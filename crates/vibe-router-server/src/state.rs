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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use vibe_router_config::{AppConfig, ConfigClassifier};
use vibe_router_core::{HardwareProfile, RuntimeProfile};
use vibe_router_health::HealthState;
use vibe_router_providers::{HttpUpstream, ProxyEntry, ProxyTag, Registry};
use vibe_router_routing::{BudgetGate, Policy, Router};
use vibe_router_storage::{ProxyRecord, SqliteStore, StorageBackend, Store, UsageRecord};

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
    /// Auth may be re-resolved from a reloaded config.
    pub auth: Mutex<Auth>,
    /// Admin key set for `/api/*` (`server.admin_keys` /
    /// `server.admin_key_env`). `None` means no admin keys are configured
    /// and admin routes fall back to the inference keys (with a startup
    /// warning), preserving the single-key dashboard setup.
    pub admin_auth: Mutex<Option<Auth>>,
    /// `host:port` the server is (or will be) bound to, for display.
    pub bind_addr: String,
    pub config_path: Option<String>,
    /// Configured role assignments, if specified in configuration.
    pub roles: RwLock<Option<vibe_router_config::RolesConfig>>,
    /// In-memory LRU prompt/response cache.
    pub cache: Arc<vibe_router_cache::PromptCache>,
    /// Whether the cache is consulted at all (`[cache] enabled = true`).
    pub cache_enabled: bool,
    /// Whether streaming responses may be cached (`[cache] stream_cache = true`).
    pub stream_cache_enabled: bool,
    /// Hardware profile and runtime mode (VPS, Portable, Workstation).
    pub hardware_profile: HardwareProfile,
    /// When false (default), runtime-authored providers/proxies may not target
    /// loopback, link-local, or private networks (SSRF guard).
    pub allow_local_upstreams: AtomicBool,
    /// Daily spend cap + cached recorded-spend total. Shared across
    /// router rebuilds so a config reload updates the cap in place
    /// and the spend cache survives.
    pub budget: Arc<DailyBudget>,
}

/// The daily-budget gate: operator cap plus a cached spend total.
///
/// The driver asks synchronously on every request, so the answer
/// comes from this cache; [`DailyBudget::refresh`] re-reads recorded
/// spend from storage at most every 30 seconds (and immediately on
/// UTC day rollover), keeping the DB off the per-request path.
pub struct DailyBudget {
    cap_micros: Mutex<Option<u64>>,
    cached: Mutex<Option<CachedSpend>>,
}

struct CachedSpend {
    /// UTC day start (unix seconds) the total belongs to.
    day_start: i64,
    refreshed_at: Instant,
    spend_micros: u64,
}

/// How long a cached spend total may answer before a refresh.
const BUDGET_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

impl DailyBudget {
    pub fn new(cap_micros: Option<u64>) -> Self {
        Self {
            cap_micros: Mutex::new(cap_micros),
            cached: Mutex::new(None),
        }
    }

    /// Update the cap from a reloaded config.
    pub fn set_cap(&self, cap_micros: Option<u64>) {
        *self.cap_micros.lock() = cap_micros;
    }

    /// Re-read today's recorded spend when the cache is stale
    /// (older than the refresh interval, from a previous UTC day,
    /// or never filled). No-op while the cap is disabled. A storage
    /// error keeps the last known total and logs — the gate fails
    /// open on a storage hiccup rather than bricking routing, and
    /// the next refresh retries.
    pub async fn refresh(&self, backend: &Arc<dyn StorageBackend>) {
        if self.cap_micros.lock().is_none() {
            return;
        }
        let day_start = utc_day_start(now_unix_secs());
        {
            let cached = self.cached.lock();
            if let Some(c) = cached.as_ref() {
                if c.day_start == day_start && c.refreshed_at.elapsed() < BUDGET_REFRESH_INTERVAL {
                    return;
                }
            }
        }
        match backend.get_spend_micros_since(day_start).await {
            Ok(spend_micros) => {
                *self.cached.lock() = Some(CachedSpend {
                    day_start,
                    refreshed_at: Instant::now(),
                    spend_micros,
                });
            }
            Err(e) => {
                tracing::warn!("daily-budget spend refresh failed, keeping last known total: {e}");
            }
        }
    }
}

