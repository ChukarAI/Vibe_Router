//! Configuration for Vibe Router.
//!
//! Static configuration lives in TOML; secrets are resolved from the
//! environment at request time and never appear in config objects. Hot reload
//! is driven by the server (mtime poll -> `AppState::swap_config`), which keeps
//! the last good config serving if a reload fails to parse or validate.
//!
//! Depends on: vibe-router-core. Nothing else.

#![forbid(unsafe_code)]

mod classify;
pub mod connect;
mod error;
pub mod schema;

pub use classify::ConfigClassifier;
pub use error::{ConfigError, ConfigResult};
pub use schema::{
    alert_ip_always_blocked, alert_ip_non_public, alert_ip_non_public_resolved,
    normalize_cors_origin, presentable_server_key, valid_bind_host, valid_header_name,
    valid_header_value, valid_http_url, validate_alert_webhook_url, AffinityConfig, AlertsConfig,
    AuthConfig, AuthScheme, CacheConfig, CavemanConfig, CavemanLevel, ComboConfig, ErrorRule,
    ErrorRuleMatch, GuardrailsConfig, GuardrailsInjectionAction, GuardrailsPiiAction, LimitsConfig,
    ModelConfig, PerApiKeyConfig, ProviderBilling, ProviderConfig, RateLimitConfig, RateLimitScope,
    ResponseHealingConfig, RetryConfig, RetryEntry, RoleConfig, RolesConfig, RouterConfig,
    RtkConfig, ServerConfig, StorageConfig, StrategyConfig, TraceContextConfig, UsageConfig,
    WireFormatSerde, MAX_CONFIG_BYTES,
};

/// A fully loaded, validated configuration plus the secret environment.
///
/// `Debug` is manual and delegates to the redacting impls of the
/// nested config types: this struct duplicates the secret-bearing
/// sections (once at the top level, once inside `router`), and a
/// derived impl would print every literal key twice.
#[derive(Clone)]
pub struct AppConfig {
    pub router: RouterConfig,
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub limits: LimitsConfig,
    pub strategy: StrategyConfig,
    pub cache: CacheConfig,
    pub caveman: CavemanConfig,
    pub rtk: RtkConfig,
    pub guardrails: GuardrailsConfig,
    pub response_healing: ResponseHealingConfig,
    pub trace_context: TraceContextConfig,
    pub usage: UsageConfig,
    pub alerts: AlertsConfig,
    pub providers: Vec<ProviderConfig>,
    pub combos: Vec<ComboConfig>,
    pub roles: Option<RolesConfig>,
    /// Where the TOML was loaded from (for display in `status`).
    pub source_path: Option<String>,
}

impl AppConfig {
    /// Load from a TOML file, resolving `env:` secret references against the
    /// process environment.
    pub fn load(path: &str) -> ConfigResult<Self> {
        let router = RouterConfig::load(path)?;
        let source_path = Some(path.to_string());
        Ok(Self {
            server: router.server.clone(),
            storage: router.storage.clone(),
            limits: router.limits.clone(),
            strategy: router.strategy.clone(),
            cache: router.cache.clone(),
            caveman: router.caveman.clone(),
            rtk: router.rtk.clone(),
            guardrails: router.guardrails.clone(),
            response_healing: router.response_healing.clone(),
            trace_context: router.trace_context.clone(),
            usage: router.usage.clone(),
            alerts: router.alerts.clone(),
            providers: router.providers.clone(),
            combos: router.combos.clone(),
            roles: router.roles.clone(),
            router,
            source_path,
        })
    }

