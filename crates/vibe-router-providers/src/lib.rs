//! Provider registry: builds providers from config records and answers
//! resolution requests.
//!
//! This is where "add a provider without touching the routing core" lives:
//! a provider is a `ProviderConfig` record, and the generic OpenAI-compatible
//! transport serves it. Nothing here is provider-specific; a provider with
//! genuinely custom behaviour would be a new `UpstreamClient` impl selected
//! by `ProviderKind` at the server's wiring point — an extension point, not
//! an existing code path.
//!
//! Depends on: vibe-router-core, vibe-router-config.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use vibe_router_config::{AppConfig, ProviderBilling, ProviderConfig};
use vibe_router_core::{
    Candidate, Combo, MeasuredStats, ModelInfo, ModelRegistry, ModelSpec, Resolution, RouterError,
    Transport,
};

pub mod auto;
pub use auto::{
    generate_auto_combos, AutoMember, AUTO_MODEL_MEMBER_CAP, OTHERS_COMBO, TIERED_FREE_RESERVE,
};

mod http;
pub use http::{default_client, HttpUpstream};

pub(crate) mod ssrf;
pub use ssrf::{resolve_host_bounded_detailed, DnsResolveError};

pub mod pool;
pub use pool::{
    key_pool_generation, CredentialServability, InFlightGuard, KeySlot, ProviderKeyPool,
};

pub mod proxy;
pub use proxy::{
    fnv1a_hash, redact_proxy_url, redact_url_for_log, sticky_proxy_index, ProxyEntry, ProxyOrigin,
    ProxyPool, ProxyTag, CLOUDFLARE_WORKER_SCRIPT,
};

pub mod discovery;
pub use discovery::{discover, reconcile, scan_and_reconcile, DiscoveredNode, DiscoveryConfig};

pub mod contain;
pub use contain::contain_panic;

pub mod catalog;
pub use catalog::{
    apply_catalog_snapshot, sync_remote_catalog, CatalogModel, CatalogOffer, CatalogOfferModel,
    CatalogProvider, CatalogSnapshotPayload, CatalogTracked, KeylessModel, RadarCatalogModel,
    RadarCatalogProvider, RadarKeylessEndpoint, RadarProviderModel, RemoteCatalog,
    MAX_SNAPSHOT_PAYLOAD_BYTES,
};

#[cfg(any(test, feature = "test-mock"))]
pub mod mock;

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod discovery_tests;

#[cfg(test)]
mod catalog_tests;

/// A provider instance built from config.
#[derive(Debug, Clone)]
pub struct ConfigProvider {
    pub id: String,
    pub display_name: String,
    pub transport: Transport,
    pub auth: vibe_router_core::Auth,
    pub models: Vec<ModelSpec>,
    /// Whether undeclared models are forwarded rather than rejected.
    pub passthrough: bool,
    /// Operator-declared billing shape (`billing =
    /// "subscription"`), carried from config/runtime declaration
    /// into `auto/tiered` member ordering. `None` = undeclared;
    /// never inferred.
    pub billing: Option<ProviderBilling>,
    /// Operator-declared data policy (`[providers.data_policy]`
    /// or the provider API), carried from the declaration.
    /// `None` = unknown (catalog/discovery always); never
    /// inferred. Candidates copy this Arc at resolve time.
    pub data_policy: Option<Arc<vibe_router_core::DataPolicy>>,
    /// Operator opt-in (`allow_ollama_client_options` in
    /// config): inference clients may set Ollama `keep_alive`
    /// and resource `options` on this provider. Default
    /// `false` everywhere (config, runtime, catalog,
    /// discovery) — stripped at translation (wave 31 M7).
    pub allow_ollama_client_options: bool,
    /// Rotation/cooldown state for this provider's API keys. Shared across
    /// clones, so a 429 on one in-flight request cools the key for every
    /// later one.
    pub key_pool: Arc<ProviderKeyPool>,
    /// The node base (`http://192.168.1.50:20129`) this
    /// registration was created from by local-node discovery, or
    /// `None` for every other writer (config file, dashboard/API,
    /// catalog). This is the transport's SSRF trust boundary:
    /// exactly a discovery-marked registration whose claim was
    /// peer-validated as a local node (loopback/private host) and
    /// whose `transport.base_url` is still
    /// `<claim>/v1/chat/completions` may execute against a
    /// loopback/private target under the default SSRF policy
    /// (link-local/metadata stays blocked even then). A writer
    /// that clones a discovery registration onto a different
    /// endpoint must clear the mark; the transport blocks a
    /// marked registration whose URL no longer matches the claim
    /// rather than exempting — or silently reclassifying — the
    /// new target.
    pub discovery_claim_base: Option<String>,
}

impl ConfigProvider {
    /// Whether this provider's credential can serve right
    /// now (wave 90 batch B), mirroring `build_request`'s
    /// local-failure verdicts: an unresolvable static
    /// header secret fails every attempt before auth is
    /// even judged, so it is `Unavailable` whatever the
    /// pool says; keyless `Auth::None` with resolvable
    /// headers is `Servable`; Bearer/Header judge the
    /// live key pool (healthy resolvable key servable,
    /// all-cooling cooling with the earliest reopen,
    /// empty/unresolvable unavailable). An empty live
    /// pool beside a configured auth secret judges that
    /// secret: the transport's single-attempt path falls
    /// back to it. May read secret files — callers
    /// judging many models cache per provider per call.
    pub fn credential_servability(&self) -> CredentialServability {
        self.credential_servability_impl(false)
    }

    /// Non-parking [`Self::credential_servability`]
    /// (wave 101 batch B): cold file-secret verdicts
    /// answer `Unavailable` while their background
    /// refresh lands instead of parking the caller.
    /// For per-request checks on tokio workers (the
    /// member-cap alternative check, the count_tokens
    /// head walk), where unknown must not arm a cap or
    /// hold a worker; readiness surfaces keep the
    /// bounded-wait form for the true verdict.
    pub fn credential_servability_nonblocking(&self) -> CredentialServability {
        self.credential_servability_impl(true)
    }

    /// Known-verdict non-parking
    /// [`Self::credential_servability`] (wave 104
    /// batch B): `Some` when standing verdicts decide
    /// it, `None` when a cold file verdict (header or
    /// pool) could still change it. A known
    /// unresolvable header or a known-unavailable auth
    /// decides `Unavailable` even beside an unknown
    /// leg. Assignment judging answers `Some` inline
    /// on its dedicated thread and spends judge
    /// threads only on the unknown remainder, instead
    /// of one thread per provider per payload compute
    /// under CPU saturation.
    pub fn credential_servability_known_nonblocking(&self) -> Option<CredentialServability> {
        let mut header_unknown = false;
        for (_name, value) in &self.transport.headers {
            if let Some(reference) = vibe_router_core::parse_secret_reference(value) {
                match pool::header_secret_resolvable_known_nonblocking(&reference) {
                    Some(true) => {}
                    Some(false) => return Some(CredentialServability::Unavailable),
                    None => header_unknown = true,
                }
            }
        }
        let auth = match &self.auth {
            vibe_router_core::Auth::None => Some(CredentialServability::Servable),
            vibe_router_core::Auth::Bearer { key_pool }
            | vibe_router_core::Auth::Header { key_pool, .. } => {
                if self.key_pool.is_empty() {
                    match key_pool.first() {
                        Some(secret) => {
                            pool::secret_resolvable_known_nonblocking(secret).map(|resolvable| {
                                if resolvable {
                                    CredentialServability::Servable
                                } else {
                                    CredentialServability::Unavailable
                                }
                            })
                        }
                        None => Some(CredentialServability::Unavailable),
                    }
                } else {
                    self.key_pool.servability_known_nonblocking()
                }
            }
        };
        match auth {
            Some(CredentialServability::Unavailable) => Some(CredentialServability::Unavailable),
            Some(verdict) if !header_unknown => Some(verdict),
            _ => None,
        }
    }

    fn credential_servability_impl(&self, nonblocking: bool) -> CredentialServability {
        for (_name, value) in &self.transport.headers {
            if let Some(reference) = vibe_router_core::parse_secret_reference(value) {
                let resolvable = if nonblocking {
                    pool::header_secret_resolvable_nonblocking(&reference)
                } else {
                    pool::header_secret_resolvable(&reference)
                };
                if !resolvable {
                    return CredentialServability::Unavailable;
                }
            }
        }
        match &self.auth {
            vibe_router_core::Auth::None => CredentialServability::Servable,
            vibe_router_core::Auth::Bearer { key_pool }
            | vibe_router_core::Auth::Header { key_pool, .. } => {
                if self.key_pool.is_empty() {
                    let resolvable = key_pool.first().is_some_and(|secret| {
                        if nonblocking {
                            pool::secret_resolvable_nonblocking(secret)
                        } else {
                            pool::secret_resolvable(secret)
                        }
                    });
                    if resolvable {
                        CredentialServability::Servable
                    } else {
                        CredentialServability::Unavailable
                    }
                } else if nonblocking {
                    self.key_pool.servability_nonblocking()
                } else {
                    self.key_pool.servability()
                }
            }
        }
    }
}

/// The live registry. Cloned cheaply (Arc inside); swapped wholesale on
/// config reload so a hot reload never mutates a list a request is reading.
///
/// Combos come from two places: the config file, and runtime edits (the UI's
/// combo editor, persisted by the server behind its own store). Runtime
/// combos win by name, and *survive* a config reload — otherwise saving a
/// combo in the dashboard would silently lose it the moment the TOML file
/// was touched. vibe-router-providers never learns where runtime combos are stored;
/// the server hands them in as values.
///
/// Providers have the opposite precedence: a config-file provider wins
/// over a runtime provider of the same id. The file is the operator's
/// explicit, credentialed declaration; a runtime registration (catalog
/// auto-registration, discovery, a stale dashboard entry) must never
/// shadow it — nor inherit the file provider's SSRF exemption while
/// serving a different endpoint. The shadowed runtime registration is
/// kept, not deleted: removing the file provider (hot reload) reveals
/// it again, and deleting the runtime provider while the file one
/// exists still removes the shadowed registration.
/// How long fed measured stats stay usable for ordering. The
/// aggregates behind them span a trailing 24h window and the
/// server refreshes the feed every 60s while ordering or
/// auto-combos is enabled (plus on `/v1/models` and
/// `/v1/assignment` reads), so 2h of silence means the feed is
/// broken or off — at that point the stats describe a window
/// that has substantially rolled over and ordering falls back to
/// declared order instead of acting on stale evidence.
const MEASURED_STATS_MAX_AGE: Duration = Duration::from_secs(2 * 60 * 60);
/// Minimum interval between accepted measured-stats feeds:
/// ordering is a preference, not a correctness input, and
/// callers may offer fresh aggregates on every models listing.
const MEASURED_STATS_FEED_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Registry {
    inner: Arc<RwLock<RegistryData>>,
    runtime: Arc<RwLock<HashMap<String, Combo>>>,
    runtime_providers: Arc<RwLock<HashMap<String, Arc<ConfigProvider>>>>,
    /// Catalog-advertised models overlaid onto existing providers by id. Kept
    /// separate from `runtime_providers` so a catalog merge adds models WITHOUT
    /// shadowing the provider's configured transport/auth — a config hot reload
    /// stays authoritative for credentials and endpoints.
    catalog_models: Arc<RwLock<HashMap<String, Vec<ModelSpec>>>>,
    aliases: Arc<RwLock<HashMap<String, String>>>,
    /// Provider ids the operator explicitly disabled (stored runtime
    /// providers with `enabled == Some(false)`). Remembered here —
    /// not just deregistered — so a later catalog sync or discovery
    /// pass cannot re-register the same id anonymously and resurrect
    /// routing the operator turned off. Cleared when the provider is
    /// re-enabled or deleted. A config-file provider of the same id
    /// still serves: the file is a separate, explicit declaration.
    disabled_providers: Arc<RwLock<HashSet<String>>>,
    proxies: Arc<proxy::ProxyPool>,
    /// Auto-combo generation switch (`server.auto_combos`, default
    /// on): same-model groups plus the five `auto` models. Read on
    /// every rebuild; set from config on load.
    auto_combos_enabled: Arc<AtomicBool>,
    /// Free-only filter for generated chains
    /// (`server.auto_free_only`, default off): known-free +
    /// operator-declared subscription members only. Read on
    /// every rebuild; set from config on load.
    auto_free_only: Arc<AtomicBool>,
    /// Operator data-policy requirement
    /// (`[strategy.data_policy]`, default empty): generated
    /// auto chains exclude ineligible members under it, like
    /// `auto_free_only`. Read on every rebuild; set from
    /// config on load. Per-request header tightening is the
    /// driver's gate, not generation's.
    data_policy_requirement: Arc<RwLock<vibe_router_core::DataPolicyRequirement>>,
    /// Operator price-ceiling floor
    /// (`strategy.max_price_*_per_mtok`, default empty):
    /// generated auto chains exclude over-ceiling and
    /// unknown-price members under it, like
    /// `auto_free_only`. Read on every rebuild; set from
    /// config on load. Per-request tightening is the
    /// driver's gate, not generation's.
    price_ceiling: Arc<RwLock<vibe_router_core::PriceCeiling>>,
    /// Explicitly persisted operator rates (storage owner's
    /// snapshot, pushed by the server on build and on every
    /// rate edit; empty until then): the price-ceiling gate
    /// judges declared + persisted, so resolution, auto
    /// generation, execution re-validation, and the
    /// zero-eligible warning all read this. Frontier
    /// estimates never enter it — they are not stated
    /// prices. Read at resolve/rebuild time; a rate edit
    /// re-merges so generated chains re-judge immediately.
    persisted_rates: Arc<RwLock<HashMap<String, vibe_router_core::PersistedRate>>>,
    /// Latest measured serving stats per `provider/model`, fed by the
    /// server for auto-combo member ordering and combo latency
    /// ordering. Empty = no samples.
    measured: Arc<RwLock<HashMap<String, MeasuredStats>>>,
    /// When `measured` was last refreshed: throttles regeneration
    /// and stamps the stats for expiry — stats older than
    /// [`MEASURED_STATS_MAX_AGE`] are treated as absent by both
    /// ordering consumers, so a feed that stops (storage down,
    /// feature toggled) cannot pin yesterday's ordering forever.
    measured_refreshed: Arc<RwLock<Option<Instant>>>,
    /// Auto-combo names already logged as skipped on collision, so a
    /// persistent collision logs once, not on every rebuild.
    logged_collisions: Arc<RwLock<HashSet<String>>>,
    /// Serializes rebuilds: snapshot + build + wholesale write happen
    /// under this lock, so two concurrent rebuilds cannot finish out
    /// of order and overwrite a newer merged view with an older
    /// snapshot. Readers never take it; they read `inner` directly.
    rebuild_lock: Arc<Mutex<()>>,
    /// Batching deferral depth (see [`Registry::batch`]). While > 0,
    /// mutators update their layer and mark `batch_dirty` instead of
    /// rebuilding; the outermost guard's drop performs one rebuild.
    batch_depth: Arc<AtomicUsize>,
    batch_dirty: Arc<AtomicBool>,
    /// Completed rebuilds. Test observability for batching (one batch
    /// of N mutations = one rebuild); not a routing input.
    rebuild_count: Arc<AtomicU64>,
    /// The catalog-written `daily-free` combo, while the
    /// catalog owns it (wave 91 batch A, M5): rebuilds
    /// re-judge its membership against current free-only /
    /// persisted-rate / provider-paid state, so those
    /// changes bind without waiting for a catalog sync.
    /// `None` = operator-owned or absent, exempt. The
    /// runtime layer itself is never rewritten by the
    /// re-judge, so a member returns when the state that
    /// dropped it clears.
    catalog_daily_free: Arc<RwLock<Option<Combo>>>,
    /// Retained one-time credit catalog offers from the
    /// tracked catalog feed (wave 94 batch E), published by
    /// catalog sync for the free-tiers surface. Not a
    /// routing input: unregistered offers never register
    /// or route anything by themselves.
    catalog_offers: Arc<RwLock<Vec<CatalogOffer>>>,
    /// A remote-catalog snapshot replay is still pending
    /// (wave 115 batch B, live 2026-12-26 07:02 Tehran:
    /// a daily-free request queued through a wedge and
    /// restart landed on the fresh process before the
    /// replay registered the combo, and answered a
    /// terminal 404 `model_not_found` for a model that
    /// existed seconds later). While pending, an
    /// unknown-model resolution is a retryable 503, not
    /// a terminal 404: the catalog may be about to
    /// register exactly that name. Known config errors
    /// (alias cycle, empty combo) stay 404. Set by the
    /// server beside its assignment-payload label.
    catalog_replay_pending: Arc<AtomicBool>,
}

/// RAII guard returned by [`Registry::batch`]. While any guard is
/// alive, registry mutators defer their rebuild; dropping the
/// outermost guard performs a single rebuild publishing every
/// deferred change atomically. Guards nest (depth-counted) and are
/// `Send`, so a batch may be held across `.await` points — the
/// pre-batch snapshot keeps serving meanwhile. A single mutation
/// made by another task while a batch is open is likewise deferred
/// until the batch ends (bounded by the batch's duration); config
/// reload is the exception and always rebuilds immediately.
pub struct RegistryBatchGuard {
    registry: Registry,
}

impl Drop for RegistryBatchGuard {
    fn drop(&mut self) {
        // Publish even on panic unwind: the layers already hold the
        // partially applied changes, and converging the merged view
        // to them matches what per-mutation rebuilds would have left.
        if self.registry.batch_depth.fetch_sub(1, Ordering::SeqCst) == 1
            && self.registry.batch_dirty.swap(false, Ordering::SeqCst)
        {
            self.registry.rebuild_from_layers();
        }
    }
}

/// Longest alias chain resolution will walk. Beyond this the
/// chain is reported as an error with detail instead of silently
/// stopping mid-chain and 404ing with a misleading message.
const MAX_ALIAS_HOPS: usize = 16;

struct RegistryData {
    providers: HashMap<String, Arc<ConfigProvider>>,
    file_providers: HashMap<String, Arc<ConfigProvider>>,
    /// File combos merged with runtime combos (runtime wins) — what
    /// resolution actually reads.
    combos: HashMap<String, Combo>,
    /// The config file's combos, unmerged. Kept because the merged map
    /// cannot answer "what did the file say?" once a runtime combo shadows
    /// one by name — and deleting a runtime combo must reveal it again.
    file_combos: HashMap<String, Combo>,
    /// Generated auto-combos (same-model groups, `others`, and the
    /// five `auto` models), unmerged. Lowest precedence: a file or
    /// runtime combo of the same name replaces (in fact, prevents)
    /// the generated one.
    auto_combos: HashMap<String, Combo>,
    /// Generated free-only chains in this generation
    /// (wave 92 batch A): the generated auto combos while
    /// `server.auto_free_only` is on, plus the
    /// catalog-owned `daily-free` chain while free-only
    /// filtered it. Candidates resolved from these carry
    /// `require_unmetered` so execution re-validates the
    /// then-current provider generation; operator combos
    /// (file or runtime, including an operator overwrite
    /// of `daily-free`) are never in this set. Computed
    /// at rebuild, where the ownership layers are known.
    generated_free_only_combos: HashSet<String>,
    /// Set of `provider/model` strings declared by providers with model lists.
    known: HashSet<String>,
    /// Exact-twin health identity (wave 97 batch A):
    /// provider id -> canonical (smallest) twin id, for
    /// registrations stating the same endpoint,
    /// presentation, and keys (or the same keyless
    /// endpoint) under a second id. Health cooling /
    /// circuit / provider-scope verdicts key on the
    /// canonical id so a twin id cannot evade them.
    /// Only non-canonical twins are stored; absence =
    /// the provider's own id is its health identity.
    health_canonical: HashMap<String, String>,
    /// Reverse twin index (wave 159 batch B): canonical
    /// id -> every member of its exact-twin group,
    /// canonical included, sorted. Twin lookup used to
    /// scan the whole canonical map per entry/candidate,
    /// so a catalog with many twins beside many models
    /// paid entries x twins compares on every
    /// listing/assignment build.
    twin_groups: HashMap<String, Vec<String>>,
}

impl Registry {
    pub fn from_config(cfg: &AppConfig) -> Self {
        let this = Self {
            inner: Arc::new(RwLock::new(RegistryData {
                providers: HashMap::new(),
                file_providers: HashMap::new(),
                combos: HashMap::new(),
                file_combos: HashMap::new(),
                auto_combos: HashMap::new(),
                generated_free_only_combos: HashSet::new(),
                known: HashSet::new(),
                health_canonical: HashMap::new(),
                twin_groups: HashMap::new(),
            })),
            runtime: Arc::new(RwLock::new(HashMap::new())),
            runtime_providers: Arc::new(RwLock::new(HashMap::new())),
            catalog_models: Arc::new(RwLock::new(HashMap::new())),
            aliases: Arc::new(RwLock::new(HashMap::new())),
            disabled_providers: Arc::new(RwLock::new(HashSet::new())),
            proxies: Arc::new(proxy::ProxyPool::new()),
            auto_combos_enabled: Arc::new(AtomicBool::new(true)),
            auto_free_only: Arc::new(AtomicBool::new(false)),
            data_policy_requirement: Arc::new(RwLock::new(
                vibe_router_core::DataPolicyRequirement::default(),
            )),
            price_ceiling: Arc::new(RwLock::new(vibe_router_core::PriceCeiling::default())),
            persisted_rates: Arc::new(RwLock::new(HashMap::new())),
            measured: Arc::new(RwLock::new(HashMap::new())),
            measured_refreshed: Arc::new(RwLock::new(None)),
            logged_collisions: Arc::new(RwLock::new(HashSet::new())),
            rebuild_lock: Arc::new(Mutex::new(())),
            batch_depth: Arc::new(AtomicUsize::new(0)),
            batch_dirty: Arc::new(AtomicBool::new(false)),
            rebuild_count: Arc::new(AtomicU64::new(0)),
            catalog_daily_free: Arc::new(RwLock::new(None)),
            catalog_offers: Arc::new(RwLock::new(Vec::new())),
            catalog_replay_pending: Arc::new(AtomicBool::new(false)),
        };
        this.load(cfg);
        this
    }

    fn load(&self, cfg: &AppConfig) {
        // Key-pool state survives a reload when the provider's
        // pool identity is unchanged: rebuilding fresh pools on
        // every TOML touch forgot auth retirements and 429
        // backoff, so dead keys were retried after any edit.
        // A changed identity gets a fresh pool — slot
        // indices/cooldowns no longer refer to the same keys
        // presented the same way to the same endpoint.
        let previous = self.inner.read().file_providers.clone();
        // Exact twins already registered at runtime
        // (wave 96 batch A): a file provider stating the
        // same endpoint, presentation, and keys as a
        // runtime registration shares its pool, so a mark
        // recorded through either id benches the key for
        // both.
        let runtime_twins: Vec<Arc<ConfigProvider>> =
            self.runtime_providers.read().values().cloned().collect();
        let mut entries: Vec<ConfigProvider> = Vec::new();
        for p in &cfg.providers {
            let mut provider = build_provider(p);
            if let Some(old) = previous.get(&provider.id) {
                if same_pool_identity(old, &provider) {
                    provider.key_pool = old.key_pool.clone();
                    provider.key_pool.set_auth_cooldown(auth_cooldown_of(p));
                }
            }
            // Exact twin of an earlier file provider or a
            // runtime registration (wave 96 batch A):
            // converge on the standing pool, absorbing
            // this build's marks (a preserved pool's
            // retirements included) instead of selecting
            // the same dead key through the second id.
            if !entries
                .iter()
                .any(|earlier| adopt_twin_pool(&mut provider, earlier))
            {
                let _ = runtime_twins.iter().any(|existing| {
                    if existing.id == provider.id {
                        adopt_same_id_pool(&mut provider, existing)
                    } else {
                        adopt_twin_pool(&mut provider, existing)
                    }
                });
            }
            entries.push(provider);
        }
        let mut file_providers = HashMap::new();
        for provider in entries {
            file_providers.insert(provider.id.clone(), Arc::new(provider));
        }
        let file_combos: HashMap<String, Combo> = cfg
            .combos
            .iter()
            .map(|c| {
                // Config validation rejects an unparseable
                // strategy at load; a programmatically built
                // config that bypassed it warns loudly here
                // and routes fallback rather than panicking a
                // reload.
                let strategy = match c.combo_strategy() {
                    Ok(strategy) => strategy,
                    Err(detail) => {
                        tracing::warn!(
                            combo = %c.name,
                            "invalid combo strategy ({detail}); routing fallback"
                        );
                        Default::default()
                    }
                };
                (
                    c.name.clone(),
                    Combo {
                        name: c.name.clone(),
                        description: c.description.clone(),
                        models: c.models.clone(),
                        strategy,
                    },
                )
            })
            .collect();
        self.auto_combos_enabled
            .store(cfg.server.auto_combos, Ordering::Relaxed);
        self.auto_free_only
            .store(cfg.server.auto_free_only, Ordering::Relaxed);
        *self.data_policy_requirement.write() =
            cfg.strategy.data_policy.clone().unwrap_or_default();
        *self.price_ceiling.write() = cfg.strategy.price_ceiling();
        self.rebuild(file_providers, file_combos);
        // Loud warning when a requirement is set but no
        // registered provider can satisfy it: every request
        // will 403 `data_policy` until a declaration lands.
        // Startup and hot reload both pass through here.
        let requirement = self.data_policy_requirement.read().clone();
        if !requirement.is_empty() {
            let eligible = self
                .inner
                .read()
                .providers
                .values()
                .filter(|p| requirement.check(p.data_policy.as_deref()).is_ok())
                .count();
            if eligible == 0 {
                tracing::warn!(
                    requirement = %requirement.canonical(),
                    "data-policy requirement is set but zero registered providers                      declare a satisfying [providers.data_policy]; constrained                      requests will fail with 403 data_policy (unknown is ineligible)"
                );
            }
        }
        // Same loud warning for the operator price ceiling:
        // set, but no declared model can serve under it
        // (over-ceiling or unknown price everywhere, nothing
        // known-free/subscription) — every request will 403
        // `price_ceiling` until a price is declared or the
        // ceiling raised. Passthrough models state no price,
        // so they cannot satisfy it either.
        let ceiling = *self.price_ceiling.read();
        if !ceiling.is_empty() {
            let eligible = self
                .inner
                .read()
                .providers
                .values()
                .flat_map(|p| {
                    let subscription = p.billing == Some(ProviderBilling::Subscription);
                    let persisted = self.persisted_rates.read();
                    let provider_id = p.id.clone();
                    p.models.iter().map(move |m| {
                        (
                            m.effective_price_micros(),
                            vibe_router_core::persisted_rate_for(
                                &persisted,
                                &provider_id,
                                &format!("{provider_id}/{}", m.id),
                            )
                            .filter(|rate| !(m.offer_blocks_known_free() && !rate.is_nonzero())),
                            m.effective_free(),
                            subscription && !m.offer_blocks_known_free(),
                        )
                    })
                })
                .filter(|(price, persisted, free, subscription)| {
                    ceiling
                        .check_judged(*price, *persisted, *free, *subscription)
                        .is_ok()
                })
                .count();
            if eligible == 0 {
                tracing::warn!(
                    ceiling = %ceiling.canonical(),
                    "operator price ceiling is set but zero declared models can \
                     serve under it; requests will fail with 403 price_ceiling \
                     (unknown price is ineligible)"
                );
            }
        }
    }

    /// Open a mutation batch: mutators called while the guard (or a
    /// nested one) is alive update their layer immediately but defer
    /// the merged-view rebuild to the outermost guard's drop, so a
    /// bulk reconcile (catalog sync, discovery, startup restore)
    /// pays one O(models) rebuild instead of one per setter.
    /// Visibility becomes an atomic snapshot at batch end rather
    /// than per-mutation — readers keep serving the pre-batch view
    /// meanwhile, which also means a half-reconciled registry is
    /// never served.
    pub fn batch(&self) -> RegistryBatchGuard {
        self.batch_depth.fetch_add(1, Ordering::SeqCst);
        RegistryBatchGuard {
            registry: self.clone(),
        }
    }

    /// Completed merged-view rebuilds (test observability).
    #[cfg(test)]
    pub(crate) fn rebuild_count(&self) -> u64 {
        self.rebuild_count.load(Ordering::SeqCst)
    }

    /// Rebuild the merged registry view from the file half plus every
    /// runtime layer (runtime providers/combos, catalog overlays,
    /// aliases, measured stats) and regenerate the auto-combos
    /// (same-model groups plus the five `auto` models).
    /// Precedence, lowest first: auto-combos < file combos < runtime
    /// combos; for providers, runtime < file (see the type docs).
    /// Auto-combo generation additionally skips any name a
    /// file/runtime combo, alias, or provider already owns.
    ///
    /// Serialized by `rebuild_lock` across snapshot + build + write:
    /// a rebuild that snapshots later always writes later, so no
    /// concurrent mutator's update is lost to an older snapshot.
    fn rebuild(
        &self,
        file_providers: HashMap<String, Arc<ConfigProvider>>,
        file_combos: HashMap<String, Combo>,
    ) {
        let _serialized = self.rebuild_lock.lock();
        self.rebuild_locked(file_providers, file_combos);
    }

    /// [`Registry::rebuild`] with `rebuild_lock` already held.
    fn rebuild_locked(
        &self,
        file_providers: HashMap<String, Arc<ConfigProvider>>,
        file_combos: HashMap<String, Combo>,
    ) {
        self.rebuild_count.fetch_add(1, Ordering::SeqCst);
        let runtime_combos = self.runtime.read().clone();
        let runtime_provs = self.runtime_providers.read().clone();
        let alias_names: HashSet<String> = self.aliases.read().keys().cloned().collect();
        // Expired stats are absent stats: auto-combo member
        // ordering must not keep acting on a feed that stopped.
        let measured = if self.measured_stats_fresh() {
            self.measured.read().clone()
        } else {
            HashMap::new()
        };
        // File providers win over runtime providers of the same id:
        // insert runtime first, then let the file half overwrite.
        // (Runtime combos keep the opposite precedence below.)
        let mut providers = runtime_provs;
        for (id, p) in &file_providers {
            providers.insert(id.clone(), p.clone());
        }
        // Disabled-id memory: an operator-disabled id never serves
        // from a runtime/catalog/discovery registration, whichever
        // path (re-)registered it. A file provider of the same id is
        // the operator's explicit declaration and still serves.
        {
            let disabled = self.disabled_providers.read();
            if !disabled.is_empty() {
                providers.retain(|id, _| file_providers.contains_key(id) || !disabled.contains(id));
            }
        }
        self.apply_catalog_overlays(&mut providers);
        let mut known = HashSet::new();
        for p in providers.values() {
            for m in &p.models {
                known.insert(format!("{}/{}", p.id, m.id));
            }
        }
        let (auto_combos, skipped) = if self.auto_combos_enabled.load(Ordering::Relaxed) {
            let mut reserved: HashSet<String> = file_combos.keys().cloned().collect();
            reserved.extend(runtime_combos.keys().cloned());
            reserved.extend(alias_names);
            reserved.extend(providers.keys().cloned());
            reserved.insert(crate::catalog::DAILY_FREE_COMBO.to_string());
            reserved.insert(crate::catalog::FREE_ALIAS.to_string());
            let members: Vec<AutoMember> = providers
                .values()
                .flat_map(|p| {
                    let subscription = p.billing == Some(ProviderBilling::Subscription);
                    let data_policy = p.data_policy.clone();
                    let persisted = self.persisted_rates.read();
                    p.models.iter().map(move |m| {
                        let mut member = AutoMember::from_spec(&p.id, subscription, m);
                        member.data_policy = data_policy.clone();
                        member.persisted_rate = vibe_router_core::persisted_rate_for(
                            &persisted,
                            &p.id,
                            &format!("{}/{}", p.id, m.id),
                        );
                        member
                    })
                })
                .collect();
            // Provider ids separately: a provider named `auto`
            // suppresses all five auto models, while a combo/alias
            // named `auto` owns only the bare name (see auto.rs).
            let provider_ids: HashSet<String> = providers.keys().cloned().collect();
            let (combos, skipped) = generate_auto_combos(
                &members,
                &reserved,
                &provider_ids,
                &measured,
                self.auto_free_only.load(Ordering::Relaxed),
                &self.data_policy_requirement.read(),
                &self.price_ceiling.read(),
            );
            (
                combos.into_iter().map(|c| (c.name.clone(), c)).collect(),
                skipped,
            )
        } else {
            (HashMap::new(), Vec::new())
        };
        let mut combos = auto_combos.clone();
        for (name, combo) in &file_combos {
            combos.insert(name.clone(), combo.clone());
        }
        // Daily-free re-judge (wave 91 batch A, M5): only
        // the exact catalog-written runtime combo is
        // filtered, against the merged providers, current
        // persisted rates, and current free-only flag. An
        // operator overwrite differs from the marker and
        // is exempt; an emptied catalog chain reveals any
        // file combo underneath.
        let catalog_daily_free = self.catalog_daily_free.read().clone();
        let persisted = self.persisted_rates.read().clone();
        let free_only = self.auto_free_only.load(Ordering::Relaxed);
        // Generated free-only chains (wave 92 batch A):
        // generated auto names cannot collide with
        // operator layers (reserved above), so under
        // free-only every generated auto chain qualifies;
        // the catalog daily-free chain joins only when
        // the catalog-owned combo actually serves under
        // free-only filtering below.
        let mut generated_free_only_combos: HashSet<String> = if free_only {
            auto_combos.keys().cloned().collect()
        } else {
            HashSet::new()
        };
        for (name, combo) in &runtime_combos {
            if name == crate::catalog::DAILY_FREE_COMBO
                && catalog_daily_free.as_ref() == Some(combo)
            {
                let mut filtered = combo.clone();
                filtered.models.retain(|entry| {
                    daily_free_member_eligible_in(&providers, &persisted, entry, free_only)
                });
                if !filtered.models.is_empty() {
                    if free_only {
                        generated_free_only_combos.insert(name.clone());
                    }
                    combos.insert(name.clone(), filtered);
                }
            } else {
                combos.insert(name.clone(), combo.clone());
            }
        }
        let health_canonical = health_canonical_map(&providers);
        let twin_groups = twin_groups_map(&health_canonical);
        *self.inner.write() = RegistryData {
            providers,
            file_providers,
            combos,
            file_combos,
            auto_combos,
            generated_free_only_combos,
            known,
            health_canonical,
            twin_groups,
        };
        // Log each persistent collision once, not on every rebuild.
        let mut logged = self.logged_collisions.write();
        logged.retain(|name| skipped.contains(name));
        for name in &skipped {
            if logged.insert(name.clone()) {
                tracing::info!(
                    combo = %name,
                    "auto-combo skipped: name already owned by a config/runtime combo, alias, or provider"
                );
            }
        }
    }