impl BudgetGate for DailyBudget {
    fn over_budget(&self) -> bool {
        let Some(cap) = *self.cap_micros.lock() else {
            return false;
        };
        let cached = self.cached.lock();
        match cached.as_ref() {
            // A total from a previous UTC day says nothing about
            // today; the pre-route refresh replaces it. Never-yet-
            // refreshed likewise answers open — routes refresh
            // before routing whenever a cap is configured.
            Some(c) if c.day_start == utc_day_start(now_unix_secs()) => c.spend_micros >= cap,
            _ => false,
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

/// Client-facing API key checking.
#[derive(Debug, Clone)]
pub enum Auth {
    /// No keys configured: open service, intended for loopback use.
    Open,
    Keys(Vec<String>),
}

impl Auth {
    /// Resolve configured keys plus any `api_key_env` names into the active
    /// set. A named-but-missing env var is a startup error rather than a
    /// silent hole in the auth check. Only explicitly configured sources are
    /// accepted — no implicit environment variables, no token-file fallback.
    pub fn from_config(cfg: &AppConfig) -> Result<Self, String> {
        let mut keys: Vec<String> = cfg
            .server
            .api_keys
            .iter()
            .filter(|k| !k.trim().is_empty())
            .cloned()
            .collect();
        for name in &cfg.server.api_key_env {
            match std::env::var(name) {
                Ok(v) if !v.trim().is_empty() => keys.push(v),
                Ok(_) => return Err(format!("`{name}` is set but empty")),
                Err(_) => {
                    return Err(format!(
                        "`server.api_key_env` names `{name}`, which is not set"
                    ))
                }
            }
        }

        Ok(if keys.is_empty() {
            Auth::Open
        } else {
            Auth::Keys(keys)
        })
    }

    /// Resolve the admin key set (`server.admin_keys` /
    /// `server.admin_key_env`). Returns `None` when no admin keys are
    /// configured: admin routes then fall back to the inference keys (with
    /// a startup warning), preserving the single-key dashboard setup.
    pub fn from_admin_config(cfg: &AppConfig) -> Result<Option<Self>, String> {
        let mut keys: Vec<String> = cfg
            .server
            .admin_keys
            .iter()
            .filter(|k| !k.trim().is_empty())
            .cloned()
            .collect();
        for name in &cfg.server.admin_key_env {
            match std::env::var(name) {
                Ok(v) if !v.trim().is_empty() => keys.push(v),
                Ok(_) => return Err(format!("`{name}` is set but empty")),
                Err(_) => {
                    return Err(format!(
                        "`server.admin_key_env` names `{name}`, which is not set"
                    ))
                }
            }
        }
        Ok(if keys.is_empty() {
            None
        } else {
            Some(Auth::Keys(keys))
        })
    }

    pub fn enabled(&self) -> bool {
        matches!(self, Auth::Keys(_))
    }

    /// Constant-time check against configured keys.
    pub fn verify(&self, presented: Option<&str>) -> bool {
        let Auth::Keys(keys) = self else {
            return true; // open mode
        };
        let Some(presented) = presented else {
            return false;
        };
        let mut matched = false;
        for key in keys {
            if ct_eq(key.as_bytes(), presented.as_bytes()) {
                matched = true;
            }
        }
        matched
    }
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
        apply_rate_limits(&health, cfg);
        let registry = Arc::new(Registry::from_config(cfg));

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
        let store: Arc<dyn Store> = sqlite.clone();
        let backend: Arc<dyn StorageBackend> = sqlite.clone();

        // Restore runtime-authored state so the dashboard survives restarts.
        for rc in store.list_combos().unwrap_or_default() {
            registry.set_runtime_combo(vibe_router_core::Combo {
                name: rc.name,
                description: rc.description,
                models: rc.models,
                strategy: Default::default(),
            });
        }
        for rp in store.list_providers().unwrap_or_default() {
            let p_cfg = provider_from_runtime(&rp);
            registry.set_runtime_provider(vibe_router_providers::build_provider(&p_cfg));
        }
        for (alias, target) in backend.get_aliases().await.unwrap_or_default() {
            registry.set_alias(alias, target);
        }
        for pr in backend.get_proxies().await.unwrap_or_default() {
            registry.proxies().add(proxy_entry_from_record(&pr));
        }
        if cfg.server.auto_discover_proxies {
            registry.proxies().auto_discover_local_proxies();
        }

        let budget = Arc::new(DailyBudget::new(cfg.limits.daily_budget_micros));
        let router = Arc::new(build_router(
            cfg,
            registry.clone(),
            health.clone(),
            budget.clone(),
        ));

        // An explicit `cache.max_memory_mb` always wins; `None` defers to
        // the hardware profile (e.g. 4 MB on VPS, 256 MB on workstation).
        let cache_mb = cfg
            .cache
            .max_memory_mb
            .unwrap_or(hardware_profile.cache_capacity_mb);
        let cache = Arc::new(vibe_router_cache::PromptCache::new(
            cache_mb * 1024 * 1024,
            Duration::from_secs(cfg.cache.ttl_seconds),
        ));

        Ok(Self {
            router: RwLock::new(router),
            registry,
            health,
            store,
            backend,
            sqlite,
            auth: Mutex::new(auth),
            admin_auth: Mutex::new(admin_auth),
            bind_addr: cfg.bind_addr(),
            config_path: None,
            roles: RwLock::new(cfg.roles.clone()),
            cache,
            cache_enabled: cfg.cache.enabled,
            stream_cache_enabled: cfg.cache.stream_cache,
            hardware_profile,
            allow_local_upstreams: AtomicBool::new(cfg.server.allow_local_upstreams),
            budget,
        })
    }

    pub fn with_config_path(mut self, path: Option<String>) -> Self {
        self.config_path = path;
        self
    }

    pub fn router(&self) -> Arc<AppRouter> {
        self.router.read().clone()
    }

    pub fn allow_local_upstreams(&self) -> bool {
        self.allow_local_upstreams.load(Ordering::Relaxed)
    }

    /// Refresh the cached daily-spend total if stale. Called before
    /// routing so the budget gate answers from current recorded
    /// spend; throttled inside to one storage read per interval.
    pub async fn refresh_budget(&self) {
        self.budget.refresh(&self.backend).await;
    }

    /// Record one request exactly once, priced by the storage owner. Returns
    /// the stored cost in micro-dollars for telemetry headers.
    pub async fn record_usage(&self, rec: UsageRecord) -> u64 {
        self.backend.record_usage(&rec).await.unwrap_or(0)
    }

    /// Rebuild from fresh config: auth re-resolved, rate limits re-applied,
    /// registry reloaded in place (the transport and router both point at
    /// that one Arc), then the router swapped so classifier rules and policy
    /// budgets take effect. Health and storage are deliberately untouched.
    pub fn swap_config(&self, cfg: &AppConfig) -> Result<(), String> {
        *self.auth.lock() = Auth::from_config(cfg)?;
        *self.admin_auth.lock() = Auth::from_admin_config(cfg)?;
        apply_rate_limits(&self.health, cfg);
        *self.roles.write() = cfg.roles.clone();
        self.allow_local_upstreams
            .store(cfg.server.allow_local_upstreams, Ordering::Relaxed);
        self.budget.set_cap(cfg.limits.daily_budget_micros);
        self.registry.reload(cfg);
        let router = Arc::new(build_router(
            cfg,
            self.registry.clone(),
            self.health.clone(),
            self.budget.clone(),
        ));
        *self.router.write() = router;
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
fn apply_rate_limits(health: &HealthState, cfg: &AppConfig) {
    use vibe_router_config::RateLimitScope;
    for (model, limit) in &cfg.limits.rate_limits {
        match limit.scope {
            RateLimitScope::RequestsPerMinute => {
                health.set_rpm(model, limit.limit, limit.safety_margin_pct);
            }
        }
    }
}

fn build_router(
    cfg: &AppConfig,
    registry: Arc<Registry>,
    health: Arc<HealthState>,
    budget: Arc<DailyBudget>,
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
            .with_health(health.clone())
            .with_allow_local_upstreams(cfg.server.allow_local_upstreams),
    );
    Router::new(
        registry,
        health,
        classifier,
        upstream,
        policy_from_config(cfg),
    )
    .with_budget_gate(budget)
}

fn policy_from_config(cfg: &AppConfig) -> Policy {
    Policy {
        request_budget: Duration::from_millis(cfg.strategy.request_budget_ms),
        connect_timeout: Duration::from_millis(cfg.strategy.connect_timeout_ms),
        first_chunk_timeout: Duration::from_millis(cfg.strategy.first_chunk_timeout_ms),
        chunk_stall_timeout: Duration::from_millis(cfg.strategy.stall_timeout_ms),
        default_retry_delay: DEFAULT_RETRY_DELAY,
        combo_latency_ordering: cfg.server.combo_latency_ordering,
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
            scheme: match rp.auth_scheme.as_deref().unwrap_or("Bearer") {
                "Bearer" | "bearer" => vibe_router_config::AuthScheme::Bearer,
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
            })
            .collect(),
        passthrough: rp.passthrough,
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
            })
            .collect(),
        passthrough: p.passthrough,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AppConfig {
        AppConfig::minimal()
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
            }],
            passthrough: false,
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
            }],
            passthrough: false,
        }];
        c.router.providers = c.providers.clone();
        let state = AppState::build(&c, None).await.unwrap();
        assert!(state.registry.combo("restored").is_some());
        use vibe_router_core::ModelRegistry;
        assert!(state.registry.resolve("restored").is_ok());
        std::fs::remove_dir_all(dir).ok();
    }
}