    /// Parse from inline TOML text (used by tests and `config validate`).
    pub fn parse_str(toml: &str) -> ConfigResult<Self> {
        let router = RouterConfig::parse_str(toml)?;
        Ok(Self {
            server: router.server.clone(),
            storage: router.storage.clone(),
            limits: router.limits.clone(),
            strategy: router.strategy.clone(),
            cache: router.cache.clone(),
            caveman: router.caveman.clone(),
            rtk: router.rtk.clone(),
            guardrails: router.guardrails.clone(),
            response_healing: router.response_healing.clone(),
            trace_context: router.trace_context.clone(),
            usage: router.usage.clone(),
            alerts: router.alerts.clone(),
            providers: router.providers.clone(),
            combos: router.combos.clone(),
            roles: router.roles.clone(),
            router,
            source_path: None,
        })
    }

    /// Minimum viable config: zero providers, zero combos,
    /// no auth, every section at its built-in default. This
    /// is the missing-default-config shape (no
    /// `./vibe-router.toml` found: serve starts empty and
    /// the dashboard onboarding takes over) and the base
    /// unit tests that only exercise routing build on.
    /// There is no `--no-config` flag.
    pub fn minimal() -> Self {
        Self {
            server: ServerConfig::default(),
            storage: StorageConfig::default(),
            limits: LimitsConfig::default(),
            strategy: StrategyConfig::default(),
            cache: CacheConfig::default(),
            caveman: CavemanConfig::default(),
            rtk: RtkConfig::default(),
            guardrails: GuardrailsConfig::default(),
            response_healing: ResponseHealingConfig::default(),
            trace_context: TraceContextConfig::default(),
            usage: UsageConfig::default(),
            alerts: AlertsConfig::default(),
            providers: Vec::new(),
            combos: Vec::new(),
            roles: None,
            router: RouterConfig::default(),
            source_path: None,
        }
    }

    /// Bind address for the HTTP server.
    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.server.host, self.server.port)
    }

    /// Client-facing endpoint URL (`http://host:port/v1`) for
    /// display surfaces like `GET /api/status`. Unlike
    /// [`Self::bind_addr`] this is a URL: IPv6 hosts are bracketed
    /// (`http://[::1]:20128/v1`, not the invalid
    /// `http://::1:20128/v1` the bare bind form produced), and
    /// wildcard binds map to loopback, matching the CLI's
    /// `resolve_endpoint`.
    pub fn endpoint_url(&self) -> String {
        let host = schema::normalize_host_value(self.server.host.trim());
        let host = match host.as_str() {
            "0.0.0.0" | "" => "127.0.0.1".to_string(),
            "::" => "[::1]".to_string(),
            h if h.contains(':') => format!("[{h}]"),
            h => h.to_string(),
        };
        format!("http://{host}:{}/v1", self.server.port)
    }

    /// [`connect::wildcard_bind_warning`] for this config's
    /// bind host: `Some` when [`Self::endpoint_url`] mapped
    /// a wildcard bind to loopback, so snippet/status
    /// surfaces can say the address is local-only.
    pub fn endpoint_warning(&self) -> Option<String> {
        connect::wildcard_bind_warning(&self.server.host)
    }

    /// Apply CLI `--host`/`--port` overrides on top of a loaded
    /// config. The host normalizes exactly like TOML loading
    /// (`[::1]` → `::1`), and both copies of the server section
    /// (top-level and inside `router`) move together. Startup and
    /// hot reload both call this: reload loads the raw file, so
    /// without reapplying, the restart-only check compared the
    /// file's host/port against the overridden built bind and
    /// warned `server.host/port` on every reload.
    pub fn apply_host_port_overrides(
        &mut self,
        host: Option<&str>,
        port: Option<u16>,
    ) -> Result<(), String> {
        // CLI overrides get the same validation as the config
        // file: `--port 0` used to bind ephemeral while
        // /api/status advertised port 0, and a padded or
        // bracketed-non-IPv6 `--host` failed later with a raw
        // bind error instead of naming the flag.
        if let Some(port) = port {
            if port == 0 {
                return Err("--port 0 is not allowed (it would bind an ephemeral port \
                     the advertised endpoint cannot name); pass a real port"
                    .to_string());
            }
        }
        let host = host.map(schema::normalize_host_value);
        if let Some(host) = &host {
            if !schema::valid_bind_host(host) {
                // The echoed flag value is operator text
                // (wave 122 batch C): a newline/ESC in
                // `--host` injected fake lines into the
                // startup log, the config-value twin.
                return Err(format!(
                    "--host `{}` is not a valid IP address or hostname \
                     (no surrounding whitespace; IPv6 may be bare or [bracketed])",
                    error::sanitize_error_text(host)
                ));
            }
        }
        if let Some(host) = host {
            self.server.host = host.clone();
            self.router.server.host = host;
        }
        if let Some(port) = port {
            self.server.port = port;
            self.router.server.port = port;
        }
        Ok(())
    }
}