    /// Replace the config-derived half of the registry, keeping runtime combos and providers.
    pub fn reload(&self, cfg: &AppConfig) {
        self.load(cfg);
    }

    /// Add or replace a runtime provider. If a file provider owns
    /// the same id, the runtime registration is stored but shadowed
    /// (the file provider serves) until the file provider goes away.
    pub fn set_runtime_provider(&self, mut provider: ConfigProvider) {
        let id = provider.id.clone();
        {
            // Pool identity survives a runtime replacement
            // exactly as a file reload (wave 96 batch A):
            // an admin save that changes no identity field
            // used to rebuild a fresh pool and forget auth
            // retirements/429 cooldowns. An exact twin of
            // a standing registration shares its pool.
            // Lock order inner -> runtime_providers, as in
            // `set_runtime_provider_if`.
            let data = self.inner.read();
            let mut runtime = self.runtime_providers.write();
            adopt_standing_pool(
                &mut provider,
                runtime.get(&id).map(|p| p.as_ref()),
                runtime
                    .values()
                    .map(|p| p.as_ref())
                    .chain(data.file_providers.values().map(|p| p.as_ref())),
            );
            runtime.insert(id, Arc::new(provider));
        }
        self.remerge();
    }

    /// Conditionally add/replace a runtime provider: `condition`
    /// is evaluated against the current runtime-layer registration
    /// (plus file-declared and operator-disabled state) under the
    /// same locks that then perform the insert, so a check made
    /// before an `.await` (catalog DNS validation, discovery scan)
    /// cannot clobber an operator provider created — or an id
    /// disabled — during that await. Returns whether the provider
    /// was installed. Lock order inner -> disabled ->
    /// runtime_providers; no other path holds runtime_providers
    /// while acquiring inner/disabled (rebuilds clone layers and
    /// drop the guards before writing the merged view).
    pub fn set_runtime_provider_if(
        &self,
        mut provider: ConfigProvider,
        condition: impl FnOnce(Option<&ConfigProvider>, bool, bool) -> bool,
    ) -> bool {
        let id = provider.id.clone();
        {
            let data = self.inner.read();
            let is_file = data.file_providers.contains_key(&id);
            let disabled = self.disabled_providers.read();
            let mut runtime = self.runtime_providers.write();
            if !condition(
                runtime.get(&id).map(|p| p.as_ref()),
                is_file,
                disabled.contains(&id),
            ) {
                return false;
            }
            // Same pool-identity adoption as
            // `set_runtime_provider` (wave 96 batch A),
            // under the locks that install it.
            adopt_standing_pool(
                &mut provider,
                runtime.get(&id).map(|p| p.as_ref()),
                runtime
                    .values()
                    .map(|p| p.as_ref())
                    .chain(data.file_providers.values().map(|p| p.as_ref())),
            );
            runtime.insert(id, Arc::new(provider));
        }
        self.remerge();
        true
    }

    /// Conditionally remove a runtime provider (see
    /// [`Self::set_runtime_provider_if`]): stale-cleanup paths
    /// re-check ownership under the removal lock, so a
    /// registration the operator took over in the meantime is
    /// never deleted. Returns whether anything was removed.
    pub fn remove_runtime_provider_if(
        &self,
        id: &str,
        condition: impl FnOnce(Option<&ConfigProvider>) -> bool,
    ) -> bool {
        let removed = {
            let mut runtime = self.runtime_providers.write();
            if !condition(runtime.get(id).map(|p| p.as_ref())) {
                return false;
            }
            runtime.remove(id).is_some()
        };
        if removed {
            self.remerge();
        }
        removed
    }

    /// Remove a runtime provider. A file provider of the same id is
    /// unaffected (it was already the one serving); with no file
    /// provider, the id stops resolving.
    pub fn remove_runtime_provider(&self, id: &str) {
        self.runtime_providers.write().remove(id);
        self.remerge();
    }

    /// Record or clear the operator's disable of provider `id`.
    /// While disabled, the id is excluded from the merged view (see
    /// the rebuild guard) and catalog/discovery registration sites
    /// skip it, so neither feed can resurrect it anonymously.
    /// Callers clear it on re-enable (before re-registering) and on
    /// delete (the stored provider is gone, so the id is free).
    pub fn set_provider_disabled(&self, id: &str, disabled: bool) {
        let changed = {
            let mut set = self.disabled_providers.write();
            if disabled {
                set.insert(id.to_string())
            } else {
                set.remove(id)
            }
        };
        if changed {
            self.remerge();
        }
    }

    /// True while the operator's disable of `id` is remembered.
    pub fn is_provider_disabled(&self, id: &str) -> bool {
        self.disabled_providers.read().contains(id)
    }

    /// Canonical fingerprint of the routing *identity* surface:
    /// provider id → (base_url, wire format), combo name → ordered
    /// members, alias → target. The serve loop compares it across a
    /// catalog sync / discovery pass and purges the prompt cache
    /// only when it changed — a cached answer is only valid while
    /// the identity that produced it still routes the same way, but
    /// purging on every sync (interval can be 30s) would gut the
    /// cache. Generated auto-combos are excluded: their member
    /// order follows measured stats, and a stats refeed must not
    /// purge. Routing-decision metadata is included (wave 51
    /// audit): stated price / free / billing (sort:price,
    /// max_price, budget gate), declared data policy
    /// (deny/zdr gates), capability / context / effort /
    /// stated-latency declarations (require_parameters,
    /// demotions, sort:latency), passthrough and the Ollama
    /// client-options opt-in — each changes who may answer or
    /// what is forwarded, so a sync changing only metadata
    /// must purge exactly as a persisted-rate change does
    /// (wave 50 audit). Display/provenance text (names,
    /// quality source, policy source/as-of) and auto-only
    /// ordering inputs (quality tier/score, stated limits —
    /// generated chains are member-keyed in the cache and
    /// skip it as fallbacks) stay excluded. The
    /// credential *shape* is included (auth scheme, auth header
    /// name, configured headers): switching a provider from
    /// bearer to a custom header, or adding a routing header,
    /// can change which account/tier answers at the same URL,
    /// so it must purge like an endpoint change. Each stated
    /// header value enters only as its SHA-256 digest beside
    /// the header name, in declaration order (wave 82: a
    /// value-only change — a different tenant/account selector
    /// under the same header name — used to keep serving the
    /// cached identity; the digest moves the fingerprint
    /// without ever carrying the value, which can itself be a
    /// credential, in plaintext). Auth secret values stay
    /// excluded entirely: rotating a key for the same account
    /// is not an identity change and must not purge.
    pub fn identity_fingerprint(&self) -> String {
        // Lock order inner -> aliases -> runtime, matching
        // resolve/list (see resolve_alias).
        let data = self.inner.read();
        let aliases = self.aliases.read();
        let runtime_combos = self.runtime.read();
        // Every field is length-prefixed: space/comma/newline
        // joins let distinct identities fingerprint identically
        // (combo ["a,b", "c"] vs ["a", "b,c"]), which would skip
        // the cache purge an identity change requires.
        fn field(out: &mut String, value: &str) {
            out.push_str(&value.len().to_string());
            out.push(':');
            out.push_str(value);
            out.push('\n');
        }
        let mut out = String::new();
        let mut provider_ids: Vec<&String> = data.providers.keys().collect();
        provider_ids.sort();
        for id in provider_ids {
            let p = &data.providers[id];
            field(&mut out, "provider");
            field(&mut out, id);
            // Wave 104 batch A: the endpoint enters in the
            // normalized spelling pool/health identity
            // already judges (bare `/v1` for the full
            // endpoint, scheme/host case, default port,
            // trailing slash), so a cosmetic respelling
            // does not purge the cache for an identity
            // that routes identically.
            field(
                &mut out,
                &normalized_base_url(&p.transport.base_url, p.transport.format),
            );
            field(&mut out, p.transport.format.as_str());
            // Credential shape (see fn docs): scheme, header
            // names, and header-value digests, never a value.
            // Wave 104 batch A: the Authorization header
            // under the Bearer scheme is the bearer
            // presentation, stated identically.
            match &p.auth {
                vibe_router_core::Auth::None => field(&mut out, "auth:none"),
                vibe_router_core::Auth::Bearer { .. } => field(&mut out, "auth:bearer"),
                vibe_router_core::Auth::Header {
                    name,
                    scheme: vibe_router_core::HeaderScheme::Bearer,
                    ..
                } if name.eq_ignore_ascii_case("authorization") => field(&mut out, "auth:bearer"),
                vibe_router_core::Auth::Header { name, scheme, .. } => {
                    field(&mut out, "auth:header");
                    field(&mut out, &name.to_ascii_lowercase());
                    field(
                        &mut out,
                        match scheme {
                            vibe_router_core::HeaderScheme::Raw => "raw",
                            vibe_router_core::HeaderScheme::Bearer => "bearer",
                        },
                    );
                }
            }
            // Declaration order, duplicates included: the
            // transport sends headers in this order, so
            // swapping two same-name values is a different
            // stated identity. The value enters only as a
            // SHA-256 digest (see fn docs).
            field(&mut out, &p.transport.headers.len().to_string());
            for (name, value) in &p.transport.headers {
                use sha2::Digest as _;
                field(&mut out, &name.to_ascii_lowercase());
                let digest = sha2::Sha256::digest(value.as_bytes());
                let mut hex = String::with_capacity(digest.len() * 2);
                for byte in digest {
                    use std::fmt::Write as _;
                    let _ = write!(hex, "{byte:02x}");
                }
                field(&mut out, &hex);
            }
            // Routing-decision declarations (wave 51 audit,
            // see fn docs): every field a gate, demotion, or
            // sort judges, in declaration order for models
            // (list order can rank) and sorted order for
            // capability/region sets (order states nothing).
            fn opt_bool(out: &mut String, value: Option<bool>) {
                field(
                    out,
                    match value {
                        None => "unknown",
                        Some(true) => "true",
                        Some(false) => "false",
                    },
                );
            }
            fn opt_u64(out: &mut String, value: Option<u64>) {
                match value {
                    None => field(out, "unknown"),
                    Some(v) => field(out, &v.to_string()),
                }
            }
            field(
                &mut out,
                if p.passthrough {
                    "passthrough"
                } else {
                    "declared"
                },
            );
            field(
                &mut out,
                match p.billing {
                    Some(ProviderBilling::Subscription) => "billing:subscription",
                    None => "billing:undeclared",
                },
            );
            field(
                &mut out,
                if p.allow_ollama_client_options {
                    "ollama-options:client"
                } else {
                    "ollama-options:stripped"
                },
            );
            match &p.data_policy {
                None => field(&mut out, "data-policy:unknown"),
                Some(policy) => {
                    field(&mut out, "data-policy:declared");
                    opt_bool(&mut out, policy.training);
                    field(&mut out, policy.retention.map_or("unknown", |r| r.as_str()));
                    opt_u64(&mut out, policy.retention_days.map(u64::from));
                    match &policy.regions {
                        None => field(&mut out, "regions:unknown"),
                        Some(regions) => {
                            let mut regions = regions.clone();
                            regions.sort();
                            field(&mut out, &regions.len().to_string());
                            for region in &regions {
                                field(&mut out, region);
                            }
                        }
                    }
                }
            }
            field(&mut out, &p.models.len().to_string());
            for model in &p.models {
                field(&mut out, "model");
                field(&mut out, &model.id);
                opt_u64(&mut out, model.context.map(u64::from));
                opt_u64(&mut out, model.max_output.map(u64::from));
                let mut capabilities: Vec<&str> =
                    model.capabilities.iter().map(|c| c.as_str()).collect();
                capabilities.sort_unstable();
                field(&mut out, &capabilities.len().to_string());
                for capability in capabilities {
                    field(&mut out, capability);
                }
                match &model.effort_levels {
                    None => field(&mut out, "effort:unknown"),
                    Some(levels) => {
                        field(&mut out, &levels.len().to_string());
                        for level in levels {
                            field(&mut out, level);
                        }
                    }
                }
                opt_bool(&mut out, model.supports_tools);
                opt_bool(&mut out, model.supports_vision);
                opt_bool(&mut out, model.free);
                match model.price_micros {
                    None => field(&mut out, "price:unknown"),
                    Some(price) => {
                        field(&mut out, &price.prompt.to_string());
                        field(&mut out, &price.completion.to_string());
                    }
                }
                match &model.stated_offer {
                    None => field(&mut out, "offer:unknown"),
                    Some(offer) => {
                        field(&mut out, offer.kind.as_str());
                        opt_u64(&mut out, offer.grant_tokens_total);
                        match &offer.note {
                            None => field(&mut out, "offer-note:unknown"),
                            Some(note) => field(&mut out, note),
                        }
                        opt_bool(&mut out, offer.requires_card);
                        opt_bool(&mut out, offer.requires_deposit);
                        match &offer.claim_url {
                            None => field(&mut out, "offer-claim:unknown"),
                            Some(url) => field(&mut out, url),
                        }
                    }
                }
                match model.stated_latency {
                    None => field(&mut out, "stated-latency:unknown"),
                    Some(latency) => {
                        opt_u64(&mut out, latency.p50_ms);
                        opt_u64(&mut out, latency.success_rate_milli.map(u64::from));
                        opt_u64(&mut out, latency.samples);
                    }
                }
            }
        }
        // File combos merged with runtime combos (runtime wins) —
        // the non-generated combo surface. Auto-combos live only in
        // `data.auto_combos` and never enter here.
        let mut combos: HashMap<&String, &Combo> = HashMap::new();
        for (name, combo) in &data.file_combos {
            combos.insert(name, combo);
        }
        for (name, combo) in runtime_combos.iter() {
            combos.insert(name, combo);
        }
        let mut combo_names: Vec<&String> = combos.keys().copied().collect();
        combo_names.sort();
        for name in combo_names {
            field(&mut out, "combo");
            field(&mut out, name);
            // Strategy + sticky batch are routing identity
            // (wave 52 audit): flipping a combo between
            // fallback and round-robin (or resizing its
            // batch) changes who answers next, so a sync or
            // reload changing only the strategy must purge
            // exactly as a member change does.
            field(&mut out, combos[name].strategy.as_str());
            match combos[name].strategy.sticky_limit() {
                Some(limit) => field(&mut out, &limit.to_string()),
                None => field(&mut out, "sticky:none"),
            }
            field(&mut out, &combos[name].models.len().to_string());
            for model in &combos[name].models {
                field(&mut out, model);
            }
        }
        let mut alias_names: Vec<&String> = aliases.keys().collect();
        alias_names.sort();
        for alias in alias_names {
            field(&mut out, "alias");
            field(&mut out, alias);
            field(&mut out, &aliases[alias]);
        }
        out
    }

    /// True when `id` was declared in the config file.
    pub fn is_file_provider(&self, id: &str) -> bool {
        self.inner.read().file_providers.contains_key(id)
    }

    /// The runtime-layer registration for `id`, whether or not a
    /// file provider currently shadows it in the merged view.
    /// Ownership checks (catalog refresh/cleanup) must look here,
    /// not at [`Registry::provider`]: the merged view cannot tell a
    /// credentialed shadowed registration from no registration.
    pub fn runtime_provider(&self, id: &str) -> Option<Arc<ConfigProvider>> {
        self.runtime_providers.read().get(id).cloned()
    }

    /// Providers authored at runtime rather than in the config file.
    /// Includes registrations currently shadowed by a file provider
    /// of the same id — they exist and can be deleted.
    pub fn runtime_provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.runtime_providers.read().keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Add or replace a runtime combo. The server validates the model list
    /// against [`Registry::known_models`] before calling this.
    pub fn set_runtime_combo(&self, combo: Combo) {
        let name = combo.name.clone();
        self.runtime.write().insert(name, combo);
        self.remerge();
    }

    /// Conditionally add/replace a runtime combo: `condition`
    /// sees the current runtime combo and whether a file combo
    /// owns the name, evaluated under the insert locks (see
    /// [`Self::set_runtime_provider_if`]). The catalog's
    /// daily-free ownership check uses this so an operator combo
    /// created between check and set is never clobbered.
    pub fn set_runtime_combo_if(
        &self,
        combo: Combo,
        condition: impl FnOnce(Option<&Combo>, bool) -> bool,
    ) -> bool {
        let name = combo.name.clone();
        {
            let data = self.inner.read();
            let is_file = data.file_combos.contains_key(&name);
            let mut runtime = self.runtime.write();
            if !condition(runtime.get(&name), is_file) {
                return false;
            }
            runtime.insert(name, combo);
        }
        self.remerge();
        true
    }

    /// Conditionally remove a runtime combo (see
    /// [`Self::set_runtime_combo_if`]).
    pub fn remove_runtime_combo_if(
        &self,
        name: &str,
        condition: impl FnOnce(Option<&Combo>, bool) -> bool,
    ) -> bool {
        let removed = {
            let data = self.inner.read();
            let is_file = data.file_combos.contains_key(name);
            let mut runtime = self.runtime.write();
            if !condition(runtime.get(name), is_file) {
                return false;
            }
            runtime.remove(name).is_some()
        };
        if removed {
            self.remerge();
        }
        removed
    }

    /// Remove a runtime combo, unmasking a file combo of the same name if one
    /// exists.
    pub fn remove_runtime_combo(&self, name: &str) {
        self.runtime.write().remove(name);
        self.remerge();
    }

    /// Record catalog ownership of `daily-free` after a
    /// catalog sync (wave 91 batch A, M5): `Some(combo)`
    /// is the exact combo the catalog wrote, `None` ends
    /// catalog ownership. Re-merges so the re-judge binds
    /// immediately.
    pub(crate) fn note_catalog_daily_free(&self, written: Option<Combo>) {
        *self.catalog_daily_free.write() = written;
        self.remerge();
    }

    /// Publish the retained one-time credit catalog offers
    /// after a catalog sync (wave 94 batch E). No remerge:
    /// offers are a surface input, never a routing input.
    pub(crate) fn set_catalog_offers(&self, offers: Vec<CatalogOffer>) {
        *self.catalog_offers.write() = offers;
    }

    /// Retained one-time credit catalog offers, minus any
    /// provider the operator disabled (a disabled id must
    /// not reappear as a claimable offer; a file provider
    /// of the same id still serves and is the caller's
    /// registered-provider filter to apply).
    pub fn catalog_offers(&self) -> Vec<CatalogOffer> {
        let disabled = self.disabled_providers.read();
        let file_ids: HashSet<String> = self.inner.read().file_providers.keys().cloned().collect();
        self.catalog_offers
            .read()
            .iter()
            .filter(|offer| {
                !disabled.contains(&offer.provider_id) || file_ids.contains(&offer.provider_id)
            })
            .cloned()
            .collect()
    }

    /// Rebuild the merged view from the current file half + layers,
    /// unless a batch is open, in which case mark dirty and let the
    /// outermost guard's drop rebuild once.
    fn remerge(&self) {
        // Dirty first, then depth: if the guard drop races us, either
        // it observes the dirty flag and rebuilds (its snapshot is
        // taken after our layer update, which preceded this call),
        // or we observe depth 0 and rebuild ourselves. The reverse
        // order could strand a dirty flag with depth already 0.
        self.batch_dirty.store(true, Ordering::SeqCst);
        if self.batch_depth.load(Ordering::SeqCst) > 0 {
            return;
        }
        self.batch_dirty.store(false, Ordering::SeqCst);
        self.rebuild_from_layers();
    }

    /// Unconditional rebuild keeping the current file half. The file
    /// half is snapshotted under `rebuild_lock` so a concurrent
    /// reload cannot be overwritten by a remerge that read the old
    /// file half before the reload published the new one.
    fn rebuild_from_layers(&self) {
        let _serialized = self.rebuild_lock.lock();
        let (file_providers, file_combos) = {
            let data = self.inner.read();
            (data.file_providers.clone(), data.file_combos.clone())
        };
        self.rebuild_locked(file_providers, file_combos);
    }

    /// Generated auto-combo names currently live (same-model
    /// groups, `others`, and the five `auto` models).
    pub fn auto_combo_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.inner.read().auto_combos.keys().cloned().collect();
        names.sort();
        names
    }

    /// Feed measured serving stats (trailing-window aggregates keyed by
    /// `provider/model`) for auto-combo member ordering and combo
    /// latency ordering. Regeneration is throttled to once a minute:
    /// ordering is a preference, not a correctness input, and callers
    /// may offer fresh aggregates on every models listing. Each
    /// accepted feed re-stamps the stats; ordering treats stats
    /// older than [`MEASURED_STATS_MAX_AGE`] as absent.
    /// Replace the persisted-operator-rate snapshot the
    /// price-ceiling gate judges beside declared prices
    /// (wave 41 audit). The server pushes the storage
    /// owner's rates on build and after every rate
    /// set/delete; frontier estimates are never in this
    /// map. A changed snapshot re-merges so generated auto
    /// chains re-judge under the operator floor at once;
    /// resolution and execution re-validation read the
    /// snapshot live either way.
    pub fn set_persisted_rates(&self, rates: HashMap<String, vibe_router_core::PersistedRate>) {
        let changed = {
            let mut current = self.persisted_rates.write();
            if *current == rates {
                false
            } else {
                *current = rates;
                true
            }
        };
        if changed {
            self.remerge();
        }
    }

    /// The persisted operator rate for a concrete model,
    /// by charging's key precedence (exact qualified, then
    /// provider/upstream, upstream, bare). `served` may be
    /// qualified or bare. `None` = no persisted rate (a
    /// frontier estimate, if any, is not one).
    pub fn persisted_rate(
        &self,
        provider: &str,
        served: &str,
    ) -> Option<vibe_router_core::PersistedRate> {
        vibe_router_core::persisted_rate_for(&self.persisted_rates.read(), provider, served)
    }

    /// Whether `server.auto_free_only` is on (wave 89 batch
    /// B: daily-free assembly and assignment picks judge
    /// against it, not only auto-combo generation).
    pub fn auto_free_only(&self) -> bool {
        self.auto_free_only.load(Ordering::Relaxed)
    }

    pub fn refresh_measured_stats(&self, stats: HashMap<String, MeasuredStats>) {
        if let Some(claim) = self.try_claim_measured_stats_feed() {
            self.refresh_measured_stats_claimed(stats, claim);
        }
    }

    /// Atomically claim the one measured-stats feed slot
    /// for this interval (wave 92 batch B): stamps the
    /// throttle under its lock and returns the claim
    /// stamp only for the claimer. The deferred feed
    /// used to check the advisory
    /// [`Self::should_feed_measured_stats`],
    /// spawn, and only stamp after converting the whole
    /// aggregates map inside the spawned task — a herd of
    /// concurrent models/assignment polls all passed the
    /// check, spawned, and converted before any of them
    /// stamped. Claiming before the spawn/conversion
    /// makes exactly one caller do that work; the trade
    /// is that a claimed feed whose task never runs
    /// (runtime shutdown) consumes the interval, which
    /// the next interval heals. The stamp rides to
    /// [`Self::refresh_measured_stats_claimed`] so a
    /// feed queued past the interval can tell it was
    /// superseded (wave 112 batch B).
    pub fn try_claim_measured_stats_feed(&self) -> Option<Instant> {
        let mut refreshed = self.measured_refreshed.write();
        if refreshed.is_some_and(|t| t.elapsed() < MEASURED_STATS_FEED_INTERVAL) {
            return None;
        }
        let claim = Instant::now();
        *refreshed = Some(claim);
        Some(claim)
    }

    /// Feed stats for a slot already claimed with
    /// [`Self::try_claim_measured_stats_feed`]: no second
    /// throttle check (the claim stamped it), just the
    /// map swap and remerge — unless a newer claim has
    /// stamped since (wave 112 batch B): the deferred
    /// feed queues on the blocking pool, and queued
    /// past the interval under saturation a newer claim
    /// feeds fresh stats first; the obsolete task then
    /// landed its older aggregates over them, plus a
    /// remerge, regressing ordering until the next
    /// interval. A superseded feed skips whole. The
    /// stamp check and map swap hold the throttle lock
    /// (the same lock order `measured_stats_fresh`
    /// uses), so no newer claim can stamp between them
    /// and be overwritten either.
    pub fn refresh_measured_stats_claimed(
        &self,
        stats: HashMap<String, MeasuredStats>,
        claim: Instant,
    ) {
        // Exact-twin expansion (wave 145 batch B):
        // aggregates book the raw served spelling, so
        // a bare twin ordered unmeasured beside its
        // twin's samples in auto-combo generation and
        // driver latency ordering. A twin with no
        // stats of its own copies the first stated
        // twin's (sorted order); own stats win.
        let stats = {
            let (canonical, groups) = {
                let data = self.inner.read();
                (data.health_canonical.clone(), data.twin_groups.clone())
            };
            expand_twin_measured(stats, &canonical, &groups)
        };
        {
            let refreshed = self.measured_refreshed.write();
            if *refreshed != Some(claim) {
                return;
            }
            *self.measured.write() = stats;
        }
        self.remerge();
    }

    /// True when a measured-stats feed offered now would be
    /// accepted (never fed, or the last accepted feed is at
    /// least [`MEASURED_STATS_FEED_INTERVAL`] old). Callers that
    /// must build/convert the stats map check this first, so a
    /// poll inside the throttle window does not clone/convert
    /// the whole aggregates map only for
    /// [`Self::refresh_measured_stats`] to discard it. Advisory:
    /// the refresh re-checks under its lock, so a race between
    /// the check and the feed still accepts at most one feed
    /// per interval.
    pub fn should_feed_measured_stats(&self) -> bool {
        self.measured_refreshed
            .read()
            .is_none_or(|t| t.elapsed() >= MEASURED_STATS_FEED_INTERVAL)
    }

    /// True when stats have been fed and are within
    /// [`MEASURED_STATS_MAX_AGE`]. Never-fed and expired both read
    /// as "no samples", never as "bad". Expired stats are also
    /// dropped, not just ignored: the map's keys are model names
    /// from usage rows, and retaining them after the feed stops
    /// pins them for the process lifetime. The clear runs under
    /// the `measured_refreshed` write lock so it cannot race a
    /// refresh: a refresh stamps that lock before writing the
    /// map, so either the stamp is already fresh here (no clear)
    /// or the refresh's map write lands after this clear.
    fn measured_stats_fresh(&self) -> bool {
        let refreshed = self.measured_refreshed.write();
        let fresh = refreshed.is_some_and(|t| t.elapsed() <= MEASURED_STATS_MAX_AGE);
        if !fresh {
            let mut measured = self.measured.write();
            if !measured.is_empty() {
                *measured = HashMap::new();
            }
        }
        fresh
    }

    /// Overlay catalog-advertised models onto an existing provider WITHOUT
    /// shadowing its configured transport/auth. Reapplied on every load/remerge
    /// so a config hot reload stays authoritative for credentials and endpoints.
    pub fn set_catalog_models(&self, id: &str, models: Vec<ModelSpec>) {
        self.catalog_models.write().insert(id.to_string(), models);
        self.remerge();
    }

    /// Drop a catalog model overlay (e.g. the provider left the feed).
    pub fn remove_catalog_models(&self, id: &str) {
        let removed = self.catalog_models.write().remove(id).is_some();
        if removed {
            self.remerge();
        }
    }

    /// Ids with catalog-advertised model overlays.
    pub fn catalog_overlay_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.catalog_models.read().keys().cloned().collect();
        ids.sort();
        ids
    }

    fn apply_catalog_overlays(&self, providers: &mut HashMap<String, Arc<ConfigProvider>>) {
        let overlays = self.catalog_models.read();
        for (id, extra) in overlays.iter() {
            let Some(existing) = providers.get(id) else {
                continue;
            };
            let mut merged = (**existing).clone();
            for m in extra {
                if let Some(declared) = merged.models.iter_mut().find(|x| x.id == m.id) {
                    // Config/runtime declarations win field-by-field; the
                    // catalog only fills fields the declaration left
                    // unknown. (Previously an overlay for a declared model
                    // was dropped wholesale, so e.g. Radar's
                    // supports_tools/effort for a config-listed OpenRouter
                    // model never reached the client surface.)
                    fill_unknown_metadata(declared, m);
                } else {
                    merged.models.push(m.clone());
                }
            }
            providers.insert(id.clone(), Arc::new(merged));
        }
    }

    /// The runtime-layer combo for `name`, whether or not a file
    /// combo of the same name exists underneath it. Ownership
    /// checks (catalog daily-free) must look here, not at
    /// [`Registry::combo`]: the merged view cannot tell an
    /// operator runtime combo from a file combo it shadows.
    pub fn runtime_combo(&self, name: &str) -> Option<Combo> {
        self.runtime.read().get(name).cloned()
    }

    /// Combos authored at runtime rather than in the config file.
    pub fn runtime_combo_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.runtime.read().keys().cloned().collect();
        names.sort();
        names
    }

    /// True when `name` was declared in the config file.
    pub fn is_file_combo(&self, name: &str) -> bool {
        self.inner.read().file_combos.contains_key(name)
    }

    pub fn provider(&self, id: &str) -> Option<Arc<ConfigProvider>> {
        self.inner.read().providers.get(id).cloned()
    }

    /// The health-tracker provider id for `id` (wave 97
    /// batch A): the canonical twin id when `id` is an
    /// exact twin of another registration, else `id`
    /// itself. Assignment, dashboard health, and circuit
    /// summaries judge through this so a twin cannot
    /// read ready/unknown while its exact twin cools.
    pub fn canonical_health_provider_id(&self, id: &str) -> String {
        self.inner
            .read()
            .health_canonical
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    /// The health-tracker key for a concrete
    /// `provider/model`: canonical twin provider over
    /// the same model suffix (wave 97 batch A).
    pub fn health_model_id(&self, model: &str) -> String {
        let Some((provider_id, suffix)) = model.split_once('/') else {
            return model.to_string();
        };
        match self.inner.read().health_canonical.get(provider_id) {
            Some(canonical) => format!("{canonical}/{suffix}"),
            None => model.to_string(),
        }
    }

    /// Whether `judge` accepts this concrete
    /// `provider/model` or the same model suffix under
    /// any exact twin of its provider (wave 132 batch
    /// B). Persisted success is booked under the raw
    /// served id, so the one-way canonical key of
    /// [`Self::health_model_id`] is not enough: success
    /// booked under the non-canonical twin must ground
    /// the canonical twin's readiness too, and vice
    /// versa - they are the same account and endpoint
    /// (wave 97). A model with no twins judges only
    /// itself, with no allocation.
    pub fn any_exact_twin_model(&self, model: &str, mut judge: impl FnMut(&str) -> bool) -> bool {
        let Some((provider_id, suffix)) = model.split_once('/') else {
            return judge(model);
        };
        // Judge the model itself first: the common case
        // (its own evidence, twin or not) never formats
        // a twin id.
        if judge(model) {
            return true;
        }
        // Collect twin ids under the lock, judge after
        // dropping it: the callback is the caller's.
        let twins: Vec<String> = {
            let data = self.inner.read();
            // Reverse index (wave 159 batch B): group
            // members only, never a whole-map scan per
            // judged model.
            twin_provider_ids(&data.health_canonical, &data.twin_groups, provider_id)
                .into_iter()
                .map(|twin| format!("{twin}/{suffix}"))
                .collect()
        };
        twins.iter().any(|twin| judge(twin))
    }

    /// The same model suffix under every exact twin of
    /// its provider, sorted, excluding the model itself
    /// (wave 145 batch B): the deterministic twin order
    /// a metadata/aggregate fill judges in, however the
    /// canonical map iterates. A combo/alias name (no
    /// provider slash, or a provider with no twins)
    /// stands alone.
    pub fn exact_twin_model_ids(&self, model: &str) -> Vec<String> {
        let Some((provider_id, suffix)) = model.split_once('/') else {
            return Vec::new();
        };
        let data = self.inner.read();
        twin_provider_ids(&data.health_canonical, &data.twin_groups, provider_id)
            .into_iter()
            .map(|twin| format!("{twin}/{suffix}"))
            .collect()
    }

    /// Fill each concrete entry's unknown stated
    /// metadata from its exact twins (wave 145 batch
    /// B; see `fill_twin_metadata`). The registry list
    /// fills its own concrete entries before combo
    /// aggregation; the server calls this again after
    /// augmenting observed/role passthrough names the
    /// registry never declared. Idempotent: a filled
    /// field reads stated on the second pass.
    pub fn fill_exact_twin_metadata(&self, list: &mut [ModelInfo]) {
        let data = self.inner.read();
        fill_twin_metadata(list, &data.health_canonical, &data.twin_groups);
    }

    /// One-generation snapshot for a request: the serving provider
    /// and whether it is file-declared (operator-trusted, SSRF-exempt),
    /// read under a single lock. Reading the two separately lets a
    /// reload/sync land between them, pairing one generation's
    /// endpoint and credentials with another's trust decision.
    pub fn provider_snapshot(&self, id: &str) -> Option<(Arc<ConfigProvider>, bool)> {
        let data = self.inner.read();
        let provider = data.providers.get(id).cloned()?;
        let is_file = data.file_providers.contains_key(id);
        Some((provider, is_file))
    }

    pub fn combo(&self, name: &str) -> Option<Combo> {
        self.inner.read().combos.get(name).cloned()
    }

    /// True when `name` is an exact addressable name in its
    /// own right — a combo (generated included), an alias,
    /// or a concrete `provider/model` the provider declares
    /// (or accepts passthrough / with no model list) —
    /// mirroring `resolve`'s precedence without resolving.
    /// Existence, not resolvability: an empty combo or an
    /// alias to a vanished target still owns its name, so
    /// the `:nitro` / `:floor` suffix reading (wave 66
    /// batch B) never reinterprets a literal declared id
    /// like `provider/model:nitro` and never masks a
    /// broken exact name by sorting its base instead. A
    /// name this returns false for cannot resolve.
    pub fn has_exact_model_name(&self, name: &str) -> bool {
        // Lock order inner -> aliases, matching resolve/list.
        let data = self.inner.read();
        if data.combos.contains_key(name) {
            return true;
        }
        if self.aliases.read().contains_key(name) {
            return true;
        }
        match name.split_once('/') {
            Some((provider_id, model_id)) if !model_id.is_empty() => data
                .providers
                .get(provider_id)
                .is_some_and(|p| p.passthrough || p.models.is_empty() || data.known.contains(name)),
            _ => false,
        }
    }

    /// Every provider id.
    pub fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.inner.read().providers.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// The known-model set, for config-side combo validation.
    pub fn known_models(&self) -> HashSet<String> {
        self.inner.read().known.clone()
    }

    /// Register a virtual model alias (e.g. `gpt-4o -> openai/gpt-4o` or `claude -> anthropic-combo`).
    pub fn set_alias(&self, alias: impl Into<String>, target: impl Into<String>) {
        self.aliases.write().insert(alias.into(), target.into());
        // An alias name is reserved: regenerate so an auto-combo of
        // the same name yields instead of shadowing/duplicating it.
        self.remerge();
    }

    /// Register an alias only while the name is still unset,
    /// atomically (the catalog's `free` alias must not overwrite
    /// an operator alias created between its check and set).
    /// Returns whether the alias was installed.
    pub fn set_alias_if_absent(&self, alias: &str, target: &str) -> bool {
        {
            let mut aliases = self.aliases.write();
            if aliases.contains_key(alias) {
                return false;
            }
            aliases.insert(alias.to_string(), target.to_string());
        }
        self.remerge();
        true
    }

    /// Remove a virtual model alias.
    pub fn remove_alias(&self, alias: &str) -> bool {
        let removed = self.aliases.write().remove(alias).is_some();
        if removed {
            self.remerge();
        }
        removed
    }

    /// Look up the immediate target of an alias.
    pub fn get_alias(&self, alias: &str) -> Option<String> {
        self.aliases.read().get(alias).cloned()
    }

    /// Return snapshot of all virtual aliases.
    pub fn aliases(&self) -> HashMap<String, String> {
        self.aliases.read().clone()
    }

    /// Recursively resolve an alias to its ultimate target, for
    /// labelling (cache keys, metadata copy). Bounded and
    /// cycle-safe; `resolve` is the checked path that reports
    /// cycles honestly. A name that is a combo stops the walk:
    /// stored data where an alias shadows a combo resolves as
    /// the combo (the entry `list()` advertises), not the alias.
    /// Mark the catalog snapshot replay pending/landed
    /// (wave 115 batch B; see the field docs).
    pub fn set_catalog_replay_pending(&self, pending: bool) {
        self.catalog_replay_pending
            .store(pending, Ordering::Relaxed);
    }

    pub fn catalog_replay_pending(&self) -> bool {
        self.catalog_replay_pending.load(Ordering::Relaxed)
    }

    /// Unknown-model verdict (wave 115 batch B): while
    /// the catalog replay is pending the name may
    /// register momentarily, so the honest answer is a
    /// retryable 503 with a short Retry-After, never a
    /// terminal 404 a client caches as "model gone".
    fn unknown_model(&self, model: &str, detail: String) -> RouterError {
        if self.catalog_replay_pending() {
            RouterError::AllUnavailable {
                requested: model.to_string(),
                detail: format!(
                    "{detail}; remote catalog replay is still pending, \
                     so the model may register momentarily — retry shortly"
                ),
                retry_after_secs: Some(1),
                upstream: Box::default(),
            }
        } else {
            RouterError::ModelNotFound {
                requested: model.to_string(),
                detail,
            }
        }
    }

    pub fn resolve_alias(&self, model: &str) -> String {
        let mut current = model.to_string();
        // Lock order inner -> aliases, matching resolve/list/
        // validate: the reverse order could deadlock against a
        // queued writer on either lock.
        let data = self.inner.read();
        let g = self.aliases.read();
        let combos = &data.combos;
        let mut visited: HashSet<String> = HashSet::new();
        for _ in 0..MAX_ALIAS_HOPS {
            if combos.contains_key(&current) || !visited.insert(current.clone()) {
                break;
            }
            match g.get(&current) {
                Some(target) => current = target.clone(),
                None => break,
            }
        }
        current
    }

    /// Validate runtime combo members at the boundary: each must
    /// be a concrete `provider/model` (declared, or accepted by a
    /// passthrough / model-list-less provider). A member naming
    /// another combo, an alias, or the combo itself used to pass
    /// (`resolve().is_ok()`), then fail in the driver as a
    /// malformed candidate — RPM charged, terminal masked as
    /// 503. Duplicates are rejected like file combos reject them.
    /// A *new* combo named `auto` (or a slash variant) is rejected:
    /// the name belongs to the generated auto model. A pre-existing
    /// file/runtime combo of that name may still be updated — it
    /// owns the name and generation yields to it — and a member
    /// naming any of the five auto models is always rejected
    /// (members are concrete ids, never a generated chain).
    pub fn validate_combo_members(&self, name: &str, models: &[String]) -> Result<(), String> {
        let data = self.inner.read();
        let aliases = self.aliases.read();
        if vibe_router_core::is_auto_model(name)
            && !data.file_combos.contains_key(name)
            && !self.runtime.read().contains_key(name)
        {
            return Err(format!(
                "combo `{name}` is reserved for the generated auto model (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/tiered`) and cannot be created"
            ));
        }
        // A new combo must not shadow an existing alias either
        // (replacing an existing combo of the same name stays
        // allowed even if a stored alias shadows it).
        if aliases.contains_key(name) && !data.combos.contains_key(name) {
            return Err(format!(
                "combo `{name}` shadows an existing alias of the same name"
            ));
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for m in models {
            if !seen.insert(m.as_str()) {
                return Err(format!("combo `{name}` lists model `{m}` twice"));
            }
            if m == name {
                return Err(format!(
                    "combo `{name}` cannot contain itself; members must be concrete `provider/model` ids"
                ));
            }
            if vibe_router_core::is_auto_model(m) {
                return Err(format!(
                    "combo member `{m}` is a generated auto model; members must be concrete `provider/model` ids"
                ));
            }
            if data.combos.contains_key(m) {
                return Err(format!(
                    "combo member `{m}` is itself a combo; members must be concrete `provider/model` ids"
                ));
            }
            if aliases.contains_key(m) {
                return Err(format!(
                    "combo member `{m}` is an alias; members must be concrete `provider/model` ids"
                ));
            }
            let Some((provider_id, model_id)) = m.split_once('/') else {
                return Err(format!(
                    "combo member `{m}` is not a concrete `provider/model` id"
                ));
            };
            if provider_id.is_empty() || model_id.is_empty() {
                return Err(format!(
                    "combo member `{m}` is not a concrete `provider/model` id"
                ));
            }
            let Some(provider) = data.providers.get(provider_id) else {
                return Err(format!("unknown model `{m}`"));
            };
            let known =
                provider.passthrough || provider.models.is_empty() || data.known.contains(m);
            if !known {
                return Err(format!("unknown model `{m}`"));
            }
        }
        Ok(())
    }

    /// Validate an alias create/update at the boundary: the
    /// alias must not shadow an existing combo name, and the
    /// resulting chain must neither cycle nor exceed
    /// [`MAX_ALIAS_HOPS`] — the same bound `resolve` enforces, so
    /// a chain that would 404 at request time is rejected at
    /// creation instead. Cycles were constructible by update
    /// (`a->model`, `b->a`, then `a->b` passed because
    /// `resolve(b)` was Ok) and then silently 404'd at request
    /// time; over-long chains had the same failure shape. The
    /// length check covers chains *through* this alias in both
    /// directions: retargeting an alias that many aliases already
    /// point at can push a predecessor's chain over the bound
    /// even when this alias's own suffix is short. A pre-existing
    /// over-long chain elsewhere does not block an unrelated
    /// alias. Target existence is the caller's check (it needs
    /// the same error shape as before).
    pub fn validate_alias(&self, alias: &str, target: &str) -> Result<(), String> {
        // The catalog-reserved names are not operator aliases:
        // `daily-free` is the catalog combo (an alias there is
        // dead — the combo wins resolution), and `free` is the
        // catalog alias pointing at it (persisting an operator
        // `free` overwrites the catalog's). The CLI/MCP registry
        // is config-only and has neither, so without this check
        // `set_alias daily-free|free` persisted happily there
        // while the server surface rejected or shadowed it.
        if alias == crate::catalog::DAILY_FREE_COMBO || alias == crate::catalog::FREE_ALIAS {
            return Err(format!(
                "alias `{alias}` is reserved for the remote catalog \
                 (`daily-free` combo / `free` alias) and cannot be set"
            ));
        }
        // Lock order inner -> aliases, matching resolve/list.
        let data = self.inner.read();
        let aliases = self.aliases.read();
        // A *new* alias named `auto` (or a slash variant) is
        // reserved for the generated auto model, on every surface
        // (the config-only CLI/MCP registry generates it too, so
        // the shadow check below would catch the bare name there —
        // but not when `server.auto_combos = false`, and the name
        // stays reserved either way). A pre-existing alias of that
        // name owns it — generation yields — and may be retargeted.
        if vibe_router_core::is_auto_model(alias) && !aliases.contains_key(alias) {
            return Err(format!(
                "alias `{alias}` is reserved for the generated auto model (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/tiered`) and cannot be set"
            ));
        }
        if data.combos.contains_key(alias) {
            return Err(format!(
                "alias `{alias}` shadows an existing combo of the same name"
            ));
        }
        // The chain as it would exist after this update. A combo
        // name stops the walk, mirroring `resolve` (a stored alias
        // shadowing a combo does not hijack it).
        let next_of = |current: &str| -> Option<String> {
            if data.combos.contains_key(current) {
                None
            } else if current == alias {
                Some(target.to_string())
            } else {
                aliases.get(current).cloned()
            }
        };
        // Suffix: hops from this alias to the chain's end.
        let mut visited: HashSet<String> = HashSet::new();
        let mut current = alias.to_string();
        let mut suffix_hops = 0usize;
        while let Some(next) = next_of(&current) {
            if !visited.insert(current.clone()) {
                return Err(format!(
                    "alias `{alias}` would create a cycle through `{current}`"
                ));
            }
            suffix_hops += 1;
            if suffix_hops > MAX_ALIAS_HOPS {
                return Err(format!(
                    "alias `{alias}` would create a chain exceeding {MAX_ALIAS_HOPS} hops"
                ));
            }
            current = next;
        }
        // Predecessors: aliases whose chain runs through this one.
        // Reverse edges of the hypothetical graph; a combo-named
        // predecessor stops resolution at the combo, so its own
        // predecessors never traverse through it either.
        let mut predecessors: HashMap<&str, Vec<&str>> = HashMap::new();
        for (name, existing_target) in aliases.iter() {
            if name != alias {
                predecessors
                    .entry(existing_target.as_str())
                    .or_default()
                    .push(name.as_str());
            }
        }
        let mut seen: HashSet<&str> = HashSet::new();
        seen.insert(alias);
        let mut frontier: Vec<(&str, usize)> = vec![(alias, 0)];
        while let Some((node, depth)) = frontier.pop() {
            let Some(preds) = predecessors.get(node) else {
                continue;
            };
            for pred in preds {
                if data.combos.contains_key(*pred) || !seen.insert(pred) {
                    continue;
                }
                let pred_depth = depth + 1;
                if pred_depth + suffix_hops > MAX_ALIAS_HOPS {
                    return Err(format!(
                        "alias `{alias}` would create a chain exceeding {MAX_ALIAS_HOPS} hops through `{pred}`"
                    ));
                }
                frontier.push((pred, pred_depth));
            }
        }
        Ok(())
    }

    /// The smart proxy pool.
    pub fn proxies(&self) -> Arc<proxy::ProxyPool> {
        self.proxies.clone()
    }
}

/// Fill only the unknown (`None`) metadata fields of a declared model
/// from a catalog-advertised spec for the same model. A stated value —
/// including `effort_levels: Some([])`, "known to accept none" — is
/// never overwritten by the feed.
///
/// Free/price cross-field rule: the `free` flag describes *this
/// route* (declared, or filled from the overlay when undeclared),
/// while an overlay price may describe a list price or a different
/// (e.g. anonymous) route. `effective_free` lets a known price win
/// over the flag, so an overlay price is filled only when it agrees
/// with the effective flag — declared `free: false` + zero overlay
/// price stays not-known-free (price not filled), declared
/// `free: true` + positive overlay price stays free (price not
/// filled). With no flag stated anywhere, the price fills and
/// determines effective-free as before.
fn fill_unknown_metadata(declared: &mut ModelSpec, catalog: &ModelSpec) {
    if declared.name.is_none() {
        declared.name = catalog.name.clone();
    }
    if declared.context.is_none() {
        declared.context = catalog.context;
    }
    if declared.max_output.is_none() {
        declared.max_output = catalog.max_output;
    }
    if declared.effort_levels.is_none() {
        declared.effort_levels = catalog.effort_levels.clone();
    }
    if declared.supports_tools.is_none() {
        declared.supports_tools = catalog.supports_tools;
    }
    if declared.supports_vision.is_none() {
        declared.supports_vision = catalog.supports_vision;
    }
    if declared.free.is_none() {
        declared.free = catalog.free;
    }
    if declared.price_micros.is_none() {
        // Only fill a price that does not flip effective-free
        // against the (declared or just-filled) free flag; see the
        // cross-field rule above.
        let agrees = match (declared.free, catalog.price_micros) {
            (Some(free), Some(price)) => free == price.is_zero(),
            _ => true,
        };
        if agrees {
            declared.price_micros = catalog.price_micros;
        }
    }
    if declared.quality.is_none() {
        declared.quality = catalog.quality.clone();
    }
    if declared.stated_latency.is_none() {
        declared.stated_latency = catalog.stated_latency;
    }
    if declared.stated_limits.is_none() {
        declared.stated_limits = catalog.stated_limits.clone();
    }
    // Stated offer fills unknown like stated limits, with
    // worst-case precedence (wave 94 batch E, wave 95
    // batch C): one-time credit wins over every other
    // label, unrecognized vocabulary wins over card/free
    // labels, and card/deposit wins over free tier, so a
    // grant or an unknown offer can never be masked by
    // merge order. Between two statements of the same
    // kind, missing fields fill.
    fn offer_rank(offer: &vibe_router_core::StatedOffer) -> u8 {
        use vibe_router_core::StatedOfferKind as Kind;
        match offer.kind {
            Kind::OneTimeCredit => 3,
            Kind::Unknown => 2,
            Kind::CardOrDeposit => 1,
            Kind::FreeTier => 0,
        }
    }
    match (&mut declared.stated_offer, &catalog.stated_offer) {
        (slot @ None, Some(offer)) => *slot = Some(offer.clone()),
        (Some(existing), Some(offer)) if offer_rank(offer) > offer_rank(existing) => {
            *existing = offer.clone();
        }
        (Some(existing), Some(offer)) if existing.kind == offer.kind => {
            if existing.grant_tokens_total.is_none() {
                existing.grant_tokens_total = offer.grant_tokens_total;
            }
            if existing.note.is_none() {
                existing.note = offer.note.clone();
            }
            if existing.requires_card.is_none() {
                existing.requires_card = offer.requires_card;
            }
            if existing.requires_deposit.is_none() {
                existing.requires_deposit = offer.requires_deposit;
            }
            if existing.claim_url.is_none() {
                existing.claim_url = offer.claim_url.clone();
            }
        }
        _ => {}
    }
    for capability in &catalog.capabilities {
        if !declared.capabilities.contains(capability) {
            declared.capabilities.push(*capability);
        }
    }
    // Wave 44 audit B6: the merge itself can create the
    // contradiction (declared false + catalog positive, or a
    // filled false tri-state beside a declared positive) —
    // the explicit negative wins over the advertised list.
    declared.strip_contradicted_capabilities();
}

/// Minimum over members, present only when every member is known.
/// Used for combo context/output: failover may land on any member, so
/// the combo can only guarantee the smallest member's limit.
fn combo_min(values: impl Iterator<Item = Option<u32>>) -> Option<u32> {
    let mut min: Option<u32> = None;
    for value in values {
        let value = value?;
        min = Some(min.map_or(value, |m| m.min(value)));
    }
    min
}

/// Minimum over members, present only when every member is known
/// (`u64` twin of [`combo_min`], for stated sample counts).
fn combo_min_u64(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut min: Option<u64> = None;
    for value in values {
        let value = value?;
        min = Some(min.map_or(value, |m| m.min(value)));
    }
    min
}

/// Maximum over members, present only when every member is known.
/// Used for combo stated latency: failover may land on the slowest
/// member, so that is the latency the combo can guarantee.
fn combo_max_u64(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut max: Option<u64> = None;
    for value in values {
        let value = value?;
        max = Some(max.map_or(value, |m| m.max(value)));
    }
    max
}

/// Weakest member tier, present only when every member's tier is
/// known. Mirrors [`combo_min`] for the ordered tier enum.
fn combo_min_tier(
    values: impl Iterator<Item = Option<vibe_router_core::QualityTier>>,
) -> Option<vibe_router_core::QualityTier> {
    let mut min: Option<vibe_router_core::QualityTier> = None;
    for value in values {
        let value = value?;
        min = Some(min.map_or(value, |m| m.min(value)));
    }
    min
}

/// Tri-state combo aggregation for guarantee-style booleans
/// (supports_tools, free): true only when all members are known-true,
/// false when any member is known-false (the combo cannot guarantee
/// the property), otherwise unknown.
fn combo_all(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut all_known_true = true;
    let mut any = false;
    for value in values {
        any = true;
        match value {
            Some(true) => {}
            Some(false) => return Some(false),
            None => all_known_true = false,
        }
    }
    (any && all_known_true).then_some(true)
}

/// True when two builds of a provider share a key-pool
/// identity, so the existing pool's per-slot state still refers
/// to the same keys presented the same way to the same
/// endpoint: the same transport (`base_url` up to cosmetic
/// spelling, wire format, static headers) and the same auth
/// (scheme, header name up to case, keys in the same order,
/// strategy). Keys alone are not identity: the same key
/// retired at one endpoint, or presented under a different
/// header, may be perfectly healthy at the new one, and
/// carrying its retirement/cooldown over would keep it benched
/// for a fault that was never its own.
pub(crate) fn same_pool_identity(old: &ConfigProvider, new: &ConfigProvider) -> bool {
    // Wave 95 batch A: cosmetic spellings of the same
    // endpoint/presentation are the same identity — a
    // trailing slash on the base URL, scheme/host case,
    // an explicit default port, and auth header-name
    // case. Byte equality rebuilt a fresh pool on such a
    // reload edit and forgot retirements/cooldowns for
    // the same keys at the same endpoint. Everything
    // else (host, non-default port, path case, query,
    // userinfo, static headers, auth scheme/keys/order)
    // still compares exactly: a real change is fresh.
    normalized_base_url(&old.transport.base_url, old.transport.format)
        == normalized_base_url(&new.transport.base_url, new.transport.format)
        && old.transport.format == new.transport.format
        && same_headers_identity(&old.transport.headers, &new.transport.headers)
        && same_auth_identity(&old.auth, &new.auth)
}

/// Static-header identity (wave 96 batch A): header
/// names are case-insensitive and declaration order
/// states nothing (duplicate names are rejected at
/// validation), so a case/order-only edit is the same
/// presentation. Values compare by resolved
/// presentation (wave 102 batch A): `env:NAME` beside
/// the literal it holds is the same header credential,
/// exactly as auth keys converged in wave 101.
fn same_headers_identity(old: &[(String, String)], new: &[(String, String)]) -> bool {
    if old.len() != new.len() {
        return false;
    }
    fn normalized(headers: &[(String, String)]) -> Vec<(String, &str)> {
        let mut entries: Vec<(String, &str)> = headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str()))
            .collect();
        // Stable sort by name only: duplicate names
        // (rejected at validation, possible code-built)
        // keep declaration order, which is the order
        // the transport sends them in.
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }
    normalized(old)
        .iter()
        .zip(normalized(new).iter())
        .all(|(a, b)| a.0 == b.0 && pool::same_header_value(a.1, b.1))
}

/// Adopt a standing registration's key pool into a new
/// build of the same provider id (wave 96 batch A):
/// identity unchanged keeps the pool and its marks, with
/// the new build's auth cooldown applied exactly as a
/// file reload applies it. Returns whether it adopted.
fn adopt_same_id_pool(provider: &mut ConfigProvider, existing: &ConfigProvider) -> bool {
    if !same_pool_identity(existing, provider) {
        return false;
    }
    if Arc::ptr_eq(&existing.key_pool, &provider.key_pool) {
        return true;
    }
    let auth_cooldown = provider.key_pool.auth_cooldown();
    provider.key_pool = existing.key_pool.clone();
    provider.key_pool.set_auth_cooldown(auth_cooldown);
    true
}

/// Reverse exact-twin index (wave 159 batch B):
/// canonical id -> sorted group members, canonical
/// included, built once per rebuild from the
/// canonical map.
fn twin_groups_map(health_canonical: &HashMap<String, String>) -> HashMap<String, Vec<String>> {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for (twin, canonical) in health_canonical {
        groups
            .entry(canonical.clone())
            .or_insert_with(|| vec![canonical.clone()])
            .push(twin.clone());
    }
    for members in groups.values_mut() {
        members.sort();
        members.dedup();
    }
    groups
}