/// Key-hygiene warnings shared by `config validate`, serve
/// startup, and hot reload (wave 78 batch C: these used to
/// warn only in validate, so a short / duplicate /
/// admin-identical key served silently forever, with no
/// lockout or delay on failed auth to blunt guessing).
/// Warning only, never an error; key values are never
/// printed. `env_lookup` resolves `*_key_env` names the same
/// way auth resolution does (trimmed, empties dropped).
pub fn key_hygiene_warnings(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let resolved = |literal: &[String], env_names: &[String]| -> Vec<String> {
        let mut keys: Vec<String> = literal
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        for name in env_names {
            // Never look up an invalid name (wave 88 batch
            // A): a code-built config naming `A=B` reached
            // `std::env::var` through the injected lookup.
            // Config load rejects such names; hygiene stays
            // warning-only and simply skips them.
            if !vibe_router_core::valid_env_name(name) {
                continue;
            }
            if let Some(value) = env_lookup(name) {
                let value = value.trim().to_string();
                if !value.is_empty() {
                    keys.push(value);
                }
            }
        }
        keys
    };
    let inference = resolved(&cfg.server.api_keys, &cfg.server.api_key_env);
    let admin = resolved(&cfg.server.admin_keys, &cfg.server.admin_key_env);
    let mut warnings = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        if inference.iter().any(|k| !seen.insert(k.as_str())) {
            warnings.push(
                "server.api_keys contains a duplicate key (duplicates share one \
                 identity and per-key limits)"
                    .to_string(),
            );
        }
    }
    if admin.iter().any(|k| inference.contains(k)) {
        warnings.push(
            "a server.admin_keys entry is identical to a server.api_keys entry: \
             the inference key also grants admin access — use distinct keys"
                .to_string(),
        );
    }
    if inference
        .iter()
        .chain(admin.iter())
        .any(|k| k.chars().count() < 16)
    {
        warnings.push(
            "a server key is very short (under 16 characters): use a long \
             random key"
                .to_string(),
        );
    }
    warnings
}