/// Every exact-twin provider id of `provider_id`
/// (wave 145 batch B), sorted, excluding itself: the
/// canonical id plus every registration mapping to
/// it. A provider with no twins yields none. Judged
/// through the reverse index (wave 159 batch B), so
/// the cost is the group size, never the whole
/// canonical map.
fn twin_provider_ids(
    health_canonical: &HashMap<String, String>,
    twin_groups: &HashMap<String, Vec<String>>,
    provider_id: &str,
) -> Vec<String> {
    if twin_groups.is_empty() {
        return Vec::new();
    }
    let canonical = health_canonical
        .get(provider_id)
        .map(String::as_str)
        .unwrap_or(provider_id);
    match twin_groups.get(canonical) {
        Some(members) => members
            .iter()
            .filter(|member| member.as_str() != provider_id)
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

/// Copy measured stats onto exact twins stating
/// none of their own (wave 145 batch B; see
/// `refresh_measured_stats_claimed`). Deterministic:
/// stated ids judge in sorted order, own stats win,
/// a different endpoint copies nothing.
fn expand_twin_measured(
    mut stats: HashMap<String, MeasuredStats>,
    health_canonical: &HashMap<String, String>,
    twin_groups: &HashMap<String, Vec<String>>,
) -> HashMap<String, MeasuredStats> {
    if twin_groups.is_empty() {
        return stats;
    }
    let mut stated: Vec<String> = stats.keys().cloned().collect();
    stated.sort();
    let mut additions: Vec<(String, MeasuredStats)> = Vec::new();
    let mut added: HashSet<String> = HashSet::new();
    for id in &stated {
        let Some((provider_id, suffix)) = id.split_once('/') else {
            continue;
        };
        for twin in twin_provider_ids(health_canonical, twin_groups, provider_id) {
            let twin_id = format!("{twin}/{suffix}");
            if !stats.contains_key(&twin_id) && added.insert(twin_id.clone()) {
                additions.push((twin_id, stats[id]));
            }
        }
    }
    stats.extend(additions);
    stats
}

/// Fill unknown stated metadata from exact twins
/// (wave 145 batch B, the wave-144 assignment fill on
/// the listing surface): exact twins are the same
/// endpoint, presentation, and keys serving the same
/// model, and already share health, credential
/// verdicts, quota-dead sibling skipping, and
/// persisted success, but a bare twin's listing entry
/// stated the raw spelling - name/tier/quality/
/// context/offer unknown beside the same account's
/// other twin stating all of it. A field fills only
/// where the entry itself states nothing, from the
/// first twin (sorted provider order) stating it, so
/// own stated fields win and the fill is
/// deterministic; a different endpoint is a different
/// account and fills nothing. Tier/score/source and
/// the stated-latency figures fill as one stated
/// block, never merged across twins. Price and free
/// never fill upward: the driver partitions the bare
/// twin on its own candidate metadata, so the
/// listing must not claim a free state or price the
/// driver would not honor. The one downward
/// Side-endpoint capabilities likewise never fill:
/// that gate keeps only candidates whose own
/// declaration states the capability, so a filled
/// claim would advertise routing eligibility the
/// driver refuses. Modality capabilities (tools /
/// vision / audio / video / pdf) fill like
/// supports_tools: unknown still serves, proven
/// only orders first. The one downward
/// exception is a filled offer's own verdict: a
/// one-time credit grant reads known-paid and an
/// unrecognized offer reads unknown beside a
/// known-free/zero-price claim, exactly the
/// effective-free/price reading the stated twin
/// already gets. Data policy and subscription are
/// per-registration declarations and never fill.
fn fill_twin_metadata(
    list: &mut [ModelInfo],
    health_canonical: &HashMap<String, String>,
    twin_groups: &HashMap<String, Vec<String>>,
) {
    if twin_groups.is_empty() {
        return;
    }
    // Snapshot only twin-relevant entries: a catalog
    // list clones nothing for providers with no twin.
    let twin_providers: std::collections::HashSet<&str> = health_canonical
        .iter()
        .flat_map(|(twin, canonical)| [twin.as_str(), canonical.as_str()])
        .collect();
    let snapshot: HashMap<String, ModelInfo> = list
        .iter()
        .filter(|m| {
            m.owned_by != "combo"
                && m.owned_by != "alias"
                && twin_providers.contains(m.owned_by.as_str())
        })
        .map(|m| (m.id.clone(), m.clone()))
        .collect();
    for info in list
        .iter_mut()
        .filter(|m| m.owned_by != "combo" && m.owned_by != "alias")
    {
        let Some((provider_id, suffix)) = info.id.split_once('/') else {
            continue;
        };
        let twins: Vec<&ModelInfo> = twin_provider_ids(health_canonical, twin_groups, provider_id)
            .iter()
            .filter_map(|twin| snapshot.get(&format!("{twin}/{suffix}")))
            .collect();
        if twins.is_empty() {
            continue;
        }
        if info.name.is_none() {
            info.name = twins.iter().find_map(|t| t.name.clone());
        }
        if info.effort_levels.is_none() {
            info.effort_levels = twins.iter().find_map(|t| t.effort_levels.clone());
        }
        if info.context_length.is_none() {
            info.context_length = twins.iter().find_map(|t| t.context_length);
        }
        if info.max_output.is_none() {
            info.max_output = twins.iter().find_map(|t| t.max_output);
        }
        if info.supports_tools.is_none() {
            info.supports_tools = twins.iter().find_map(|t| t.supports_tools);
        }
        if info.supports_vision.is_none() {
            info.supports_vision = twins.iter().find_map(|t| t.supports_vision);
        }
        if info.tier.is_none() && info.quality_score_milli.is_none() {
            if let Some(twin) = twins
                .iter()
                .find(|t| t.tier.is_some() || t.quality_score_milli.is_some())
            {
                info.tier = twin.tier;
                info.quality_score_milli = twin.quality_score_milli;
                if info.quality_source.is_none() {
                    info.quality_source = twin.quality_source.clone();
                }
            }
        }
        if info.stated_latency_p50_ms.is_none()
            && info.stated_success_rate_milli.is_none()
            && info.stated_samples.is_none()
        {
            if let Some(twin) = twins.iter().find(|t| {
                t.stated_latency_p50_ms.is_some()
                    || t.stated_success_rate_milli.is_some()
                    || t.stated_samples.is_some()
            }) {
                info.stated_latency_p50_ms = twin.stated_latency_p50_ms;
                info.stated_success_rate_milli = twin.stated_success_rate_milli;
                info.stated_samples = twin.stated_samples;
            }
        }
        // Modality capabilities union across twins
        // (wave 146 batch B): the wave-145 fill only
        // replaced an EMPTY list from the first twin
        // stating any, so a partial list kept missing
        // the twin's other modalities beside a filled
        // supports_* true (and a combo intersection
        // emptied on it), while an own stated
        // supports_vision=false still gained the
        // twin's vision capability. Union every twin's
        // modality capabilities in sorted twin order,
        // own entries first; side-endpoint capabilities
        // never fill (see the fn doc), and a capability
        // the entry's own supports_* false contradicts
        // never stands.
        {
            use vibe_router_core::Capability as Cap;
            let contradicted = |cap: Cap| {
                (cap == Cap::Tools && info.supports_tools == Some(false))
                    || (cap == Cap::Vision && info.supports_vision == Some(false))
            };
            info.capabilities.retain(|cap| !contradicted(*cap));
            for twin in &twins {
                for cap in twin.capabilities.iter().copied() {
                    if matches!(
                        cap,
                        Cap::Tools | Cap::Vision | Cap::AudioInput | Cap::VideoInput | Cap::Pdf
                    ) && !contradicted(cap)
                        && !info.capabilities.contains(&cap)
                    {
                        info.capabilities.push(cap);
                    }
                }
            }
        }
        if info.stated_offer.is_none() {
            if let Some(offer) = twins.iter().find_map(|t| t.stated_offer.clone()) {
                // The filled offer's own verdict (see
                // the fn doc): never known-free beside
                // a grant, never a zero price beside a
                // blocking offer.
                if offer.is_one_time_credit() {
                    info.free = Some(false);
                } else if offer.blocks_known_free() && info.free == Some(true) {
                    info.free = None;
                }
                if offer.blocks_known_free() && info.price_micros.is_some_and(|p| p.is_zero()) {
                    info.price_micros = None;
                }
                info.stated_offer = Some(offer);
            }
        }
    }
}

/// Fill a driver candidate's unknown stated metadata
/// from its exact twins (wave 146 batch B): wave
/// 144/145 filled the assignment and listing surfaces,
/// but the candidate still judged the raw spelling, so
/// a bare twin read context/effort/supports unknown -
/// `require_parameters` kept it, the context partition
/// never demoted it past its twin's stated window, and
/// the modality partition ordered it unproven beside
/// the same account's stated twin. Own stated fields
/// win (including a stated false); each unknown field
/// fills from the first twin in sorted provider order
/// stating it, and modality capabilities union across
/// twins exactly as the listing fill does. Price, free,
/// and the stated offer never fill: the driver
/// partitions and gates the bare twin on its own
/// candidate metadata there, and the listing must not
/// claim eligibility it would refuse (wave 145).
/// Side-endpoint capabilities likewise never fill: that
/// gate keeps only candidates whose own declaration
/// states the capability. A different endpoint is a
/// different account and fills nothing.
fn fill_candidate_twin_metadata(data: &RegistryData, qualified: &str, cand: &mut Candidate) {
    if data.twin_groups.is_empty() {
        return;
    }
    let Some((provider_id, suffix)) = qualified.split_once('/') else {
        return;
    };
    let twins: Vec<&ModelSpec> =
        twin_provider_ids(&data.health_canonical, &data.twin_groups, provider_id)
            .iter()
            .filter_map(|twin| {
                data.providers
                    .get(twin)
                    .and_then(|p| p.models.iter().find(|m| m.id == suffix))
            })
            .collect();
    if twins.is_empty() {
        return;
    }
    if cand.supports_tools.is_none() {
        cand.supports_tools = twins.iter().find_map(|t| t.effective_supports_tools());
    }
    if cand.supports_vision.is_none() {
        cand.supports_vision = twins.iter().find_map(|t| t.effective_supports_vision());
    }
    if cand.context_length.is_none() {
        cand.context_length = twins.iter().find_map(|t| t.context);
    }
    if cand.effort_levels.is_none() {
        cand.effort_levels = twins.iter().find_map(|t| t.effort_levels.clone());
    }
    if cand.stated_latency_p50_ms.is_none() {
        cand.stated_latency_p50_ms = twins
            .iter()
            .find_map(|t| t.stated_latency.and_then(|s| s.p50_ms));
    }
    use vibe_router_core::Capability as Cap;
    let contradicted = |cap: Cap| {
        (cap == Cap::Tools && cand.supports_tools == Some(false))
            || (cap == Cap::Vision && cand.supports_vision == Some(false))
    };
    cand.capabilities.retain(|cap| !contradicted(*cap));
    for twin in &twins {
        for cap in twin.capabilities.iter().copied() {
            if matches!(
                cap,
                Cap::Tools | Cap::Vision | Cap::AudioInput | Cap::VideoInput | Cap::Pdf
            ) && !contradicted(cap)
                && !cand.capabilities.contains(&cap)
            {
                cand.capabilities.push(cap);
            }
        }
    }
}

/// Exact-twin health identity map (wave 97 batch A):
/// provider id -> canonical (smallest) id among
/// registrations stating the same endpoint,
/// presentation, and keys in the same order (the pool
/// identity, live slots included, so a pool that
/// gained a key no longer states the twin identity),
/// or the same keyless endpoint. A different key,
/// header, format, or endpoint is a different account
/// and never converges; identity is never guessed
/// from names. Auth-cooldown differences do not split
/// health identity: the keys and account are the same
/// even when the twins state different retirement
/// windows for their (separate) pools. Bucketed by
/// normalized endpoint so a catalog-sized registry
/// does not pay a quadratic identity scan per rebuild.
fn health_canonical_map(
    providers: &HashMap<String, Arc<ConfigProvider>>,
) -> HashMap<String, String> {
    let mut buckets: HashMap<String, Vec<&ConfigProvider>> = HashMap::new();
    for provider in providers.values() {
        buckets
            .entry(normalized_base_url(
                &provider.transport.base_url,
                provider.transport.format,
            ))
            .or_default()
            .push(provider);
    }
    let mut canonical: HashMap<String, String> = HashMap::new();
    for bucket in buckets.values().filter(|bucket| bucket.len() > 1) {
        let mut groups: Vec<Vec<&ConfigProvider>> = Vec::new();
        for provider in bucket {
            match groups.iter_mut().find(|group| {
                let first = group[0];
                same_pool_identity(first, provider) && first.key_pool.same_slots(&provider.key_pool)
            }) {
                Some(group) => group.push(provider),
                None => groups.push(vec![provider]),
            }
        }
        for group in groups.iter().filter(|group| group.len() > 1) {
            let smallest = group
                .iter()
                .map(|p| p.id.as_str())
                .min()
                .unwrap_or_default();
            for provider in group {
                if provider.id != smallest {
                    canonical.insert(provider.id.clone(), smallest.to_string());
                }
            }
        }
    }
    canonical
}

/// Adopt an exact twin's key pool (wave 96 batch A):
/// same endpoint, same presentation, same keys under a
/// different provider id is the same credential state,
/// so the twin converges on the standing pool and this
/// build's marks absorb into it. Empty pools never
/// share (a keyless twin states no credential state),
/// twins stating different auth cooldowns keep
/// separate pools rather than one id's retirement
/// window silently governing the other, and a pool
/// that gained a dynamically added key no longer
/// states the twin identity, so it is never converged
/// away.
fn adopt_twin_pool(provider: &mut ConfigProvider, existing: &ConfigProvider) -> bool {
    if existing.id == provider.id
        || provider.key_pool.is_empty()
        || existing.key_pool.is_empty()
        || provider.key_pool.auth_cooldown() != existing.key_pool.auth_cooldown()
        || !provider.key_pool.same_slots(&existing.key_pool)
        || !same_pool_identity(existing, provider)
    {
        return false;
    }
    if !Arc::ptr_eq(&existing.key_pool, &provider.key_pool) {
        existing.key_pool.absorb_state(&provider.key_pool);
        provider.key_pool = existing.key_pool.clone();
    }
    true
}

/// Pool adoption for a runtime registration (wave 96
/// batch A): the same-id standing registration first
/// (identity unchanged keeps its pool), else an exact
/// twin among the standing registrations.
fn adopt_standing_pool<'a>(
    provider: &mut ConfigProvider,
    same_id: Option<&ConfigProvider>,
    standing: impl Iterator<Item = &'a ConfigProvider>,
) {
    if let Some(existing) = same_id {
        if adopt_same_id_pool(provider, existing) {
            return;
        }
    }
    for existing in standing {
        // A same-id standing registration in the other
        // layer (a runtime shadow of a file provider, or
        // the reverse) is the same identity, not a twin.
        let adopted = if existing.id == provider.id {
            adopt_same_id_pool(provider, existing)
        } else {
            adopt_twin_pool(provider, existing)
        };
        if adopted {
            return;
        }
    }
}

/// Base URL with cosmetic spelling normalized for pool
/// identity: scheme/host lowercased and a default port
/// dropped by the URL parser, trailing path slashes
/// trimmed. Wave 103 batch A: the bare `…/v1` base
/// states the same effective endpoint as the full
/// `…/v1/chat/completions` (OpenAI) / `…/v1/messages`
/// (Anthropic) spelling the transport derives from it
/// (wave 90), so it normalizes to that endpoint — the
/// two spellings held separate pools/health identity
/// and a retirement through one id was bypassed
/// through the twin. Path case, query, and userinfo
/// stay exact; a fragment (never sent) and a trailing
/// host dot state nothing (wave 105 batch A). A custom
/// path and the other
/// format's suffix stay distinct. An unparseable URL
/// compares as written.
/// Percent-encoding normalization (RFC 3986, wave
/// 106 batch A): an encoded unreserved byte (`%76`
/// for `v`, `%7E` for `~`) decodes and percent hex
/// case uppercases; an encoded reserved byte (`%2F`)
/// stays encoded: it is not the separator it encodes.
/// Shared by endpoint identity and the transport's
/// endpoint derivation (wave 107 batch A: identity
/// converged the twin, derivation still judged the
/// raw spelling).
pub(crate) fn normalize_percent_encoding(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = &value[i + 1..i + 3];
            let byte = u8::from_str_radix(hex, 16).unwrap_or(b'%');
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                out.push(byte as char);
            } else {
                out.push('%');
                out.push_str(&hex.to_ascii_uppercase());
            }
            i += 3;
        } else {
            // Copy the whole char, not one byte.
            let ch_len = value[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&value[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}
fn normalized_base_url(raw: &str, format: vibe_router_core::WireFormat) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return raw.to_string();
    };
    let mut out = String::new();
    out.push_str(url.scheme());
    out.push_str("://");
    if !url.username().is_empty() || url.password().is_some() {
        out.push_str(&normalize_percent_encoding(url.username()));
        if let Some(password) = url.password() {
            out.push(':');
            out.push_str(&normalize_percent_encoding(password));
        }
        out.push('@');
    }
    // Wave 105 batch A: a trailing host dot is the
    // same DNS name (the guard/catalog layers already
    // judge it so); keeping it distinct split
    // pool/health identity across the twin spelling.
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    if host.contains(':') && !host.starts_with('[') {
        out.push('[');
        out.push_str(host);
        out.push(']');
    } else {
        out.push_str(host);
    }
    if let Some(port) = url.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    let path = normalize_percent_encoding(url.path().trim_end_matches('/'));
    out.push_str(&path);
    if path.ends_with("/v1") {
        match format {
            vibe_router_core::WireFormat::OpenAi => out.push_str("/chat/completions"),
            vibe_router_core::WireFormat::Anthropic => out.push_str("/messages"),
            vibe_router_core::WireFormat::Gemini | vibe_router_core::WireFormat::Ollama => {}
        }
    }
    // Wave 107 batch A: a bare trailing `?` states
    // an empty query, the same endpoint as no query.
    if let Some(query) = url.query().filter(|query| !query.is_empty()) {
        out.push('?');
        out.push_str(&normalize_percent_encoding(query));
    }
    // Wave 105 batch A: a fragment is never sent on
    // the wire, so it states no endpoint identity; a
    // `#frag` twin held a separate pool/health and a
    // retirement through one id was bypassed through
    // the other.
    out
}

/// Auth identity with header-name case normalized (HTTP
/// header names are case-insensitive); scheme and
/// strategy compare exactly, keys by resolved
/// credential (wave 101 batch A).
fn same_auth_identity(old: &vibe_router_core::Auth, new: &vibe_router_core::Auth) -> bool {
    use vibe_router_core::Auth;
    // Keys compare by resolved credential, not
    // reference spelling (wave 101 batch A): `env:NAME`
    // beside the literal it holds is the same account.
    fn same_pool(a: &vibe_router_core::KeyPool, b: &vibe_router_core::KeyPool) -> bool {
        a.strategy == b.strategy
            && a.keys.len() == b.keys.len()
            && a.keys
                .iter()
                .zip(&b.keys)
                .all(|(x, y)| pool::same_credential(x, y))
    }
    // Wave 104 batch A: bearer auth and the
    // `Authorization` header under the Bearer scheme
    // present byte-identical wire bytes; code-built
    // registrations that never passed build-time
    // canonicalization still state one identity.
    fn bearer_presentation(auth: &vibe_router_core::Auth) -> Option<&vibe_router_core::KeyPool> {
        match auth {
            Auth::Bearer { key_pool } => Some(key_pool),
            Auth::Header {
                name,
                scheme: vibe_router_core::HeaderScheme::Bearer,
                key_pool,
            } if name.eq_ignore_ascii_case("authorization") => Some(key_pool),
            _ => None,
        }
    }
    if let (Some(a), Some(b)) = (bearer_presentation(old), bearer_presentation(new)) {
        return same_pool(a, b);
    }
    match (old, new) {
        (
            Auth::Header {
                name: a_name,
                scheme: a_scheme,
                key_pool: a,
            },
            Auth::Header {
                name: b_name,
                scheme: b_scheme,
                key_pool: b,
            },
        ) => a_name.eq_ignore_ascii_case(b_name) && a_scheme == b_scheme && same_pool(a, b),
        (Auth::None, Auth::None) => true,
        _ => false,
    }
}

/// The configured auth-fault cooldown, defaulting when unset. A
/// 0 ms value would retire a dead key for no time at all (a typo
/// for "use the default"); treat it as unset.
fn auth_cooldown_of(p: &ProviderConfig) -> Duration {
    p.auth
        .auth_cooldown_ms
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(pool::DEFAULT_AUTH_COOLDOWN)
}

/// Canonical auth presentation (wave 104 batch A): a
/// custom header whose raw literal keys each state the
/// `Bearer ` scheme word sends byte-identical wire
/// bytes to the Bearer-scheme presentation of the
/// stripped keys — and, for the `Authorization` header,
/// to bearer auth itself. Canonicalizing at build lets
/// pool/health identity (which compares presentation
/// and slot credentials) judge the twins one identity
/// instead of two, so a retirement recorded through one
/// spelling benches the other. Only literal keys
/// canonicalize: an env/file reference's value is not
/// frozen into the pool, so a reference stating the
/// scheme word stays its own presentation (safe
/// direction, flagged). A raw key without the scheme
/// word is a different presented value and is untouched.
fn canonical_auth(auth: vibe_router_core::Auth) -> vibe_router_core::Auth {
    use vibe_router_core::{Auth, HeaderScheme, SecretRef};
    let Auth::Header {
        name,
        scheme,
        key_pool,
    } = auth
    else {
        return auth;
    };
    let key_pool = match scheme {
        HeaderScheme::Bearer => key_pool,
        HeaderScheme::Raw => {
            let stripped: Option<Vec<SecretRef>> = key_pool
                .keys
                .iter()
                .map(|key| match key {
                    SecretRef::Literal(value) => value
                        .trim()
                        .strip_prefix("Bearer ")
                        .map(str::trim)
                        .filter(|rest| !rest.is_empty())
                        .map(|rest| SecretRef::Literal(rest.to_string())),
                    _ => None,
                })
                .collect();
            match stripped {
                Some(keys) if !keys.is_empty() => {
                    vibe_router_core::KeyPool::new(keys, key_pool.strategy)
                }
                _ => {
                    return Auth::Header {
                        name,
                        scheme,
                        key_pool,
                    }
                }
            }
        }
    };
    if name.eq_ignore_ascii_case("authorization") {
        Auth::Bearer { key_pool }
    } else {
        Auth::Header {
            name,
            scheme: HeaderScheme::Bearer,
            key_pool,
        }
    }
}

pub fn build_provider(p: &ProviderConfig) -> ConfigProvider {
    let auth = canonical_auth(p.auth());
    let key_pool = match auth.key_pool() {
        Some(kp) => ProviderKeyPool::new(kp.keys.clone(), kp.strategy)
            .with_auth_cooldown(auth_cooldown_of(p)),
        None => ProviderKeyPool::empty(),
    };
    ConfigProvider {
        id: p.id.clone(),
        display_name: p.display_name.clone().unwrap_or_else(|| p.id.clone()),
        transport: vibe_router_core::Transport {
            base_url: p.base_url.clone(),
            format: p
                .format
                .0
                .parse::<vibe_router_core::WireFormat>()
                .unwrap_or_default(),
            headers: p.headers.clone(),
        },
        auth,
        // One conversion path for declared models, so metadata fields
        // cannot drift between config's view and the registry's.
        models: p.model_specs(),
        passthrough: p.passthrough,
        billing: p.billing,
        data_policy: p.data_policy.clone().map(Arc::new),
        allow_ollama_client_options: p.allow_ollama_client_options,
        key_pool: Arc::new(key_pool),
        discovery_claim_base: None,
    }
}

/// Daily-free membership judgement against a providers
/// map (wave 91 batch A, M5), mirroring the catalog
/// assembly rule: nonzero persisted rate drops; stated
/// paid (`free: false` or positive price) drops unless
/// subscription; under free-only only known-free or
/// subscription remains; unknown remains otherwise. An
/// absent provider or undeclared non-passthrough model
/// is not eligible.
pub(crate) fn daily_free_member_eligible_in(
    providers: &HashMap<String, Arc<ConfigProvider>>,
    persisted: &HashMap<String, vibe_router_core::PersistedRate>,
    entry: &str,
    free_only: bool,
) -> bool {
    let Some((provider_id, model_id)) = entry.split_once('/') else {
        return false;
    };
    if provider_id.is_empty() || model_id.is_empty() {
        return false;
    }
    let Some(provider) = providers.get(provider_id) else {
        return false;
    };
    let spec = provider.models.iter().find(|m| m.id == model_id);
    if spec.is_none() && !provider.passthrough && !provider.models.is_empty() {
        return false;
    }
    if vibe_router_core::persisted_rate_for(persisted, provider_id, entry)
        .is_some_and(|rate| rate.is_nonzero())
    {
        return false;
    }
    // Wave 94 batch E: one-time credit never re-judges
    // into daily-free on a rebuild, subscription or not.
    if spec.is_some_and(|m| m.offer_blocks_known_free()) {
        return false;
    }
    let subscription = provider.billing == Some(ProviderBilling::Subscription);
    let spec_paid = spec.is_some_and(|m| {
        m.free == Some(false) || m.price_micros.is_some_and(|price| !price.is_zero())
    });
    let effective_free = spec.and_then(|m| m.effective_free());
    let stated_paid = spec_paid
        || effective_free == Some(false)
        || spec.is_some_and(|m| m.price_micros.is_some_and(|price| !price.is_zero()));
    if stated_paid && !subscription {
        return false;
    }
    if free_only {
        return effective_free == Some(true) || subscription;
    }
    true
}

/// The declared spec for a `provider/model` string, when the provider
/// declares that model. `None` for passthrough/undeclared members —
/// their metadata is unknown, not absent-by-default.
fn declared_spec<'a>(data: &'a RegistryData, qualified: &str) -> Option<&'a ModelSpec> {
    let (provider_id, model_id) = qualified.split_once('/')?;
    data.providers
        .get(provider_id)?
        .models
        .iter()
        .find(|m| m.id == model_id)
}

/// Unknown-metadata entry for an operator-authored concrete
/// member `resolve` accepts as Single but no provider
/// declares (wave 82 batch C): a combo member or alias
/// target on a passthrough / model-list-less provider. The
/// provider's declared data policy and subscription ride
/// (they are the provider's, not the model's); every
/// model-level field stays unknown. `None` when the id
/// would not resolve Single: malformed, naming a combo or
/// alias, provider absent, or undeclared on a closed
/// provider — advertising it would promise a route chat
/// 404s.
fn synthesized_member_info(
    data: &RegistryData,
    aliases: &HashMap<String, String>,
    id: &str,
) -> Option<ModelInfo> {
    let (provider_id, model_id) = id.split_once('/')?;
    if provider_id.is_empty()
        || model_id.is_empty()
        || data.combos.contains_key(id)
        || aliases.contains_key(id)
    {
        return None;
    }
    let provider = data.providers.get(provider_id)?;
    if !(provider.passthrough || provider.models.is_empty() || data.known.contains(id)) {
        return None;
    }
    let mut info = ModelInfo::unknown(id.to_string(), provider_id.to_string());
    info.data_policy = provider.data_policy.clone();
    info.subscription = provider.billing == Some(ProviderBilling::Subscription);
    Some(info)
}

impl ModelRegistry for Registry {
    fn catalog_replay_pending(&self) -> bool {
        // Inherent flag the server sets beside its own
        // label (wave 115 batch B); the driver judges
        // catalog-stated metadata verdicts against it
        // (wave 119 batch B).
        Registry::catalog_replay_pending(self)
    }

    fn resolve(&self, model: &str) -> Result<Resolution, RouterError> {
        let data = self.inner.read();
        // Checked alias walk: a stored cycle or over-long chain
        // fails honestly (404 with the reason) instead of
        // silently stopping mid-chain. A combo name stops the
        // walk — a stored alias shadowing a combo does not
        // hijack it (new shadows are rejected at create).
        let target_owned: String;
        let target: &str = {
            let aliases = self.aliases.read();
            let mut current = model;
            let mut visited: HashSet<&str> = HashSet::new();
            let mut hops = 0usize;
            loop {
                if data.combos.contains_key(current) {
                    break;
                }
                let Some(next) = aliases.get(current) else {
                    break;
                };
                if !visited.insert(current) {
                    return Err(RouterError::ModelNotFound {
                        requested: model.to_string(),
                        detail: format!("alias cycle detected at `{current}`"),
                    });
                }
                hops += 1;
                if hops > MAX_ALIAS_HOPS {
                    return Err(RouterError::ModelNotFound {
                        requested: model.to_string(),
                        detail: format!("alias chain exceeds {MAX_ALIAS_HOPS} hops at `{current}`"),
                    });
                }
                current = next;
            }
            if current == model {
                model
            } else {
                target_owned = current.to_string();
                &target_owned
            }
        };
        // Combo name?
        if let Some(combo) = data.combos.get(target) {
            if combo.models.is_empty() {
                return Err(RouterError::ModelNotFound {
                    requested: model.to_string(),
                    detail: "combo is empty".into(),
                });
            }
            // Stored combos that violate member validation (a
            // member naming a combo/alias, or malformed) fail
            // honestly: invalid members are dropped with a
            // warning when concrete members remain, and a combo
            // with no concrete member is a 404 with detail —
            // never a chain the driver masks as 503. A member
            // whose provider is merely absent stays: it was
            // concrete when authored and may return on reload.
            let aliases = self.aliases.read();
            let mut invalid: Vec<&str> = Vec::new();
            let mut members: Vec<&String> = Vec::new();
            // HashSet membership: the linear `members.contains`
            // made resolving a large stored combo quadratic.
            let mut seen_members: HashSet<&str> = HashSet::new();
            for m in &combo.models {
                let malformed = match m.split_once('/') {
                    Some((provider, rest)) => provider.is_empty() || rest.is_empty(),
                    None => true,
                };
                if malformed || data.combos.contains_key(m) || aliases.contains_key(m) {
                    invalid.push(m);
                } else if !seen_members.insert(m.as_str()) {
                    // Duplicate stored member (validation rejects
                    // these at write time; a hand-edited store can
                    // still carry one): keep the first occurrence
                    // only, or one request would charge/contact
                    // the same candidate twice in one pass.
                    tracing::warn!(
                        combo = %combo.name,
                        member = %m,
                        "stored combo lists a member twice; keeping the first"
                    );
                } else {
                    members.push(m);
                }
            }
            if members.is_empty() {
                return Err(RouterError::ModelNotFound {
                    requested: model.to_string(),
                    detail: format!(
                        "combo `{}` has no concrete `provider/model` member (invalid: {})",
                        combo.name,
                        invalid.join(", ")
                    ),
                });
            }
            if !invalid.is_empty() {
                tracing::warn!(
                    combo = %combo.name,
                    invalid = ?invalid,
                    "stored combo members are not concrete provider/model ids; skipping them"
                );
            }
            let require_unmetered = data.generated_free_only_combos.contains(target);
            let cands: Vec<Candidate> = members
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    // The endpoint's declared data policy rides
                    // every candidate of that provider, declared
                    // model or passthrough alike; an absent
                    // provider (member kept for reload) is
                    // unknown.
                    let provider = m
                        .split_once('/')
                        .and_then(|(provider_id, _)| data.providers.get(provider_id));
                    let provider_policy = provider.and_then(|p| p.data_policy.clone());
                    let subscription =
                        provider.is_some_and(|p| p.billing == Some(ProviderBilling::Subscription));
                    // Single-account = no key pool, or a
                    // one-key pool with nothing to rotate to
                    // (wave 89 batch B; one-key joined wave
                    // 90 batch A): provider-scope quota/402
                    // cooling gates on this. An absent
                    // provider is not single-account
                    // (unknown = pooled = model scope).
                    let pool_less = provider.is_some_and(|p| p.key_pool.total_keys() <= 1);
                    let pool_empty = provider.is_some_and(|p| p.key_pool.total_keys() == 0);
                    // The persisted operator rate rides every
                    // candidate too (declared or passthrough):
                    // the ceiling judges declared + persisted.
                    let persisted = self.persisted_rate(
                        m.split_once('/').map_or("", |(provider_id, _)| provider_id),
                        m,
                    );
                    let cand = Candidate::combo(&combo.name, m)
                        .with_health_provider(m.split_once('/').and_then(|(provider_id, _)| {
                            data.health_canonical.get(provider_id).cloned()
                        }))
                        .with_index(i)
                        .with_strategy(combo.strategy)
                        .with_data_policy(provider_policy)
                        .with_provider_pool_less(pool_less)
                        .with_provider_pool_empty(pool_empty)
                        .with_require_unmetered(require_unmetered)
                        .with_persisted_rate(persisted);
                    let mut cand = match declared_spec(&data, m) {
                        Some(spec) => cand
                            .with_stated_metadata(
                                spec.effective_supports_tools(),
                                spec.effective_supports_vision(),
                                spec.effective_free(),
                            )
                            .with_capabilities(spec.capabilities.clone())
                            .with_price(spec.effective_price_micros(), subscription)
                            .with_context_length(spec.context)
                            .with_stated_latency_p50_ms(spec.stated_latency.and_then(|s| s.p50_ms))
                            .with_effort_levels(spec.effort_levels.clone())
                            .with_stated_offer(spec.stated_offer.clone()),
                        // Passthrough/undeclared member: metadata stays
                        // unknown, never guessed from the id. The
                        // subscription declaration still rides:
                        // it is the provider's, not the model's.
                        None => cand.with_price(None, subscription),
                    };
                    // Exact-twin candidate fill (wave 146
                    // batch B): unknown stated metadata
                    // states the same account's twin
                    // values, as the listing already does.
                    fill_candidate_twin_metadata(&data, m, &mut cand);
                    cand
                })
                .collect();
            return Ok(Resolution::Chain(cands));
        }
        // provider/model?
        if let Some((provider_id, model_id)) = target.split_once('/') {
            let Some(p) = data.providers.get(provider_id) else {
                return Err(
                    self.unknown_model(model, format!("no provider `{provider_id}` is configured"))
                );
            };
            let known = p.passthrough
                || p.models.is_empty()
                || data.known.contains(&format!("{provider_id}/{model_id}"));
            if !known {
                return Err(self.unknown_model(
                    model,
                    format!("provider `{provider_id}` does not declare model `{model_id}`"),
                ));
            }
            let subscription = p.billing == Some(ProviderBilling::Subscription);
            let cand = Candidate::direct(target)
                .with_health_provider(data.health_canonical.get(provider_id).cloned())
                .with_data_policy(p.data_policy.clone())
                .with_provider_pool_less(p.key_pool.total_keys() <= 1)
                .with_provider_pool_empty(p.key_pool.total_keys() == 0)
                .with_persisted_rate(self.persisted_rate(provider_id, target));
            let mut cand = match p.models.iter().find(|m| m.id == model_id) {
                Some(spec) => cand
                    .with_stated_metadata(
                        spec.effective_supports_tools(),
                        spec.effective_supports_vision(),
                        spec.effective_free(),
                    )
                    .with_capabilities(spec.capabilities.clone())
                    .with_price(spec.effective_price_micros(), subscription)
                    .with_context_length(spec.context)
                    .with_stated_latency_p50_ms(spec.stated_latency.and_then(|s| s.p50_ms))
                    .with_effort_levels(spec.effort_levels.clone())
                    .with_stated_offer(spec.stated_offer.clone()),
                None => cand.with_price(None, subscription),
            };
            // Exact-twin candidate fill (wave 146 batch
            // B; see the combo branch).
            fill_candidate_twin_metadata(&data, target, &mut cand);
            return Ok(Resolution::Single(cand));
        }
        Err(self.unknown_model(
            model,
            "expected `provider/model` or a configured combo name".into(),
        ))
    }

    fn list(&self) -> Vec<ModelInfo> {
        let data = self.inner.read();
        let mut out = Vec::new();
        let mut concrete: HashMap<String, ModelInfo> = HashMap::new();
        // Declared models of every provider.
        for p in data.providers.values() {
            for m in &p.models {
                let info = ModelInfo {
                    id: format!("{}/{}", p.id, m.id),
                    owned_by: p.id.clone(),
                    name: m.name.clone(),
                    effort_levels: m.effort_levels.clone(),
                    models: None,
                    context_length: m.context,
                    max_output: m.max_output,
                    supports_tools: m.effective_supports_tools(),
                    supports_vision: m.effective_supports_vision(),
                    free: m.effective_free(),
                    price_micros: m.effective_price_micros(),
                    // Declared prices never state unit
                    // sides; a persisted unit rate folds in
                    // at the HTTP layer (wave 86 batch B).
                    unit_price_micros: None,
                    tier: m.quality.as_ref().and_then(|q| q.tier),
                    quality_score_milli: m.quality.as_ref().and_then(|q| q.score_milli),
                    quality_source: m.quality.as_ref().and_then(|q| q.source.clone()),
                    stated_latency_p50_ms: m.stated_latency.and_then(|s| s.p50_ms),
                    stated_success_rate_milli: m.stated_latency.and_then(|s| s.success_rate_milli),
                    stated_samples: m.stated_latency.and_then(|s| s.samples),
                    capabilities: m.capabilities.clone(),
                    data_policy: p.data_policy.clone(),
                    subscription: p.billing == Some(ProviderBilling::Subscription),
                    stated_offer: m.stated_offer.clone(),
                };
                concrete.insert(info.id.clone(), info.clone());
                out.push(info);
            }
        }
        // Operator-authored concrete members resolve() accepts
        // but no provider declares (wave 82 batch C): combo
        // members and alias targets resolving Single on a
        // passthrough / model-list-less provider. Without an
        // entry they were invisible to /v1/models and to
        // assignment ranking while chat served them. Bounded
        // by construction: only names the operator authored
        // in a combo or alias, never client-minted names
        // (the server augments observed/role names under its
        // own cap and screen). Declared entries win; repeats
        // collapse through `concrete`.
        let aliases = self.aliases.read();
        let mut authored: Vec<String> = Vec::new();
        for combo in data.combos.values() {
            authored.extend(combo.models.iter().cloned());
        }
        for alias in aliases.keys() {
            // Walk the chain exactly as resolve() does (combo
            // name stops the walk; a cycle or over-long chain
            // resolves nowhere and synthesizes nothing).
            let mut current = alias.as_str();
            let mut visited: HashSet<&str> = HashSet::new();
            let mut hops = 0usize;
            let target = loop {
                if data.combos.contains_key(current) {
                    break Some(current);
                }
                let Some(next) = aliases.get(current) else {
                    break Some(current);
                };
                if !visited.insert(current) {
                    break None;
                }
                hops += 1;
                if hops > MAX_ALIAS_HOPS {
                    break None;
                }
                current = next;
            };
            if let Some(target) = target {
                authored.push(target.to_string());
            }
        }
        for id in authored {
            if concrete.contains_key(&id) {
                continue;
            }
            if let Some(info) = synthesized_member_info(&data, &aliases, &id) {
                concrete.insert(info.id.clone(), info.clone());
                out.push(info);
            }
        }
        // Exact-twin metadata fill (wave 145 batch B):
        // a bare twin's unknown fields state the same
        // account's stated twin values, before combo
        // aggregation judges member metadata, so the
        // listing, retrieve, combo aggregates, CLI
        // config listing, and assignment all read one
        // filled entry. Price/free never fill upward
        // (see `fill_twin_metadata`).
        fill_twin_metadata(&mut out, &data.health_canonical, &data.twin_groups);
        concrete = out.iter().map(|m| (m.id.clone(), m.clone())).collect();
        // Combos appear as virtual models — that is how clients address
        // them. Aggregated fields use guarantee semantics (see
        // `ModelInfo`): a combo advertises only what every member it
        // might land on can honour. A passthrough member's
        // model-level metadata is unknown, so those aggregates
        // stay unknown, not guessed; its provider policy /
        // subscription are stated and aggregate like a declared
        // member's. Effort levels stay unadvertised for combos:
        // members advertise their own ladders and clients
        // intersect them.
        for c in data.combos.values() {
            let members: Vec<Option<&ModelInfo>> =
                c.models.iter().map(|m| concrete.get(m)).collect();
            let price_micros = {
                let mut prices = members.iter().map(|m| m.and_then(|i| i.price_micros));
                match prices.next() {
                    Some(Some(first)) if prices.all(|p| p == Some(first)) => Some(first),
                    _ => None,
                }
            };
            // Unit price aggregates identically (wave 86
            // batch B); at this layer members state none
            // (persisted rates fold in at the HTTP layer,
            // which re-aggregates), but the rule lives
            // beside the token rule it mirrors.
            let unit_price_micros = {
                let mut prices = members.iter().map(|m| m.and_then(|i| i.unit_price_micros));
                match prices.next() {
                    Some(Some(first)) if prices.all(|p| p == Some(first)) => Some(first),
                    _ => None,
                }
            };
            // Stated offer aggregates worst-case (wave 95
            // batch C): any one-time member makes the
            // combo one-time credit; grant/note only when
            // identical on every member.
            let stated_offer = vibe_router_core::StatedOffer::aggregate_combo(
                &members
                    .iter()
                    .map(|m| m.and_then(|i| i.stated_offer.as_ref()))
                    .collect::<Vec<_>>(),
            );
            out.push(ModelInfo {
                id: c.name.clone(),
                owned_by: "combo".to_string(),
                name: None,
                effort_levels: None,
                models: Some(c.models.clone()),
                context_length: combo_min(members.iter().map(|m| m.and_then(|i| i.context_length))),
                max_output: combo_min(members.iter().map(|m| m.and_then(|i| i.max_output))),
                supports_tools: combo_all(members.iter().map(|m| m.and_then(|i| i.supports_tools))),
                supports_vision: combo_all(
                    members.iter().map(|m| m.and_then(|i| i.supports_vision)),
                ),
                free: combo_all(members.iter().map(|m| m.and_then(|i| i.free))),
                price_micros,
                unit_price_micros,
                // Weakest member, all members known (guarantee
                // semantics, like context): a same-model auto-combo
                // whose members share a stated tier advertises it.
                tier: combo_min_tier(members.iter().map(|m| m.and_then(|i| i.tier))),
                quality_score_milli: combo_min(
                    members
                        .iter()
                        .map(|m| m.and_then(|i| i.quality_score_milli)),
                ),
                quality_source: None,
                // Stated-latency guarantee semantics: slowest member
                // latency, weakest member success rate and evidence
                // base, each present only when every member is known.
                stated_latency_p50_ms: combo_max_u64(
                    members
                        .iter()
                        .map(|m| m.and_then(|i| i.stated_latency_p50_ms)),
                ),
                stated_success_rate_milli: combo_min(
                    members
                        .iter()
                        .map(|m| m.and_then(|i| i.stated_success_rate_milli)),
                ),
                stated_samples: combo_min_u64(
                    members.iter().map(|m| m.and_then(|i| i.stated_samples)),
                ),
                // Intersection: only a capability every member
                // states is guaranteed under failover. An
                // undeclared member states nothing and empties it.
                // Guarantee aggregation over member providers'
                // declarations; an undeclared (or passthrough)
                // member makes the combo's policy unknown.
                data_policy: vibe_router_core::combo_data_policy(
                    &members
                        .iter()
                        .map(|m| m.and_then(|i| i.data_policy.as_deref()))
                        .collect::<Vec<_>>(),
                )
                .map(Arc::new),
                // Guarantee aggregation, like `free`: unmetered
                // only when every member is subscription (an
                // undeclared member is not).
                subscription: !members.is_empty()
                    && members.iter().all(|m| m.is_some_and(|i| i.subscription)),
                stated_offer,
                capabilities: {
                    let mut iter = members.iter();
                    match iter.next() {
                        Some(Some(first)) => first
                            .capabilities
                            .iter()
                            .copied()
                            .filter(|cap| {
                                iter.clone()
                                    .all(|m| m.is_some_and(|i| i.capabilities.contains(cap)))
                            })
                            .collect(),
                        _ => Vec::new(),
                    }
                },
            });
        }
        // Virtual model aliases. Metadata is copied from the resolved
        // target at the HTTP layer, where rates/aggregates are also
        // known; the registry entry itself stays identity-only.
        for alias in aliases.keys() {
            out.push(ModelInfo::unknown(alias.clone(), "alias"));
        }
        // Never emit duplicate ids: stored data can contain an
        // alias shadowing a combo (new shadows are rejected at
        // create), and clients keying on id must see one entry.
        // First occurrence wins — concrete, then combo, then
        // alias — matching resolution precedence.
        let mut seen: HashSet<String> = HashSet::new();
        out.retain(|info| seen.insert(info.id.clone()));
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    fn measured_stats(&self, model: &str) -> Option<MeasuredStats> {
        // Expired stats are absent stats (see
        // MEASURED_STATS_MAX_AGE): latency ordering falls back to
        // declared order rather than a stale feed's verdict.
        if !self.measured_stats_fresh() {
            return None;
        }
        // Twin fallback (wave 145 batch B): the feed
        // expands twins standing at feed time, but a
        // twin registration landing after the feed
        // still orders on the same account's evidence.
        // Twin ids collect before the measured lock:
        // no inner-under-measured lock order.
        let twins = self.exact_twin_model_ids(model);
        let measured = self.measured.read();
        measured
            .get(model)
            .copied()
            .or_else(|| twins.iter().find_map(|twin| measured.get(twin).copied()))
    }

    fn candidate_format(&self, candidate: &Candidate) -> Option<vibe_router_core::WireFormat> {
        let (provider_id, _) = candidate.model.split_once('/')?;
        self.provider(provider_id)
            .map(|provider| provider.transport.format)
    }

    fn credential_servable(&self, candidate: &Candidate) -> bool {
        let Some((provider_id, _)) = candidate.model.split_once('/') else {
            return false;
        };
        // An absent provider states no credential verdict;
        // the format gate already refuses to forward to it.
        self.provider(provider_id).is_none_or(|provider| {
            provider.credential_servability() == CredentialServability::Servable
        })
    }

    fn credential_servable_nonblocking(&self, candidate: &Candidate) -> bool {
        let Some((provider_id, _)) = candidate.model.split_once('/') else {
            return false;
        };
        self.provider(provider_id).is_none_or(|provider| {
            provider.credential_servability_nonblocking() == CredentialServability::Servable
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_router_config::schema::{ComboConfig, ModelConfig};

    fn provider(id: &str, models: Vec<&str>, passthrough: bool) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            display_name: None,
            base_url: format!("https://api.{id}.test/v1/chat/completions"),
            format: Default::default(),
            auth: vibe_router_config::AuthConfig {
                scheme: Default::default(),
                secret: format!("env:{id}_KEY"),
                ..Default::default()
            },
            api_keys: vec![],
            key_strategy: None,
            headers: vec![],
            models: models
                .into_iter()
                .map(|m| ModelConfig {
                    id: m.into(),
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
                })
                .collect(),
            passthrough,
            billing: None,
            data_policy: None,
            allow_ollama_client_options: false,
        }
    }

    fn cfg(providers: Vec<ProviderConfig>, combos: Vec<ComboConfig>) -> AppConfig {
        AppConfig {
            server: Default::default(),
            storage: Default::default(),
            limits: Default::default(),
            strategy: Default::default(),
            cache: Default::default(),
            caveman: Default::default(),
            rtk: Default::default(),
            guardrails: Default::default(),
            response_healing: Default::default(),
            trace_context: Default::default(),
            usage: Default::default(),
            alerts: Default::default(),
            providers: providers.clone(),
            combos: combos.clone(),
            roles: None,
            router: vibe_router_config::RouterConfig {
                server: Default::default(),
                storage: Default::default(),
                limits: Default::default(),
                strategy: Default::default(),
                providers,
                combos,
                error_rules: vec![],
                roles: None,
                cache: Default::default(),
                caveman: Default::default(),
                rtk: Default::default(),
                guardrails: Default::default(),
                response_healing: Default::default(),
                trace_context: Default::default(),
                usage: Default::default(),
                alerts: Default::default(),
                replace_default_error_rules: false,
            },
            source_path: None,
        }
    }

    #[test]
    fn resolves_declared_models() {
        let r = Registry::from_config(&cfg(
            vec![provider("openai", vec!["gpt-4o-mini"], false)],
            vec![],
        ));
        assert!(r.resolve("openai/gpt-4o-mini").is_ok());
        assert!(r.resolve("openai/gpt-99999").is_err());
    }

    #[test]
    fn unknown_model_retryable_while_catalog_replay_pending_wave115() {
        // Wave 115 batch B (live 2026-12-26 07:02
        // Tehran): a daily-free request queued through
        // a wedge/restart landed on the fresh process
        // before the catalog replay registered the
        // combo and answered a terminal 404
        // model_not_found (usage row latency 0,
        // chain_len 0) for a model that existed seconds
        // later. While the replay is pending an unknown
        // name is a retryable 503; once it lands, the
        // same name is the honest terminal 404. Known
        // models resolve either way.
        let r = Registry::from_config(&cfg(
            vec![provider("openai", vec!["gpt-4o-mini"], false)],
            vec![],
        ));
        for unknown in ["daily-free", "ghost/x", "openai/gpt-99999"] {
            let err = r.resolve(unknown).expect_err("unknown before pending");
            assert_eq!(err.status(), 404, "{unknown}: {err}");
            assert_eq!(err.code(), "model_not_found");
        }
        r.set_catalog_replay_pending(true);
        for unknown in ["daily-free", "ghost/x", "openai/gpt-99999"] {
            let err = r.resolve(unknown).expect_err("unknown while pending");
            assert_eq!(
                err.status(),
                503,
                "{unknown} retryable while pending: {err}"
            );
            assert_ne!(err.code(), "model_not_found");
        }
        assert!(
            r.resolve("openai/gpt-4o-mini").is_ok(),
            "known resolves while pending"
        );
        r.set_catalog_replay_pending(false);
        let err = r.resolve("daily-free").expect_err("unknown after replay");
        assert_eq!(
            err.status(),
            404,
            "terminal again once replay landed: {err}"
        );
    }

    #[test]
    fn has_exact_model_name_mirrors_resolve_precedence() {
        // Wave 66 batch B: the `:nitro` / `:floor` suffix
        // reading yields to an exact addressable name, and
        // an unknown suffix base is loud — both judged by
        // existence here, never by resolvability.
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["x", "x:nitro"], false),
                provider("gw", vec!["known"], true),
                provider("open", vec![], false),
            ],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        r.set_alias("alias-x", "a/x");
        for exact in [
            "chain",
            "alias-x",
            "a/x",
            "a/x:nitro",
            "gw/anything:nitro",
            "open/whatever:floor",
            "auto",
        ] {
            assert!(r.has_exact_model_name(exact), "{exact} is exact");
        }
        for not_exact in [
            "chain:nitro",
            "alias-x:floor",
            "a/y",
            "a/y:nitro",
            "ghost/x",
            "nope",
            "a/",
            "",
        ] {
            assert!(
                !r.has_exact_model_name(not_exact),
                "{not_exact} is not exact"
            );
        }
    }

    #[test]
    fn provider_without_model_list_accepts_anything() {
        let r = Registry::from_config(&cfg(vec![provider("myvps", vec![], false)], vec![]));
        assert!(r.resolve("myvps/whatever-we-run").is_ok());
    }

    #[test]
    fn passthrough_accepts_undeclared_alongside_declared() {
        let r = Registry::from_config(&cfg(
            vec![provider("gw", vec!["known-model"], true)],
            vec![],
        ));
        assert!(r.resolve("gw/known-model").is_ok());
        assert!(r.resolve("gw/brand-new-model").is_ok());
    }

    #[test]
    fn resolves_combo_to_ordered_chain() {
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["x"], false),
                provider("b", vec!["y"], false),
            ],
            vec![ComboConfig {
                name: "cheap-first".into(),
                description: None,
                models: vec!["b/y".into(), "a/x".into()],
                ..Default::default()
            }],
        ));
        let res = r.resolve("cheap-first").unwrap();
        let cands = match res {
            Resolution::Chain(c) => c,
            _ => panic!("expected chain"),
        };
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].model, "b/y");
        assert_eq!(cands[1].model, "a/x");
        assert_eq!(cands[0].combo.as_deref(), Some("cheap-first"));
        // No stated strategy: fallback on every candidate.
        assert!(cands
            .iter()
            .all(|c| c.strategy == vibe_router_core::ComboStrategy::Fallback));
    }

    #[test]
    fn resolves_round_robin_combo_strategy_onto_candidates() {
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["x"], false),
                provider("b", vec!["y"], false),
            ],
            vec![ComboConfig {
                name: "spread".into(),
                description: None,
                models: vec!["a/x".into(), "b/y".into()],
                strategy: Some("round_robin".into()),
                sticky_limit: Some(2),
            }],
        ));
        let cands = match r.resolve("spread").unwrap() {
            Resolution::Chain(c) => c,
            _ => panic!("expected chain"),
        };
        // Declared order is preserved at resolve; rotation is
        // the driver's per-request ordering over this chain.
        assert_eq!(cands[0].model, "a/x");
        assert_eq!(cands[1].model, "b/y");
        assert!(cands.iter().all(|c| {
            c.strategy == vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 2 }
        }));
    }

    #[test]
    fn unknown_provider_is_not_found() {
        let r = Registry::from_config(&cfg(vec![], vec![]));
        let err = r.resolve("ghost/model").unwrap_err();
        assert_eq!(err.status(), 404);
    }

    #[test]
    fn identity_fingerprint_tracks_routing_identity_only() {
        // The serve loop purges the prompt cache when this changes
        // across a catalog sync / discovery pass, so it must move on
        // provider endpoint, combo members, and alias target — and
        // must NOT move on a measured-stats refeed (auto-combo
        // ordering follows stats; refeeds are periodic).
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["shared-model"], false),
                provider("b", vec!["shared-model"], false),
            ],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["a/shared-model".into(), "b/shared-model".into()],
                ..Default::default()
            }],
        ));
        let base = r.identity_fingerprint();
        assert_eq!(base, r.identity_fingerprint(), "stable when unchanged");

        // Measured-stats refeed: ordering evidence, not identity.
        let mut stats = HashMap::new();
        stats.insert(
            "b/shared-model".to_string(),
            MeasuredStats {
                success_rate: 1.0,
                latency_p50_ms: Some(10),
                samples: 50,
                success_samples: 50,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        stats.insert(
            "a/shared-model".to_string(),
            MeasuredStats {
                success_rate: 0.5,
                latency_p50_ms: Some(900),
                samples: 50,
                success_samples: 25,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        r.refresh_measured_stats(stats);
        assert_eq!(
            base,
            r.identity_fingerprint(),
            "measured-stats refeed must not change identity"
        );

        // Alias target.
        r.set_alias("fast", "a/shared-model");
        let with_alias = r.identity_fingerprint();
        assert_ne!(base, with_alias, "new alias is an identity change");
        r.set_alias("fast", "b/shared-model");
        assert_ne!(
            with_alias,
            r.identity_fingerprint(),
            "alias retarget is an identity change"
        );

        // Combo members (order matters).
        let before_combo = r.identity_fingerprint();
        r.set_runtime_combo(Combo::new(
            "chain",
            vec!["b/shared-model".into(), "a/shared-model".into()],
        ));
        assert_ne!(
            before_combo,
            r.identity_fingerprint(),
            "combo member reorder is an identity change"
        );

        // Combo strategy + sticky batch (wave 52 audit):
        // same members, different selection = identity
        // change; resizing the batch alone also moves it.
        let before_strategy = r.identity_fingerprint();
        let mut rr = Combo::new(
            "chain",
            vec!["b/shared-model".into(), "a/shared-model".into()],
        );
        rr.strategy = vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 2 };
        r.set_runtime_combo(rr.clone());
        assert_ne!(
            before_strategy,
            r.identity_fingerprint(),
            "fallback -> round_robin is an identity change"
        );
        let before_sticky = r.identity_fingerprint();
        rr.strategy = vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 5 };
        r.set_runtime_combo(rr);
        assert_ne!(
            before_sticky,
            r.identity_fingerprint(),
            "sticky batch resize is an identity change"
        );

        // Provider endpoint via reload.
        let before_reload = r.identity_fingerprint();
        let mut moved = provider("a", vec!["shared-model"], false);
        moved.base_url = "https://elsewhere.test/v1/chat/completions".into();
        r.reload(&cfg(
            vec![moved, provider("b", vec!["shared-model"], false)],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["a/shared-model".into(), "b/shared-model".into()],
                ..Default::default()
            }],
        ));
        assert_ne!(
            before_reload,
            r.identity_fingerprint(),
            "provider base_url change is an identity change"
        );
    }

    #[test]
    fn identity_fingerprint_tracks_routing_metadata() {
        // Wave 51 audit: stated metadata now decides who may
        // answer — price (sort:price / max_price), data
        // policy (deny/zdr gates), capability/context/effort
        // (require_parameters + demotions), free/billing
        // (budget gate). A catalog/discovery sync changing
        // only metadata must move the fingerprint so the
        // prompt cache purges, exactly as a persisted-rate
        // change does (wave 50 audit). Before the fix the
        // fingerprint excluded all metadata and a cached
        // answer replayed under the new declaration.
        let fingerprint = |mutate: &dyn Fn(&mut ProviderConfig)| {
            let mut p = provider("a", vec!["m"], false);
            mutate(&mut p);
            Registry::from_config(&cfg(vec![p], vec![])).identity_fingerprint()
        };
        let base = fingerprint(&|_| {});
        assert_ne!(
            base,
            fingerprint(&|p| {
                p.models[0].price_micros = Some(vibe_router_core::PriceMicros {
                    prompt: 1_000_000,
                    completion: 2_000_000,
                });
            }),
            "stated price is routing identity"
        );
        assert_ne!(
            base,
            fingerprint(&|p| {
                p.data_policy = Some(vibe_router_core::DataPolicy {
                    training: Some(true),
                    ..Default::default()
                });
            }),
            "declared data policy is routing identity"
        );
        assert_ne!(
            base,
            fingerprint(&|p| p.models[0].supports_tools = Some(false)),
            "stated capability is routing identity"
        );
        assert_ne!(
            base,
            fingerprint(&|p| p.models[0].context = Some(4096)),
            "stated context is routing identity"
        );
        assert_ne!(
            base,
            fingerprint(&|p| p.models[0].free = Some(true)),
            "stated free state is routing identity"
        );
        // Provenance/display text does not route: renaming
        // the model must not purge the cache.
        assert_eq!(
            base,
            fingerprint(&|p| p.models[0].name = Some("Pretty Name".into())),
            "display name is not routing identity"
        );
    }

    #[test]
    fn identity_fingerprint_delimiters_cannot_collide() {
        // The fingerprint gates the prompt-cache purge. Joining
        // combo members with "," makes ["a,b", "c"] and
        // ["a", "b,c"] fingerprint identically, so swapping one
        // routing identity for the other would keep serving
        // answers cached under the old members.
        let combo = |models: Vec<&str>| {
            Registry::from_config(&cfg(
                vec![],
                vec![ComboConfig {
                    name: "chain".into(),
                    description: None,
                    models: models.into_iter().map(str::to_string).collect(),
                    ..Default::default()
                }],
            ))
            .identity_fingerprint()
        };
        assert_ne!(combo(vec!["a,b", "c"]), combo(vec!["a", "b,c"]));
        // Same for the space/newline-joined provider and alias
        // lines: an alias target containing a newline plus a
        // forged second line must not equal two real aliases.
        let one = Registry::from_config(&cfg(vec![], vec![]));
        one.set_alias("x", "a/m\nalias y b/m");
        let two = Registry::from_config(&cfg(vec![], vec![]));
        two.set_alias("x", "a/m");
        two.set_alias("y", "b/m");
        assert_ne!(one.identity_fingerprint(), two.identity_fingerprint());
    }

    #[test]
    fn disabled_provider_id_is_hidden_until_reenabled() {
        // Disabled-id memory at the registry choke point: whatever
        // path re-registers the id, it does not serve while
        // disabled; a file provider of the same id still does.
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        r.set_provider_disabled("dyn", true);
        let mut dyn_cfg = provider("dyn", vec!["m"], false);
        dyn_cfg.auth.secret = String::new();
        r.set_runtime_provider(build_provider(&dyn_cfg));
        assert!(
            r.provider("dyn").is_none(),
            "disabled id must not serve from a runtime registration"
        );
        r.set_provider_disabled("dyn", false);
        assert!(
            r.provider("dyn").is_some(),
            "clearing the disable reveals the registration"
        );

        // File provider wins over a remembered runtime disable.
        r.set_provider_disabled("a", true);
        assert!(
            r.provider("a").is_some(),
            "file declaration serves regardless of runtime disable"
        );
    }

    #[test]
    fn list_includes_models_and_combos() {
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["x", "y"], false)],
            vec![ComboConfig {
                name: "c1".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        let ids: Vec<_> = r.list().into_iter().map(|m| m.id).collect();
        assert_eq!(
            ids,
            vec![
                "a/x",
                "a/y",
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered",
                "c1"
            ],
            "concrete models, the five generated auto models, and the authored combo"
        );
    }

    #[test]
    fn list_synthesizes_operator_authored_passthrough_members_wave82() {
        // Wave 82 batch C: resolve() accepts provider/anything
        // on a passthrough (or model-list-less) provider, but
        // list() emitted only declared + combos + aliases, so
        // an operator-authored combo member / alias target on
        // such a provider was invisible to /v1/models and to
        // assignment ranking while chat served it. Synthesize
        // unknown-metadata entries for exactly those concrete
        // members: provider policy/subscription ride, every
        // model-level field stays unknown, duplicates collapse.
        let mut gw = provider("gw", vec!["declared"], true);
        gw.data_policy = Some(vibe_router_core::DataPolicy {
            training: Some(false),
            ..Default::default()
        });
        gw.billing = Some(ProviderBilling::Subscription);
        let r = Registry::from_config(&cfg(
            vec![gw],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec![
                    "gw/member-only".into(),
                    "gw/declared".into(),
                    "gw/member-only".into(),
                ],
                ..Default::default()
            }],
        ));
        r.set_alias("shortcut", "gw/alias-only");
        r.set_alias("member-alias", "gw/member-only");
        let list = r.list();
        for id in ["gw/member-only", "gw/alias-only"] {
            let entries: Vec<_> = list.iter().filter(|m| m.id == id).collect();
            assert_eq!(entries.len(), 1, "{id} exactly once: {list:?}");
            let entry = entries[0];
            assert_eq!(entry.owned_by, "gw");
            assert!(entry.subscription, "{id} carries subscription");
            assert_eq!(
                entry.data_policy.as_ref().and_then(|p| p.training),
                Some(false),
                "{id} carries provider data policy"
            );
            assert_eq!(entry.name, None);
            assert_eq!(entry.context_length, None);
            assert_eq!(entry.max_output, None);
            assert_eq!(entry.supports_tools, None);
            assert_eq!(entry.supports_vision, None);
            assert_eq!(entry.free, None);
            assert_eq!(entry.price_micros, None);
            assert_eq!(entry.tier, None);
            assert_eq!(entry.quality_score_milli, None);
            assert!(entry.capabilities.is_empty());
        }
        // A member/alias target that does not resolve Single
        // (undeclared on a non-passthrough provider with a
        // declared list) is not advertised.
        let closed = Registry::from_config(&cfg(
            vec![provider("closed", vec!["declared"], false)],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["closed/ghost".into()],
                ..Default::default()
            }],
        ));
        closed.set_alias("ghost-alias", "closed/ghost");
        assert!(
            closed.list().iter().all(|m| m.id != "closed/ghost"),
            "unresolvable member stays unlisted"
        );
    }

    #[test]
    fn runtime_combo_resolves_without_being_in_the_file() {
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x", "y"], false)], vec![]));
        assert!(r.resolve("ui-chain").is_err(), "not authored yet");
        r.set_runtime_combo(Combo::new("ui-chain", vec!["a/y".into(), "a/x".into()]));
        let res = r.resolve("ui-chain").unwrap();
        let models: Vec<_> = match res {
            Resolution::Chain(cs) => cs.iter().map(|c| c.model.clone()).collect(),
            Resolution::Single(c) => vec![c.model],
        };
        assert_eq!(models, vec!["a/y", "a/x"]);
        assert_eq!(r.combo("ui-chain").unwrap().models.len(), 2);
    }

    #[test]
    fn runtime_combo_overrides_file_combo_by_name() {
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["x", "y"], false)],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        assert_eq!(r.combo("chain").unwrap().models, vec!["a/x"]);
        assert!(r.is_file_combo("chain"));

        r.set_runtime_combo(Combo::new("chain", vec!["a/y".into(), "a/x".into()]));
        assert_eq!(r.combo("chain").unwrap().models, vec!["a/y", "a/x"]);
        assert_eq!(r.runtime_combo_names(), vec!["chain".to_string()]);
    }

    #[test]
    fn deleting_a_runtime_combo_falls_back_to_the_file_version() {
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["x", "y"], false)],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        r.set_runtime_combo(Combo::new("chain", vec!["a/y".into()]));
        assert_eq!(r.combo("chain").unwrap().models, vec!["a/y"]);

        r.remove_runtime_combo("chain");
        assert_eq!(
            r.combo("chain").unwrap().models,
            vec!["a/x"],
            "the file combo must reappear, not vanish"
        );
        assert!(r.runtime_combo_names().is_empty());
    }

    #[test]
    fn deleting_an_unshadowed_runtime_combo_removes_it_entirely() {
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        r.set_runtime_combo(Combo::new("temp", vec!["a/x".into()]));
        assert!(r.resolve("temp").is_ok());
        r.remove_runtime_combo("temp");
        assert!(r.resolve("temp").is_err());
        assert!(r.combo("temp").is_none());
    }

    #[test]
    fn runtime_combos_survive_a_config_reload() {
        // The reload path is what the file watcher drives; losing UI-authored
        // chains there would make the editor feel broken.
        let mut c = cfg(vec![provider("a", vec!["x"], false)], vec![]);
        let r = Registry::from_config(&c);
        r.set_runtime_combo(Combo::new("ui", vec!["a/x".into()]));

        // Config file changes: providers replaced, runtime kept.
        c.providers = vec![provider("b", vec!["z"], false)];
        c.combos = vec![];
        c.router.providers = c.providers.clone();
        r.reload(&c);

        assert!(r.resolve("ui").is_ok(), "runtime combo must survive reload");
        assert_eq!(r.combo("ui").unwrap().models, vec!["a/x"]);
        assert!(r.provider("a").is_none(), "file providers were replaced");
        assert!(r.provider("b").is_some());
    }

    #[test]
    fn reload_replaces_file_combos_that_runtime_does_not_shadow() {
        let mut c = cfg(
            vec![provider("a", vec!["x"], false)],
            vec![ComboConfig {
                name: "file-chain".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        );
        let r = Registry::from_config(&c);
        assert!(r.resolve("file-chain").is_ok());
        c.router.combos = vec![];
        c.combos = vec![];
        r.reload(&c);
        assert!(
            r.resolve("file-chain").is_err(),
            "a deleted file combo must disappear from resolution"
        );
    }

    #[test]
    fn virtual_model_alias_resolution() {
        let r = Registry::from_config(&cfg(
            vec![provider("openai", vec!["gpt-4o-mini"], false)],
            vec![ComboConfig {
                name: "smart-chain".into(),
                description: None,
                models: vec!["openai/gpt-4o-mini".into()],
                ..Default::default()
            }],
        ));

        // Alias to direct model
        r.set_alias("fast", "openai/gpt-4o-mini");
        let res = r.resolve("fast").unwrap();
        match res {
            Resolution::Single(c) => assert_eq!(c.model, "openai/gpt-4o-mini"),
            _ => panic!("expected Single"),
        }

        // Alias to combo
        r.set_alias("smart", "smart-chain");
        let res2 = r.resolve("smart").unwrap();
        match res2 {
            Resolution::Chain(cs) => {
                assert_eq!(cs.len(), 1);
                assert_eq!(cs[0].model, "openai/gpt-4o-mini");
            }
            _ => panic!("expected Chain"),
        }

        // Alias chaining (alias -> alias -> target)
        r.set_alias("flagship", "smart");
        let res3 = r.resolve("flagship").unwrap();
        match res3 {
            Resolution::Chain(cs) => assert_eq!(cs[0].model, "openai/gpt-4o-mini"),
            _ => panic!("expected Chain"),
        }

        // Models list includes aliases
        let list = r.list();
        assert!(list.iter().any(|m| m.id == "fast" && m.owned_by == "alias"));
        assert!(list
            .iter()
            .any(|m| m.id == "smart" && m.owned_by == "alias"));
        assert!(list
            .iter()
            .any(|m| m.id == "flagship" && m.owned_by == "alias"));
    }

    #[test]
    fn list_carries_effort_levels_and_combo_members() {
        let mut p = provider("openai", vec!["gpt-x"], false);
        p.models[0].effort_levels = Some(vec!["low".into(), "high".into()]);
        let r = Registry::from_config(&cfg(
            vec![p],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["openai/gpt-x".into()],
                ..Default::default()
            }],
        ));
        let list = r.list();
        let model = list.iter().find(|m| m.id == "openai/gpt-x").unwrap();
        assert_eq!(
            model.effort_levels,
            Some(vec!["low".to_string(), "high".to_string()])
        );
        assert_eq!(model.models, None);
        let combo = list.iter().find(|m| m.id == "chain").unwrap();
        assert_eq!(combo.models, Some(vec!["openai/gpt-x".to_string()]));
        assert_eq!(combo.effort_levels, None);
    }

    #[test]
    fn list_advertises_metadata_and_combo_guarantees() {
        let mut a = provider("a", vec!["big"], false);
        a.models[0].context = Some(200_000);
        a.models[0].max_output = Some(16_384);
        a.models[0].supports_tools = Some(true);
        a.models[0].free = Some(true);
        a.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 0,
            completion: 0,
        });
        let mut b = provider("b", vec!["small:free"], false);
        b.models[0].context = Some(64_000);
        b.models[0].max_output = Some(4_096);
        b.models[0].supports_tools = Some(false);
        // No free/price statement: the `:free` suffix must not become one.
        let r = Registry::from_config(&cfg(
            vec![a, b],
            vec![
                ComboConfig {
                    name: "both".into(),
                    description: None,
                    models: vec!["a/big".into(), "b/small:free".into()],
                    ..Default::default()
                },
                ComboConfig {
                    name: "only-a".into(),
                    description: None,
                    models: vec!["a/big".into()],
                    ..Default::default()
                },
            ],
        ));
        let list = r.list();
        let big = list.iter().find(|m| m.id == "a/big").unwrap();
        assert_eq!(big.context_length, Some(200_000));
        assert_eq!(big.max_output, Some(16_384));
        assert_eq!(big.supports_tools, Some(true));
        assert_eq!(big.free, Some(true));
        assert_eq!(
            big.price_micros,
            Some(vibe_router_core::PriceMicros {
                prompt: 0,
                completion: 0
            })
        );
        let small = list.iter().find(|m| m.id == "b/small:free").unwrap();
        assert_eq!(small.free, None);
        assert_eq!(small.price_micros, None);

        let both = list.iter().find(|m| m.id == "both").unwrap();
        assert_eq!(both.context_length, Some(64_000), "combo guarantees min");
        assert_eq!(both.max_output, Some(4_096));
        assert_eq!(both.supports_tools, Some(false));
        assert_eq!(both.free, None, "one unknown member: not known-free");
        assert_eq!(both.price_micros, None, "differing/unknown prices");

        let only_a = list.iter().find(|m| m.id == "only-a").unwrap();
        assert_eq!(only_a.context_length, Some(200_000));
        assert_eq!(only_a.supports_tools, Some(true));
        assert_eq!(only_a.free, Some(true));
        assert_eq!(
            only_a.price_micros,
            Some(vibe_router_core::PriceMicros {
                prompt: 0,
                completion: 0
            })
        );
    }

    #[test]
    fn auto_combos_group_same_model_and_advertise() {
        let mut or = provider("openrouter", vec!["deepseek/deepseek-chat:free"], false);
        or.models[0].free = Some(true);
        or.models[0].tier = Some("strong".into());
        or.models[0].quality_score = Some(0.9);
        or.models[0].quality_source = Some("benchmark:test".into());
        let mut ds = provider("deepseek", vec!["deepseek-chat"], false);
        ds.models[0].tier = Some("strong".into());
        ds.models[0].quality_score = Some(0.85);
        let r = Registry::from_config(&cfg(vec![or, ds], vec![]));

        assert_eq!(
            r.auto_combo_names(),
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered",
                "deepseek-chat"
            ]
        );
        let combo = r.combo("deepseek-chat").expect("auto-combo resolves");
        assert_eq!(
            combo.models,
            vec![
                "openrouter/deepseek/deepseek-chat:free",
                "deepseek/deepseek-chat"
            ],
            "known-free member first"
        );
        assert!(r.resolve("deepseek-chat").is_ok());

        let list = r.list();
        let entry = list.iter().find(|m| m.id == "deepseek-chat").unwrap();
        assert_eq!(entry.owned_by, "combo");
        assert_eq!(
            entry.models.as_deref(),
            Some(combo.models.as_slice()),
            "members advertised like any combo"
        );
        assert_eq!(entry.tier, Some(vibe_router_core::QualityTier::Strong));
        assert_eq!(entry.quality_score_milli, Some(850), "weakest member");
        assert_eq!(entry.free, None, "one member not known-free");
        let concrete = list
            .iter()
            .find(|m| m.id == "openrouter/deepseek/deepseek-chat:free")
            .unwrap();
        assert_eq!(concrete.tier, Some(vibe_router_core::QualityTier::Strong));
        assert_eq!(concrete.quality_score_milli, Some(900));
        assert_eq!(concrete.quality_source.as_deref(), Some("benchmark:test"));
    }

    #[test]
    fn auto_combo_never_shadows_config_combo_or_alias() {
        let providers = vec![
            provider("openrouter", vec!["deepseek/deepseek-chat"], false),
            provider("deepseek", vec!["deepseek-chat"], false),
        ];
        // Config combo owns the name.
        let r = Registry::from_config(&cfg(
            providers.clone(),
            vec![ComboConfig {
                name: "deepseek-chat".into(),
                description: None,
                models: vec!["deepseek/deepseek-chat".into()],
                ..Default::default()
            }],
        ));
        assert_eq!(
            r.auto_combo_names(),
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered"
            ]
        );
        assert_eq!(
            r.combo("deepseek-chat").unwrap().models,
            vec!["deepseek/deepseek-chat"],
            "config combo untouched"
        );
        // Alias owns the name.
        let r = Registry::from_config(&cfg(providers, vec![]));
        assert!(r.auto_combo_names().contains(&"deepseek-chat".to_string()));
        r.set_alias("deepseek-chat", "deepseek/deepseek-chat");
        assert_eq!(
            r.auto_combo_names(),
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered"
            ],
            "alias reservation regenerates the same-model auto-combo away"
        );
    }

    #[test]
    fn auto_combos_opt_out_switch() {
        let mut c = cfg(
            vec![
                provider("openrouter", vec!["deepseek/deepseek-chat"], false),
                provider("deepseek", vec!["deepseek-chat"], false),
            ],
            vec![],
        );
        c.server.auto_combos = false;
        let r = Registry::from_config(&c);
        assert!(r.auto_combo_names().is_empty());
        assert!(r.resolve("deepseek-chat").is_err(), "no generated combo");
        for name in vibe_router_core::AUTO_MODELS {
            assert!(r.resolve(name).is_err(), "auto_combos=false: no {name}");
            assert!(r.combo(name).is_none(), "auto_combos=false: no {name}");
        }
        assert!(
            r.resolve("deepseek/deepseek-chat").is_ok(),
            "concrete models unaffected"
        );
    }

    #[test]
    fn auto_free_only_filters_generated_chains_not_direct_models() {
        // Wave 35: `server.auto_free_only` reaches generation
        // through the registry; direct addressing is untouched.
        let mut free_side = provider("freeco", vec!["deepseek-chat"], false);
        free_side.models[0].free = Some(true);
        let mut paid_side = provider("paidco", vec!["deepseek-chat"], false);
        paid_side.models[0].free = Some(false);
        let mut c = cfg(vec![free_side, paid_side], vec![]);
        c.server.auto_free_only = true;
        let r = Registry::from_config(&c);
        for name in vibe_router_core::AUTO_MODELS {
            let combo = r.combo(name).unwrap_or_else(|| panic!("{name} generated"));
            assert_eq!(
                combo.models,
                vec!["freeco/deepseek-chat"],
                "{name} carries only the known-free member"
            );
        }
        assert!(
            r.combo("deepseek-chat").is_none(),
            "same-model group left with one eligible provider is omitted"
        );
        assert!(
            r.resolve("paidco/deepseek-chat").is_ok(),
            "the paid model stays directly addressable"
        );
    }

    #[test]
    fn generated_free_only_chains_carry_require_unmetered_wave92() {
        // Wave 92 batch A: candidates from generated
        // free-only chains carry the execution-time
        // unmetered revalidation flag; operator combos and
        // direct models never do.
        let mut free_side = provider("freeco", vec!["deepseek-chat"], false);
        free_side.models[0].free = Some(true);
        let mut paid_side = provider("paidco", vec!["deepseek-chat"], false);
        paid_side.models[0].free = Some(false);
        let operator = ComboConfig {
            name: "mine".into(),
            description: None,
            models: vec!["freeco/deepseek-chat".into()],
            ..Default::default()
        };
        let mut c = cfg(vec![free_side.clone(), paid_side.clone()], vec![operator]);
        c.server.auto_free_only = true;
        let r = Registry::from_config(&c);
        match r.resolve("auto").unwrap() {
            Resolution::Chain(cands) => {
                assert!(!cands.is_empty());
                assert!(
                    cands.iter().all(|cand| cand.require_unmetered),
                    "generated free-only chain carries the flag: {cands:?}"
                );
            }
            other => panic!("auto resolves chain, got {other:?}"),
        }
        match r.resolve("mine").unwrap() {
            Resolution::Chain(cands) => assert!(
                cands.iter().all(|cand| !cand.require_unmetered),
                "operator combo untouched: {cands:?}"
            ),
            other => panic!("operator combo resolves chain, got {other:?}"),
        }
        match r.resolve("freeco/deepseek-chat").unwrap() {
            Resolution::Single(cand) => assert!(!cand.require_unmetered, "direct untouched"),
            other => panic!("direct resolves single, got {other:?}"),
        }
        // Catalog-owned daily-free under free-only carries
        // it; an operator overwrite of the same name does
        // not.
        let daily = Combo::new("daily-free", vec!["freeco/deepseek-chat".into()]);
        r.set_runtime_combo(daily.clone());
        r.note_catalog_daily_free(Some(daily));
        match r.resolve("daily-free").unwrap() {
            Resolution::Chain(cands) => assert!(
                cands.iter().all(|cand| cand.require_unmetered),
                "catalog daily-free under free-only carries the flag: {cands:?}"
            ),
            other => panic!("daily-free resolves chain, got {other:?}"),
        }
        r.set_runtime_combo(Combo::new(
            "daily-free",
            vec!["freeco/deepseek-chat".into(), "paidco/deepseek-chat".into()],
        ));
        match r.resolve("daily-free").unwrap() {
            Resolution::Chain(cands) => assert!(
                cands.iter().all(|cand| !cand.require_unmetered),
                "operator daily-free overwrite untouched: {cands:?}"
            ),
            other => panic!("daily-free resolves chain, got {other:?}"),
        }
        // Without free-only, generated chains carry no
        // flag: daily-free deliberately admits
        // unknown-price members on the collection claim,
        // and auto chains are not free-restricted.
        let c = cfg(vec![free_side, paid_side], vec![]);
        let r = Registry::from_config(&c);
        match r.resolve("auto").unwrap() {
            Resolution::Chain(cands) => assert!(
                cands.iter().all(|cand| !cand.require_unmetered),
                "no free-only, no flag: {cands:?}"
            ),
            other => panic!("auto resolves chain, got {other:?}"),
        }
        let daily = Combo::new("daily-free", vec!["freeco/deepseek-chat".into()]);
        r.set_runtime_combo(daily.clone());
        r.note_catalog_daily_free(Some(daily));
        match r.resolve("daily-free").unwrap() {
            Resolution::Chain(cands) => assert!(
                cands.iter().all(|cand| !cand.require_unmetered),
                "daily-free without free-only carries no flag: {cands:?}"
            ),
            other => panic!("daily-free resolves chain, got {other:?}"),
        }
    }

    #[test]
    fn data_policy_requirement_filters_auto_and_rides_candidates() {
        // Wave 39 batch B: the operator requirement reaches
        // generation through the registry (unknown excluded
        // from auto chains), candidates carry their provider's
        // declaration (passthrough included), and list()
        // advertises concrete + combo-guarantee policies.
        let mut declared = provider("zdrco", vec!["deepseek-chat"], false);
        declared.data_policy = Some(vibe_router_core::DataPolicy {
            training: Some(false),
            retention: Some(vibe_router_core::Retention::Zero),
            regions: Some(vec!["eu".into()]),
            ..Default::default()
        });
        let unknown = provider("mystery", vec!["deepseek-chat"], false);
        let mut gateway = provider("gw", vec![], true);
        gateway.data_policy = declared.data_policy.clone();
        let mut c = cfg(vec![declared, unknown, gateway], vec![]);
        c.strategy.data_policy = Some(vibe_router_core::DataPolicyRequirement {
            require_no_training: true,
            ..Default::default()
        });
        let r = Registry::from_config(&c);
        for name in vibe_router_core::AUTO_MODELS {
            let combo = r.combo(name).unwrap_or_else(|| panic!("{name} generated"));
            assert_eq!(
                combo.models,
                vec!["zdrco/deepseek-chat"],
                "{name} carries only the declared member"
            );
        }
        // Direct resolution still resolves (the driver gate
        // decides), carrying the provider declaration.
        match r.resolve("mystery/deepseek-chat").unwrap() {
            Resolution::Single(cand) => assert!(cand.data_policy.is_none()),
            other => panic!("direct resolves single, got {other:?}"),
        }
        match r.resolve("gw/anything").unwrap() {
            Resolution::Single(cand) => {
                assert_eq!(
                    cand.data_policy.as_deref().and_then(|p| p.training),
                    Some(false),
                    "passthrough carries the endpoint policy"
                );
            }
            other => panic!("passthrough resolves single, got {other:?}"),
        }
        // list(): concrete policy verbatim, auto combo guarantee.
        let list = r.list();
        let concrete = list.iter().find(|m| m.id == "zdrco/deepseek-chat").unwrap();
        assert_eq!(
            concrete.data_policy.as_deref().and_then(|p| p.retention),
            Some(vibe_router_core::Retention::Zero)
        );
        let unknown_entry = list
            .iter()
            .find(|m| m.id == "mystery/deepseek-chat")
            .unwrap();
        assert!(unknown_entry.data_policy.is_none());
        let auto = list.iter().find(|m| m.id == "auto").unwrap();
        assert_eq!(
            auto.data_policy.as_deref().and_then(|p| p.training),
            Some(false),
            "combo guarantee: every member states no-train"
        );
    }

    #[test]
    fn price_ceiling_filters_auto_and_rides_candidates() {
        // Wave 40 batch B: the operator ceiling reaches
        // generation through the registry (over-ceiling and
        // unknown-price excluded from auto chains,
        // subscription kept), and candidates carry stated
        // price + subscription for the driver gate (direct
        // and passthrough alike).
        let mut cheap = provider("cheapco", vec!["deepseek-chat"], false);
        cheap.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 1_000_000,
            completion: 2_000_000,
        });
        let mut pricey = provider("priceyco", vec!["deepseek-chat"], false);
        pricey.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 50_000_000,
            completion: 50_000_000,
        });
        let unknown = provider("mystery", vec!["deepseek-chat"], false);
        let mut sub = provider("subco", vec!["deepseek-chat"], false);
        sub.billing = Some(ProviderBilling::Subscription);
        sub.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 99_000_000,
            completion: 99_000_000,
        });
        let mut c = cfg(vec![cheap, pricey, unknown, sub], vec![]);
        c.strategy.max_price_input_per_mtok = Some(1.5);
        c.strategy.max_price_output_per_mtok = Some(6.0);
        let r = Registry::from_config(&c);
        for name in vibe_router_core::AUTO_MODELS {
            let combo = r.combo(name).unwrap_or_else(|| panic!("{name} generated"));
            assert_eq!(combo.models.len(), 2, "{name}: {:?}", combo.models);
            assert!(
                combo
                    .models
                    .iter()
                    .all(|m| !m.starts_with("priceyco/") && !m.starts_with("mystery/")),
                "{name} carries only ceiling-eligible members: {:?}",
                combo.models
            );
        }
        // Direct resolution still resolves (the driver gate
        // decides), carrying price and subscription.
        match r.resolve("priceyco/deepseek-chat").unwrap() {
            Resolution::Single(cand) => {
                assert_eq!(cand.price_micros.map(|p| p.prompt), Some(50_000_000));
                assert!(!cand.subscription);
            }
            other => panic!("direct resolves single, got {other:?}"),
        }
        match r.resolve("subco/deepseek-chat").unwrap() {
            Resolution::Single(cand) => assert!(cand.subscription),
            other => panic!("direct resolves single, got {other:?}"),
        }
        match r.resolve("mystery/deepseek-chat").unwrap() {
            Resolution::Single(cand) => assert!(cand.price_micros.is_none()),
            other => panic!("direct resolves single, got {other:?}"),
        }
        // list(): subscription verbatim on concrete entries.
        let list = r.list();
        let sub_entry = list.iter().find(|m| m.id == "subco/deepseek-chat").unwrap();
        assert!(sub_entry.subscription);
        let cheap_entry = list
            .iter()
            .find(|m| m.id == "cheapco/deepseek-chat")
            .unwrap();
        assert!(!cheap_entry.subscription);
    }

    #[test]
    fn persisted_rate_judges_in_auto_generation_and_rides_candidates() {
        // Wave 41 audit: the ceiling judged declared price
        // alone. A persisted operator rate over the floor
        // must exclude even a cheap-declared (and a
        // subscription) member from generated chains; a
        // persisted-only price must count as known and
        // admit an otherwise unknown-priced member; and
        // candidates carry the rate for the driver gate.
        let mut cheap = provider("cheapco", vec!["model-a"], false);
        cheap.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 100_000,
            completion: 100_000,
        });
        let unknown = provider("mystery", vec!["model-b"], false);
        let mut sub = provider("subco", vec!["model-c"], false);
        sub.billing = Some(ProviderBilling::Subscription);
        let mut c = cfg(vec![cheap, unknown, sub], vec![]);
        c.strategy.max_price_input_per_mtok = Some(1.5);
        c.strategy.max_price_output_per_mtok = Some(6.0);
        let r = Registry::from_config(&c);
        // Before any persisted snapshot: cheap + subscription
        // generate, unknown is excluded.
        let auto = r.combo("auto").expect("auto generated");
        assert_eq!(auto.models.len(), 2, "{:?}", auto.models);
        let rate = |prompt: u64, completion: u64| vibe_router_core::PersistedRate {
            prompt_micros: prompt,
            completion_micros: completion,
            cache_read_micros: None,
            cache_creation_micros: None,
            ..Default::default()
        };
        r.set_persisted_rates(HashMap::from([
            // Cheap declaration, expensive persisted rate.
            ("cheapco/model-a".to_string(), rate(2_000_000, 0)),
            // No declaration; persisted-only known price,
            // under the floor even at 1.25x cache-creation.
            ("model-b".to_string(), rate(1_000_000, 2_000_000)),
            // Subscription, but a nonzero persisted rate
            // over the floor meter-bills it.
            ("subco/model-c".to_string(), rate(0, 9_000_000)),
        ]));
        let auto = r.combo("auto").expect("auto regenerated");
        assert_eq!(
            auto.models,
            vec!["mystery/model-b".to_string()],
            "only the persisted-known under-floor member remains"
        );
        // Candidates carry the persisted rate (bare-key
        // lookup included) for the driver gate.
        match r.resolve("mystery/model-b").unwrap() {
            Resolution::Single(cand) => {
                assert!(cand.price_micros.is_none());
                assert_eq!(
                    cand.persisted_rate().map(|rate| rate.prompt_micros),
                    Some(1_000_000)
                );
            }
            other => panic!("direct resolves single, got {other:?}"),
        }
        // Clearing the snapshot restores declared-only
        // judging.
        r.set_persisted_rates(HashMap::new());
        let auto = r.combo("auto").expect("auto regenerated");
        assert_eq!(auto.models.len(), 2, "{:?}", auto.models);
    }

    #[test]
    fn auto_models_resolve_and_advertise() {
        let mut free_side = provider("orx", vec!["model-a"], false);
        free_side.models[0].free = Some(true);
        let paid_side = provider("vendor", vec!["model-b"], false);
        // Passthrough provider with no declared models contributes
        // no member: there is no concrete id to name.
        let gateway = provider("gw", vec![], true);
        let r = Registry::from_config(&cfg(vec![free_side, paid_side, gateway], vec![]));
        for name in vibe_router_core::AUTO_MODELS {
            let combo = r.combo(name).unwrap_or_else(|| panic!("{name} generated"));
            assert_eq!(combo.models.len(), 2, "{name} members: {:?}", combo.models);
            assert!(
                combo.models.iter().all(|m| !m.starts_with("gw/")),
                "{name} has no passthrough member"
            );
            match r.resolve(name).unwrap() {
                Resolution::Chain(cands) => {
                    assert_eq!(cands.len(), 2);
                    assert_eq!(cands[0].combo.as_deref(), Some(name));
                }
                other => panic!("{name} resolves to a chain, got {other:?}"),
            }
            let entry = r
                .list()
                .into_iter()
                .find(|m| m.id == name)
                .unwrap_or_else(|| panic!("{name} advertised in list()"));
            assert_eq!(entry.owned_by, "combo");
            assert_eq!(entry.models.as_deref(), Some(combo.models.as_slice()));
        }
        // `auto` is free-first.
        assert_eq!(r.combo("auto").unwrap().models[0], "orx/model-a");
        // No declared models anywhere: the five are omitted.
        let empty = Registry::from_config(&cfg(vec![provider("gw", vec![], true)], vec![]));
        assert!(empty.auto_combo_names().is_empty());
        for name in vibe_router_core::AUTO_MODELS {
            assert!(
                empty.resolve(name).is_err(),
                "no declared models: no {name}"
            );
        }
    }

    #[test]
    fn auto_tiered_ranks_subscription_provider_first() {
        // Billing plumbs config -> ConfigProvider -> AutoMember:
        // the subscription provider's model heads auto/tiered
        // even with a high stated price; priced next; free last.
        // Without the declaration the same provider ranks priced.
        let mut sub = provider("subco", vec!["big"], false);
        sub.billing = Some(ProviderBilling::Subscription);
        sub.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 5_000_000,
            completion: 5_000_000,
        });
        let mut priced = provider("metered", vec!["mid"], false);
        priced.models[0].price_micros = Some(vibe_router_core::PriceMicros {
            prompt: 100,
            completion: 100,
        });
        let mut free = provider("freeco", vec!["small"], false);
        free.models[0].free = Some(true);

        assert_eq!(
            build_provider(&sub).billing,
            Some(ProviderBilling::Subscription),
            "build_provider carries the declaration"
        );
        let r = Registry::from_config(&cfg(
            vec![free.clone(), priced.clone(), sub.clone()],
            vec![],
        ));
        assert_eq!(
            r.combo("auto/tiered").unwrap().models,
            vec!["subco/big", "metered/mid", "freeco/small"]
        );
        // auto/cheap is unaffected by billing: free first, then
        // price (the subscription model is the priciest there).
        assert_eq!(
            r.combo("auto/cheap").unwrap().models,
            vec!["freeco/small", "metered/mid", "subco/big"]
        );

        // Undeclared: subco ranks by its stated price, last of
        // the priced class, ahead of free.
        sub.billing = None;
        let r = Registry::from_config(&cfg(vec![free, priced, sub], vec![]));
        assert_eq!(
            r.combo("auto/tiered").unwrap().models,
            vec!["metered/mid", "subco/big", "freeco/small"]
        );
    }

    #[test]
    fn auto_models_yield_to_existing_owners() {
        let providers = || {
            vec![
                provider("a", vec!["x"], false),
                provider("b", vec!["y"], false),
            ]
        };
        // Pre-existing runtime combo named `auto` (stored data from
        // before the reservation): generation yields, the stored
        // combo serves, and updating it stays allowed.
        let r = Registry::from_config(&cfg(providers(), vec![]));
        r.set_runtime_combo(Combo::new("auto", vec!["b/y".into()]));
        assert_eq!(r.combo("auto").unwrap().models, vec!["b/y"]);
        assert!(
            !r.auto_combo_names().contains(&"auto".to_string()),
            "generated auto yielded to the runtime combo"
        );
        assert!(
            r.auto_combo_names().contains(&"auto/fast".to_string()),
            "slash variants still generate"
        );
        assert!(
            r.validate_combo_members("auto", &["a/x".into()]).is_ok(),
            "updating the existing owner stays allowed"
        );
        // Deleting the owner reveals the generated model again.
        r.remove_runtime_combo("auto");
        assert_eq!(r.combo("auto").unwrap().models.len(), 2);

        // Pre-existing alias named `auto`: same yield, retargeting
        // stays allowed.
        let r = Registry::from_config(&cfg(providers(), vec![]));
        r.set_alias("auto", "b/y");
        assert!(!r.auto_combo_names().contains(&"auto".to_string()));
        assert!(r.auto_combo_names().contains(&"auto/coding".to_string()));
        assert!(
            r.validate_alias("auto", "a/x").is_ok(),
            "retargeting the existing alias stays allowed"
        );
        match r.resolve("auto").unwrap() {
            Resolution::Single(cand) => assert_eq!(cand.model, "b/y"),
            other => panic!("alias auto resolves to its target, got {other:?}"),
        }

        // Pre-existing provider named `auto` (runtime/stored data;
        // config now rejects the id): all five yield so its own
        // `coding` model stays addressable.
        let r = Registry::from_config(&cfg(
            vec![
                provider("auto", vec!["coding", "fast"], false),
                provider("b", vec!["y"], false),
            ],
            vec![],
        ));
        assert!(
            r.auto_combo_names()
                .iter()
                .all(|n| !vibe_router_core::is_auto_model(n)),
            "provider `auto` suppresses all five: {:?}",
            r.auto_combo_names()
        );
        match r.resolve("auto/coding").unwrap() {
            Resolution::Single(cand) => assert_eq!(cand.model, "auto/coding"),
            other => panic!("provider auto's model resolves directly, got {other:?}"),
        }
    }

    #[test]
    fn auto_names_reserved_at_write_boundaries() {
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["x"], false),
                provider("b", vec!["y"], false),
            ],
            vec![],
        ));
        // New combo named `auto` / a slash variant: rejected even
        // though the generated combo currently owns the name.
        for name in vibe_router_core::AUTO_MODELS {
            let err = r.validate_combo_members(name, &["a/x".into()]).unwrap_err();
            assert!(err.contains("reserved"), "{name}: {err}");
        }
        // Combo members naming any of the five: rejected.
        for member in vibe_router_core::AUTO_MODELS {
            let err = r
                .validate_combo_members("mine", &[member.to_string()])
                .unwrap_err();
            assert!(err.contains("auto model"), "{member}: {err}");
        }
        // New alias named `auto` / a slash variant: rejected.
        for name in vibe_router_core::AUTO_MODELS {
            let err = r.validate_alias(name, "a/x").unwrap_err();
            assert!(err.contains("reserved"), "{name}: {err}");
        }
        // An alias *to* an auto model is fine.
        assert!(r.validate_alias("smart", "auto/coding").is_ok());
        // With auto_combos off the names stay reserved.
        let mut c = cfg(vec![provider("a", vec!["x"], false)], vec![]);
        c.server.auto_combos = false;
        let r = Registry::from_config(&c);
        assert!(r.validate_alias("auto", "a/x").is_err());
        assert!(r.validate_combo_members("auto", &["a/x".into()]).is_err());
    }

    #[test]
    fn others_bucket_for_unclear_free_entries() {
        let mut or = provider("openrouter", vec!["free"], false);
        or.models[0].free = Some(true);
        let mut gw = provider("gateway", vec!["model"], false);
        gw.models[0].free = Some(true);
        let paid = provider("openai", vec!["gpt-4o"], false);
        let r = Registry::from_config(&cfg(vec![or, gw, paid], vec![]));
        assert_eq!(
            r.auto_combo_names(),
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered",
                "others"
            ]
        );
        assert_eq!(
            r.combo("others").unwrap().models,
            vec!["gateway/model", "openrouter/free"]
        );
    }

    #[test]
    fn no_tier_data_anywhere_is_null_safe() {
        // Today's catalogs/configs state no tier: everything unknown,
        // grouping and ordering still deterministic.
        let r = Registry::from_config(&cfg(
            vec![
                provider("openrouter", vec!["qwen/qwen3-32b"], false),
                provider("groq", vec!["qwen3-32b"], false),
            ],
            vec![],
        ));
        let list = r.list();
        assert!(list.iter().all(|m| m.tier.is_none()
            && m.quality_score_milli.is_none()
            && m.quality_source.is_none()));
        assert_eq!(
            r.auto_combo_names(),
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered",
                "qwen-3-32b"
            ]
        );
    }

    #[test]
    fn combo_stated_latency_uses_guarantee_semantics() {
        // Slowest member latency, weakest success rate and evidence
        // base; one unknown member makes the aggregate unknown.
        let r = Registry::from_config(&cfg(vec![], vec![]));
        let mut fast = build_provider(&provider("fast", vec!["m"], false));
        fast.models[0].stated_latency =
            vibe_router_core::StatedLatency::stated(Some(100), Some(0.99), Some(50));
        let mut slow = build_provider(&provider("slow", vec!["m"], false));
        slow.models[0].stated_latency =
            vibe_router_core::StatedLatency::stated(Some(800), Some(0.80), Some(10));
        let unknown = build_provider(&provider("unknown", vec!["m"], false));
        r.set_runtime_provider(fast);
        r.set_runtime_provider(slow);
        r.set_runtime_provider(unknown);
        r.set_runtime_combo(Combo::new(
            "known-pair",
            vec!["fast/m".into(), "slow/m".into()],
        ));
        r.set_runtime_combo(Combo::new(
            "with-unknown",
            vec!["fast/m".into(), "unknown/m".into()],
        ));

        let list = r.list();
        let pair = list.iter().find(|m| m.id == "known-pair").unwrap();
        assert_eq!(pair.stated_latency_p50_ms, Some(800), "slowest member");
        assert_eq!(pair.stated_success_rate_milli, Some(800), "weakest member");
        assert_eq!(pair.stated_samples, Some(10), "weakest evidence base");
        let with_unknown = list.iter().find(|m| m.id == "with-unknown").unwrap();
        assert_eq!(with_unknown.stated_latency_p50_ms, None);
        assert_eq!(with_unknown.stated_success_rate_milli, None);
        assert_eq!(with_unknown.stated_samples, None);
    }

    #[test]
    fn file_provider_wins_over_runtime_provider_of_same_id() {
        // Regression: a catalog-registered anonymous runtime provider
        // used to shadow a later hot-reloaded file provider with
        // credentials (and inherit its SSRF exemption).
        let r = Registry::from_config(&cfg(vec![], vec![]));
        let mut runtime_cfg = provider("groq", vec!["runtime-model"], true);
        runtime_cfg.base_url = "https://catalog.example/v1/chat/completions".into();
        r.set_runtime_provider(build_provider(&runtime_cfg));
        assert_eq!(
            r.provider("groq").unwrap().transport.base_url,
            "https://catalog.example/v1/chat/completions"
        );

        // Hot reload adds the operator's credentialed file provider.
        let mut file_cfg = provider("groq", vec!["file-model"], false);
        file_cfg.base_url = "https://api.groq.example/openai/v1/chat/completions".into();
        r.reload(&cfg(vec![file_cfg], vec![]));
        let p = r.provider("groq").expect("file provider serves");
        assert_eq!(
            p.transport.base_url, "https://api.groq.example/openai/v1/chat/completions",
            "file provider must win over the runtime registration"
        );
        assert!(r.is_file_provider("groq"));
        assert_eq!(
            r.runtime_provider_ids(),
            vec!["groq".to_string()],
            "shadowed runtime registration is kept and deletable"
        );
        assert!(r.resolve("groq/file-model").is_ok());

        // Deleting the shadowed runtime registration leaves the file
        // provider serving.
        r.remove_runtime_provider("groq");
        assert_eq!(
            r.provider("groq").unwrap().transport.base_url,
            "https://api.groq.example/openai/v1/chat/completions"
        );
        assert!(r.runtime_provider_ids().is_empty());

        // Re-register at runtime, then remove the file provider via
        // reload: the runtime registration is revealed again.
        r.set_runtime_provider(build_provider(&runtime_cfg));
        r.reload(&cfg(vec![], vec![]));
        assert_eq!(
            r.provider("groq").unwrap().transport.base_url,
            "https://catalog.example/v1/chat/completions",
            "removing the file provider reveals the runtime one"
        );
        assert!(!r.is_file_provider("groq"));
    }

    #[test]
    fn batch_of_mutations_is_one_rebuild_published_atomically() {
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        let before = r.rebuild_count();
        {
            let _batch = r.batch();
            for i in 0..10 {
                let mut p = provider(&format!("p{i}"), vec!["m"], false);
                p.base_url = format!("https://p{i}.example/v1/chat/completions");
                r.set_runtime_provider(build_provider(&p));
            }
            r.set_runtime_combo(Combo::new("batched", vec!["a/x".into()]));
            r.set_alias("batched-alias", "a/x");
            assert_eq!(
                r.rebuild_count(),
                before,
                "no rebuild while the batch is open"
            );
            assert!(
                r.provider("p0").is_none(),
                "pre-batch snapshot keeps serving during the batch"
            );
            {
                let _nested = r.batch();
                r.set_runtime_combo(Combo::new("nested", vec!["a/x".into()]));
            }
            assert_eq!(
                r.rebuild_count(),
                before,
                "dropping a nested guard does not rebuild"
            );
        }
        assert_eq!(
            r.rebuild_count(),
            before + 1,
            "the whole batch publishes in exactly one rebuild"
        );
        for i in 0..10 {
            assert!(r.provider(&format!("p{i}")).is_some());
        }
        assert!(r.combo("batched").is_some());
        assert!(r.combo("nested").is_some());
        assert!(r.resolve("batched-alias").is_ok());

        // Single mutations outside a batch still rebuild immediately.
        r.set_runtime_combo(Combo::new("single", vec!["a/x".into()]));
        assert_eq!(r.rebuild_count(), before + 2);
        assert!(r.combo("single").is_some());
    }

    #[test]
    fn reload_preserves_pool_across_cosmetic_identity_wave95() {
        // Wave 95 batch A: pool identity compared the
        // base URL and auth header name byte-for-byte, so
        // a cosmetic reload edit (trailing slash,
        // scheme/host case, an explicit default port, an
        // auth header-name case change) rebuilt a fresh
        // pool and forgot auth retirements/cooldowns for
        // the same endpoint presenting the same keys. A
        // real change still gets a fresh pool.
        let mut p = provider("a", vec!["x"], false);
        p.base_url = "https://api.example.test/v1/chat/completions".into();
        p.auth.scheme = vibe_router_config::AuthScheme::Custom {
            header_name: "x-api-key".into(),
        };
        p.auth.secret = "sk-a-key-1".into();
        p.api_keys = vec!["sk-a-key-2".into()];
        let r = Registry::from_config(&cfg(vec![p.clone()], vec![]));
        let pool = r.provider("a").unwrap().key_pool.clone();
        pool.mark_auth_fault(0);
        assert_eq!(pool.healthy_keys(), 1);

        for (what, mutate) in [
            ("trailing slash", 0u8),
            ("scheme/host case", 1),
            ("explicit default port", 2),
            ("auth header-name case", 3),
            ("all cosmetic at once", 4),
        ] {
            let mut variant = p.clone();
            match mutate {
                0 => variant.base_url = format!("{}/", p.base_url),
                1 => variant.base_url = "HTTPS://API.EXAMPLE.TEST/v1/chat/completions".into(),
                2 => variant.base_url = "https://api.example.test:443/v1/chat/completions".into(),
                3 => {
                    variant.auth.scheme = vibe_router_config::AuthScheme::Custom {
                        header_name: "X-Api-Key".into(),
                    }
                }
                _ => {
                    variant.base_url = "HTTPS://API.EXAMPLE.TEST:443/v1/chat/completions/".into();
                    variant.auth.scheme = vibe_router_config::AuthScheme::Custom {
                        header_name: "X-API-KEY".into(),
                    };
                }
            }
            r.reload(&cfg(vec![variant], vec![]));
            let after = r.provider("a").unwrap().key_pool.clone();
            assert!(
                Arc::ptr_eq(&pool, &after),
                "{what}: same endpoint, pool carried over"
            );
            assert_eq!(after.healthy_keys(), 1, "{what}: retirement survives");
            // Back to the base spelling: still the same pool.
            r.reload(&cfg(vec![p.clone()], vec![]));
            assert!(Arc::ptr_eq(
                &pool,
                &r.provider("a").unwrap().key_pool.clone()
            ));
        }

        // Real changes stay fresh: non-default port, path
        // case, a different auth header, a different host.
        for (what, mutate) in [
            ("non-default port", 0u8),
            ("path case", 1),
            ("different auth header", 2),
            ("different host", 3),
        ] {
            let mut variant = p.clone();
            match mutate {
                0 => variant.base_url = "https://api.example.test:8443/v1/chat/completions".into(),
                1 => variant.base_url = "https://api.example.test/V1/chat/completions".into(),
                2 => {
                    variant.auth.scheme = vibe_router_config::AuthScheme::Custom {
                        header_name: "x-other-key".into(),
                    }
                }
                _ => variant.base_url = "https://api.other.test/v1/chat/completions".into(),
            }
            r.reload(&cfg(vec![variant], vec![]));
            let fresh = r.provider("a").unwrap().key_pool.clone();
            assert!(!Arc::ptr_eq(&pool, &fresh), "{what}: fresh pool");
            assert_eq!(fresh.healthy_keys(), 2, "{what}: all keys healthy");
            r.reload(&cfg(vec![p.clone()], vec![]));
            let back = r.provider("a").unwrap().key_pool.clone();
            assert!(!Arc::ptr_eq(&fresh, &back), "{what}: moving back is fresh");
            back.mark_auth_fault(0);
            assert_eq!(back.healthy_keys(), 1);
        }
    }

    #[test]
    fn runtime_replacement_and_exact_twin_share_pool_wave96() {
        // Wave 96 batch A: file reload and discovery
        // carried the live pool over an unchanged identity,
        // but an admin runtime-provider save rebuilt a
        // fresh pool, so a display-name-only edit forgot
        // auth retirements/429 cooldowns and dead keys
        // were retried. An exact twin (same endpoint, same
        // presentation, same keys under a second provider
        // id) likewise held a separate pool, so a 402/429
        // mark on one twin left the other twin selecting
        // the same dead key. Static header name case and
        // order are cosmetic identity too (HTTP header
        // names are case-insensitive; duplicates are
        // rejected at validation, so order states nothing).
        let mut p = provider("a", vec!["x"], false);
        p.base_url = "https://api.example.test/v1/chat/completions".into();
        p.auth.secret = "sk-a-key-1".into();
        p.api_keys = vec!["sk-a-key-2".into()];
        p.headers = vec![
            ("x-tenant".into(), "acme".into()),
            ("x-region".into(), "eu".into()),
        ];

        // Runtime replacement, identity unchanged.
        let r = Registry::from_config(&cfg(vec![], vec![]));
        r.set_runtime_provider(build_provider(&p));
        let pool = r.provider("a").unwrap().key_pool.clone();
        pool.mark_auth_fault(0);
        assert_eq!(pool.healthy_keys(), 1);
        let mut renamed = p.clone();
        renamed.display_name = Some("A renamed".into());
        renamed.headers = vec![
            ("X-Region".into(), "eu".into()),
            ("X-Tenant".into(), "acme".into()),
        ];
        r.set_runtime_provider(build_provider(&renamed));
        let after = r.provider("a").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool, &after),
            "runtime save with unchanged identity keeps the pool"
        );
        assert_eq!(after.healthy_keys(), 1, "retirement survives the save");
        // The conditional install path preserves it too.
        assert!(r.set_runtime_provider_if(build_provider(&p), |_, _, _| true));
        assert!(Arc::ptr_eq(
            &pool,
            &r.provider("a").unwrap().key_pool.clone()
        ));
        // A real identity change still gets a fresh pool.
        let mut moved = p.clone();
        moved.base_url = "https://api.other.test/v1/chat/completions".into();
        r.set_runtime_provider(build_provider(&moved));
        let fresh = r.provider("a").unwrap().key_pool.clone();
        assert!(!Arc::ptr_eq(&pool, &fresh), "moved endpoint is fresh");
        assert_eq!(fresh.healthy_keys(), 2);

        // Exact twins in the file share one pool: a mark
        // recorded through one id benches the same key
        // under the other id.
        let mut twin = p.clone();
        twin.id = "b".into();
        twin.models = provider("b", vec!["y"], false).models;
        let r = Registry::from_config(&cfg(vec![p.clone(), twin.clone()], vec![]));
        let pool_a = r.provider("a").unwrap().key_pool.clone();
        let pool_b = r.provider("b").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool_a, &pool_b),
            "exact twins share the key pool"
        );
        pool_a.mark_cooldown_stated(0, None, Duration::from_secs(600), None);
        assert_eq!(pool_b.healthy_keys(), 1, "402-style mark benches the twin");
        // Reload keeps the shared pool and its marks.
        r.reload(&cfg(vec![p.clone(), twin], vec![]));
        assert!(Arc::ptr_eq(
            &pool_a,
            &r.provider("b").unwrap().key_pool.clone()
        ));
        assert_eq!(pool_a.healthy_keys(), 1);

        // A twin added by reload inherits the standing
        // pool's marks instead of starting fresh beside it.
        let r = Registry::from_config(&cfg(vec![p.clone()], vec![]));
        let pool = r.provider("a").unwrap().key_pool.clone();
        pool.mark_auth_fault(0);
        let mut twin = p.clone();
        twin.id = "b".into();
        r.reload(&cfg(vec![p, twin], vec![]));
        let pool_b = r.provider("b").unwrap().key_pool.clone();
        assert!(Arc::ptr_eq(&pool, &pool_b), "added twin joins the pool");
        assert_eq!(pool_b.healthy_keys(), 1, "standing retirement inherited");
    }

    #[test]
    fn resolved_duplicate_spelling_twins_share_pool_wave101() {
        // Wave 101 batch A: twin identity compared the
        // secret *reference spelling*, so the same
        // credential stated as `env:NAME` under one
        // provider id and as the literal value under a
        // second id (same endpoint, same presentation)
        // held separate pools and health identity — a
        // retirement recorded through one id left the
        // other selecting the same dead key. Within one
        // pool, resolved duplicates were already twins
        // (wave 99); across providers they were not. A
        // different resolved value stays a different
        // account.
        std::env::set_var("VIBE_ROUTER_TEST_TWIN_KEY_WAVE101", "sk-twin-key-1");
        let mut p = provider("a", vec!["x"], false);
        p.base_url = "https://api.example.test/v1/chat/completions".into();
        p.auth.secret = "env:VIBE_ROUTER_TEST_TWIN_KEY_WAVE101".into();
        p.api_keys = vec!["sk-a-key-2".into()];
        let mut twin = p.clone();
        twin.id = "b".into();
        twin.auth.secret = "sk-twin-key-1".into();
        twin.models = provider("b", vec!["y"], false).models;
        let r = Registry::from_config(&cfg(vec![p.clone(), twin], vec![]));
        let pool_a = r.provider("a").unwrap().key_pool.clone();
        let pool_b = r.provider("b").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool_a, &pool_b),
            "resolved-duplicate twins share the key pool"
        );
        pool_a.mark_auth_fault(0);
        assert_eq!(pool_b.healthy_keys(), 1, "retirement benches the twin");
        assert_eq!(
            r.canonical_health_provider_id("b"),
            "a",
            "resolved-duplicate twins share health identity"
        );

        // A different resolved value is not a twin.
        let mut other = p.clone();
        other.id = "c".into();
        other.auth.secret = "sk-different-key".into();
        let r = Registry::from_config(&cfg(vec![p, other], vec![]));
        assert!(
            !Arc::ptr_eq(
                &r.provider("a").unwrap().key_pool.clone(),
                &r.provider("c").unwrap().key_pool.clone()
            ),
            "different resolved key keeps its own pool"
        );
    }

    #[test]
    fn static_header_secret_spelling_twins_share_pool_wave102() {
        // Wave 102 batch A (wave-101 deferred item): twin
        // identity converged resolved auth credentials,
        // but static-header values still compared by
        // spelling, so the same presentation stated as
        // `env:NAME` under one provider id and as the
        // literal it holds under a second id (same
        // endpoint, same auth keys) held separate pools
        // and health identity — a retirement/cooldown
        // recorded through one id was bypassed through
        // the header-spelling twin, and a reload that
        // only respelled the header forgot the marks.
        // A different resolved header value, and an
        // unresolvable reference beside a literal, stay
        // different presentations.
        std::env::set_var("VIBE_ROUTER_TEST_HEADER_TWIN_WAVE102", "hdr-twin-secret");
        let mut p = provider("a", vec!["x"], false);
        p.base_url = "https://api.example.test/v1/chat/completions".into();
        p.auth.secret = "sk-a-key-1".into();
        p.api_keys = vec!["sk-a-key-2".into()];
        p.headers = vec![(
            "x-api-key".into(),
            "env:VIBE_ROUTER_TEST_HEADER_TWIN_WAVE102".into(),
        )];
        let mut twin = p.clone();
        twin.id = "b".into();
        twin.headers = vec![("X-Api-Key".into(), "hdr-twin-secret".into())];
        twin.models = provider("b", vec!["y"], false).models;
        let r = Registry::from_config(&cfg(vec![p.clone(), twin.clone()], vec![]));
        let pool_a = r.provider("a").unwrap().key_pool.clone();
        let pool_b = r.provider("b").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool_a, &pool_b),
            "header-spelling twins share the key pool"
        );
        pool_a.mark_auth_fault(0);
        assert_eq!(pool_b.healthy_keys(), 1, "retirement benches the twin");
        assert_eq!(
            r.canonical_health_provider_id("b"),
            "a",
            "header-spelling twins share health identity"
        );
        // A reload that only respells the header secret
        // keeps the pool and its marks.
        let mut respelled = p.clone();
        respelled.headers = twin.headers.clone();
        r.reload(&cfg(vec![respelled], vec![]));
        assert!(
            Arc::ptr_eq(&pool_a, &r.provider("a").unwrap().key_pool.clone()),
            "header respelling on reload keeps the pool"
        );
        assert_eq!(pool_a.healthy_keys(), 1, "retirement survives respelling");

        // A different resolved header value is not a twin.
        let mut other = p.clone();
        other.id = "c".into();
        other.headers = vec![("x-api-key".into(), "hdr-other-secret".into())];
        let r = Registry::from_config(&cfg(vec![p.clone(), other], vec![]));
        assert!(
            !Arc::ptr_eq(
                &r.provider("a").unwrap().key_pool.clone(),
                &r.provider("c").unwrap().key_pool.clone()
            ),
            "different resolved header value keeps its own pool"
        );
        assert_eq!(r.canonical_health_provider_id("c"), "c");

        // An unresolvable reference states no value and
        // matches no literal.
        let mut missing = p.clone();
        missing.id = "d".into();
        missing.headers = vec![(
            "x-api-key".into(),
            "env:VIBE_ROUTER_TEST_HEADER_TWIN_MISSING_WAVE102".into(),
        )];
        std::env::remove_var("VIBE_ROUTER_TEST_HEADER_TWIN_MISSING_WAVE102");
        let mut literal = p.clone();
        literal.id = "e".into();
        literal.headers = vec![("x-api-key".into(), "hdr-twin-secret".into())];
        let r = Registry::from_config(&cfg(vec![missing, literal], vec![]));
        assert!(
            !Arc::ptr_eq(
                &r.provider("d").unwrap().key_pool.clone(),
                &r.provider("e").unwrap().key_pool.clone()
            ),
            "unresolvable header reference is no twin"
        );
    }

    #[test]
    fn endpoint_spelling_twins_share_pool_and_health_wave103() {
        // Wave 103 batch A: the bare `…/v1` base and the
        // full `…/v1/chat/completions` endpoint are the
        // same effective endpoint (the transport derives
        // one from the other, wave 90), but pool/health
        // identity compared the stated path, so the same
        // keys under the two spellings held separate
        // pools and health identity and a retirement
        // through one id was bypassed through the twin.
        // Anthropic's `…/v1` / `…/v1/messages` pair is
        // the same shape. A custom path or the other
        // format's suffix is a different endpoint.
        let mut a = provider("a", vec!["x"], false);
        a.base_url = "https://api.example.test/v1".into();
        a.auth.secret = "sk-a-key-1".into();
        a.api_keys = vec!["sk-a-key-2".into()];
        let mut b = a.clone();
        b.id = "b".into();
        b.base_url = "https://api.example.test/v1/chat/completions".into();
        let r = Registry::from_config(&cfg(vec![a.clone(), b], vec![]));
        let pool_a = r.provider("a").unwrap().key_pool.clone();
        let pool_b = r.provider("b").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool_a, &pool_b),
            "bare-v1 and full-endpoint twins share the pool"
        );
        assert_eq!(r.canonical_health_provider_id("b"), "a");
        pool_a.mark_auth_fault(0);
        assert_eq!(pool_b.healthy_keys(), 1, "retirement benches the twin");

        // Reload respelling keeps the standing pool.
        let r = Registry::from_config(&cfg(vec![a.clone()], vec![]));
        let pool = r.provider("a").unwrap().key_pool.clone();
        pool.mark_auth_fault(0);
        let mut respelled = a.clone();
        respelled.base_url = "https://api.example.test/v1/chat/completions/".into();
        r.reload(&cfg(vec![respelled], vec![]));
        assert!(Arc::ptr_eq(
            &pool,
            &r.provider("a").unwrap().key_pool.clone()
        ));

        // Anthropic pair converges; the OpenAI suffix on
        // an Anthropic provider does not.
        let mut a = provider("a", vec!["x"], false);
        a.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
        a.base_url = "https://api.example.test/v1".into();
        a.auth.secret = "sk-a-key-1".into();
        let mut b = a.clone();
        b.id = "b".into();
        b.base_url = "https://api.example.test/v1/messages".into();
        let mut c = a.clone();
        c.id = "c".into();
        c.base_url = "https://api.example.test/v1/chat/completions".into();
        let r = Registry::from_config(&cfg(vec![a, b, c], vec![]));
        assert!(Arc::ptr_eq(
            &r.provider("a").unwrap().key_pool.clone(),
            &r.provider("b").unwrap().key_pool.clone()
        ));
        assert_eq!(r.canonical_health_provider_id("b"), "a");
        assert!(!Arc::ptr_eq(
            &r.provider("a").unwrap().key_pool.clone(),
            &r.provider("c").unwrap().key_pool.clone()
        ));
        assert_eq!(r.canonical_health_provider_id("c"), "c");
    }

    #[test]
    fn auth_presentation_twins_share_pool_and_health_wave104() {
        // Wave 104 batch A: the same credential presented
        // as bearer auth (`Authorization: Bearer <key>`)
        // and as a custom `Authorization` header whose raw
        // literal value states the same `Bearer <key>` is
        // byte-identical on the wire, but pool/health
        // identity compared the auth shape, so the twins
        // held separate pools and a retirement through one
        // id was bypassed through the other. A raw custom
        // header without the scheme word, and a different
        // header name, stay distinct identities.
        let mut a = provider("a", vec!["x"], false);
        a.base_url = "https://api.example.test/v1/chat/completions".into();
        a.auth.secret = "sk-a-key-1".into();
        a.api_keys = vec!["sk-a-key-2".into()];
        let mut b = a.clone();
        b.id = "b".into();
        b.auth.scheme = vibe_router_config::AuthScheme::Custom {
            header_name: "authorization".into(),
        };
        b.auth.secret = "Bearer sk-a-key-1".into();
        b.api_keys = vec!["Bearer sk-a-key-2".into()];
        let mut c = a.clone();
        c.id = "c".into();
        c.auth.scheme = vibe_router_config::AuthScheme::Custom {
            header_name: "Authorization".into(),
        };
        c.auth.secret = "sk-a-key-1".into();
        c.api_keys = vec!["sk-a-key-2".into()];
        let r = Registry::from_config(&cfg(vec![a.clone(), b, c], vec![]));
        let pool_a = r.provider("a").unwrap().key_pool.clone();
        let pool_b = r.provider("b").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool_a, &pool_b),
            "bearer and Authorization-header twins share the pool"
        );
        assert_eq!(r.canonical_health_provider_id("b"), "a");
        pool_a.mark_auth_fault(0);
        assert_eq!(pool_b.healthy_keys(), 1, "retirement benches the twin");
        assert!(
            !Arc::ptr_eq(&pool_a, &r.provider("c").unwrap().key_pool.clone()),
            "raw Authorization without the scheme word is a different presentation"
        );
        assert_eq!(r.canonical_health_provider_id("c"), "c");

        // Reload respelling the auth shape keeps the
        // standing pool and its marks.
        let r = Registry::from_config(&cfg(vec![a.clone()], vec![]));
        let pool = r.provider("a").unwrap().key_pool.clone();
        pool.mark_auth_fault(0);
        let mut respelled = a.clone();
        respelled.auth.scheme = vibe_router_config::AuthScheme::Custom {
            header_name: "Authorization".into(),
        };
        respelled.auth.secret = "Bearer sk-a-key-1".into();
        respelled.api_keys = vec!["Bearer sk-a-key-2".into()];
        r.reload(&cfg(vec![respelled], vec![]));
        assert!(Arc::ptr_eq(
            &pool,
            &r.provider("a").unwrap().key_pool.clone()
        ));
        assert_eq!(pool.healthy_keys(), 1);
    }

    #[test]
    fn identity_fingerprint_ignores_endpoint_and_auth_respelling_wave104() {
        // Wave 104 batch A: the identity fingerprint
        // stated the base URL and auth shape verbatim, so
        // a cosmetic respelling (bare `/v1` for the full
        // endpoint, host case, trailing slash, bearer auth
        // for the identical Authorization-header
        // presentation) purged the prompt cache for an
        // identity pool/health already judge unchanged. A
        // real endpoint move still purges.
        let fingerprint = |mutate: &dyn Fn(&mut ProviderConfig)| {
            let mut p = provider("a", vec!["m"], false);
            p.base_url = "https://api.example.test/v1/chat/completions".into();
            p.auth.secret = "sk-a-key-1".into();
            mutate(&mut p);
            Registry::from_config(&cfg(vec![p], vec![])).identity_fingerprint()
        };
        let base = fingerprint(&|_| {});
        assert_eq!(
            base,
            fingerprint(&|p| p.base_url = "https://api.example.test/v1".into()),
            "bare /v1 is the same effective endpoint"
        );
        assert_eq!(
            base,
            fingerprint(&|p| {
                p.base_url = "HTTPS://API.EXAMPLE.TEST:443/v1/chat/completions/".into()
            }),
            "scheme/host case, default port, trailing slash state nothing"
        );
        assert_eq!(
            base,
            fingerprint(&|p| {
                p.auth.scheme = vibe_router_config::AuthScheme::Custom {
                    header_name: "Authorization".into(),
                };
                p.auth.secret = "Bearer sk-a-key-1".into();
            }),
            "the Authorization-header twin is the same presentation"
        );
        assert_ne!(
            base,
            fingerprint(&|p| p.base_url = "https://api.other.test/v1/chat/completions".into()),
            "a real endpoint move still purges"
        );
    }

    #[test]
    fn endpoint_fragment_and_trailing_dot_twin_identity_wave105() {
        // Wave 105 batch A: a fragment is never sent on
        // the wire and a trailing host dot is the same
        // DNS name (the guard/catalog layers already
        // judge it so), but pool/health/fingerprint
        // identity kept both spellings distinct, so a
        // retirement recorded through one id was bypassed
        // through the twin and a respelling purged the
        // prompt cache. A real path/query difference
        // still states a different endpoint.
        let fingerprint = |base_url: &str| {
            let mut p = provider("a", vec!["m"], false);
            p.base_url = base_url.into();
            p.auth.secret = "sk-a-key-1".into();
            Registry::from_config(&cfg(vec![p], vec![])).identity_fingerprint()
        };
        let base = fingerprint("https://api.example.test/v1/chat/completions");
        assert_eq!(
            base,
            fingerprint("https://api.example.test/v1/chat/completions#frag"),
            "a fragment states nothing on the wire"
        );
        assert_eq!(
            base,
            fingerprint("https://api.example.test./v1/chat/completions"),
            "a trailing host dot is the same DNS name"
        );
        assert_ne!(
            base,
            fingerprint("https://api.example.test/v1/chat/completions?tenant=b"),
            "a query still states a different endpoint"
        );
        assert_ne!(
            base,
            fingerprint("https://api.example.test/v2/chat/completions"),
            "a real path move still purges"
        );
    }

    #[test]
    fn endpoint_percent_encoded_twin_identity_wave106() {
        // Wave 106 batch A: a percent-encoded spelling
        // of the same endpoint (`/%76%31` for `/v1`, a
        // lowercase-hex triplet in the query) is the
        // same wire target (RFC 3986 unreserved decoding
        // and hex-case are normalization equivalences),
        // but pool/health/fingerprint identity kept the
        // spellings distinct, so a retirement recorded
        // through one id was bypassed through the twin.
        // An encoded reserved byte still states its own
        // path (`%2F` is not a path separator), and a
        // real query difference still purges.
        let fingerprint = |base_url: &str| {
            let mut p = provider("a", vec!["m"], false);
            p.base_url = base_url.into();
            p.auth.secret = "sk-a-key-1".into();
            Registry::from_config(&cfg(vec![p], vec![])).identity_fingerprint()
        };
        let base = fingerprint("https://api.example.test/v1/chat/completions");
        assert_eq!(
            base,
            fingerprint("https://api.example.test/%76%31/chat/completions"),
            "percent-encoded unreserved path bytes state the same endpoint"
        );
        assert_eq!(
            fingerprint("https://api.example.test/~tenant/v1/chat/completions"),
            fingerprint("https://api.example.test/%7Etenant/v1/chat/completions"),
            "an encoded tilde is the same path segment"
        );
        assert_eq!(
            fingerprint("https://api.example.test/v1/chat/completions?tenant=a%2Fb"),
            fingerprint("https://api.example.test/v1/chat/completions?tenant=a%2fb"),
            "percent hex case states nothing"
        );
        assert_ne!(
            base,
            fingerprint("https://api.example.test/v1%2Fchat/completions"),
            "an encoded slash is not a path separator"
        );
        assert_ne!(
            base,
            fingerprint("https://api.example.test/v1/chat/completions?tenant=b"),
            "a query still states a different endpoint"
        );
        // Wave 107 batch A: a bare trailing `?` states
        // an empty query, the same endpoint as no query
        // (the fragment twin closed in wave 105).
        assert_eq!(
            base,
            fingerprint("https://api.example.test/v1/chat/completions?"),
            "an empty query states nothing"
        );
    }

    #[test]
    fn exact_twin_health_cooling_not_evaded_by_twin_id_wave97() {
        // Wave 97 batch A: exact twins shared the key pool
        // (wave 96) but health cooling/circuit/provider
        // verdicts keyed on the raw provider id, so a model
        // or provider-scope cooldown recorded through one
        // twin left the other twin's same model ready and
        // assignment/routing re-burned attempts on the same
        // dead upstream account. Identity is exact only:
        // same endpoint, presentation, and keys (or the
        // same keyless endpoint); a different key is a
        // different account and keeps its own verdicts.
        use vibe_router_core::{CooldownScope, Fallback, Outcome};
        use vibe_router_health::{HealthState, HealthView};

        let mut a = provider("a", vec!["x", "y"], false);
        a.base_url = "https://api.example.test/v1/chat/completions".into();
        a.auth.secret = "sk-shared-key".into();
        let mut b = a.clone();
        b.id = "b".into();
        // Same endpoint, different key: not a twin.
        let mut c = a.clone();
        c.id = "c".into();
        c.auth.secret = "sk-other-key".into();
        let r = Registry::from_config(&cfg(vec![a, b, c], vec![]));
        let candidate = |model: &str| match r.resolve(model).unwrap() {
            Resolution::Single(candidate) => candidate,
            Resolution::Chain(_) => panic!("direct model resolves single"),
        };
        let health = HealthState::default();
        // Provider-scope verdict through twin `a`.
        health.record(
            "a/x",
            Outcome::Fallback(
                Fallback::new(402)
                    .with_scope(CooldownScope::Provider)
                    .with_cooldown(Duration::from_secs(600)),
            ),
        );
        assert!(
            !<HealthState as HealthView>::peek(&health, &candidate("b/x")).is_ready(),
            "twin same model shares the cooldown"
        );
        assert!(
            !<HealthState as HealthView>::peek(&health, &candidate("b/y")).is_ready(),
            "twin sibling shares the provider-scope verdict"
        );
        assert!(
            <HealthState as HealthView>::peek(&health, &candidate("c/x")).is_ready(),
            "different key keeps its own verdicts"
        );
        assert_eq!(r.health_model_id("b/y"), "a/y");
        assert_eq!(r.health_model_id("c/y"), "c/y");
        assert_eq!(r.canonical_health_provider_id("b"), "a");
        assert_eq!(r.canonical_health_provider_id("a"), "a");
    }

    #[test]
    fn twin_metadata_fill_not_quadratic_in_twin_map_wave159() {
        // Wave 159 batch B: the listing fill judged
        // every concrete entry by scanning the whole
        // twin map for its provider, so a catalog with
        // many exact twins (one keyless endpoint under
        // many ids) beside many unrelated models paid
        // entries x twins string compares on every
        // listing/assignment build, inside the payload
        // flight the herd shares. Twin lookup must be
        // indexed by canonical group, not a map scan
        // per entry.
        let canonical: HashMap<String, String> = (0..4_000)
            .map(|i| (format!("twin{i}"), "canon".to_string()))
            .collect();
        let mut list: Vec<ModelInfo> = (0..20_000)
            .map(|i| ModelInfo::unknown(format!("p{i}/m"), format!("p{i}")))
            .collect();
        let started = Instant::now();
        fill_twin_metadata(&mut list, &canonical, &twin_groups_map(&canonical));
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "fill took {:?} for 20k entries beside a 4k twin map",
            started.elapsed()
        );
        assert!(list.iter().all(|m| m.name.is_none()));
    }

    #[test]
    fn reload_preserves_key_pool_state_when_keys_unchanged() {
        // Any TOML touch used to rebuild fresh key pools: auth
        // retirements and 429 backoff forgotten, dead keys
        // retried. Same declared keys => same pool Arc.
        let mut p = provider("a", vec!["x"], false);
        // Literal keys: an unset `env:` reference is not
        // healthy since wave 75 batch A, and this test is
        // about pool identity across reload.
        p.auth.secret = "sk-a-key-1".into();
        p.api_keys = vec!["sk-a-key-2".into()];
        let c = cfg(vec![p.clone()], vec![]);
        let r = Registry::from_config(&c);
        let pool_before = r.provider("a").unwrap().key_pool.clone();
        assert_eq!(pool_before.total_keys(), 2);
        pool_before.mark_auth_fault(0);
        assert_eq!(pool_before.healthy_keys(), 1);

        r.reload(&c);
        let pool_after = r.provider("a").unwrap().key_pool.clone();
        assert!(
            Arc::ptr_eq(&pool_before, &pool_after),
            "unchanged keys must carry the pool over reload"
        );
        assert_eq!(pool_after.healthy_keys(), 1, "retirement survives reload");

        // Same keys under a different pool identity are not the
        // same pool: a key retired at the old endpoint (wrong
        // account/tenant there) must not stay retired when the
        // provider moves. Identity is the whole transport plus
        // how the keys are presented — base_url, wire format,
        // static headers, auth scheme/header name. Each variant
        // differs from the base in exactly one of those; moving
        // back to the base is likewise an identity change.
        let mut moved_url = p.clone();
        moved_url.base_url = "https://api.other.test/v1/chat/completions".into();
        let mut moved_format = p.clone();
        moved_format.format.0 = "anthropic".into();
        let mut moved_headers = p.clone();
        moved_headers.headers = vec![("x-tenant".into(), "other".into())];
        let mut moved_auth = p.clone();
        moved_auth.auth.scheme = vibe_router_config::AuthScheme::Custom {
            header_name: "x-api-key".into(),
        };
        let mut current = pool_after;
        for (what, variant) in [
            ("base_url", moved_url),
            ("wire format", moved_format),
            ("headers", moved_headers),
            ("auth scheme/header", moved_auth),
        ] {
            r.reload(&cfg(vec![variant], vec![]));
            let fresh = r.provider("a").unwrap().key_pool.clone();
            assert!(
                !Arc::ptr_eq(&current, &fresh),
                "changed {what} must not carry the pool over"
            );
            assert_eq!(
                fresh.healthy_keys(),
                2,
                "changed {what}: fresh pool, all keys healthy"
            );
            fresh.mark_auth_fault(0);
            assert_eq!(fresh.healthy_keys(), 1);
            r.reload(&c);
            current = r.provider("a").unwrap().key_pool.clone();
            assert!(
                !Arc::ptr_eq(&fresh, &current),
                "moving back from changed {what} must not carry the pool over"
            );
            assert_eq!(current.healthy_keys(), 2);
            current.mark_auth_fault(0);
            assert_eq!(current.healthy_keys(), 1);
        }

        // Changed key set => fresh pool, no stale slot state.
        let mut p2 = provider("a", vec!["x"], false);
        p2.auth.secret = "sk-a-key-1".into();
        p2.api_keys = vec!["sk-a-key-3".into()];
        let c2 = cfg(vec![p2], vec![]);
        r.reload(&c2);
        let pool_fresh = r.provider("a").unwrap().key_pool.clone();
        assert!(!Arc::ptr_eq(&current, &pool_fresh));
        assert_eq!(pool_fresh.healthy_keys(), 2, "fresh pool, all keys healthy");
    }

    #[test]
    fn combo_member_validation_rejects_combos_aliases_and_self() {
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["x"], false),
                provider("gw", vec![], true),
            ],
            vec![ComboConfig {
                name: "existing".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        r.set_alias("fast", "a/x");
        // Concrete declared and passthrough members pass.
        assert!(r
            .validate_combo_members("new", &["a/x".into(), "gw/anything".into()])
            .is_ok());
        for (member, why) in [
            ("existing", "combo member"),
            ("fast", "alias member"),
            ("new", "self member"),
            ("no-slash", "malformed member"),
            ("a/undeclared", "unknown model"),
            ("ghost/x", "unknown provider"),
        ] {
            let err = r
                .validate_combo_members("new", &[member.to_string()])
                .unwrap_err();
            assert!(!err.is_empty(), "{why} rejected with a reason");
        }
        assert!(
            r.validate_combo_members("new", &["a/x".into(), "a/x".into()])
                .is_err(),
            "duplicate members rejected"
        );
        assert!(
            r.validate_combo_members("fast", &["a/x".into()]).is_err(),
            "combo name shadowing an alias rejected"
        );
    }

    #[test]
    fn alias_validation_rejects_cycles_and_combo_shadowing() {
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["x"], false)],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        // Shadowing a combo name.
        assert!(r.validate_alias("chain", "a/x").is_err());
        // Direct self-cycle.
        assert!(r.validate_alias("loop", "loop").is_err());
        // Cycle by update: a1 -> a/x, a2 -> a1, then a1 -> a2.
        r.set_alias("a1", "a/x");
        assert!(r.validate_alias("a2", "a1").is_ok());
        r.set_alias("a2", "a1");
        assert!(
            r.validate_alias("a1", "a2").is_err(),
            "update closing a cycle must be rejected"
        );
        // A plain retarget still passes.
        assert!(r.validate_alias("a1", "a/x").is_ok());
    }

    #[test]
    fn stored_bad_combo_and_alias_data_fails_honestly() {
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["x"], false)],
            vec![ComboConfig {
                name: "good".into(),
                description: None,
                models: vec!["a/x".into()],
                ..Default::default()
            }],
        ));
        // Stored combo whose only member is another combo: 404
        // with detail at resolve, not a 503-masked chain.
        r.set_runtime_combo(Combo::new("bad", vec!["good".into()]));
        let err = r.resolve("bad").unwrap_err();
        assert_eq!(err.status(), 404);
        assert!(err.message().contains("no concrete"), "{}", err.message());
        // Mixed stored combo: concrete member still serves.
        r.set_runtime_combo(Combo::new("mixed", vec!["good".into(), "a/x".into()]));
        match r.resolve("mixed").unwrap() {
            Resolution::Chain(cs) => {
                assert_eq!(cs.len(), 1);
                assert_eq!(cs[0].model, "a/x");
            }
            _ => panic!("expected chain"),
        }
        // Duplicate stored member: resolved once, first wins —
        // one request must not charge/contact it twice.
        r.set_runtime_combo(Combo::new("dup", vec!["a/x".into(), "a/x".into()]));
        match r.resolve("dup").unwrap() {
            Resolution::Chain(cs) => assert_eq!(cs.len(), 1),
            _ => panic!("expected chain"),
        }
        // Stored alias cycle: honest 404 naming the cycle.
        r.set_alias("c1", "c2");
        r.set_alias("c2", "c1");
        let err = r.resolve("c1").unwrap_err();
        assert_eq!(err.status(), 404);
        assert!(err.message().contains("cycle"), "{}", err.message());
        // Stored alias shadowing a combo: combo wins resolution
        // and list() emits the id once.
        r.set_alias("good", "a/x");
        match r.resolve("good").unwrap() {
            Resolution::Chain(cs) => assert_eq!(cs[0].model, "a/x"),
            _ => panic!("combo must win over shadowing alias"),
        }
        let ids: Vec<_> = r.list().into_iter().map(|m| m.id).collect();
        let mut deduped = ids.clone();
        deduped.dedup();
        assert_eq!(ids, deduped, "list() never emits duplicate ids: {ids:?}");
        assert_eq!(ids.iter().filter(|id| *id == "good").count(), 1);
    }

    #[test]
    fn twin_measured_stats_fallback_wave145() {
        // Wave 145 batch B: usage aggregates book the
        // raw served spelling, so measured ordering
        // judged a bare exact twin unmeasured beside
        // its twin's samples - the listing aggregate
        // class in ordering form. Own stats win; a
        // different endpoint states nothing.
        let mut a = provider("a", vec!["m"], false);
        let mut b = provider("b", vec!["m"], false);
        let c = provider("c", vec!["m"], false);
        for p in [&mut a, &mut b] {
            p.base_url = "https://93.184.216.34/v1".into();
            p.auth.secret = String::new();
        }
        let r = Registry::from_config(&cfg(vec![a, b, c], vec![]));
        let stats = |samples: u64| MeasuredStats {
            success_rate: 0.99,
            latency_p50_ms: Some(50),
            samples,
            success_samples: samples,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        };
        r.refresh_measured_stats(HashMap::from([("a/m".to_string(), stats(10))]));
        assert_eq!(
            r.measured_stats("b/m").map(|s| s.samples),
            Some(10),
            "bare twin orders on the twin's measured evidence"
        );
        assert!(
            r.measured_stats("c/m").is_none(),
            "different endpoint: no measured evidence"
        );
    }

    #[test]
    fn twin_candidate_metadata_fills_unknown_wave146() {
        // Wave 146 batch B: wave 144/145 filled the
        // assignment and listing metadata from the exact
        // twin, but the driver candidate still judged the
        // raw spelling - a bare twin read context/effort/
        // supports unknown, so require_parameters kept it,
        // the context partition never demoted it, and the
        // modality partition ordered it unproven beside
        // the same account's stated twin. The listing fill
        // beside it only filled an EMPTY capability list
        // from the first twin stating any: a partial list
        // kept missing the twin's other modalities beside
        // a filled supports_* true, and an own stated
        // supports_vision=false still gained the twin's
        // vision capability. Candidate and listing now
        // union modality capabilities across twins,
        // never a contradicted or side-endpoint one;
        // price/free never fill.
        use vibe_router_core::Capability as Cap;
        let mut a = provider("a", vec!["m"], false);
        let mut b = provider("b", vec!["m"], false);
        let c = provider("c", vec!["m"], false);
        let mut f = provider("f", vec![], true);
        for p in [&mut a, &mut b, &mut f] {
            p.base_url = "https://93.184.216.34/v1".into();
            p.auth.secret = String::new();
        }
        a.models[0].context = Some(424_242);
        a.models[0].effort_levels = Some(vec!["low".into(), "high".into()]);
        a.models[0].supports_tools = Some(true);
        a.models[0].supports_vision = Some(true);
        a.models[0].free = Some(true);
        a.models[0].capabilities = vec!["vision".into(), "pdf".into(), "embeddings".into()];
        // Partial + contradicted bare twin: own pdf and
        // own vision=false win, the rest fills.
        b.models[0].supports_vision = Some(false);
        b.models[0].capabilities = vec!["pdf".into()];
        let r = Registry::from_config(&cfg(
            vec![a, b, c, f],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["b/m".into()],
                ..Default::default()
            }],
        ));
        let single = |model: &str| match r.resolve(model).expect("resolves") {
            Resolution::Single(cand) => cand,
            Resolution::Chain(_) => panic!("{model} is single"),
        };
        let bare = single("b/m");
        assert_eq!(bare.context_length, Some(424_242), "{bare:?}");
        assert_eq!(
            bare.effort_levels.as_deref(),
            Some(["low".to_string(), "high".to_string()].as_slice()),
            "{bare:?}"
        );
        assert_eq!(bare.supports_tools, Some(true), "{bare:?}");
        assert_eq!(bare.supports_vision, Some(false), "own stated wins");
        assert_eq!(
            bare.capabilities,
            vec![Cap::Pdf, Cap::Tools],
            "modality union, no contradicted vision, no side embeddings: {bare:?}"
        );
        assert_eq!(bare.free, None, "free never fills upward");
        // Combo member candidate fills the same way.
        let chain = match r.resolve("chain").expect("combo resolves") {
            Resolution::Chain(cands) => cands,
            Resolution::Single(_) => panic!("chain is a combo"),
        };
        assert_eq!(chain[0].context_length, Some(424_242), "{chain:?}");
        assert_eq!(chain[0].capabilities, vec![Cap::Pdf, Cap::Tools]);
        // Passthrough twin with no declaration at all.
        let pass = single("f/m");
        assert_eq!(pass.context_length, Some(424_242), "{pass:?}");
        assert_eq!(pass.supports_vision, Some(true), "{pass:?}");
        assert!(pass.capabilities.contains(&Cap::Vision), "{pass:?}");
        assert!(pass.capabilities.contains(&Cap::Pdf), "{pass:?}");
        assert!(pass.capabilities.contains(&Cap::Tools), "{pass:?}");
        assert!(
            !pass.capabilities.contains(&Cap::Embeddings),
            "side-endpoint capability never fills: {pass:?}"
        );
        assert_eq!(pass.free, None, "free never fills upward");
        // Different endpoint is a different account.
        let other = single("c/m");
        assert_eq!(other.context_length, None, "{other:?}");
        assert_eq!(other.supports_tools, None, "{other:?}");
        assert!(other.capabilities.is_empty(), "{other:?}");
        // Listing entry states the same filled shape.
        let list = r.list();
        let listed = list.iter().find(|m| m.id == "b/m").expect("b/m listed");
        assert_eq!(listed.supports_tools, Some(true), "{listed:?}");
        assert_eq!(listed.supports_vision, Some(false), "{listed:?}");
        assert_eq!(
            listed.capabilities,
            vec![Cap::Pdf, Cap::Tools],
            "listing union, no contradicted vision: {listed:?}"
        );
    }

    #[test]
    fn measured_stats_expire_after_max_age() {
        // Same model on two providers: the auto-combo orders by
        // measured success while the feed is fresh, and both
        // ordering consumers treat the stats as absent once the
        // feed is older than MEASURED_STATS_MAX_AGE — a stopped
        // feed must not pin the ordering forever.
        let r = Registry::from_config(&cfg(
            vec![
                provider("a", vec!["deepseek-chat"], false),
                provider("b", vec!["deepseek-chat"], false),
            ],
            vec![],
        ));
        let stats: HashMap<String, MeasuredStats> = [(
            "b/deepseek-chat".to_string(),
            MeasuredStats {
                success_rate: 0.99,
                latency_p50_ms: Some(50),
                samples: 10,
                success_samples: 10,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        )]
        .into();
        r.refresh_measured_stats(stats);
        assert!(
            r.measured_stats("b/deepseek-chat").is_some(),
            "fresh stats are served to latency ordering"
        );
        assert_eq!(
            r.combo("deepseek-chat").unwrap().models,
            vec!["b/deepseek-chat", "a/deepseek-chat"],
            "fresh stats order auto-combo members"
        );

        // Backdate the feed past the expiry and rebuild.
        *r.measured_refreshed.write() =
            Some(Instant::now() - MEASURED_STATS_MAX_AGE - Duration::from_secs(1));
        assert!(
            r.measured_stats("b/deepseek-chat").is_none(),
            "stale stats are absent for latency ordering"
        );
        assert!(
            r.measured.read().is_empty(),
            "expired stats are dropped, not retained for the process lifetime"
        );
        r.remerge();
        assert_eq!(
            r.combo("deepseek-chat").unwrap().models,
            vec!["a/deepseek-chat", "b/deepseek-chat"],
            "stale stats no longer order auto-combo members"
        );
    }

    #[test]
    fn should_feed_measured_stats_tracks_throttle() {
        // The predicate callers check before building/converting
        // a stats map: due when never fed, not due inside the
        // 60s throttle window after an accepted feed, due again
        // once the window passes. A feed offered inside the
        // window is still discarded by the refresh itself.
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["deepseek-chat"], false)],
            vec![],
        ));
        assert!(r.should_feed_measured_stats(), "never fed: due");
        let stats = |samples: u64| {
            HashMap::from([(
                "a/deepseek-chat".to_string(),
                MeasuredStats {
                    success_rate: 0.99,
                    latency_p50_ms: Some(50),
                    samples,
                    success_samples: samples,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            )])
        };
        r.refresh_measured_stats(stats(10));
        assert!(
            !r.should_feed_measured_stats(),
            "inside the throttle window: not due"
        );
        r.refresh_measured_stats(stats(99));
        assert_eq!(
            r.measured_stats("a/deepseek-chat").unwrap().samples,
            10,
            "throttled feed discarded, previous stats stand"
        );
        *r.measured_refreshed.write() =
            Some(Instant::now() - MEASURED_STATS_FEED_INTERVAL - Duration::from_secs(1));
        assert!(r.should_feed_measured_stats(), "window passed: due again");
    }

    #[test]
    fn measured_stats_feed_claim_is_single_winner_wave92() {
        // Wave 92 batch B: the deferred feed checked the
        // advisory predicate, spawned, and stamped only
        // after converting — a concurrent herd all spawned
        // and converted. The claim stamps atomically, so
        // exactly one concurrent caller wins the interval.
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["deepseek-chat"], false)],
            vec![],
        ));
        let wins = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..16 {
                let r = r.clone();
                let wins = &wins;
                scope.spawn(move || {
                    if r.try_claim_measured_stats_feed().is_some() {
                        wins.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(wins.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(!r.should_feed_measured_stats(), "claim stamps the throttle");
        // After the interval the slot can be claimed again.
        *r.measured_refreshed.write() =
            Some(Instant::now() - MEASURED_STATS_FEED_INTERVAL - Duration::from_secs(1));
        assert!(r.try_claim_measured_stats_feed().is_some());
    }

    #[test]
    fn superseded_measured_stats_feed_never_overwrites_wave112() {
        // Wave 112 batch B: the deferred feed claims its
        // slot, then queues on the blocking pool. Queued
        // past the feed interval under saturation, a
        // newer claim feeds fresh stats first — and the
        // obsolete task then landed its older aggregates
        // over them (plus a remerge), regressing
        // ordering until the next interval. A claimed
        // feed superseded by a newer claim must skip.
        let r = Registry::from_config(&cfg(
            vec![provider("a", vec!["deepseek-chat"], false)],
            vec![],
        ));
        let stats = |samples: u64| {
            HashMap::from([(
                "a/deepseek-chat".to_string(),
                MeasuredStats {
                    success_rate: 0.99,
                    latency_p50_ms: Some(50),
                    samples,
                    success_samples: samples,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            )])
        };
        // The deferred feed claims, then queues.
        let claim = r.try_claim_measured_stats_feed().expect("first claim");
        // The interval passes in the queue; a newer
        // claim feeds fresh stats.
        *r.measured_refreshed.write() =
            Some(Instant::now() - MEASURED_STATS_FEED_INTERVAL - Duration::from_secs(1));
        r.refresh_measured_stats(stats(99));
        // The obsolete claimed feed lands late.
        r.refresh_measured_stats_claimed(stats(10), claim);
        assert_eq!(
            r.measured_stats("a/deepseek-chat").unwrap().samples,
            99,
            "superseded feed does not overwrite the newer stats"
        );
    }

    #[test]
    fn concurrent_mutators_do_not_lose_updates() {
        // Rebuilds are serialized across snapshot+build+write, so an
        // older snapshot can never overwrite a newer merged view.
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        std::thread::scope(|scope| {
            for t in 0..8 {
                let r = r.clone();
                scope.spawn(move || {
                    for i in 0..25 {
                        let id = format!("p{t}-{i}");
                        let mut p = provider(&id, vec!["m"], false);
                        p.base_url = format!("https://{id}.example/v1/chat/completions");
                        r.set_runtime_provider(build_provider(&p));
                        r.set_runtime_combo(Combo::new(format!("c{t}-{i}"), vec!["a/x".into()]));
                        r.set_alias(format!("alias{t}-{i}"), "a/x");
                    }
                });
            }
        });
        for t in 0..8 {
            for i in 0..25 {
                assert!(
                    r.provider(&format!("p{t}-{i}")).is_some(),
                    "provider p{t}-{i} lost to a concurrent rebuild"
                );
                assert!(r.combo(&format!("c{t}-{i}")).is_some());
                assert!(r.resolve(&format!("alias{t}-{i}")).is_ok());
            }
        }
    }

    #[test]
    fn conditional_setters_refuse_changed_hands() {
        // The catalog/discovery check-then-set race: a condition
        // evaluated at install time must refuse when an operator
        // provider appeared, the id was disabled, or a combo/alias
        // was taken between the caller's check and its set.
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        let absent_only = |cur: Option<&ConfigProvider>, is_file: bool, disabled: bool| {
            cur.is_none() && !is_file && !disabled
        };
        assert!(r.set_runtime_provider_if(
            build_provider(&provider("b", vec!["m"], false)),
            absent_only
        ));
        assert!(
            !r.set_runtime_provider_if(
                build_provider(&provider("b", vec!["m"], false)),
                absent_only
            ),
            "existing registration must refuse an absent-only install"
        );
        r.set_provider_disabled("c", true);
        assert!(
            !r.set_runtime_provider_if(
                build_provider(&provider("c", vec!["m"], false)),
                absent_only
            ),
            "disabled id must refuse install"
        );
        assert!(
            !r.set_runtime_provider_if(
                build_provider(&provider("a", vec!["m"], false)),
                absent_only
            ),
            "file-declared id must refuse install"
        );
        // Conditional removal only removes what the condition accepts.
        assert!(!r.remove_runtime_provider_if("b", |_| false));
        assert!(r.provider("b").is_some());
        assert!(r.remove_runtime_provider_if("b", |cur| cur.is_some()));
        assert!(r.provider("b").is_none());

        // Combo: expected-value condition.
        assert!(r.set_runtime_combo_if(
            Combo::new("daily-free", vec!["a/x".into()]),
            |cur, is_file| { cur.is_none() && !is_file }
        ));
        assert!(!r
            .set_runtime_combo_if(Combo::new("daily-free", vec!["a/x".into()]), |cur, _| cur
                .is_none()));
        // Alias: install only while unset.
        assert!(r.set_alias_if_absent("free", "daily-free"));
        assert!(!r.set_alias_if_absent("free", "a/x"));
        assert_eq!(r.get_alias("free").as_deref(), Some("daily-free"));
    }

    #[test]
    fn alias_validation_rejects_chains_exceeding_max_hops() {
        // Regression (audit): validate_alias accepted chains
        // longer than MAX_ALIAS_HOPS, which then 404'd at resolve.
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        // a1 -> a/x, a2 -> a1, ... a16 -> a15: resolving a16
        // traverses exactly MAX_ALIAS_HOPS aliases.
        r.set_alias("a1", "a/x");
        for i in 2..=MAX_ALIAS_HOPS {
            assert!(
                r.validate_alias(&format!("a{i}"), &format!("a{}", i - 1))
                    .is_ok(),
                "chain of {i} hops is within the bound"
            );
            r.set_alias(format!("a{i}"), format!("a{}", i - 1));
        }
        assert!(r.resolve(&format!("a{MAX_ALIAS_HOPS}")).is_ok());
        // One more hop exceeds the bound and is rejected at
        // creation, not discovered at request time.
        assert!(
            r.validate_alias(
                &format!("a{}", MAX_ALIAS_HOPS + 1),
                &format!("a{MAX_ALIAS_HOPS}")
            )
            .is_err(),
            "chain exceeding MAX_ALIAS_HOPS must be rejected"
        );

        // Predecessor direction: retargeting an alias many aliases
        // point at can push their chains over the bound even when
        // the alias's own suffix is short.
        let r = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        r.set_alias("mid", "a/x");
        r.set_alias("p1", "mid");
        for i in 2..MAX_ALIAS_HOPS {
            r.set_alias(format!("p{i}"), format!("p{}", i - 1));
        }
        // p15 -> ... -> p1 -> mid -> a/x is exactly at the bound.
        assert!(r.validate_alias("mid", "a/x").is_ok());
        // mid -> b -> a/x makes p15's chain one hop too long.
        r.set_alias("b", "a/x");
        assert!(
            r.validate_alias("mid", "b").is_err(),
            "retarget pushing a predecessor chain over the bound must be rejected"
        );
    }

    fn priced_spec(free: Option<bool>, price: Option<(u64, u64)>) -> ModelSpec {
        ModelSpec {
            id: "m".into(),
            name: None,
            context: None,
            max_output: None,
            capabilities: Vec::new(),
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free,
            price_micros: price
                .map(|(prompt, completion)| vibe_router_core::PriceMicros { prompt, completion }),
            quality: None,
            stated_latency: None,
            stated_limits: None,
            stated_offer: None,
        }
    }

    #[test]
    fn pricing_overlay_never_flips_declared_free_flag() {
        // Declared paid + zero overlay price: stays not-known-free,
        // price not filled (effective_free lets price win).
        let mut declared = priced_spec(Some(false), None);
        fill_unknown_metadata(&mut declared, &priced_spec(None, Some((0, 0))));
        assert_eq!(declared.effective_free(), Some(false));
        assert_eq!(declared.price_micros, None);

        // Declared free + positive overlay price: stays free,
        // price not filled.
        let mut declared = priced_spec(Some(true), None);
        fill_unknown_metadata(&mut declared, &priced_spec(None, Some((100, 200))));
        assert_eq!(declared.effective_free(), Some(true));
        assert_eq!(declared.price_micros, None);

        // Consistent prices still fill, both directions.
        let mut declared = priced_spec(Some(false), None);
        fill_unknown_metadata(&mut declared, &priced_spec(None, Some((100, 200))));
        assert_eq!(declared.effective_free(), Some(false));
        assert!(declared.price_micros.is_some());
        let mut declared = priced_spec(Some(true), None);
        fill_unknown_metadata(&mut declared, &priced_spec(None, Some((0, 0))));
        assert_eq!(declared.effective_free(), Some(true));
        assert!(declared.price_micros.is_some());

        // No flag anywhere: price fills and determines free.
        let mut declared = priced_spec(None, None);
        fill_unknown_metadata(&mut declared, &priced_spec(None, Some((0, 0))));
        assert_eq!(declared.effective_free(), Some(true));
        // Overlay flag + contradicting overlay price: the flag
        // (route claim) wins, price is not filled.
        let mut declared = priced_spec(None, None);
        fill_unknown_metadata(&mut declared, &priced_spec(Some(false), Some((0, 0))));
        assert_eq!(declared.effective_free(), Some(false));
        assert_eq!(declared.price_micros, None);
    }

    #[test]
    fn combo_offer_aggregation_worst_case_wave95() {
        // Wave 95 batch C: a mixed combo used to advertise
        // no offer at all (identical-or-none), so a
        // free-tier + one-time-credit chain read as
        // unlabelled. Worst case wins: any one-time member
        // makes the combo one-time credit, card/deposit
        // sits below one-time, and the grant/note survive
        // only when every member states them identically.
        let offer =
            |access: Option<&str>, kind: Option<&str>, grant: Option<u64>, note: Option<&str>| {
                vibe_router_core::StatedOffer::derive(
                    access,
                    kind,
                    Some(true),
                    grant,
                    note.map(str::to_string),
                    None,
                    None,
                    None,
                )
            };
        let registry_with = |members: Vec<(&str, Option<vibe_router_core::StatedOffer>)>| {
            let names: Vec<String> = members.iter().map(|(id, _)| format!("{id}/m")).collect();
            let r = Registry::from_config(&cfg(
                vec![],
                vec![ComboConfig {
                    name: "mixed".into(),
                    description: None,
                    models: names,
                    ..Default::default()
                }],
            ));
            for (id, stated) in members {
                let mut p = build_provider(&provider(id, vec!["m"], false));
                p.models[0].free = Some(true);
                p.models[0].stated_offer = stated;
                r.set_runtime_provider(p);
            }
            r.list()
                .into_iter()
                .find(|m| m.id == "mixed")
                .expect("combo listed")
                .stated_offer
        };
        // Mixed free + one-time: one-time, no grant/note
        // (not identical across members).
        let mixed = registry_with(vec![
            (
                "a",
                offer(Some("truly_free"), Some("free_tier"), None, None),
            ),
            (
                "b",
                offer(
                    Some("credits_only"),
                    Some("free_credits"),
                    Some(5_000_000),
                    Some("weighted"),
                ),
            ),
        ])
        .expect("mixed combo states an offer");
        assert_eq!(mixed.kind.as_str(), "one_time_credit");
        assert_eq!(mixed.grant_tokens_total, None);
        assert_eq!(mixed.note, None);
        // Identical one-time members keep grant + note.
        let identical = registry_with(vec![
            (
                "a",
                offer(
                    Some("credits_only"),
                    Some("free_credits"),
                    Some(500_000),
                    Some("per model"),
                ),
            ),
            (
                "b",
                offer(
                    Some("credits_only"),
                    Some("free_credits"),
                    Some(500_000),
                    Some("per model"),
                ),
            ),
        ])
        .expect("identical combo states an offer");
        assert_eq!(identical.kind.as_str(), "one_time_credit");
        assert_eq!(identical.grant_tokens_total, Some(500_000));
        assert_eq!(identical.note.as_deref(), Some("per model"));
        // Differing grants: one-time, grant/note dropped.
        let differing = registry_with(vec![
            (
                "a",
                offer(None, Some("free_credits"), Some(500_000), Some("x")),
            ),
            (
                "b",
                offer(None, Some("free_credits"), Some(5_000_000), Some("y")),
            ),
        ])
        .expect("differing combo states an offer");
        assert_eq!(differing.kind.as_str(), "one_time_credit");
        assert_eq!(differing.grant_tokens_total, None);
        assert_eq!(differing.note, None);
        // Card/deposit below one-time, above free tier.
        let card = registry_with(vec![
            (
                "a",
                offer(Some("truly_free"), Some("free_tier"), None, None),
            ),
            ("b", offer(Some("card_or_deposit"), None, None, None)),
        ])
        .expect("card combo states an offer");
        assert_eq!(card.kind.as_str(), "card_or_deposit");
        let card_credit = registry_with(vec![
            ("a", offer(Some("card_or_deposit"), None, None, None)),
            ("b", offer(None, Some("signup credits"), None, None)),
        ])
        .expect("card+credit combo states an offer");
        assert_eq!(card_credit.kind.as_str(), "one_time_credit");
    }

    #[test]
    fn identity_fingerprint_tracks_credential_shape_not_secret_values() {
        // Auth scheme / header names are identity (they can change
        // which account answers at the same URL); secret values
        // are not, and must never enter the fingerprint.
        let base = Registry::from_config(&cfg(vec![provider("a", vec!["x"], false)], vec![]));
        let base_fp = base.identity_fingerprint();

        let mut header_auth = build_provider(&provider("a", vec!["x"], false));
        header_auth.auth = vibe_router_core::Auth::Header {
            name: "x-api-key".into(),
            scheme: vibe_router_core::HeaderScheme::Raw,
            key_pool: vibe_router_core::KeyPool::single(vibe_router_core::SecretRef::Literal(
                "sekrit-one".into(),
            )),
        };
        let r = Registry::from_config(&AppConfig::minimal());
        r.set_runtime_provider(header_auth.clone());
        let header_fp = r.identity_fingerprint();
        assert_ne!(base_fp, header_fp, "auth scheme/header change is identity");
        assert!(
            !header_fp.contains("sekrit-one"),
            "secret value in fingerprint"
        );

        // Rotating only the secret value does not move it.
        let mut rotated = header_auth.clone();
        rotated.auth = vibe_router_core::Auth::Header {
            name: "x-api-key".into(),
            scheme: vibe_router_core::HeaderScheme::Raw,
            key_pool: vibe_router_core::KeyPool::single(vibe_router_core::SecretRef::Literal(
                "sekrit-two".into(),
            )),
        };
        let r2 = Registry::from_config(&AppConfig::minimal());
        r2.set_runtime_provider(rotated);
        assert_eq!(header_fp, r2.identity_fingerprint());

        // Adding a configured header moves it; its value never
        // enters in plaintext (wave 82: a digest of the stated
        // value does, so a value-only change purges too).
        let mut with_header = header_auth.clone();
        with_header
            .transport
            .headers
            .push(("x-routing".into(), "sekrit-three".into()));
        let r3 = Registry::from_config(&AppConfig::minimal());
        r3.set_runtime_provider(with_header);
        let fp3 = r3.identity_fingerprint();
        assert_ne!(header_fp, fp3, "header name change is identity");
        assert!(!fp3.contains("sekrit-three"), "header value in fingerprint");

        // Same header name, different stated value: different
        // fingerprint, neither value in plaintext.
        let mut other_value = header_auth;
        other_value
            .transport
            .headers
            .push(("x-routing".into(), "sekrit-four".into()));
        let r4 = Registry::from_config(&AppConfig::minimal());
        r4.set_runtime_provider(other_value);
        let fp4 = r4.identity_fingerprint();
        assert_ne!(fp3, fp4, "header value change is identity");
        assert!(!fp4.contains("sekrit-four"), "header value in fingerprint");
        assert!(!fp4.contains("sekrit-three"), "header value in fingerprint");

        // Duplicate header names: declaration order matters, so
        // swapping the two stated values moves the fingerprint
        // and neither value appears in plaintext.
        let dup_fp = |values: [&str; 2]| {
            let mut provider = build_provider(&provider("a", vec!["x"], false));
            for value in values {
                provider
                    .transport
                    .headers
                    .push(("x-routing".into(), value.into()));
            }
            let registry = Registry::from_config(&AppConfig::minimal());
            registry.set_runtime_provider(provider);
            registry.identity_fingerprint()
        };
        let ab = dup_fp(["tenant-alpha", "tenant-beta"]);
        let ba = dup_fp(["tenant-beta", "tenant-alpha"]);
        assert_ne!(ab, ba, "swapped duplicate header values are identity");
        assert_eq!(ab, dup_fp(["tenant-alpha", "tenant-beta"]), "stable");
        for fp in [&ab, &ba] {
            assert!(!fp.contains("tenant-alpha"), "header value in fingerprint");
            assert!(!fp.contains("tenant-beta"), "header value in fingerprint");
        }
    }

    #[test]
    fn single_key_provider_resolves_single_account_wave90() {
        // Wave 90 batch A (F3): a one-key pool has exactly
        // one account state, like a pool-less provider, so
        // provider-scope quota/402 cooling gates on it;
        // a multi-key pool does not (its other keys are
        // untested on a non-rotating 402). Both resolve
        // sites (combo member and direct) agree.
        let mut multi = provider("multi", vec!["x"], false);
        multi.auth.secret = String::new();
        multi.auth.secrets = vec!["k1".into(), "k2".into()];
        let mut keyless = provider("keyless", vec!["x"], false);
        keyless.auth.secret = String::new();
        let r = Registry::from_config(&cfg(
            vec![provider("single", vec!["x"], false), multi, keyless],
            vec![ComboConfig {
                name: "chain".into(),
                description: None,
                models: vec!["single/x".into(), "multi/x".into(), "keyless/x".into()],
                ..Default::default()
            }],
        ));
        let flags: Vec<(String, bool)> = match r.resolve("chain").unwrap() {
            Resolution::Chain(cs) => cs
                .iter()
                .map(|c| (c.model.clone(), c.provider_pool_less))
                .collect(),
            Resolution::Single(c) => vec![(c.model, c.provider_pool_less)],
        };
        assert_eq!(
            flags,
            vec![
                ("single/x".to_string(), true),
                ("multi/x".to_string(), false),
                ("keyless/x".to_string(), true),
            ]
        );
        for (model, want) in [("single/x", true), ("multi/x", false), ("keyless/x", true)] {
            match r.resolve(model).unwrap() {
                Resolution::Single(c) => assert_eq!(c.provider_pool_less, want, "{model}"),
                Resolution::Chain(_) => panic!("{model} resolves single"),
            }
        }
    }
}