/// The `server.log_dir` dead-field warning (wave 83 batch C):
/// the field is accepted for compatibility and ignored —
/// nothing writes log files (usage lives in SQLite, process
/// logs go to the process stream, stderr via tracing) — but
/// it used to be silently swallowed, so an operator who set
/// it believed logs were landing in that directory. Warns
/// only when explicitly set (`Some`, including the old
/// default spelling `log_dir = "logs"`); absent stays
/// silent. The value is never echoed (config-supplied text
/// headed for a terminal). Shared by `config validate` and
/// `serve` startup so both name it identically.
pub fn log_dir_warning(cfg: &AppConfig) -> Option<String> {
    cfg.server.log_dir.as_ref().map(|_| {
        "server.log_dir is set but ignored: no log files are written there \
         (usage lives in SQLite; process logs go to stderr) — remove it \
         from the config"
            .to_string()
    })
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppConfig")
            .field("router", &self.router)
            .field("server", &self.server)
            .field("storage", &self.storage)
            .field("limits", &self.limits)
            .field("strategy", &self.strategy)
            .field("cache", &self.cache)
            .field("caveman", &self.caveman)
            .field("rtk", &self.rtk)
            .field("guardrails", &self.guardrails)
            .field("response_healing", &self.response_healing)
            .field("trace_context", &self.trace_context)
            .field("usage", &self.usage)
            .field("alerts", &self.alerts)
            .field("providers", &self.providers)
            .field("combos", &self.combos)
            .field("roles", &self.roles)
            .field("source_path", &self.source_path)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_app_config_secrets() {
        let cfg = AppConfig::parse_str(
            "[server]\napi_keys = [\"SENTINEL_APP_SERVER_KEY\"]\nadmin_keys = [\"SENTINEL_APP_ADMIN_KEY\"]\nremote_catalog_url = \"https://feed.example/c.json?token=SENTINEL_APP_CATALOG\"\n[[providers]]\nid = \"p\"\nbase_url = \"https://user:SENTINEL_APP_BASE@api.example/v1\"\napi_keys = [\"SENTINEL_APP_PROVIDER_KEY\"]\nheaders = [[\"X-Custom\", \"Bearer SENTINEL_APP_HEADER\"]]\n[providers.auth]\nsecret = \"SENTINEL_APP_SECRET\"\n",
        )
        .expect("valid config");
        let dbg = format!("{cfg:?}");
        for sentinel in [
            "SENTINEL_APP_SERVER_KEY",
            "SENTINEL_APP_ADMIN_KEY",
            "SENTINEL_APP_CATALOG",
            "SENTINEL_APP_BASE",
            "SENTINEL_APP_PROVIDER_KEY",
            "SENTINEL_APP_HEADER",
            "SENTINEL_APP_SECRET",
        ] {
            assert!(!dbg.contains(sentinel), "{sentinel} leaked in {dbg}");
        }
    }
    #[test]
    fn log_dir_warning_only_when_explicitly_set_wave83() {
        // Absent: silent (every existing config without the
        // field must not start warning).
        let cfg = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\n").unwrap();
        assert_eq!(cfg.server.log_dir, None);
        assert!(log_dir_warning(&cfg).is_none());
        // Explicit, including the old default value: warned,
        // value never echoed.
        for value in ["logs", "/var/log/SENTINEL_DIR", ""] {
            let cfg = AppConfig::parse_str(&format!(
                "[server]\nhost = \"127.0.0.1\"\nlog_dir = \"{value}\"\n"
            ))
            .unwrap();
            assert_eq!(cfg.server.log_dir.as_deref(), Some(value));
            let warning = log_dir_warning(&cfg).expect("explicit log_dir warns");
            assert!(
                warning.contains("server.log_dir is set but ignored"),
                "{warning}"
            );
            assert!(warning.contains("stderr"), "{warning}");
            assert!(!warning.contains("SENTINEL_DIR"), "value echoed: {warning}");
        }
    }

    #[test]
    fn key_hygiene_warnings_cover_short_duplicate_and_identical() {
        // Wave 78 batch C: serve/reload share these with
        // `config validate`; key values never print, and no
        // literal backslash from a botched line continuation.
        let cfg = AppConfig::parse_str(
            "[server]\napi_keys = [\"sk-dup\", \"sk-dup\"]\nadmin_keys = [\"sk-dup\"]\n",
        )
        .unwrap();
        let warnings = key_hygiene_warnings(&cfg, |_| None);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("duplicate")));
        assert!(warnings.iter().any(|w| w.contains("identical")));
        assert!(warnings.iter().any(|w| w.contains("very short")));
        assert!(warnings.iter().all(|w| !w.contains("sk-dup")));
        assert!(warnings.iter().all(|w| !w.contains('\\')), "{warnings:?}");
        // Env-resolved keys count too.
        let cfg =
            AppConfig::parse_str("[server]\napi_key_env = [\"VR_K\"]\nadmin_keys = [\"tiny\"]\n")
                .unwrap();
        let warnings = key_hygiene_warnings(&cfg, |_| Some("tiny".to_string()));
        assert!(warnings.iter().any(|w| w.contains("identical")));
        // Long distinct keys: clean.
        let cfg = AppConfig::parse_str(
            "[server]\napi_keys = [\"sk-inference-0123456789\"]\n\
             admin_keys = [\"sk-admin-0123456789abcd\"]\n",
        )
        .unwrap();
        assert!(key_hygiene_warnings(&cfg, |_| None).is_empty());
    }

    #[test]
    fn key_hygiene_never_looks_up_invalid_env_names_wave88() {
        // Wave 88 batch A: a code-built config naming `A=B`
        // reached `std::env::var` via the hygiene scan with
        // a name it rejects. Invalid names are never
        // looked up.
        let mut cfg = AppConfig::minimal();
        cfg.server.api_key_env = vec!["A=B".into(), "A\0B".into()];
        cfg.server.admin_key_env = vec!["MY-KEY".into()];
        let warnings = key_hygiene_warnings(&cfg, |name| std::env::var(name).ok());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn endpoint_url_brackets_ipv6_and_maps_wildcards_to_loopback() {
        let mut cfg = AppConfig::minimal();
        cfg.server.port = 20128;
        cfg.server.host = "::1".into();
        assert_eq!(cfg.endpoint_url(), "http://[::1]:20128/v1");
        // A bracketed spelling (CLI override before normalization,
        // or a direct field write) renders the same URL.
        cfg.server.host = "[::1]".into();
        assert_eq!(cfg.endpoint_url(), "http://[::1]:20128/v1");
        cfg.server.host = "::".into();
        assert_eq!(cfg.endpoint_url(), "http://[::1]:20128/v1");
        cfg.server.host = "0.0.0.0".into();
        assert_eq!(cfg.endpoint_url(), "http://127.0.0.1:20128/v1");
        cfg.server.host = "127.0.0.1".into();
        assert_eq!(cfg.endpoint_url(), "http://127.0.0.1:20128/v1");
        cfg.server.host = "router.lan".into();
        assert_eq!(cfg.endpoint_url(), "http://router.lan:20128/v1");
        for host in ["::1", "::", "0.0.0.0", "127.0.0.1"] {
            cfg.server.host = host.into();
            let url = cfg.endpoint_url();
            // No url crate in this crate's dev-deps: pin the shape
            // a URL parser needs (bracketed IPv6, single port).
            assert!(url.starts_with("http://"), "{url}");
            assert!(url.ends_with(":20128/v1"), "{url}");
            assert!(!url.contains("::1:"), "unbracketed IPv6 in {url}");
        }
    }

    #[test]
    fn host_port_overrides_normalize_and_move_both_copies() {
        // Startup shape: file says 127.0.0.1:20128, flags override.
        let mut cfg = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\nport = 20128\n")
            .expect("valid config");
        cfg.apply_host_port_overrides(Some("[::1]"), Some(20140))
            .unwrap();
        assert_eq!(cfg.server.host, "::1");
        assert_eq!(cfg.router.server.host, "::1");
        assert_eq!(cfg.server.port, 20140);
        assert_eq!(cfg.router.server.port, 20140);
        assert_eq!(cfg.bind_addr(), "::1:20140");

        // Reload shape: a fresh load of the same file, overrides
        // reapplied, compares equal to the built bind — no
        // spurious restart-only warning.
        let mut fresh = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\nport = 20128\n")
            .expect("valid config");
        fresh
            .apply_host_port_overrides(Some("[::1]"), Some(20140))
            .unwrap();
        assert_eq!(fresh.bind_addr(), cfg.bind_addr());

        // Absent flags leave the file values alone.
        let mut plain = AppConfig::minimal();
        let before = plain.bind_addr();
        plain.apply_host_port_overrides(None, None).unwrap();
        assert_eq!(plain.bind_addr(), before);
    }
}
