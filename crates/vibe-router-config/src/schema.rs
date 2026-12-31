//! The configuration schema.
//!
//! Everything behaviour-shaped is data here, not code: error classification,
//! retry policy, cooldown parameters and rate limits are all editable without
//! touching routing logic.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use vibe_router_core::WireFormat;

/// Largest config file [`RouterConfig::load`] will read
/// (wave 39 audit L3): gated on metadata before any content
/// is read, and the read itself is capped, so a stray huge
/// file at the config path cannot be slurped whole by the
/// loader or the hot-reload stamp. Real configs are
/// kilobytes; 4 MiB is generous headroom.
pub const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// Root of the TOML file.
///
/// `Debug` is manual (see the impls below): the tree holds literal
/// API keys, pinned header values, and credentialed URLs, none of
/// which a derived impl may print.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouterConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub strategy: StrategyConfig,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub combos: Vec<ComboConfig>,
    /// Ordered error-classification rules. First match wins, text before status.
    #[serde(default)]
    pub error_rules: Vec<ErrorRule>,
    /// Optional role assignments for orchestration tools (e.g. Vibe Assembly).
    #[serde(default)]
    pub roles: Option<RolesConfig>,
    /// In-memory prompt & response LRU cache.
    #[serde(default)]
    pub cache: CacheConfig,
    /// Caveman mode: an opt-in terse-style system directive.
    #[serde(default)]
    pub caveman: CavemanConfig,
    /// RTK compression: opt-in shrinking of oversized tool results.
    #[serde(default)]
    pub rtk: RtkConfig,
    /// Guardrails: opt-in PII / prompt-injection scanning.
    #[serde(default)]
    pub guardrails: GuardrailsConfig,
    /// Response healing: opt-in bounded syntax repair of
    /// JSON answers / tool arguments (`[response_healing]`).
    #[serde(default)]
    pub response_healing: ResponseHealingConfig,
    /// W3C trace-context propagation (`[trace_context]`):
    /// honor a client-sent `traceparent`/`tracestate` by
    /// forwarding it upstream and recording the trace id.
    /// On by default (the client explicitly sent a standard
    /// propagation header); `enabled = false` strips the
    /// headers at ingress and forwards/echoes/stores
    /// nothing.
    #[serde(default)]
    pub trace_context: TraceContextConfig,
    /// Client-stated request tags (`[usage]`): record the
    /// `x-vibe-tags` / `x-litellm-tags` header or body
    /// `metadata.tags` labels on the usage row for
    /// cost/usage attribution. On by default (the client
    /// explicitly stated the labels);
    /// `record_request_tags = false` refuses a tagged
    /// request with a loud 400 naming the switch, never
    /// silently drops the labels.
    #[serde(default)]
    pub usage: UsageConfig,
    /// Operator webhook alerts (`[alerts]`): opt-in, off by
    /// default (no `webhook_url` = no alerts, no worker).
    #[serde(default)]
    pub alerts: AlertsConfig,
    /// When true, custom `error_rules` fully replace the built-in defaults.
    /// When false (default), custom rules are merged ahead of the defaults so
    /// the baseline classification still applies to anything not overridden.
    #[serde(default)]
    pub replace_default_error_rules: bool,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            storage: StorageConfig::default(),
            limits: LimitsConfig::default(),
            strategy: StrategyConfig::default(),
            providers: Vec::new(),
            combos: Vec::new(),
            // A sensible baseline: rate limits and overload fall back; request
            // errors do not. See ARCHITECTURE.md.
            error_rules: default_error_rules(),
            roles: None,
            cache: CacheConfig::default(),
            caveman: CavemanConfig::default(),
            rtk: RtkConfig::default(),
            guardrails: GuardrailsConfig::default(),
            response_healing: ResponseHealingConfig::default(),
            trace_context: TraceContextConfig::default(),
            usage: UsageConfig::default(),
            alerts: AlertsConfig::default(),
            replace_default_error_rules: false,
        }
    }
}

/// Bare form of a host value: an exact bracketed IPv6 literal
/// (`[::1]`) loses its brackets; anything else is unchanged.
/// Shared by TOML loading and the CLI `--host` override so both
/// spellings compare equal against the built bind address.
pub(crate) fn normalize_host_value(host: &str) -> String {
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        if inner.parse::<std::net::Ipv6Addr>().is_ok() {
            return inner.to_string();
        }
    }
    host.to_string()
}

/// True when a bind host is a valid IP or a hostname the
/// resolver can be asked about: no surrounding whitespace,
/// all-numeric dotted strings must be real IPv4, bracketed
/// IPv6 must already be normalized to the bare form, and a
/// hostname is dot-joined labels of 1..=63 ASCII
/// alphanumerics/hyphens/underscores with no leading or
/// trailing hyphen and no empty label (wave 77 batch C:
/// `-bad-.example`, `a..b`, and `.localhost.` passed
/// validation and only failed at listen time, if at all).
/// One trailing root dot is allowed (`localhost.`, wave 80
/// batch C), as are underscore labels (`my_host`,
/// `_service.local`): hosts files and LAN DNS use both and
/// the resolver accepts them, so rejecting them only
/// blocked working binds. Shared by config validation and
/// the CLI `--host` override, which used to bypass it
/// entirely.
/// True when an id-like name (provider id, model id,
/// combo name) carries a control or bidi/zero-width
/// format character (wave 122 batch C): such a name
/// echoes raw into logs and the dashboard, and a
/// provider id with one silently loses its
/// `x-vibe-router-provider` header (not a valid
/// header value). Whitespace rules stay per-field;
/// this is only the invisible-character class.
fn id_has_control(name: &str) -> bool {
    name.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    })
}

pub fn valid_bind_host(host: &str) -> bool {
    if host.is_empty() || host != host.trim() || host.len() > 254 {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    // One trailing root dot: strip it for the label checks
    // (a second dot leaves an empty final label and fails).
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let numeric_dotted = host.chars().all(|c| c.is_ascii_digit() || c == '.');
    if numeric_dotted {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

/// True when a server key can actually be presented in an
/// `Authorization: Bearer` / `x-api-key` header and match:
/// visible ASCII only, no spaces, controls, or non-ASCII
/// (wave 77 batch C: such a key configured cleanly, then
/// could never authenticate — the presented header value is
/// trimmed and read as ASCII, so the server looked keyed
/// while every client was locked out, or an admin surface
/// silently fell back). Surrounding whitespace is trimmed
/// by both sides before this check, as before.
pub fn presentable_server_key(key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// True when a provider auth value is a literal secret that
/// can never be presented in the auth header (wave 81
/// batch C): `env:`/`file:` references resolve later and
/// are judged there, an empty literal is the keyless /
/// dropped-entry spelling, and a padded literal trims at
/// presentation like a server key.
/// True when a secret value is an `env:` reference naming
/// a variable that cannot exist (`env:A=B`, a NUL, `1KEY`):
/// it loaded cleanly and then never resolved (wave 88
/// batch A — `config validate` warned exit-0 for the
/// webhook spelling while serve failed resolving it).
/// Rejected at load naming the field, never echoing the
/// name, which may carry control characters.
fn invalid_env_secret_ref(value: &str) -> bool {
    matches!(
        vibe_router_core::parse_secret_reference(value),
        Some(vibe_router_core::SecretRef::Env(name))
            if !vibe_router_core::valid_env_name(&name)
    )
}

fn literal_auth_secret_unpresentable(value: &str) -> bool {
    vibe_router_core::parse_secret_reference(value).is_none()
        && !value.trim().is_empty()
        && !presentable_server_key(value)
}

/// Canonical form of one CORS origin, or `None` when the value
/// is not a bare `http(s)://host[:port]` origin. Shared by
/// config normalization/validation and the server's request
/// check, so both sides compare the same spelling a browser
/// sends in `Origin`: lowercase scheme and host, default port
/// dropped, one trailing slash dropped. Wildcards, userinfo,
/// paths, queries, and fragments are not origins and return
/// `None` — `*` in particular must never become an allowlist
/// entry (any site could then spend the operator's keys from
/// a visitor's browser).
pub fn normalize_cors_origin(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty()
        || rest.contains(['/', '?', '#', '@', ' ', '\\'])
        || rest.contains(char::is_whitespace)
    {
        return None;
    }
    // Split host and optional port; bracketed IPv6 keeps its
    // brackets, a bare IPv6 literal is not a valid origin host.
    let (host, port) = if let Some(inside) = rest.strip_prefix('[') {
        let (inside, after) = inside.split_once(']')?;
        if inside.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return None,
        };
        (format!("[{}]", inside.to_ascii_lowercase()), port)
    } else {
        match rest.rsplit_once(':') {
            Some((host, port)) => (host.to_ascii_lowercase(), Some(port)),
            None => (rest.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty()
        || host.starts_with(['.', '-'])
        || host.ends_with(['.', '-'])
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'[' | b']' | b':'))
    {
        return None;
    }
    let port = match port {
        None => None,
        Some(port) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let port: u32 = port.parse().ok()?;
            if port == 0 || port > 65_535 {
                return None;
            }
            // A browser omits the scheme's default port in
            // `Origin`; keeping it would never match.
            let default = if scheme == "https" { 443 } else { 80 };
            if port == default {
                None
            } else {
                Some(port)
            }
        }
    };
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

// ---------------------------------------------------------------------------
// Redacting Debug impls
//
// Config objects carry literal secrets (server/provider/auth keys,
// pinned header values, credentialed URLs). A derived `Debug`
// prints them verbatim into any log line or panic message that
// formats the config, so these types format manually: key lists
// show as a redacted count, header values drop to names, URLs go
// through core's redactor, and a secret *reference* (`env:NAME` /
// `file:/path`) shows as the reference — the name is not the
// secret, matching core `SecretRef`'s own Debug. Serialization is
// untouched.
// ---------------------------------------------------------------------------

/// One secret value for Debug: references show, literals redact.
fn redacted_secret(value: &str) -> String {
    match vibe_router_core::parse_secret_reference(value) {
        Some(reference) => format!("{reference:?}"),
        None if value.trim().is_empty() => String::new(),
        None => "<redacted>".to_string(),
    }
}

fn redacted_secrets(values: &[String]) -> Vec<String> {
    values.iter().map(|v| redacted_secret(v)).collect()
}

fn header_names(headers: &[(String, String)]) -> Vec<&str> {
    headers.iter().map(|(name, _)| name.as_str()).collect()
}

impl std::fmt::Debug for RouterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouterConfig")
            .field("server", &self.server)
            .field("storage", &self.storage)
            .field("limits", &self.limits)
            .field("strategy", &self.strategy)
            .field("providers", &self.providers)
            .field("combos", &self.combos)
            .field("error_rules", &self.error_rules)
            .field("roles", &self.roles)
            .field("cache", &self.cache)
            .field("caveman", &self.caveman)
            .field("rtk", &self.rtk)
            .field("guardrails", &self.guardrails)
            .field("response_healing", &self.response_healing)
            .field("trace_context", &self.trace_context)
            .field("usage", &self.usage)
            .field("alerts", &self.alerts)
            .field(
                "replace_default_error_rules",
                &self.replace_default_error_rules,
            )
            .finish()
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "api_keys",
                &format_args!("<redacted: {}>", self.api_keys.len()),
            )
            .field("api_key_env", &self.api_key_env)
            .field("allow_open_non_loopback", &self.allow_open_non_loopback)
            .field("allow_shared_database", &self.allow_shared_database)
            .field(
                "admin_keys",
                &format_args!("<redacted: {}>", self.admin_keys.len()),
            )
            .field("admin_key_env", &self.admin_key_env)
            .field("log_dir", &self.log_dir)
            .field("allow_local_upstreams", &self.allow_local_upstreams)
            .field("auto_discover_proxies", &self.auto_discover_proxies)
            .field("auto_discover_local", &self.auto_discover_local)
            .field(
                "remote_catalog_url",
                &self
                    .remote_catalog_url
                    .as_deref()
                    .map(vibe_router_core::redact_url_for_log),
            )
            .field(
                "remote_catalog_interval_secs",
                &self.remote_catalog_interval_secs,
            )
            .field("auto_combos", &self.auto_combos)
            .field("auto_free_only", &self.auto_free_only)
            .field("combo_latency_ordering", &self.combo_latency_ordering)
            .field("body_read_timeout_ms", &self.body_read_timeout_ms)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("max_concurrent_body_mb", &self.max_concurrent_body_mb)
            .field("max_connections", &self.max_connections)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .finish()
    }
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field(
                "base_url",
                &vibe_router_core::redact_url_for_log(&self.base_url),
            )
            .field("format", &self.format)
            .field("auth", &self.auth)
            .field("api_keys", &redacted_secrets(&self.api_keys))
            .field("key_strategy", &self.key_strategy)
            .field("headers", &header_names(&self.headers))
            .field("models", &self.models)
            .field("passthrough", &self.passthrough)
            .field("billing", &self.billing)
            .field("data_policy", &self.data_policy)
            .finish()
    }
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthConfig")
            .field("scheme", &self.scheme)
            .field("secret", &redacted_secret(&self.secret))
            .field("secrets", &redacted_secrets(&self.secrets))
            .field("api_keys", &redacted_secrets(&self.api_keys))
            .field("strategy", &self.strategy)
            .field("auth_cooldown_ms", &self.auth_cooldown_ms)
            .finish()
    }
}

/// Merge custom error rules with the built-in defaults. Custom rules take
/// precedence (evaluated first); defaults fill in anything not overridden.
/// With `replace = true`, only the custom rules are used.
fn merge_error_rules(custom: Vec<ErrorRule>, replace: bool) -> Vec<ErrorRule> {
    if replace {
        return custom;
    }
    let mut merged = custom;
    for d in default_error_rules() {
        if !merged.iter().any(|r| r.match_ == d.match_) {
            merged.push(d);
        }
    }
    merged
}

/// Directory containing the config file, made absolute against the
/// current CWD when the config path itself is relative (so a later
/// open cannot drift if the process working directory differs from
/// load time). `None` only when the path has no parent at all.
///
/// The config path is canonicalized first (wave 87 batch
/// C): a symlinked config anchored relative paths to the
/// link's directory instead of the target file's, opening
/// a different (empty) database than the config's own
/// directory names. Canonicalization also resolves
/// symlinked parent components. If it fails (the file was
/// deleted between load and anchoring) the lexical parent
/// below is the fallback, as before.
fn config_dir(config_path: &str) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(config_path) {
        if let Some(parent) = canonical.parent() {
            return Some(parent.to_path_buf());
        }
    }
    let parent = Path::new(config_path).parent()?;
    if parent.as_os_str().is_empty() {
        // Bare filename: the config sits in the CWD, which is also
        // the anchor relative paths already resolve against.
        return std::env::current_dir().ok();
    }
    if parent.is_absolute() {
        Some(parent.to_path_buf())
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(parent))
    }
}

/// The operator's home directory for `~` expansion (the
/// shared core helper, so sqlite paths and `file:` secret
/// refs expand identically).
fn home_dir() -> Option<String> {
    vibe_router_core::home_dir()
}

/// Expand a leading `~` / `~/` / `~\` in `raw` against
/// `home` (wave 80 batch C: `storage.sqlite_path =
/// "~/data/router.db"` created a literal `~` directory).
/// `~user/...` is not expanded (no passwd lookup) and any
/// other value passes through unchanged. A tilde path with
/// no home to expand against is a loud error naming the
/// field, never a literal-`~` fallback.
fn expand_tilde_path(raw: &str, home: Option<&str>) -> Result<String, String> {
    vibe_router_core::expand_tilde_home(raw, home).map_err(|_| {
        format!(
            "storage.sqlite_path `{}` starts with `~` but HOME is not set, \
             so it cannot be expanded; set HOME or state an absolute path",
            raw.trim()
        )
    })
}

/// Rewrite one relative path value in place against `dir`; values
/// that are not plain relative filesystem paths stay untouched.
fn resolve_path_value(value: &mut String, dir: &Path) {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed == ":memory:"
        || trimmed.contains("{{PORTABLE_ROOT}}")
        || trimmed == "~"
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || Path::new(trimmed).is_absolute()
    {
        return;
    }
    *value = dir.join(trimmed).to_string_lossy().into_owned();
}

/// Rewrite a `file:<relative>` secret reference against `dir`
/// and a `file:~...` reference against the home directory;
/// `env:` references, literals, and absolute `file:` paths are
/// untouched.
fn resolve_secret_ref(value: &mut String, dir: &Path) {
    // The shared parser, so ` FILE:keys/k ` anchors exactly like
    // `file:keys/k` instead of resolving against the process CWD.
    let Some(vibe_router_core::SecretRef::File(rest)) =
        vibe_router_core::parse_secret_reference(value)
    else {
        return;
    };
    // `file:~/key`, `file:~`, and `file:~\key` anchor to
    // home, never to the config directory (wave 85 batch
    // B: the first stayed a literal `~` path, the other
    // two anchored under the config dir). With no home to
    // expand against the reference stays as written and
    // the shared secret reader refuses it loudly naming
    // the path, instead of silently reading under the
    // config directory.
    match vibe_router_core::expand_tilde_home(&rest, home_dir().as_deref()) {
        Ok(expanded) if expanded != rest => {
            *value = format!("file:{expanded}");
            return;
        }
        Ok(_) => {}
        Err(_) => return,
    }
    let mut path = rest.clone();
    resolve_path_value(&mut path, dir);
    if path != rest {
        *value = format!("file:{path}");
    }
}

impl RouterConfig {
    pub fn load(path: &str) -> ConfigResult<Self> {
        // Error messages echo the path; keep a
        // control-carrying file name inert (wave 121
        // batch C). The open below uses the raw path.
        let shown_path = crate::error::sanitize_error_text(path);
        // Open through the shared regular-file opener
        // (wave 87 batch C): metadata-check-then-open left
        // a TOCTOU window where a config path swapped for
        // a FIFO blocked forever on open. O_NONBLOCK +
        // handle re-check makes it a fast refusal;
        // `/dev/stdin`-style piping stays refused loudly.
        // The length gate reads the opened handle's
        // metadata (wave 39 audit L3): an over-cap file is
        // refused without reading it, and the read is
        // capped at cap+1 as the second lock, so a file
        // growing after the gate still cannot be slurped
        // unbounded.
        let file = vibe_router_core::open_regular_file(Path::new(path)).map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidData {
                ConfigError::invalid(format!(
                    "config `{shown_path}` is not a regular file; a regular file is required \
                     (a FIFO, device, or directory cannot be loaded as config)"
                ))
            } else {
                ConfigError::read(path, e)
            }
        })?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > MAX_CONFIG_BYTES {
            return Err(ConfigError::invalid(format!(
                "config `{shown_path}` is {len} bytes, over the 4 MiB cap"
            )));
        }
        let raw = {
            use std::io::Read;
            let mut raw = String::new();
            file.take(MAX_CONFIG_BYTES + 1)
                .read_to_string(&mut raw)
                .map_err(|e| ConfigError::read(path, e))?;
            if raw.len() as u64 > MAX_CONFIG_BYTES {
                return Err(ConfigError::invalid(format!(
                    "config `{shown_path}` is over the 4 MiB cap"
                )));
            }
            raw
        };
        let mut cfg: Self = toml::from_str(&raw).map_err(|e| ConfigError::parse(path, e))?;
        cfg.error_rules = merge_error_rules(cfg.error_rules, cfg.replace_default_error_rules);
        cfg.normalize_host();
        cfg.normalize_cors_origins();
        cfg.normalize_data_policy();
        cfg.normalize_sqlite_path();
        cfg.expand_home_sqlite_path()?;
        cfg.resolve_relative_paths(path);
        cfg.validate()?;
        Ok(cfg)
    }

    /// Anchor relative filesystem paths in the config to the config
    /// file's directory instead of the process CWD. Hosts that launch
    /// the binary with an arbitrary working directory (MCP hosts,
    /// TUI/CLI invocations from elsewhere, service managers) pass an
    /// absolute `--config`; resolving `sqlite_path` against the CWD
    /// there opened a different, empty database than the server's —
    /// silent wrong-DB reads. The same applies to `file:` secret
    /// references. Absolute paths, `:memory:`/empty (ephemeral),
    /// `{{PORTABLE_ROOT}}` placeholders (expanded later against the
    /// portable root) are left as written (the sqlite path was
    /// already trimmed at load); `~/…` was
    /// already expanded against the home directory. With no
    /// config file (`parse_str` /
    /// minimal defaults) nothing is rewritten and the CWD remains
    /// the anchor, as before.
    fn resolve_relative_paths(&mut self, config_path: &str) {
        let Some(dir) = config_dir(config_path) else {
            return;
        };
        resolve_path_value(&mut self.storage.sqlite_path, &dir);
        if let Some(secret) = &mut self.alerts.webhook_secret {
            resolve_secret_ref(secret, &dir);
        }
        for p in &mut self.providers {
            resolve_secret_ref(&mut p.auth.secret, &dir);
            for s in &mut p.auth.secrets {
                resolve_secret_ref(s, &dir);
            }
            for s in &mut p.auth.api_keys {
                resolve_secret_ref(s, &dir);
            }
            for s in &mut p.api_keys {
                resolve_secret_ref(s, &dir);
            }
            for (_, value) in &mut p.headers {
                resolve_secret_ref(value, &dir);
            }
        }
    }

    /// Parse from TOML text (used by tests, `config validate`, and the
    /// watcher). Named `parse_str`, not `from_str`, deliberately: it takes
    /// a whole document, not a token — `std::str::FromStr` would be the
    /// wrong trait for it.
    pub fn parse_str(raw: &str) -> ConfigResult<Self> {
        let mut cfg: Self = toml::from_str(raw).map_err(|e| ConfigError::parse("<inline>", e))?;
        cfg.error_rules = merge_error_rules(cfg.error_rules, cfg.replace_default_error_rules);
        cfg.normalize_host();
        cfg.normalize_cors_origins();
        cfg.normalize_data_policy();
        cfg.normalize_sqlite_path();
        cfg.expand_home_sqlite_path()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Trim `storage.sqlite_path` once at load (wave 88
    /// batch A): the value was judged trimmed (relative
    /// anchoring, `:memory:`/empty ephemeral checks, the
    /// serve open) but stored padded, so raw CLI consumers
    /// opened a padded-name file — a split database. The
    /// stored value is now the trimmed one every consumer
    /// already assumed, consistent with relative-path
    /// anchoring, which always joined the trimmed spelling.
    fn normalize_sqlite_path(&mut self) {
        self.storage.sqlite_path = self.storage.sqlite_path.trim().to_string();
    }

    /// Expand `~` / `~/...` in `storage.sqlite_path`
    /// against the home directory (see
    /// [`expand_tilde_path`]); runs before relative-path
    /// anchoring so the expanded absolute path is final.
    fn expand_home_sqlite_path(&mut self) -> ConfigResult<()> {
        self.storage.sqlite_path =
            expand_tilde_path(&self.storage.sqlite_path, home_dir().as_deref())
                .map_err(ConfigError::invalid)?;
        Ok(())
    }

    /// `[::1]` is how an IPv6 literal is written in URLs, so accept
    /// it and store the bare form. Consumers that render a URL
    /// (`AppConfig::endpoint_url`) re-bracket colon hosts; the bind
    /// address and loopback check take the bare form. Only an exact
    /// bracketed IPv6 literal normalizes; padded or
    /// bracketed-non-IPv6 hosts fall through to validation, which
    /// rejects them naming the field.
    fn normalize_host(&mut self) {
        self.server.host = normalize_host_value(&self.server.host);
    }

    /// Canonicalize CORS origins to the exact spelling a
    /// browser sends in `Origin` (lowercase scheme/host,
    /// default port and one trailing slash dropped), so the
    /// request-path check is a plain exact match. Entries that
    /// do not parse as a bare origin are left as written for
    /// `validate` to reject naming the field.
    fn normalize_cors_origins(&mut self) {
        for origin in &mut self.server.cors_allowed_origins {
            if let Some(normalized) = normalize_cors_origin(origin) {
                *origin = normalized;
            }
        }
    }

    /// Canonicalize data-policy declarations and the
    /// requirement (region labels trimmed/lowercased/deduped)
    /// so eligibility checks compare sets, not spellings.
    fn normalize_data_policy(&mut self) {
        for provider in &mut self.providers {
            if let Some(policy) = &mut provider.data_policy {
                policy.normalize();
            }
        }
        if let Some(requirement) = &mut self.strategy.data_policy {
            requirement.normalize();
        }
    }

    /// Reject structurally broken config before the server starts.
    fn validate(&self) -> ConfigResult<()> {
        if self.server.port == 0 {
            return Err(ConfigError::invalid("server.port must be > 0"));
        }
        // Data-policy requirement shape (`[strategy.data_policy]`).
        if let Some(requirement) = &self.strategy.data_policy {
            requirement
                .validate_config()
                .map_err(ConfigError::invalid)?;
        }
        // Operator price-ceiling floor shape
        // (`strategy.max_price_*_per_mtok`): a negative,
        // non-finite, or huge figure is a config error naming
        // the field — never a silently ignored or clamped
        // ceiling (TOML spells infinity `inf`, NaN `nan`).
        for (field, value) in [
            (
                "strategy.max_price_input_per_mtok",
                self.strategy.max_price_input_per_mtok,
            ),
            (
                "strategy.max_price_output_per_mtok",
                self.strategy.max_price_output_per_mtok,
            ),
        ] {
            if let Some(dollars) = value {
                vibe_router_core::dollars_to_micros(dollars)
                    .map_err(|e| ConfigError::invalid(format!("{field} {e}")))?;
            }
        }
        // CORS allowlist: bare origins only, no wildcard, no
        // duplicates (after normalization, so `HTTPS://A.com/`
        // and `https://a.com` collide), bounded count. A bad
        // entry would silently never match a browser `Origin`
        // — or worse, `*` would match every site — so reject
        // loudly naming the field, never echoing more than the
        // operator's own entry.
        if self.server.cors_allowed_origins.len() > 64 {
            return Err(ConfigError::invalid(format!(
                "server.cors_allowed_origins has {} entries, maximum 64",
                self.server.cors_allowed_origins.len()
            )));
        }
        {
            let mut seen = std::collections::HashSet::new();
            for origin in &self.server.cors_allowed_origins {
                if normalize_cors_origin(origin).as_deref() != Some(origin.as_str()) {
                    return Err(ConfigError::invalid(format!(
                        "server.cors_allowed_origins entry `{origin}` is not a bare \
                         http(s) origin (expected e.g. `https://app.example.com` or \
                         `http://localhost:3000`; no path, query, userinfo, or `*`)"
                    )));
                }
                if !seen.insert(origin.as_str()) {
                    return Err(ConfigError::invalid(format!(
                        "server.cors_allowed_origins entry `{origin}` is duplicated"
                    )));
                }
            }
        }
        // A bind host that is neither a valid IP nor a plausible hostname
        // only fails at listen time with an OS error; reject it here with
        // the field named. All-numeric dotted strings must be real IPv4.
        {
            // Surrounding whitespace used to be trimmed for this
            // check but kept in the stored host, so the bind
            // address carried the padding and failed at listen
            // time (and the loopback check read a different host
            // than the one bound). Reject it like provider ids.
            // Bracketed IPv6 was normalized to the bare form at
            // load; anything still bracketed here is not IPv6.
            let valid = valid_bind_host(&self.server.host);
            if !valid {
                return Err(ConfigError::invalid(format!(
                    "server.host `{}` is not a valid IP address or hostname \
                     (no surrounding whitespace; IPv6 may be bare or [bracketed])",
                    self.server.host
                )));
            }
        }
        // An explicit-but-empty key entry used to be filtered
        // downstream, silently turning an intended-auth server
        // open (or an intended admin key into the inference-key
        // fallback). The empty *list* is the documented open
        // spelling; an empty entry in a non-empty list is a typo.
        for (field, keys) in [
            ("server.api_keys", &self.server.api_keys),
            ("server.admin_keys", &self.server.admin_keys),
            ("server.api_key_env", &self.server.api_key_env),
            ("server.admin_key_env", &self.server.admin_key_env),
        ] {
            if keys.iter().any(|k| k.trim().is_empty()) {
                return Err(ConfigError::invalid(format!(
                    "{field} contains an empty entry (remove it, or empty the list \
                     entirely for the documented no-auth spelling)"
                )));
            }
        }
        // An env name that cannot exist (`A=B`, a NUL,
        // `1KEY`, padding) loaded cleanly and then never
        // resolved (wave 88 batch A): validate hard-failed
        // it as an unresolved secret while serve died in
        // the auth build, and neither named it as the typo
        // it is. Reject at load naming the field, never
        // echoing the name (control characters).
        for (field, names) in [
            ("server.api_key_env", &self.server.api_key_env),
            ("server.admin_key_env", &self.server.admin_key_env),
        ] {
            if names.iter().any(|n| !vibe_router_core::valid_env_name(n)) {
                return Err(ConfigError::invalid(format!(
                    "{field} contains a name that is not a valid environment \
                     variable name (a letter or `_`, then letters, digits, \
                     and `_`; no surrounding whitespace)"
                )));
            }
        }
        // A reference-shaped server/admin key (wave 84 batch
        // C): `env:NAME` / `file:/path` in `server.api_keys`
        // or `server.admin_keys` is NOT resolved the way
        // provider secrets are — it was copied literally, so
        // the guessable reference text itself became the key
        // while `config validate` reported 0/0 secrets
        // resolved and exited 0. Reject it naming the
        // `*_key_env` field that does resolve. The shared
        // parser, so ` ENV:NAME ` / `File:/path` spellings
        // are caught too; the value never echoes. This
        // validation runs on load, parse, and hot reload
        // (all three funnel through here), so a reload
        // introducing a reference key is refused and the
        // previous config keeps serving.
        for (field, env_field, keys) in [
            (
                "server.api_keys",
                "server.api_key_env",
                &self.server.api_keys,
            ),
            (
                "server.admin_keys",
                "server.admin_key_env",
                &self.server.admin_keys,
            ),
        ] {
            if keys
                .iter()
                .any(|k| vibe_router_core::parse_secret_reference(k).is_some())
            {
                return Err(ConfigError::invalid(format!(
                    "{field} contains an `env:`/`file:` secret reference, which \
                     is not resolved for server keys and would be accepted as a \
                     literal, guessable key; name the environment variable in \
                     {env_field} instead (for a key stored in a file, load it \
                     into an environment variable and name that variable)"
                )));
            }
        }
        // A server key that can never be presented in a
        // header (non-visible-ASCII, controls, inner spaces)
        // is a config error naming the field, never echoing
        // the key: it would lock every client out while the
        // config read as keyed. Env-resolved keys get the
        // same check where they resolve (Auth build and
        // `config validate`).
        for (field, keys) in [
            ("server.api_keys", &self.server.api_keys),
            ("server.admin_keys", &self.server.admin_keys),
        ] {
            if keys.iter().any(|k| !presentable_server_key(k)) {
                return Err(ConfigError::invalid(format!(
                    "{field} contains a key that cannot be presented in an HTTP \
                     header (visible ASCII only, no spaces or control characters)"
                )));
            }
        }
        // Provider ids are the namespace everything else keys off.
        let mut seen = std::collections::HashSet::new();
        for p in &self.providers {
            if p.id.trim().is_empty() {
                return Err(ConfigError::invalid("a provider has an empty id"));
            }
            // The id is the namespace in `provider/model` strings: a `/`
            // inside it breaks the split, and surrounding whitespace makes
            // two ids that look identical resolve differently.
            if p.id != p.id.trim() || p.id.contains('/') || id_has_control(&p.id) {
                return Err(ConfigError::invalid(format!(
                    "provider id `{}` must not contain `/`, surrounding whitespace, or control characters",
                    p.id
                )));
            }
            if !seen.insert(p.id.clone()) {
                return Err(ConfigError::invalid(format!(
                    "duplicate provider id: `{}`",
                    p.id
                )));
            }
            // Operator-declared data policy shape (retention_days
            // only with retained, region labels, as_of date):
            // a malformed declaration must fail loudly here,
            // never read as unknown at routing time.
            if let Some(policy) = &p.data_policy {
                policy.validate().map_err(|message| {
                    ConfigError::invalid(format!("provider `{}` {message}", p.id))
                })?;
            }
            // `auto` is reserved for the generated auto model
            // (`auto` / `auto/coding` / `auto/fast` / `auto/cheap` /
            // `auto/tiered`): a provider with that id would own
            // the `auto/…` namespace and shadow/confuse every
            // generated chain. `combo` / `alias` are reserved
            // as the `owned_by` values virtual entries carry:
            // a real provider with either id would be filtered
            // out wherever surfaces key on `owned_by`.
            if p.id == vibe_router_core::AUTO_MODEL {
                return Err(ConfigError::invalid(
                    "provider id `auto` is reserved for the generated auto model (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/tiered`); rename the provider",
                ));
            }
            if matches!(p.id.as_str(), "combo" | "alias") {
                return Err(ConfigError::invalid(format!(
                    "provider id `{}` is reserved for virtual {} entries (`owned_by`); rename the provider",
                    p.id, p.id
                )));
            }
            // base_url must be an absolute http(s) URL with a
            // real authority: a typo here otherwise surfaces
            // as a connect failure on every request instead of
            // a config error at startup.
            if !valid_http_url(&p.base_url) {
                // Wave 90 batch C: the stated URL rode
                // verbatim, userinfo/query secret included.
                return Err(ConfigError::invalid(format!(
                    "provider `{}` base_url `{}` is not a valid http(s) URL",
                    p.id,
                    vibe_router_core::redact_url_for_log(&p.base_url)
                )));
            }
            // Declared prices obey the same ceiling the
            // runtime-provider API enforces: over-ceiling
            // config prices were advertised raw on /v1/models
            // while charging clamped, so stated != charged.
            for m in &p.models {
                if let Some(price) = m.price_micros {
                    for (field, value) in
                        [("prompt", price.prompt), ("completion", price.completion)]
                    {
                        if value > vibe_router_core::MAX_PRICE_MICROS {
                            return Err(ConfigError::invalid(format!(
                                "provider `{}` model `{}` price_micros.{field} {value} \
                                 exceeds the maximum {} micro-dollars per 1M tokens",
                                p.id,
                                m.id,
                                vibe_router_core::MAX_PRICE_MICROS
                            )));
                        }
                    }
                }
            }
            // A key_strategy typo must not silently become round-robin.
            if let Some(strategy) = &p.key_strategy {
                let known = matches!(
                    strategy.trim().to_ascii_lowercase().as_str(),
                    "round-robin" | "round_robin" | "least-loaded" | "least_loaded" | "weighted"
                );
                if !known {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` declares unknown key_strategy `{strategy}` (expected `round-robin`, `least-loaded`, or `weighted`)",
                        p.id
                    )));
                }
            }
            // An auth.strategy typo must not silently become
            // round-robin either (same rule as key_strategy above;
            // key_strategy wins when both are set, but a typo in
            // either is still a config error).
            if let Some(strategy) = &p.auth.strategy {
                let known = matches!(
                    strategy.trim().to_ascii_lowercase().as_str(),
                    "round-robin" | "round_robin" | "least-loaded" | "least_loaded" | "weighted"
                );
                if !known {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` declares unknown auth.strategy `{strategy}` (expected `round-robin`, `least-loaded`, or `weighted`)",
                        p.id
                    )));
                }
            }
            // A format typo must not silently become OpenAI: the
            // provider would speak the wrong protocol to its upstream
            // and fail mysteriously at request time. Absent/empty is
            // the OpenAI default; anything else must parse.
            if !p.format.0.trim().is_empty() && p.format.0.parse::<WireFormat>().is_err() {
                return Err(ConfigError::invalid(format!(
                    "provider `{}` declares unknown format `{}` (expected `openai`, `anthropic`, `gemini`, or `ollama`)",
                    p.id, p.format.0
                )));
            }
            // A Gemini base_url is a prefix the transport appends
            // `/models/{model}:generateContent` to; a complete
            // endpoint or a query/fragment would append onto
            // itself and 404 at request time.
            if p.format.0.parse::<WireFormat>() == Ok(WireFormat::Gemini) {
                if let Err(message) = vibe_router_core::validate_gemini_base_url(&p.base_url) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` {message}",
                        p.id
                    )));
                }
            }
            // A duplicated model id inside one provider makes the second
            // declaration silently shadow the first (effort levels,
            // context, pricing) — reject it instead.
            let mut seen_models = std::collections::HashSet::new();
            for m in &p.models {
                if m.id.trim().is_empty() {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` has a model with an empty id",
                        p.id
                    )));
                }
                // Surrounding/internal whitespace in a model id
                // makes `provider/model` strings that look right
                // resolve nowhere; reject like provider ids.
                if m.id != m.id.trim()
                    || m.id.chars().any(char::is_whitespace)
                    || id_has_control(&m.id)
                {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` model id `{}` must not contain whitespace or control characters",
                        p.id, m.id
                    )));
                }
                if m.context == Some(0) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` model `{}` context must be > 0 when set",
                        p.id, m.id
                    )));
                }
                if m.max_output == Some(0) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` model `{}` max_output must be > 0 when set",
                        p.id, m.id
                    )));
                }
                // A tier typo used to silently become "unknown"
                // (QualityTier::parse fail-closed is right for the
                // catalog feed, wrong for operator config).
                if let Some(tier) = &m.tier {
                    if vibe_router_core::QualityTier::parse(tier).is_none() {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` model `{}` declares unknown tier `{tier}` (expected `weak`, `standard`, or `strong`)",
                            p.id, m.id
                        )));
                    }
                }
                if let Some(score) = m.quality_score {
                    if !score.is_finite() || !(0.0..=1.0).contains(&score) {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` model `{}` quality_score {score} is outside 0.0..=1.0",
                            p.id, m.id
                        )));
                    }
                }
                if !seen_models.insert(m.id.clone()) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` declares model `{}` twice",
                        p.id, m.id
                    )));
                }
            }
            // Effort capability declarations name ladder levels only; a
            // typo here is a config error, not something to silently drop
            // (contrast the remote catalog, which sanitizes fail-closed).
            for m in &p.models {
                if let Some(levels) = &m.effort_levels {
                    for level in levels {
                        if vibe_router_core::effort_rank(level).is_none() {
                            return Err(ConfigError::invalid(format!(
                                "provider `{}` model `{}` declares unknown effort level `{level}` (expected one of: {})",
                                p.id,
                                m.id,
                                vibe_router_core::EFFORT_LADDER.join(", ")
                            )));
                        }
                    }
                }
            }
            // Capability declarations name known capabilities only;
            // a typo (`embeding`) would silently leave the side
            // endpoint ungated for this model, so it is a config
            // error like an effort-level typo.
            for m in &p.models {
                for cap in &m.capabilities {
                    if vibe_router_core::Capability::parse_stated(cap).is_none() {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` model `{}` declares unknown capability `{cap}` (expected one of: {})",
                            p.id,
                            m.id,
                            vibe_router_core::Capability::ALL
                                .iter()
                                .map(|c| c.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )));
                    }
                }
            }
            // Static header names/values must be valid HTTP field
            // syntax. reqwest's builder *panics* on an invalid
            // header, so a typo here used to crash every request
            // task for this provider instead of failing config load.
            // Values carrying a secret reference (`env:`/`file:`) are
            // resolved at request time and validated there; literal
            // values are fully known now, so check them now. The
            // custom auth header name is static too.
            // An `env:`/`file:` reference with nothing after the
            // scheme parses as Empty and used to silently mean
            // anonymous, instead of the loud no-credential fault a
            // missing variable produces. Reject it in every secret
            // position. (`secret = ""` stays the documented keyless
            // spelling; empty entries in the rotation lists are
            // still dropped, as before.) Beside it, a literal
            // auth secret that can never be presented in the
            // auth header (inner space, control, non-ASCII)
            // is the same class of config error (wave 81
            // batch C): it configured cleanly and failed
            // every request. An `env:` reference naming a
            // variable that cannot exist (`env:A=B`) is the
            // same class (wave 88 batch A). Resolved values
            // are judged where they resolve (`config
            // validate` / serve).
            for (field, values) in [
                ("auth.secret", std::slice::from_ref(&p.auth.secret)),
                ("auth.secrets", p.auth.secrets.as_slice()),
            ] {
                for v in values {
                    if vibe_router_core::parse_secret_reference(v)
                        == Some(vibe_router_core::SecretRef::Empty)
                    {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` {field} is an empty secret reference \
                             (`env:`/`file:` with nothing after it); name the variable/file, \
                             or use an empty secret for a keyless provider",
                            p.id
                        )));
                    }
                    if invalid_env_secret_ref(v) {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` {field} names a variable that is not a \
                             valid environment variable name (a letter or `_`, \
                             then letters, digits, and `_`)",
                            p.id
                        )));
                    }
                    if literal_auth_secret_unpresentable(v) {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` {field} contains a secret that cannot be \
                             presented in an HTTP header (visible ASCII only, no \
                             spaces or control characters)",
                            p.id
                        )));
                    }
                }
            }
            for (field, values) in [
                ("auth.api_keys", &p.auth.api_keys),
                ("api_keys", &p.api_keys),
            ] {
                for v in values {
                    if vibe_router_core::parse_secret_reference(v)
                        == Some(vibe_router_core::SecretRef::Empty)
                    {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` {field} contains an empty secret reference \
                             (`env:`/`file:` with nothing after it)",
                            p.id
                        )));
                    }
                    if invalid_env_secret_ref(v) {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` {field} names a variable that is not a \
                             valid environment variable name (a letter or `_`, \
                             then letters, digits, and `_`)",
                            p.id
                        )));
                    }
                    if literal_auth_secret_unpresentable(v) {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` {field} contains a secret that cannot be \
                             presented in an HTTP header (visible ASCII only, no \
                             spaces or control characters)",
                            p.id
                        )));
                    }
                }
            }
            // Whether an auth header will actually be sent: only
            // then does a static header with that name collide
            // (two values on the wire). With no credential, a
            // pinned `Authorization` header IS the credential
            // mechanism and stays valid.
            let has_credential = std::iter::once(&p.auth.secret)
                .chain(p.auth.secrets.iter())
                .chain(p.auth.api_keys.iter())
                .chain(p.api_keys.iter())
                .any(|v| !v.trim().is_empty());
            let auth_header = match &p.auth.scheme {
                AuthScheme::Bearer => "authorization".to_string(),
                AuthScheme::Custom { header_name } => header_name.to_ascii_lowercase(),
            };
            let mut seen_headers = std::collections::HashSet::new();
            for (name, value) in &p.headers {
                if !valid_header_name(name) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` declares invalid header name `{name}`",
                        p.id
                    )));
                }
                // Duplicates (case-insensitive) sent both values;
                // Content-Type/Content-Length/Host are owned by
                // the transport (JSON body, framing, authority),
                // so a static copy duplicates or fights them.
                let lower = name.to_ascii_lowercase();
                if !seen_headers.insert(lower.clone()) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` declares header `{name}` twice",
                        p.id
                    )));
                }
                if matches!(lower.as_str(), "content-type" | "content-length" | "host") {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` header `{name}` is reserved: the transport sets it \
                         itself, so a static value would duplicate or fight it",
                        p.id
                    )));
                }
                if has_credential && lower == auth_header {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` header `{name}` collides with the auth header: \
                         the configured secret is sent in it, so a static value would \
                         duplicate it (drop one)",
                        p.id
                    )));
                }
                match vibe_router_core::parse_secret_reference(value) {
                    Some(vibe_router_core::SecretRef::Empty) => {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` header `{name}` is an empty secret reference \
                             (`env:`/`file:` with nothing after it)",
                            p.id
                        )));
                    }
                    // An `env:` name that cannot exist is a
                    // config error now, not a per-request
                    // no-credential fault forever (wave 88
                    // batch A).
                    Some(vibe_router_core::SecretRef::Env(env_name))
                        if !vibe_router_core::valid_env_name(&env_name) =>
                    {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` header `{name}` names a variable that \
                             is not a valid environment variable name (a letter \
                             or `_`, then letters, digits, and `_`)",
                            p.id
                        )));
                    }
                    // Resolved at request time and validated there.
                    Some(_) => {}
                    None if !valid_header_value(value) => {
                        return Err(ConfigError::invalid(format!(
                            "provider `{}` header `{name}` has a value that is not a valid HTTP header value",
                            p.id
                        )));
                    }
                    None => {}
                }
            }
            if let AuthScheme::Custom { header_name } = &p.auth.scheme {
                if !valid_header_name(header_name) {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` declares invalid auth header name `{header_name}`",
                        p.id
                    )));
                }
            }
        }
        // A zero timeout, budget, cooldown, or limit is never a sane
        // explicit value: budget 0 would 504 every request, limit 0 would
        // silently become 1 RPM via `max(1)`. Reject at startup instead of
        // failing mysteriously at request time.
        let s = &self.strategy;
        for (name, v) in [
            ("strategy.request_budget_ms", s.request_budget_ms),
            ("strategy.connect_timeout_ms", s.connect_timeout_ms),
            ("strategy.first_chunk_timeout_ms", s.first_chunk_timeout_ms),
            ("strategy.stall_timeout_ms", s.stall_timeout_ms),
        ] {
            if v == 0 {
                return Err(ConfigError::invalid(format!("{name} must be > 0")));
            }
        }
        if s.max_attempts == 0 {
            return Err(ConfigError::invalid("strategy.max_attempts must be > 0"));
        }
        // A cap past any real chain (auto chains cap at 64
        // members) only disables the bound it names; 1024 is a
        // generous typo guard, not a policy.
        if s.max_attempts > 1024 {
            return Err(ConfigError::invalid(format!(
                "strategy.max_attempts {} exceeds the maximum 1024",
                s.max_attempts
            )));
        }
        // Per-member send cap (wave 50 batch B): a cap of
        // 0 forbids the first send — a typo for "omit the
        // field". A member cap above the global cap can
        // never bind, so it reads as protection it does
        // not provide; reject it rather than silently
        // carrying a dead bound. (The elapsed cap's 0 is
        // the explicit disable since wave 96 batch A made
        // it default-on.)
        if let Some(member_attempts) = s.max_member_attempts {
            if member_attempts == 0 || member_attempts > s.max_attempts {
                return Err(ConfigError::invalid(format!(
                    "strategy.max_member_attempts {member_attempts} must be between 1 and strategy.max_attempts {}",
                    s.max_attempts
                )));
            }
        }
        // Affinity bounds are typo guards, checked even while
        // disabled (the header can enable it per request, so
        // a disabled-but-wrong table is still live config):
        // a TTL under a minute pins nothing useful, past a
        // day it outlives every provider prompt cache; the
        // entry cap keeps the in-memory store bounded.
        if !(60..=86_400).contains(&s.affinity.ttl_seconds) {
            return Err(ConfigError::invalid(format!(
                "strategy.affinity.ttl_seconds {} is outside 60..=86400",
                s.affinity.ttl_seconds
            )));
        }
        if !(16..=65_536).contains(&s.affinity.max_entries) {
            return Err(ConfigError::invalid(format!(
                "strategy.affinity.max_entries {} is outside 16..=65536",
                s.affinity.max_entries
            )));
        }
        // Magnitude bounds: an absurd budget/delay (extra zeros
        // are the usual cause) would overflow Instant arithmetic
        // or pin a request far beyond any sane horizon. A week
        // is generous for both; the driver also saturates, so
        // this is a config-typo guard, not the only defence.
        const MAX_DURATION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
        // The same ceiling on every no-off-switch duration: a
        // magnitude past a week disables the bound it names (body
        // read, stall, stream lifetime) as surely as 0 would,
        // which is why 0 is already rejected for each of them.
        for (name, v) in [
            ("strategy.request_budget_ms", s.request_budget_ms),
            ("strategy.connect_timeout_ms", s.connect_timeout_ms),
            ("strategy.first_chunk_timeout_ms", s.first_chunk_timeout_ms),
            ("strategy.stall_timeout_ms", s.stall_timeout_ms),
            // Opt-in caps: the ceiling binds only when set /
            // nonzero (`max_blocked_wait_ms = 0` is the stated
            // never-wait spelling, absent early-commit is off),
            // but a set value past a week disables the bound it
            // names exactly like the always-on durations above.
            ("strategy.max_blocked_wait_ms", s.max_blocked_wait_ms),
            (
                "strategy.stream_early_commit_ms",
                s.stream_early_commit_ms.unwrap_or(0),
            ),
            (
                "server.body_read_timeout_ms",
                self.server.body_read_timeout_ms,
            ),
            (
                "strategy.stream_total_timeout_ms",
                s.stream_total_timeout_ms.unwrap_or(0),
            ),
            (
                "strategy.max_member_elapsed_ms",
                s.max_member_elapsed_ms.unwrap_or(0),
            ),
        ] {
            if v > MAX_DURATION_MS {
                return Err(ConfigError::invalid(format!(
                    "{name} {v} exceeds the maximum {MAX_DURATION_MS} (7 days)"
                )));
            }
        }
        for (status, entry) in &s.retry.by_status {
            if entry.delay_ms > MAX_DURATION_MS {
                return Err(ConfigError::invalid(format!(
                    "strategy.retry.by_status.{status}.delay_ms {} exceeds the maximum {MAX_DURATION_MS} (7 days)",
                    entry.delay_ms
                )));
            }
        }
        let l = &self.limits;
        for (name, v) in [
            ("limits.cooldown.transient_ms", l.cooldown.transient_ms),
            ("limits.cooldown.max_ms", l.cooldown.max_ms),
            ("limits.backoff.base_ms", l.backoff.base_ms),
            ("limits.backoff.max_ms", l.backoff.max_ms),
        ] {
            if v == 0 {
                return Err(ConfigError::invalid(format!("{name} must be > 0")));
            }
        }
        if l.backoff.max_levels == 0 {
            return Err(ConfigError::invalid(
                "limits.backoff.max_levels must be > 0",
            ));
        }
        // Same magnitude bound for every duration that becomes a
        // cooldown: an absurd limits.cooldown.max_ms (extra zeros)
        // used to pass validation and panic `Instant + Duration`
        // arithmetic on the request path. Health also saturates,
        // so this is the config-typo guard, not the only defence.
        for (name, v) in [
            ("limits.cooldown.transient_ms", l.cooldown.transient_ms),
            ("limits.cooldown.max_ms", l.cooldown.max_ms),
            ("limits.backoff.base_ms", l.backoff.base_ms),
            ("limits.backoff.max_ms", l.backoff.max_ms),
        ] {
            if v > MAX_DURATION_MS {
                return Err(ConfigError::invalid(format!(
                    "{name} {v} exceeds the maximum {MAX_DURATION_MS} (7 days)"
                )));
            }
        }
        for p in &self.providers {
            if let Some(v) = p.auth.auth_cooldown_ms {
                // Zero is rejected like every other explicit
                // duration: it used to pass validation and then
                // silently mean "use the default" downstream.
                if v == 0 {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` auth.auth_cooldown_ms must be > 0 when set \
                         (omit it for the default cooldown)",
                        p.id
                    )));
                }
                if v > MAX_DURATION_MS {
                    return Err(ConfigError::invalid(format!(
                        "provider `{}` auth.auth_cooldown_ms {v} exceeds the maximum {MAX_DURATION_MS} (7 days)",
                        p.id
                    )));
                }
            }
        }
        for (model, rl) in &l.rate_limits {
            if rl.limit == 0 {
                return Err(ConfigError::invalid(format!(
                    "rate limit for `{model}` must be > 0"
                )));
            }
            // The margin is clamped to 1..=100 at use; an explicit
            // value outside that range is a typo (0 would mean
            // "use none of the limit", 900 a percent/fraction mixup),
            // not a policy to silently clamp.
            if !(1..=100).contains(&rl.safety_margin_pct) {
                return Err(ConfigError::invalid(format!(
                    "rate limit for `{model}` safety_margin_pct {} is outside 1..=100",
                    rl.safety_margin_pct
                )));
            }
        }
        // Retry table: a bogus status key (`"bogus"`, `999`) never
        // matches a real response, so the retry the operator wrote
        // silently never happens; attempts are bounded so a typo
        // cannot pin a candidate in a retry loop.
        for (status, entry) in &s.retry.by_status {
            // Canonical spelling only: the classifier looks the
            // entry up by `status.to_string()`, so `"0429"` or
            // `" 429 "` would pass a trimmed parse yet never match.
            let parsed: Option<u16> = status.parse().ok();
            if !matches!(parsed, Some(100..=599))
                || parsed.is_some_and(|p| p.to_string() != *status)
            {
                return Err(ConfigError::invalid(format!(
                    "strategy.retry.by_status key `{status}` is not an HTTP status code (100..=599)"
                )));
            }
            if entry.attempts == 0 || entry.attempts > 10 {
                return Err(ConfigError::invalid(format!(
                    "strategy.retry.by_status.{status}.attempts {} is outside 1..=10",
                    entry.attempts
                )));
            }
        }
        // Error rules: an empty text match matches every error, a
        // status 0 matches none, and cooldown 0 is a no-op the
        // operator almost certainly did not mean. (Merged defaults
        // are all valid; this catches the operator's own rules.)
        for rule in &self.error_rules {
            match &rule.match_ {
                ErrorRuleMatch::Text(text) if text.trim().is_empty() => {
                    return Err(ConfigError::invalid(
                        "an error_rules text match is empty (it would match every error)",
                    ));
                }
                ErrorRuleMatch::Status(status) if !(100..=599).contains(status) => {
                    return Err(ConfigError::invalid(format!(
                        "error_rules status match {status} is not an HTTP status code (100..=599)"
                    )));
                }
                _ => {}
            }
            if rule.cooldown_ms == Some(0) {
                return Err(ConfigError::invalid(
                    "error_rules cooldown_ms must be > 0 when set (omit it for the default cooldown)",
                ));
            }
            if let Some(v) = rule.cooldown_ms {
                if v > MAX_DURATION_MS {
                    return Err(ConfigError::invalid(format!(
                        "error_rules cooldown_ms {v} exceeds the maximum {MAX_DURATION_MS} (7 days)"
                    )));
                }
            }
        }
        // Cache: explicit 0 capacity/TTL used to build a cache that
        // stores nothing while reporting itself enabled.
        if self.cache.max_memory_mb == Some(0) {
            return Err(ConfigError::invalid(
                "cache.max_memory_mb must be > 0 when set (omit it to defer to the hardware profile)",
            ));
        }
        if self.cache.ttl_seconds == 0 {
            return Err(ConfigError::invalid(
                "cache.ttl_seconds must be > 0 (set cache.enabled = false to disable the cache)",
            ));
        }
        // Caveman prompt override: it is appended verbatim to the
        // system prompt of every affected request, so it is capped
        // and control characters (which could smuggle terminal
        // escapes into logs that echo prompts, or break the
        // directive's own framing) are refused at load. An
        // empty/whitespace override is a typo, not a directive.
        if let Some(prompt) = &self.caveman.prompt {
            if prompt.trim().is_empty() {
                return Err(ConfigError::invalid(
                    "caveman.prompt must not be empty (omit it for the built-in directive)",
                ));
            }
            if prompt.len() > CAVEMAN_PROMPT_MAX_BYTES {
                return Err(ConfigError::invalid(format!(
                    "caveman.prompt exceeds {CAVEMAN_PROMPT_MAX_BYTES} bytes"
                )));
            }
            if prompt.chars().any(char::is_control) {
                return Err(ConfigError::invalid(
                    "caveman.prompt must not contain control characters",
                ));
            }
        }
        // RTK bounds: head+tail plus marker room must stay below
        // the eligibility threshold, or a "compressed" result
        // could be as large as the original; floors keep the
        // kept context meaningful, ceilings keep a typo (an
        // extra zero) from disabling compression silently.
        // Validated even when disabled, like caveman.prompt: a
        // broken section must fail at load, not at first enable.
        {
            let rtk = &self.rtk;
            for (name, value, max) in [
                ("rtk.min_bytes", rtk.min_bytes, RTK_MIN_BYTES_MAX),
                ("rtk.head_bytes", rtk.head_bytes, RTK_HEAD_TAIL_MAX),
                ("rtk.tail_bytes", rtk.tail_bytes, RTK_HEAD_TAIL_MAX),
            ] {
                if value < RTK_BYTES_FLOOR {
                    return Err(ConfigError::invalid(format!(
                        "{name} {value} is below the minimum {RTK_BYTES_FLOOR}"
                    )));
                }
                if value > max {
                    return Err(ConfigError::invalid(format!(
                        "{name} {value} exceeds the maximum {max}"
                    )));
                }
            }
            if rtk.head_bytes + rtk.tail_bytes + RTK_MARKER_ROOM_BYTES >= rtk.min_bytes {
                return Err(ConfigError::invalid(format!(
                    "rtk.head_bytes + rtk.tail_bytes + {RTK_MARKER_ROOM_BYTES} must be below rtk.min_bytes ({} + {} + {RTK_MARKER_ROOM_BYTES} >= {})",
                    rtk.head_bytes, rtk.tail_bytes, rtk.min_bytes
                )));
            }
        }
        // Guardrails with both scanners off would report
        // itself enabled while scanning nothing — a typo, not
        // a mode. Validated even when disabled, like the RTK
        // bounds: a broken section fails at load, not at the
        // first `x-vibe-guardrails: on` header.
        if !self.guardrails.scan_pii && !self.guardrails.scan_injection {
            return Err(ConfigError::invalid(
                "guardrails.scan_pii and guardrails.scan_injection must not both be false",
            ));
        }
        // A catalog URL typo otherwise fails every sync forever
        // with a fetch error instead of failing config load.
        if let Some(url) = &self.server.remote_catalog_url {
            if !valid_http_url(url) {
                return Err(ConfigError::invalid(format!(
                    "server.remote_catalog_url `{}` is not a valid http(s) URL",
                    vibe_router_core::redact_url_for_log(url)
                )));
            }
        }
        if self.server.max_concurrent_requests == Some(0) {
            return Err(ConfigError::invalid(
                "server.max_concurrent_requests must be > 0 when set (omit it to defer \
                 to the hardware profile; there is no off switch: an unbounded \
                 concurrent-request count is the resource hole it closes)",
            ));
        }
        if self.server.max_concurrent_body_mb == Some(0) {
            return Err(ConfigError::invalid(
                "server.max_concurrent_body_mb must be > 0 when set (omit it to defer \
                 to the hardware profile; there is no off switch: an unbounded \
                 concurrent request-body byte total is the memory hole it closes)",
            ));
        }
        if self.server.max_connections == Some(0) {
            return Err(ConfigError::invalid(
                "server.max_connections must be > 0 when set (omit it to defer \
                 to the hardware profile; there is no off switch: an unbounded \
                 accepted-connection count is the FD-exhaustion hole it closes)",
            ));
        }
        if self.server.body_read_timeout_ms == 0 {
            return Err(ConfigError::invalid(
                "server.body_read_timeout_ms must be > 0 (there is no off switch: \
                 an unbounded body read is the slow-loris hole it closes)",
            ));
        }
        // Sane ceilings as typo guards on the no-off-switch caps:
        // past these magnitudes the cap no longer bounds anything
        // (100k concurrent requests/connections, 64 GiB of bodies
        // or cache, a week of cache TTL / catalog interval), so
        // the value is extra zeros, not a policy. Boundaries
        // themselves are accepted.
        const MAX_DURATION_SECS: u64 = 7 * 24 * 60 * 60;
        for (name, v, max) in [
            (
                "server.max_concurrent_requests",
                self.server.max_concurrent_requests.unwrap_or(0) as u64,
                100_000u64,
            ),
            (
                "server.max_connections",
                self.server.max_connections.unwrap_or(0) as u64,
                100_000,
            ),
            (
                "server.max_concurrent_body_mb",
                self.server.max_concurrent_body_mb.unwrap_or(0) as u64,
                65_536,
            ),
            (
                "cache.max_memory_mb",
                self.cache.max_memory_mb.unwrap_or(0) as u64,
                65_536,
            ),
            (
                "cache.ttl_seconds",
                self.cache.ttl_seconds,
                MAX_DURATION_SECS,
            ),
            (
                "server.remote_catalog_interval_secs",
                self.server.remote_catalog_interval_secs,
                MAX_DURATION_SECS,
            ),
        ] {
            if v > max {
                return Err(ConfigError::invalid(format!(
                    "{name} {v} exceeds the maximum {max}"
                )));
            }
        }
        if s.stream_early_commit_ms == Some(0) {
            return Err(ConfigError::invalid(
                "strategy.stream_early_commit_ms must be > 0 when set (omit it to disable early commit)",
            ));
        }
        if s.stream_total_timeout_ms == Some(0) {
            return Err(ConfigError::invalid(
                "strategy.stream_total_timeout_ms must be > 0 when set (omit it to disable the cap)",
            ));
        }
        if let Some(days) = self.storage.usage_retention_days {
            // 0 is keep-forever, documented above. The ceiling is a
            // typo guard (a century of raw rows is keep-forever with
            // extra steps) and keeps the cutoff arithmetic far from
            // overflow.
            if days > 36_500 {
                return Err(ConfigError::invalid(
                    "storage.usage_retention_days must be <= 36500 (0 = keep raw usage rows forever)",
                ));
            }
        }
        self.alerts.validate().map_err(ConfigError::invalid)?;
        if l.daily_budget_micros == Some(0) {
            return Err(ConfigError::invalid(
                "limits.daily_budget_micros must be > 0 when set (omit it to disable the cap)",
            ));
        }
        // Per-key fairness caps: an empty table caps nothing
        // while reading as protection; a zero is a typo for
        // "omit the field"; and with no client keys configured
        // there is nobody to apply the caps to (open mode has
        // no key identity), so the table would silently do
        // nothing. Ceilings mirror the global gate's typo
        // guards; the RPM ceiling keeps the fixed window exact
        // (its effective limit caps below the unbounded
        // sentinel, so `u32::MAX` would silently shrink).
        if let Some(per_key) = &l.per_api_key {
            if per_key.is_empty() {
                return Err(ConfigError::invalid(
                    "limits.per_api_key sets no caps (set at least one of \
                     max_concurrent_requests, max_concurrent_body_mb, \
                     requests_per_minute, or remove the table)",
                ));
            }
            if self.server.api_keys.is_empty() && self.server.api_key_env.is_empty() {
                return Err(ConfigError::invalid(
                    "limits.per_api_key requires client keys (set server.api_keys \
                     or server.api_key_env; in open mode there is no key identity \
                     to cap)",
                ));
            }
            for (name, v, max) in [
                (
                    "limits.per_api_key.max_concurrent_requests",
                    per_key.max_concurrent_requests.unwrap_or(0) as u64,
                    100_000u64,
                ),
                (
                    "limits.per_api_key.max_concurrent_body_mb",
                    per_key.max_concurrent_body_mb.unwrap_or(0) as u64,
                    65_536,
                ),
                (
                    "limits.per_api_key.requests_per_minute",
                    u64::from(per_key.requests_per_minute.unwrap_or(0)),
                    u64::from(u32::MAX - 1),
                ),
            ] {
                let set = match name {
                    "limits.per_api_key.max_concurrent_requests" => {
                        per_key.max_concurrent_requests.is_some()
                    }
                    "limits.per_api_key.max_concurrent_body_mb" => {
                        per_key.max_concurrent_body_mb.is_some()
                    }
                    _ => per_key.requests_per_minute.is_some(),
                };
                if set && v == 0 {
                    return Err(ConfigError::invalid(format!(
                        "{name} must be > 0 when set (omit it to leave that \
                         dimension uncapped per key)"
                    )));
                }
                if v > max {
                    return Err(ConfigError::invalid(format!(
                        "{name} {v} exceeds the maximum {max}"
                    )));
                }
            }
        }
        // Combo model strings must resolve to a known provider/model,
        // otherwise a typo only surfaces at request time. Providers that
        // declare no model list are gateways: any model passes validation.
        let known: std::collections::HashSet<String> = self
            .providers
            .iter()
            .flat_map(|p| p.models.iter().map(move |m| format!("{}/{}", p.id, m.id)))
            .collect();
        // A rate limit keyed by an unknown model never applies:
        // the typo silently leaves the real model unlimited.
        // Passthrough/undeclared-model providers accept any model
        // name (model_known), matching combo validation.
        for model in l.rate_limits.keys() {
            if self.model_known(model, &known).is_none() {
                return Err(ConfigError::invalid(format!(
                    "rate limit for unknown model `{model}`: {}",
                    self.unknown_model_guidance(model)
                )));
            }
        }
        let mut seen_combos = std::collections::HashSet::new();
        for c in &self.combos {
            if c.name.trim().is_empty() {
                return Err(ConfigError::invalid("a combo has an empty name"));
            }
            // A `/` makes the name parse as provider/model; any
            // whitespace makes it unaddressable in practice.
            if c.name.contains('/')
                || c.name.chars().any(char::is_whitespace)
                || id_has_control(&c.name)
            {
                return Err(ConfigError::invalid(format!(
                    "combo name `{}` must not contain `/`, whitespace, or control characters",
                    c.name
                )));
            }
            if !seen_combos.insert(c.name.clone()) {
                return Err(ConfigError::invalid(format!(
                    "duplicate combo name: `{}`",
                    c.name
                )));
            }
            // Reserved for the generated auto model (see the
            // provider-id check): a file combo named `auto` would
            // silently replace the generated chain.
            if c.name == vibe_router_core::AUTO_MODEL {
                return Err(ConfigError::invalid(
                    "combo name `auto` is reserved for the generated auto model (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/tiered`); rename the combo",
                ));
            }
            if c.models.is_empty() {
                return Err(ConfigError::invalid(format!(
                    "combo `{}` has no models",
                    c.name
                )));
            }
            // A strategy typo must not silently become
            // fallback (same rule as key_strategy): unknown
            // names, a zero sticky batch, and a sticky batch
            // without round-robin all fail the load.
            if let Err(detail) = c.combo_strategy() {
                return Err(ConfigError::invalid(format!(
                    "combo `{}`: {detail}",
                    c.name
                )));
            }
            let mut seen_members = std::collections::HashSet::new();
            for m in &c.models {
                if !seen_members.insert(m.clone()) {
                    return Err(ConfigError::invalid(format!(
                        "combo `{}` lists model `{m}` twice",
                        c.name
                    )));
                }
                // A member naming a generated auto model is a
                // chain, not a concrete provider/model — rejected
                // by name, since `auto/coding` would otherwise
                // parse as provider `auto`, model `coding`.
                if vibe_router_core::is_auto_model(m) {
                    return Err(ConfigError::invalid(format!(
                        "combo `{}` member `{m}` is a generated auto model; members must be concrete `provider/model` ids",
                        c.name
                    )));
                }
                // A member naming another combo is never a
                // concrete provider/model, even when the combo
                // name happens to parse as one (slash + a
                // passthrough provider prefix).
                if self.combos.iter().any(|other| &other.name == m) {
                    return Err(ConfigError::invalid(format!(
                        "combo `{}` member `{m}` is itself a combo; members must be concrete `provider/model` ids",
                        c.name
                    )));
                }
                if self.model_known(m, &known).is_none() {
                    return Err(ConfigError::invalid(format!(
                        "combo `{}` refers to unknown model `{m}`: {}",
                        c.name,
                        self.unknown_model_guidance(m)
                    )));
                }
            }
        }
        if let Some(roles) = &self.roles {
            let check_role = |r: &Option<RoleConfig>, name: &str| -> ConfigResult<()> {
                if let Some(rc) = r {
                    if rc.context_window == Some(0) {
                        return Err(ConfigError::invalid(format!(
                            "role `{name}` context_window must be > 0 when set"
                        )));
                    }
                    if rc.model.trim().is_empty() {
                        return Err(ConfigError::invalid(format!(
                            "role `{name}` has an empty model"
                        )));
                    }
                    let is_combo = self.combos.iter().any(|c| c.name == rc.model);
                    // The generated auto models are valid role
                    // targets even though no provider/combo declares
                    // them (`auto/coding` for the code role is the
                    // point). With `server.auto_combos = false` the
                    // role simply reports unavailable until the
                    // operator re-enables generation or repoints it.
                    let is_auto_model = vibe_router_core::is_auto_model(&rc.model);
                    // A `:nitro` / `:floor` sort suffix on a
                    // known base is a valid role spelling
                    // (wave 140 batch B): ingress strips it
                    // and sorts the base's chain, and
                    // assignment judges the base, so the
                    // config must not reject the route it
                    // serves. A literal declared suffixed
                    // name already passed above as itself;
                    // a suffix on an unknown or chained
                    // base stays rejected.
                    let suffixed_base_known = vibe_router_core::ModelSortSuffix::parse(&rc.model)
                        .is_some_and(|(base, _suffix)| {
                            self.combos.iter().any(|c| c.name == base)
                                || vibe_router_core::is_auto_model(base)
                                || self.model_known(base, &known).is_some()
                        });
                    if !is_combo
                        && !is_auto_model
                        && !suffixed_base_known
                        && self.model_known(&rc.model, &known).is_none()
                    {
                        return Err(ConfigError::invalid(format!(
                            "role `{name}` refers to unknown model or combo `{}`: {}",
                            rc.model,
                            self.unknown_model_guidance(&rc.model)
                        )));
                    }
                }
                Ok(())
            };
            check_role(&roles.boss, "boss")?;
            check_role(&roles.code, "code")?;
            check_role(&roles.debug, "debug")?;
            check_role(&roles.chat, "chat")?;
        }
        Ok(())
    }

    /// Does `provider/model` resolve? Returns the provider id when yes.
    /// A provider with no declared models (or `passthrough = true`) accepts
    /// any model name; a provider with a list accepts only its members.
    pub fn model_known(
        &self,
        qualified: &str,
        known: &std::collections::HashSet<String>,
    ) -> Option<String> {
        let (provider, rest) = qualified.split_once('/')?;
        if rest.is_empty() {
            return None;
        }
        let p = self.providers.iter().find(|p| p.id == provider)?;
        if p.models.is_empty() || p.passthrough || known.contains(qualified) {
            Some(provider.to_string())
        } else {
            None
        }
    }

    /// Why an unknown `provider/model` reference failed,
    /// stated so the operator can fix it without guessing
    /// (wave 101 batch C): a bare model id, an undeclared
    /// provider, and an undeclared model on a declared
    /// provider are three different typos and used to earn
    /// one identical "unknown model" with neither the
    /// expected form nor the declared names to compare
    /// against. Declared sets are bounded (first 8, then a
    /// count) so a large config cannot mint a giant error.
    fn unknown_model_guidance(&self, qualified: &str) -> String {
        fn bounded(names: &[String]) -> String {
            const MAX: usize = 8;
            if names.len() <= MAX {
                names.join(", ")
            } else {
                format!(
                    "{}, … ({} more)",
                    names[..MAX].join(", "),
                    names.len() - MAX
                )
            }
        }
        let declared: Vec<String> = self
            .providers
            .iter()
            .flat_map(|p| p.models.iter().map(move |m| format!("{}/{}", p.id, m.id)))
            .collect();
        let declared_note = if declared.is_empty() {
            "no provider models are declared yet".to_string()
        } else {
            format!("declared: {}", bounded(&declared))
        };
        match qualified.split_once('/') {
            None => format!("expected a `provider/model` id; {declared_note}"),
            Some((_, "")) => format!("expected a `provider/model` id; {declared_note}"),
            Some((provider, _)) => match self.providers.iter().find(|p| p.id == provider) {
                None => {
                    let providers: Vec<String> =
                        self.providers.iter().map(|p| p.id.clone()).collect();
                    if providers.is_empty() {
                        format!("no provider `{provider}` is declared; {declared_note}")
                    } else {
                        format!(
                            "no provider `{provider}` is declared \
                             (declared providers: {}); members are `provider/model` ids",
                            bounded(&providers)
                        )
                    }
                }
                Some(p) => {
                    let models: Vec<String> = p.models.iter().map(|m| m.id.clone()).collect();
                    format!(
                        "provider `{provider}` declares: {} \
                         (declare the model, or set `passthrough = true` \
                         on the provider to accept any model name)",
                        bounded(&models)
                    )
                }
            },
        }
    }

    /// The full known-model set, for building registries.
    pub fn known_models(&self) -> std::collections::HashSet<String> {
        self.providers
            .iter()
            .flat_map(|p| p.models.iter().map(move |m| format!("{}/{}", p.id, m.id)))
            .collect()
    }

    /// Does `qualified` resolve against this config? Used by combo validation
    /// and by the registry when it is built from a fresh config file.
    pub fn resolve_provider_of(&self, qualified: &str) -> Option<String> {
        let known = self.known_models();
        self.model_known(qualified, &known)
    }
}

/// Absolute http(s) URL with a real authority, judged by
/// the `url` parser already in this crate (wave 80 batch
/// C): the old prefix check accepted impossible authorities
/// (`https://api.example.com:99999/v1`, `https://[::1`)
/// and rejected a valid uppercase scheme (`HTTPS://...`).
/// Scheme is case-insensitive, host must be present, port
/// must parse and be non-zero. Whitespace/control/backslash
/// anywhere is refused first: the URL parser strips tabs
/// and newlines and treats `\` as `/` in special schemes,
/// which would let a stated authority differ from the one
/// actually contacted. Shared by provider `base_url` and
/// `server.remote_catalog_url` validation, and (wave 90
/// batch C) the runtime-provider admin API, whose own
/// prefix check had drifted from this verdict.
pub fn valid_http_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty()
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return false;
    }
    // The parser collapses extra slashes in special
    // schemes (`https:///v1` parses with host `v1`), so the
    // stated authority must be present and non-empty first.
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.port() != Some(0)
}

/// RFC 9110 `token`: the only legal header-name characters.
pub fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Header values may carry visible ASCII, spaces, tabs, and obs-text
/// (bytes >= 0x80); other control characters (notably CR/LF) are
/// illegal and are what reqwest panics on. Mirrors the `http`
/// crate's `HeaderValue` acceptance without depending on it here.
pub fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
}

/// Account/billing and quota wording plus their cooldown
/// floors live in core (wave 92 batch A) so the
/// classifier, the transport key mark, and the key
/// cooldown floor judge one list; re-exported here for
/// the default rule table below.
pub(crate) use vibe_router_core::{
    ACCOUNT_BLOCKED_COOLDOWN_MS, ACCOUNT_BLOCKED_NEEDLES, QUOTA_COOLDOWN_FLOOR_MS, QUOTA_NEEDLES,
};

pub(crate) fn default_error_rules() -> Vec<ErrorRule> {
    fn text_backoff(needle: &str) -> ErrorRule {
        ErrorRule {
            match_: ErrorRuleMatch::Text(needle.into()),
            fallback: true,
            backoff: true,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }
    }
    fn text_quota_backoff(needle: &str) -> ErrorRule {
        ErrorRule {
            cooldown_ms: Some(QUOTA_COOLDOWN_FLOOR_MS),
            ..text_backoff(needle)
        }
    }
    // Specific quota/account wording before generic
    // pacing (wave 100 batch A): a message stating both
    // ("rate limit exceeded: insufficient_quota",
    // "capacity exceeded: account suspended") took the
    // short generic backoff and reopened inside the
    // quota/account window.
    let mut rules = vec![text_quota_backoff("quota exceeded")];
    rules.extend(
        QUOTA_NEEDLES
            .iter()
            .map(|needle| text_quota_backoff(needle)),
    );
    // Account-blocked wording cools the candidate long
    // (wave 88 quota-failover, see ACCOUNT_BLOCKED_NEEDLES):
    // text rules evaluate before the 401/403 status rules
    // below, so only this narrow wording cools — a generic
    // dead key and a content-filter 403 keep
    // failover-without-cooldown.
    rules.extend(ACCOUNT_BLOCKED_NEEDLES.iter().map(|needle| ErrorRule {
        match_: ErrorRuleMatch::Text((*needle).into()),
        fallback: true,
        backoff: false,
        cooldown_ms: Some(ACCOUNT_BLOCKED_COOLDOWN_MS),
        failover_without_cooldown: false,
    }));
    rules.extend([
        text_backoff("rate limit"),
        text_backoff("too many requests"),
        text_backoff("overloaded"),
        text_backoff("capacity"),
    ]);
    rules.extend([
        // Then status rules. 401/403 are key faults: the transport rotates to
        // the next healthy key and cools the offending key (long auth cooldown).
        // They must NOT cool the whole candidate/model, or a single dead key
        // would lock out healthy keys in the same pool and trigger the wait loop
        // — but they DO fail over: a dead-key candidate must not stop the
        // chain when a healthy member sits behind it. Hence
        // failover_without_cooldown, not a plain non-fallback client error.
        // The one exception is the narrow account-blocked wording above:
        // rotation has already run (or there is no pool) by the time that
        // verdict surfaces, and the account cannot serve on any key.
        ErrorRule {
            match_: ErrorRuleMatch::Status(401),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: true,
        },
        ErrorRule {
            match_: ErrorRuleMatch::Status(403),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: true,
        },
        ErrorRule {
            match_: ErrorRuleMatch::Status(429),
            fallback: true,
            backoff: true,
            cooldown_ms: None,
            failover_without_cooldown: false,
        },
        ErrorRule {
            match_: ErrorRuleMatch::Status(503),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        },
        ErrorRule {
            match_: ErrorRuleMatch::Status(502),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(3_000),
            failover_without_cooldown: false,
        },
    ]);
    rules
}

// ---------------------------------------------------------------------------
// Server / storage
// ---------------------------------------------------------------------------

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Optional API keys accepted on `Authorization: Bearer`. When empty the
    /// server is open: fine on loopback, refused on a non-loopback
    /// bind unless `allow_open_non_loopback` opts in (admin keys
    /// alone do not count as inference auth).
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// Explicit opt-in to serving with no inference keys on a
    /// non-loopback bind. Default `false`: `serve` refuses to
    /// start open on a network-exposed address (anyone who can
    /// reach the port could spend inference quota and, without
    /// distinct admin keys, use the whole admin surface), and a
    /// hot reload that would land in that state — keys removed,
    /// or this opt-in removed while open — is refused the same
    /// way. Set `true` only when something else bounds who can
    /// reach the port (a container port published on loopback
    /// only, a trusted private network, an authenticating
    /// reverse proxy). Loopback binds never need it. Applies on
    /// config reload.
    #[serde(default)]
    pub allow_open_non_loopback: bool,
    /// Explicit opt-in to serving while another live
    /// vibe-router instance already serves the same
    /// database (`storage.sqlite_path`). Default `false`:
    /// `serve` refuses to start when the instance lock
    /// beside the database names a live holder, because
    /// two instances on one database split
    /// health/cache/registry state over shared rows.
    /// Set `true` only for an intentional shared-database
    /// setup that accepts that split; serving then
    /// continues with a warning. Read-only CLI paths
    /// never take the lock and are unaffected either
    /// way. Judged at serve startup only; a hot reload
    /// does not re-judge it.
    #[serde(default)]
    pub allow_shared_database: bool,
    /// Where to look for keys if not listed above (env var names).
    #[serde(default)]
    pub api_key_env: Vec<String>,
    /// Optional API keys accepted on the `/api/*` admin surface only. When
    /// empty, admin routes fall back to the inference keys above (with a
    /// startup warning) so the single-key dashboard keeps working; set
    /// these to give the dashboard a key that cannot spend inference quota.
    #[serde(default)]
    pub admin_keys: Vec<String>,
    /// Where to look for admin keys if not listed above (env var names).
    #[serde(default)]
    pub admin_key_env: Vec<String>,
    /// Deprecated and unused: accepted so existing config files keep
    /// loading, but nothing writes request logs to a directory
    /// (usage lives in SQLite; process logs go to stderr via tracing).
    /// `None` = absent (the common case, silent); `Some(_)` = the
    /// operator explicitly set it, which `config validate` and
    /// `serve` warn is ignored — the old `String` default made an
    /// explicit `log_dir = "logs"` indistinguishable from absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<String>,
    /// When true, runtime-authored providers and proxies may target loopback,
    /// link-local, and private (RFC1918) networks. Default false blocks SSRF
    /// via the admin API; enable only for trusted local upstreams (Ollama,
    /// Vibe-Local). Config-file providers are always trusted.
    #[serde(default)]
    pub allow_local_upstreams: bool,
    /// Auto-discover host environment proxies and local VPN ports at startup.
    /// Disable for hermetic tests or locked-down deployments.
    #[serde(default = "default_true")]
    pub auto_discover_proxies: bool,
    /// Auto-discover local "Vibe Local" worker nodes (this PC and LAN pocket
    /// workers) via UDP probe plus an HTTP fallback, registering them as
    /// passthrough OpenAI providers. Disable for hermetic tests or when no
    /// local nodes are expected.
    #[serde(default = "default_true")]
    pub auto_discover_local: bool,
    /// URL of a remote model catalog (Vibe_Radar feed). When set, the router
    /// periodically merges advertised models onto existing providers (keeping
    /// their configured credentials), registers new public providers, and
    /// builds the `daily-free` combo from the feed's `daily_free_chain`.
    #[serde(default)]
    pub remote_catalog_url: Option<String>,
    /// Refresh interval for the remote catalog, in seconds. Clamped to a 30s
    /// floor by the serve loop. Default 900 (15 minutes).
    #[serde(default = "default_remote_catalog_interval")]
    pub remote_catalog_interval_secs: u64,
    /// Generate auto-combos: one same-model combo per canonical
    /// model identity served by ≥2 providers (e.g. `deepseek-chat`
    /// grouping every provider's DeepSeek Chat), an `others` combo
    /// for identity-unclear free entries, and the five auto models
    /// over every declared model — `auto` (known-free first),
    /// `auto/coding` (known tool-capable/strong first), `auto/fast`
    /// (lowest measured/stated latency first, known-unreliable
    /// last), `auto/cheap` (known-free/lowest stated price first),
    /// `auto/tiered` (subscription providers first, then priced,
    /// then unknown/unpriced-paid, known-free last) —
    /// each a failover chain capped at 64 members. Default ON —
    /// automatic grouping is the point; set `false` to keep only
    /// config/runtime combos (and `daily-free`), with no `auto`
    /// models either. A generated name never shadows a config or
    /// runtime combo, an alias, or a provider: on collision that
    /// auto-combo is skipped. The name `auto` is reserved: a
    /// config provider or combo with that name is a config error.
    #[serde(default = "default_true")]
    pub auto_combos: bool,
    /// Restrict every *generated* chain (same-model combos,
    /// `others`, and the five auto models) to members that
    /// cannot meter-bill: known-free models (stated free, or an
    /// explicitly zero stated price) plus providers the
    /// operator declared `billing = "subscription"` (flat,
    /// already paid, zero marginal cost). Known-paid *and*
    /// unknown-price members are excluded — unknown is not
    /// free, the same fail-closed rule the daily-budget gate
    /// applies once its cap is reached — so failover inside a
    /// generated chain can never silently spend metered money
    /// (the OmniRoute `hidePaidModels` demand, tightened:
    /// hiding only known-paid would still let an unpriced
    /// member bill). Default OFF: generated chains keep every
    /// declared model, demoting paid/unknown last. Direct
    /// `provider/model` requests, config/runtime combos, and
    /// the `/v1/models` listing are unaffected — the models
    /// still exist and stay addressable; only generated
    /// routing stops choosing them. A same-model group left
    /// with fewer than two providers, and the five auto models
    /// when nothing eligible is declared, are omitted rather
    /// than advertised empty. No effect while
    /// `auto_combos = false`. Applies on config reload.
    #[serde(default)]
    pub auto_free_only: bool,
    /// Order combo candidates by measured latency (`latency_p50_ms`
    /// over the trailing 24h window, candidates with ≥5 *success*
    /// samples only; unmeasured candidates keep their relative
    /// order after the measured ones). Default OFF — opt-in,
    /// because measured order can oscillate as samples age; the
    /// declared combo order stays authoritative until the operator
    /// asks otherwise. Never drops a candidate and never reorders
    /// a direct `provider/model` request. The generated
    /// `auto/cheap` and `auto/tiered` chains are exempt: their
    /// order is a price/billing ladder, and latency reordering
    /// would silently spend past a cheaper tier. Capability
    /// demotion and the daily-budget gate still apply to them.
    ///
    /// Ordering is by measured TTFT p50 when a candidate has
    /// at least 5 TTFT samples (wave 63 batch B), falling back
    /// to total-duration p50 tiering behind TTFT-measured
    /// candidates; known-bad demotion unchanged.
    ///
    /// Feed: the server refreshes the measured aggregates into
    /// the registry every 60s in the background (and on
    /// `GET /v1/models` / `GET /v1/assignment` reads), so
    /// ordering and the per-request measured-throughput
    /// surfaces work without anyone listing models. Stats not
    /// refreshed for over 2h are treated as absent and
    /// declared order stands.
    #[serde(default)]
    pub combo_latency_ordering: bool,
    /// Deadline for collecting one request body on the inference
    /// and admin surfaces, in milliseconds. The 32 MiB size limit
    /// bounds memory; this bounds time, so a client trickling a
    /// body byte by byte (or declaring a `Content-Length` it
    /// never finishes sending) cannot hold a connection and a
    /// handler task indefinitely — it answers `408` in the
    /// surface envelope. Only body collection is timed: response
    /// streaming (SSE) is never cut by it. Default 60s, which
    /// still admits a full 32 MiB vision payload at ~4.5 Mbit/s;
    /// raise it for slower links. Applies on config reload
    /// without a restart. Zero is a config error, not "no
    /// deadline" — an unbounded body read is the hole this
    /// closes, so there is no off switch.
    #[serde(default = "default_body_read_timeout_ms")]
    pub body_read_timeout_ms: u64,
    /// Global cap on concurrently served inference requests
    /// (`POST /v1/chat/completions` + `POST /v1/messages` +
    /// `POST /v1/responses`).
    /// Per-request resources are bounded (32 MiB body, body-read
    /// deadline) but the concurrent count was not: measured
    /// ~84 KB RSS + 2 FDs per sleeping request and ~5.9 MB per
    /// 1 MiB-body request, retained after disconnect, so 1,000
    /// concurrent 100 KB requests cost ~700 MB + 2,000 FDs —
    /// reachable by legitimate parallel-agent load, not only
    /// abuse. Absent defers to the hardware profile (VPS 32,
    /// Portable 128, Workstation 256), like
    /// `cache.max_memory_mb`. An explicit value is honored.
    /// Excess requests are rejected, never queued: `503`
    /// (`overloaded` / Anthropic `overloaded_error`) +
    /// `Retry-After: 1`, before the body is read. The permit is
    /// held until the response stream ends; dashboard, models,
    /// and admin routes are exempt. Applies on config reload
    /// without a restart (shrinking never revokes held permits).
    /// Zero is a config error, not "no cap" — there is no off
    /// switch.
    #[serde(default)]
    pub max_concurrent_requests: Option<usize>,
    /// Budget, in MiB, on the summed declared request-body sizes
    /// of concurrently served inference requests — the
    /// byte-weighted side of the concurrency gate. The count
    /// cap alone admits `max_concurrent_requests` x the 32 MiB
    /// body limit (32 x 32 MiB = 1 GiB of bodies on the VPS
    /// profile, before JSON-parse expansion); this bounds the
    /// bytes. Each request is charged its `Content-Length`
    /// (rounded up to 64 KiB units, capped at the 32 MiB body
    /// limit) before its body is read; a request without a
    /// usable `Content-Length` (chunked transfer) is charged
    /// the full 32 MiB body limit (it may be max-size),
    /// settling to the actual length once collected.
    /// Small requests stay count-bound exactly as
    /// before: the profile budgets (VPS 64, Portable 256,
    /// Workstation 512 MiB) hold the full profile request count
    /// at a 2 MiB average body. A lone request is always
    /// admitted, even one larger than the whole budget, so a
    /// single max-size body can never starve. Excess requests
    /// are rejected like count saturation: `503` (`overloaded`
    /// / Anthropic `overloaded_error`) + `Retry-After: 1`,
    /// never queued, before the body is read; the charge is
    /// held until the response stream ends and released on
    /// completion, error, and client disconnect alike.
    /// Dashboard, models, and admin routes are exempt. Absent
    /// defers to the hardware profile, like
    /// `max_concurrent_requests`; an explicit value is honored
    /// and applies on config reload without a restart
    /// (shrinking never revokes held charges). Zero is a config
    /// error, not "no budget" — there is no off switch.
    #[serde(default)]
    pub max_concurrent_body_mb: Option<usize>,
    /// Cap on simultaneously accepted client connections, all
    /// routes included. The concurrent-request cap cannot bound
    /// these: a connection that never (or slowly) sends headers
    /// sits pre-auth and pre-request, held only by the 30s
    /// header-read timeout, so the count inside that window was
    /// unbounded — measured ~13 KiB RSS + 1 FD per
    /// idle/pre-header connection, and at a 1024 soft FD limit
    /// ~1,014 of them (a sustained ~34/s refresh) exhaust the
    /// process, starving legitimate clients in the accept
    /// backlog and leaving no FD for upstream connections.
    /// Absent defers to the hardware profile (VPS 128, Portable
    /// 256, Workstation 512), like `cache.max_memory_mb`; the
    /// defaults sit above the profile request caps so in-flight
    /// inference plus dashboard/models/admin traffic and pooled
    /// idle keep-alive connections fit. An explicit value is
    /// honored — keep it above `max_concurrent_requests`, or
    /// saturated inference leaves no connection for the
    /// dashboard (startup/reload warns). Excess connections are
    /// accepted and closed immediately, never queued in the
    /// backlog. Applies on config reload without a restart
    /// (shrinking never revokes held connections). Zero is a
    /// config error, not "no cap" — there is no off switch.
    #[serde(default)]
    pub max_connections: Option<usize>,
    /// Browser origins allowed to call the `/v1/*` inference
    /// surface cross-origin (CORS), e.g.
    /// `["https://app.example.com", "http://localhost:3000"]`.
    /// Default empty = CORS off: no `Access-Control-*` headers
    /// and preflight `OPTIONS` answers the ordinary 405, so a
    /// web page cannot read responses from a loopback router it
    /// was never invited to use. Each entry must be a bare
    /// origin — `http://` or `https://`, host, optional port,
    /// no path/query/userinfo — and `*` is rejected outright:
    /// a wildcard would let any site spend the operator's
    /// inference keys from the visitor's browser. Only exact
    /// listed origins are echoed back (never `*`, never with
    /// credentials), only on `/v1/*` (the admin surface and
    /// dashboard stay same-origin), and auth is unchanged: an
    /// allowed origin still needs a valid inference key when
    /// keys are configured. Applies on config reload.
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}
fn default_port() -> u16 {
    20128
}
fn default_remote_catalog_interval() -> u64 {
    900
}
fn default_body_read_timeout_ms() -> u64 {
    60_000
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            api_keys: Vec::new(),
            api_key_env: Vec::new(),
            allow_open_non_loopback: false,
            allow_shared_database: false,
            admin_keys: Vec::new(),
            admin_key_env: Vec::new(),
            log_dir: None,
            allow_local_upstreams: false,
            auto_discover_proxies: true,
            auto_discover_local: true,
            remote_catalog_url: None,
            remote_catalog_interval_secs: default_remote_catalog_interval(),
            auto_combos: true,
            auto_free_only: false,
            combo_latency_ordering: false,
            body_read_timeout_ms: default_body_read_timeout_ms(),
            max_concurrent_requests: None,
            max_concurrent_body_mb: None,
            max_connections: None,
            cors_allowed_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// SQLite path for usage rows and runtime state. Empty disables
    /// persistence. A leading `~` / `~/` expands against the home
    /// directory (`HOME`) at load; relative paths anchor to the
    /// config file's directory.
    #[serde(default = "default_db_path")]
    pub sqlite_path: String,
    /// Raw usage-row retention in days. Rows older than this are
    /// folded into a per-day rollup (counts, tokens, and costs stay
    /// exact forever; only per-row detail and exact latency
    /// percentiles age out). Absent = 90 days; `0` = keep raw rows
    /// forever. Whatever is set, rows younger than 48 hours and
    /// the newest 5,000 rows are never folded, so the daily budget
    /// and trailing-24h aggregates always read complete raw data.
    /// Applies on config reload without a restart.
    #[serde(default)]
    pub usage_retention_days: Option<u32>,
}

fn default_db_path() -> String {
    "vibe-router.db".to_string()
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            sqlite_path: default_db_path(),
            usage_retention_days: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Cache: in-memory LRU prompt & response cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Explicit cache capacity in MB. `None` (the default when the key is
    /// absent) defers to the detected `HardwareProfile`; an explicit value
    /// in TOML is always honored, even when it equals a profile default.
    #[serde(default)]
    pub max_memory_mb: Option<usize>,
    #[serde(default = "default_cache_ttl_secs")]
    pub ttl_seconds: u64,
    #[serde(default)]
    pub stream_cache: bool,
    /// Opt-in caller partition (wave 57 batch C): key cache
    /// entries per presenting client key (truncated hash of
    /// the key material), so one caller's cached answer never
    /// replays to another. Default `false` = the shared
    /// cache, byte-identical keys, zero behaviour change.
    /// Hot-reloadable like `stream_cache`. Open mode (no
    /// client keys) has no caller identity and stays shared
    /// even when this is on. Rotating a key cold-starts that
    /// caller's partition; duplicate keys share one.
    #[serde(default)]
    pub partition_by_client_key: bool,
}

fn default_cache_ttl_secs() -> u64 {
    1800 // 30 minutes
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_memory_mb: None,
            ttl_seconds: default_cache_ttl_secs(),
            stream_cache: false,
            partition_by_client_key: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Caveman: opt-in terse-style system directive
// ---------------------------------------------------------------------------

/// Cap on a `caveman.prompt` override, in bytes. The directive is
/// appended to the system prompt, so an unbounded override would
/// tax every request; 2 KiB is far beyond a style instruction.
pub const CAVEMAN_PROMPT_MAX_BYTES: usize = 2048;

/// How terse Caveman mode asks the model to be. Serialized as
/// `light` / `medium` / `full`; an unknown level is a config parse
/// error, never a silent default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CavemanLevel {
    Light,
    #[default]
    Medium,
    Full,
}

impl CavemanLevel {
    /// Wire/log spelling (`light` / `medium` / `full`).
    pub fn as_str(self) -> &'static str {
        match self {
            CavemanLevel::Light => "light",
            CavemanLevel::Medium => "medium",
            CavemanLevel::Full => "full",
        }
    }

    /// Parse a level spelling (the `x-vibe-caveman` header values
    /// `light` / `medium` / `full`; `off` is handled by the
    /// caller). Case-insensitive, surrounding whitespace ignored.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => Some(CavemanLevel::Light),
            "medium" => Some(CavemanLevel::Medium),
            "full" => Some(CavemanLevel::Full),
            _ => None,
        }
    }
}

/// `[caveman]` — append a terse-style directive to the system
/// prompt. Off by default; a per-request `x-vibe-caveman` header
/// (`off|light|medium|full`) overrides this section either way.
/// No token-savings figure is claimed anywhere: the directive asks
/// for terse prose, and whether a given model complies (and what
/// that does to output length) is the model's behaviour, not a
/// measured Router property.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CavemanConfig {
    /// Master switch for requests without an `x-vibe-caveman`
    /// header. Default `false`.
    #[serde(default)]
    pub enabled: bool,
    /// Directive strength when enabled. Default `medium`.
    #[serde(default)]
    pub level: CavemanLevel,
    /// Optional directive override, replacing the built-in text
    /// for every level. Capped at [`CAVEMAN_PROMPT_MAX_BYTES`]
    /// bytes, no control characters (validated at load).
    #[serde(default)]
    pub prompt: Option<String>,
}

impl CavemanConfig {
    /// The directive text to append at `level`: the operator
    /// override when set, else the built-in for the level. Every
    /// built-in carries the same guardrails — code, JSON, tool
    /// arguments, errors, and numbers stay exact; only prose gets
    /// terse.
    pub fn directive(&self, level: CavemanLevel) -> String {
        if let Some(prompt) = &self.prompt {
            return prompt.trim().to_string();
        }
        let style = match level {
            CavemanLevel::Light => {
                "Answer tersely: cut filler, hedging, and repetition; prefer                  short sentences, and fragments where clarity allows. Lead                  with the answer."
            }
            CavemanLevel::Medium => {
                "Answer in a terse, telegraphic style: drop articles, filler,                  and pleasantries; use fragments and short lines. Lead with                  the answer."
            }
            CavemanLevel::Full => {
                "Answer in maximally terse caveman style: fragments only, no                  articles, no filler, no pleasantries, minimal words per                  line. Lead with the answer."
            }
        };
        format!(
            "{style} Keep code, JSON, tool arguments, error messages, file              paths, commands, and numbers exact and complete; never              abbreviate or alter them. Do not drop required detail,              warnings, or caveats that affect correctness or safety."
        )
    }
}

// ---------------------------------------------------------------------------
// RTK: opt-in tool-result compression
// ---------------------------------------------------------------------------

/// Floor for every `[rtk]` byte bound. Below 1 KiB the kept
/// head/tail (or the eligibility threshold) is too small to be
/// meaningful context.
pub const RTK_BYTES_FLOOR: usize = 1_024;
/// Ceiling for `rtk.min_bytes` (4 MiB): a threshold above this
/// would compress almost nothing a client can send (bodies cap
/// at 32 MiB) and reads as a typo.
pub const RTK_MIN_BYTES_MAX: usize = 4 * 1024 * 1024;
/// Ceiling for `rtk.head_bytes` / `rtk.tail_bytes` (1 MiB each).
pub const RTK_HEAD_TAIL_MAX: usize = 1024 * 1024;
/// Marker room in the `head + tail + room < min` validation:
/// the omission marker itself must fit inside the saving.
pub const RTK_MARKER_ROOM_BYTES: usize = 512;

fn default_rtk_min_bytes() -> usize {
    16_384
}
fn default_rtk_head_tail_bytes() -> usize {
    6_144
}

/// `[rtk]` — compress oversized tool results in the canonical
/// request body before routing (see `vibe-router-translate::rtk`
/// for the rewrite rules). Off by default; a per-request
/// `x-vibe-rtk` header (`off|on`) overrides this section either
/// way. Savings are exact bytes of tool-result text removed —
/// no token or dollar figure is claimed anywhere.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RtkConfig {
    /// Master switch for requests without an `x-vibe-rtk`
    /// header. Default `false`.
    #[serde(default)]
    pub enabled: bool,
    /// A tool-result text must exceed this many bytes (and span
    /// at least 50 lines) to be eligible. Default 16384.
    #[serde(default = "default_rtk_min_bytes")]
    pub min_bytes: usize,
    /// Whole lines kept from the head, up to this many bytes.
    /// Default 6144.
    #[serde(default = "default_rtk_head_tail_bytes")]
    pub head_bytes: usize,
    /// Whole lines kept from the tail, up to this many bytes.
    /// Default 6144.
    #[serde(default = "default_rtk_head_tail_bytes")]
    pub tail_bytes: usize,
    /// Collapse consecutive duplicate-line runs (≥4) before, and
    /// possibly instead of, truncating. Default `true`.
    #[serde(default = "default_true")]
    pub dedupe_repeated_lines: bool,
    /// Skip tool results after the last assistant message (the
    /// newest, not-yet-answered evidence). Default `true`.
    #[serde(default = "default_true")]
    pub keep_latest: bool,
}

impl Default for RtkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_bytes: default_rtk_min_bytes(),
            head_bytes: default_rtk_head_tail_bytes(),
            tail_bytes: default_rtk_head_tail_bytes(),
            dedupe_repeated_lines: true,
            keep_latest: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Guardrails: opt-in PII / prompt-injection scanning
// ---------------------------------------------------------------------------

/// What guardrails do when the PII/secret scanner matches.
/// Serialized as `warn` / `redact` / `block`; an unknown action
/// is a config parse error, never a silent default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardrailsPiiAction {
    /// Report counts/kinds (headers + status counters) and let
    /// the request proceed unchanged. The default: turning
    /// guardrails on must not silently alter or refuse traffic
    /// the operator has not yet seen counted.
    #[default]
    Warn,
    /// Replace each match with `[REDACTED:<kind>]` before the
    /// cache key, so the redacted form is what is cached and
    /// sent upstream.
    Redact,
    /// Refuse locally with a 400 naming counts/kinds only; no
    /// upstream is contacted and nothing is cached.
    Block,
}

impl GuardrailsPiiAction {
    /// Wire/log spelling (`warn` / `redact` / `block`).
    pub fn as_str(self) -> &'static str {
        match self {
            GuardrailsPiiAction::Warn => "warn",
            GuardrailsPiiAction::Redact => "redact",
            GuardrailsPiiAction::Block => "block",
        }
    }
}

/// What guardrails do when the prompt-injection heuristics
/// match. Serialized as `warn` / `block` — there is no redact:
/// rewriting an instruction phrase would leave a mangled
/// instruction, not a safe one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardrailsInjectionAction {
    /// Report counts (headers + status counters) and let the
    /// request proceed unchanged. The default.
    #[default]
    Warn,
    /// Refuse locally with a 400 naming the count only; no
    /// upstream is contacted and nothing is cached.
    Block,
}

impl GuardrailsInjectionAction {
    /// Wire/log spelling (`warn` / `block`).
    pub fn as_str(self) -> &'static str {
        match self {
            GuardrailsInjectionAction::Warn => "warn",
            GuardrailsInjectionAction::Block => "block",
        }
    }
}

/// `[guardrails]` — scan outbound request text on every
/// surface for PII/secret patterns (email, phone, Luhn-valid
/// card-like numbers, well-known API-key prefixes, mod-97
/// IBANs) and conservative prompt-injection override phrases
/// (see `vibe-router-translate::guardrails` for the matchers
/// and their false-positive safeguards). Off by default; a
/// per-request `x-vibe-guardrails: on` header opts a request
/// in, but `off` is honoured only when
/// `allow_header_override` is set — or when every action is
/// `warn`, where disabling costs reporting only. An inference
/// client must not be able to switch off operator
/// block/redact enforcement (wave 31 H1). Transparency is
/// counts and kinds
/// only — a matched value is never logged, headed, or counted
/// anywhere. Applied after Caveman/RTK and before the cache
/// key, so what is scanned (and, under `redact`, cached) is
/// exactly what would go upstream.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuardrailsConfig {
    /// Master switch for requests without an
    /// `x-vibe-guardrails` header. Default `false`.
    #[serde(default)]
    pub enabled: bool,
    /// Scan for PII/secret patterns. Default `true`.
    #[serde(default = "default_true")]
    pub scan_pii: bool,
    /// Action on a PII/secret match: `warn` (default),
    /// `redact`, or `block`.
    #[serde(default)]
    pub pii_action: GuardrailsPiiAction,
    /// Scan user/tool text for prompt-injection override
    /// phrases. Default `true`.
    #[serde(default = "default_true")]
    pub scan_injection: bool,
    /// Action on an injection match: `warn` (default) or
    /// `block`.
    #[serde(default)]
    pub injection_action: GuardrailsInjectionAction,
    /// Let a per-request `x-vibe-guardrails: off` header
    /// disable scanning even when an action is `block` or
    /// `redact`. Default `false`: enforcement is the
    /// operator's, and any inference client could otherwise
    /// bypass it with one header. Warn-only configs always
    /// honour `off` (nothing is enforced to bypass), and
    /// `on` is always honoured (opting in is stricter).
    #[serde(default)]
    pub allow_header_override: bool,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            scan_pii: true,
            pii_action: GuardrailsPiiAction::default(),
            scan_injection: true,
            injection_action: GuardrailsInjectionAction::default(),
            allow_header_override: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Response healing: opt-in bounded syntax repair (wave 70 batch B)
// ---------------------------------------------------------------------------

/// `[response_healing]` — bounded, syntax-only repair of
/// JSON text on the way out (see
/// `vibe-router-translate::healing` for the closed repair
/// list): message content when JSON was requested, and
/// tool-call argument strings. Off by default. Precedence
/// per request is header > body > config: an
/// `x-vibe-response-healing: on|off` header (every surface)
/// wins, then the OpenRouter-compatible body
/// `plugins: [{"id": "response-healing"}]` (chat /
/// Responses), then this section. Healing is non-streaming
/// only — a healing request with `stream: true` is a loud
/// 400, never a silent no-op — and healing requests bypass
/// the prompt cache get and put, so a healed answer is
/// never replayed as if the model had produced it.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseHealingConfig {
    /// Operator default for requests that state neither the
    /// header nor the body plugin. Default `false`.
    /// Hot-reloadable like the other opt-in sections.
    #[serde(default)]
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// Trace context: W3C traceparent/tracestate propagation (wave 71 batch B)
// ---------------------------------------------------------------------------

/// `[trace_context]` — W3C trace-context propagation. On
/// by default: a client that sends a valid `traceparent`
/// explicitly asked for propagation, and honoring it (with
/// an operator opt-out) is what LiteLLM/Portkey do. While
/// on, a valid inbound header is forwarded to every
/// upstream attempt (gateway span id as the parent,
/// sampled flag faithful, `tracestate` verbatim when it
/// validates), echoed on the response
/// (`x-vibe-trace-id` + `traceparent`), and the trace id
/// is stored on the usage row. While off, `traceparent` /
/// `tracestate` / `baggage` are stripped at ingress and
/// nothing is forwarded, echoed, or stored. `baggage` is
/// never forwarded or stored either way (deliberate
/// non-goal: it routinely carries user/session ids). This
/// propagates context and records the trace id; it does
/// not create, store, or export spans.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TraceContextConfig {
    /// Honor client-sent trace context. Default `true`.
    /// Hot-reloadable: toggling applies to the next
    /// request.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for TraceContextConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

// ---------------------------------------------------------------------------
// Usage: client-stated request tags (wave 74 batch B)
// ---------------------------------------------------------------------------

/// `[usage]`: recorded-usage labelling. One switch for
/// now: whether client-stated request tags
/// (`x-vibe-tags` / `x-litellm-tags` header, or body
/// `metadata.tags`) are recorded on the usage row for
/// cost/usage attribution. On by default: a client that
/// states tags explicitly asked for the attribution, and
/// recording needs no opt-in. While off, a request
/// carrying tags in either spelling is a loud 400 naming
/// this switch, never silently dropped (the
/// `strategy.allow_client_deadline` precedent); untagged
/// requests serve normally either way. Tags are
/// self-asserted and untrusted: an attribution label,
/// never an identity, and never used for auth, routing,
/// affinity, rate limiting, budgets, or the cache key.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsageConfig {
    /// Record client-stated request tags on the usage
    /// row. Default `true`. Hot-reloadable: toggling
    /// applies to the next request.
    #[serde(default = "default_true")]
    pub record_request_tags: bool,
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            record_request_tags: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Alerts: operator webhook notifications (wave 54 batch B)
// ---------------------------------------------------------------------------

/// `[alerts]` — minimal operator webhook alerts. Off by
/// default: no `webhook_url`, no delivery worker, no events.
/// The URL is operator config only (never request-derived);
/// it is validated at config load here and again at delivery
/// time in the server (DNS answers checked and pinned there).
///
/// Scheme policy, decided for v1: `https` to a public target
/// is the default shape. Plain `http` is allowed only when
/// `allow_private_targets = true` AND the host is a literal
/// loopback/private IP or `localhost` — a local receiver on
/// the same box/LAN the operator explicitly opted into.
/// `http` to a public hostname is always rejected (the
/// signing secret's HMAC would still authenticate, but the
/// payload would cross the network in cleartext for no
/// reason). Cloud-metadata targets (169.254.169.254,
/// fd00:ec2::254, `metadata.google.internal`, any link-local
/// address) are rejected always, even with
/// `allow_private_targets`: no alert receiver lives there.
///
/// `Debug` is manual: the secret redacts like every other
/// config secret and the URL goes through core's redactor
/// (a query-string token must not print).
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AlertsConfig {
    /// Webhook endpoint. Absent = alerts off. Credentials in
    /// the URL and fragments are rejected; put auth in
    /// `webhook_secret` (HMAC signing) instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    /// HMAC-SHA256 signing secret: a literal, or an
    /// `env:NAME` / `file:/path` secret reference like every
    /// other config secret. Absent = unsigned deliveries
    /// (allowed, not recommended). An empty reference
    /// (`env:` with no name) and an empty/whitespace literal
    /// are config errors (wave 58 audit: a blank literal
    /// passed load, then dropped every alert at resolve);
    /// a reference that fails to resolve drops the alert
    /// rather than sending it unsigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_secret: Option<String>,
    /// Permit loopback/private webhook targets (and plain
    /// `http` to them). Default `false`: a public `https`
    /// endpoint is the only shape accepted. Metadata and
    /// link-local targets stay rejected either way.
    #[serde(default)]
    pub allow_private_targets: bool,
    /// Daily-budget warning threshold, percent of
    /// `limits.daily_budget_micros` (1..=99, default 80).
    /// `budget.threshold_crossed` fires once per UTC day at
    /// or past it; `budget.exhausted` fires once per UTC day
    /// at the cap itself.
    #[serde(default = "default_budget_threshold_pct")]
    pub budget_threshold_pct: u32,
    /// Emit the two daily-budget events. Default `true`
    /// (they still need a cap and a webhook URL to fire).
    /// `test.ping` via `POST /api/alerts/test` is unaffected.
    #[serde(default = "default_true")]
    pub budget_events: bool,
    /// Emit the provider transition events
    /// (`provider.auth_failed`, `provider.exhausted`,
    /// `provider.secret_unresolvable`) the transport
    /// observes in the key pools. Default `true`
    /// (they still need a webhook URL to fire; with no URL
    /// nothing spawns and nothing is emitted).
    /// `test.ping` via `POST /api/alerts/test` is unaffected.
    #[serde(default = "default_true")]
    pub provider_events: bool,
}

fn default_budget_threshold_pct() -> u32 {
    80
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            webhook_url: None,
            webhook_secret: None,
            allow_private_targets: false,
            budget_threshold_pct: default_budget_threshold_pct(),
            budget_events: true,
            provider_events: true,
        }
    }
}

impl std::fmt::Debug for AlertsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertsConfig")
            .field(
                "webhook_url",
                &self
                    .webhook_url
                    .as_deref()
                    .map(vibe_router_core::redact_url_for_log),
            )
            .field(
                "webhook_secret",
                &self.webhook_secret.as_deref().map(redacted_secret),
            )
            .field("allow_private_targets", &self.allow_private_targets)
            .field("budget_threshold_pct", &self.budget_threshold_pct)
            .field("budget_events", &self.budget_events)
            .field("provider_events", &self.provider_events)
            .finish()
    }
}

/// True for addresses that must never receive an alert, even
/// with `allow_private_targets`: link-local (incl. the cloud
/// metadata 169.254.169.254 and fe80::/10), unspecified,
/// multicast, broadcast, and the AWS IPv6 metadata address
/// fd00:ec2::254 (ULA, so the private check alone would let
/// `allow_private_targets` wave it through).
pub fn alert_ip_always_blocked(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            // Unwrap IPv4-embedding forms first so an embedded
            // metadata address cannot dress as IPv6 (wave 56
            // audit: mapped/compatible were unwrapped, NAT64
            // and 6to4 were not, so allow_private waived the
            // only table that judged them). Mirrors the
            // upstream guard's embedding table.
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                if v6.is_loopback() {
                    return false;
                }
                return alert_ip_always_blocked(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                IpAddr::V4(std::net::Ipv4Addr::new(
                    (hi >> 8) as u8,
                    hi as u8,
                    (lo >> 8) as u8,
                    lo as u8,
                ))
            };
            if seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
                // 64:ff9b::/96 NAT64 well-known: embedded
                // IPv4 is the low 32 bits.
                return alert_ip_always_blocked(embedded(seg[6], seg[7]));
            }
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
                // 64:ff9b:1::/48 local-use NAT64: a translation
                // prefix for local networks whose embedded
                // layout varies, so the prefix is refused
                // outright, like the upstream guard.
                return true;
            }
            if seg[0] == 0x2002 {
                // 2002::/16 6to4: embedded IPv4 is segments
                // 1..3.
                return alert_ip_always_blocked(embedded(seg[1], seg[2]));
            }
            if seg[0] == 0x2001 && seg[1] == 0 {
                // 2001::/32 Teredo: server IPv4 in segments
                // 2..4, client IPv4 the bitwise NOT of the low
                // 32 bits; either endpoint always-blocked
                // refuses the tunnel.
                let server = embedded(seg[2], seg[3]);
                let client = IpAddr::V4(std::net::Ipv4Addr::new(
                    !((seg[6] >> 8) as u8),
                    !(seg[6] as u8),
                    !((seg[7] >> 8) as u8),
                    !(seg[7] as u8),
                ));
                return alert_ip_always_blocked(server) || alert_ip_always_blocked(client);
            }
            v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || seg == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254]
        }
    }
}

/// True for a literal IP that is not a public unicast target:
/// loopback, RFC1918/ULA private, CGNAT, documentation,
/// benchmarking, reserved. Mirrors the server guard's table
/// for the literal case; DNS answers are judged at delivery
/// by the server (which also pins the validated answer)
/// through [`alert_ip_non_public_resolved`].
pub fn alert_ip_non_public(ip: std::net::IpAddr) -> bool {
    alert_ip_non_public_inner(ip, false)
}

/// [`alert_ip_non_public`] for a DNS answer (wave 55 audit
/// A2): identical except the fake-IP placeholder ranges —
/// 198.18.0.0/15 benchmarking and the documentation ranges
/// (TEST-NET-1/2/3, 2001:db8::/32) — are allowed, mirroring
/// the server guard's resolved-answer exemption. Clash-style
/// fake-IP resolvers answer public names from those ranges
/// and intercept the connection; they are not routable
/// targets a webhook could be steered to, unlike loopback /
/// RFC1918 / CGNAT answers, which stay blocked. Literal IPs
/// in the URL keep the full table ([`alert_ip_non_public`]),
/// and metadata/link-local answers stay always-blocked
/// ([`alert_ip_always_blocked`], also folded in here).
pub fn alert_ip_non_public_resolved(ip: std::net::IpAddr) -> bool {
    alert_ip_non_public_inner(ip, true)
}

fn alert_ip_non_public_inner(ip: std::net::IpAddr, resolved: bool) -> bool {
    use std::net::IpAddr;
    if alert_ip_always_blocked(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                // Fake-IP placeholders: blocked as literals,
                // allowed as DNS answers (see above).
                || (!resolved && v4.is_documentation())
                || o[0] == 0
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                || (!resolved && o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return alert_ip_non_public_inner(IpAddr::V4(v4), resolved);
            }
            let seg = v6.segments();
            // NAT64 well-known / 6to4 embed an IPv4 target.
            if seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
                return alert_ip_non_public_inner(
                    IpAddr::V4(std::net::Ipv4Addr::new(
                        (seg[6] >> 8) as u8,
                        seg[6] as u8,
                        (seg[7] >> 8) as u8,
                        seg[7] as u8,
                    )),
                    resolved,
                );
            }
            if seg[0] == 0x2002 {
                return alert_ip_non_public_inner(
                    IpAddr::V4(std::net::Ipv4Addr::new(
                        (seg[1] >> 8) as u8,
                        seg[1] as u8,
                        (seg[2] >> 8) as u8,
                        seg[2] as u8,
                    )),
                    resolved,
                );
            }
            (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 (also always-blocked)
                // 2001:db8::/32 documentation is a fake-IP
                // placeholder when resolved, like the guard.
                || (!resolved && seg[0] == 0x2001 && seg[1] == 0x0db8)
                || (seg[0] == 0x2001 && seg[1] == 0) // Teredo
                || (seg[0] == 0x2001 && seg[1] == 2 && seg[2] == 0) // benchmarking
                || (seg[0] == 0x2001 && (seg[1] & 0xfff0) == 0x0020) // ORCHIDv2
                || (seg[0] == 0x3fff && (seg[1] & 0xf000) == 0) // documentation
                || (seg[0] & 0xe000) != 0x2000 // outside global unicast 2000::/3
        }
    }
}

impl AlertsConfig {
    /// True when a webhook URL is configured (alerts on).
    pub fn enabled(&self) -> bool {
        self.webhook_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
    }

    /// Load-time validation. The server re-validates at
    /// delivery (same function) and additionally checks and
    /// pins DNS answers, so a config that passes here can
    /// still be refused there if DNS turns private.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=99).contains(&self.budget_threshold_pct) {
            return Err("alerts.budget_threshold_pct must be between 1 and 99".to_string());
        }
        if let Some(secret) = &self.webhook_secret {
            if secret.trim().is_empty() {
                return Err(
                    "alerts.webhook_secret is empty (omit it for unsigned deliveries, or state a literal / env:NAME / file:/path secret)"
                        .to_string(),
                );
            }
            if matches!(
                vibe_router_core::parse_secret_reference(secret),
                Some(vibe_router_core::SecretRef::Empty)
            ) {
                return Err(
                    "alerts.webhook_secret is an empty secret reference (env:/file: with                      nothing after it); name the variable/file or remove the field"
                        .to_string(),
                );
            }
            // `env:A=B` validated exit-0 (warning only) and
            // then failed resolving at serve (wave 88 batch
            // A): a name that cannot exist is a load error
            // naming the field, like every other position.
            if invalid_env_secret_ref(secret) {
                return Err(
                    "alerts.webhook_secret names a variable that is not a valid \
                     environment variable name (a letter or `_`, then letters, \
                     digits, and `_`)"
                        .to_string(),
                );
            }
        }
        let Some(raw) = self.webhook_url.as_deref() else {
            return Ok(());
        };
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("alerts.webhook_url is empty (omit it to disable alerts)".to_string());
        }
        validate_alert_webhook_url(raw, self.allow_private_targets)
            .map_err(|e| format!("alerts.webhook_url {e}"))
    }
}

/// Structural + literal-target validation of an alert webhook
/// URL (see [`AlertsConfig`] for the scheme policy). Shared
/// by config load and server delivery; DNS-answer checks are
/// the server's, at delivery time. Error strings never echo
/// the full URL (a query token must not reach logs).
pub fn validate_alert_webhook_url(raw: &str, allow_private: bool) -> Result<(), String> {
    let u = url::Url::parse(raw).map_err(|_| "is not a valid URL".to_string())?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err(
            "must not carry credentials (use alerts.webhook_secret signing instead)".to_string(),
        );
    }
    if u.fragment().is_some() {
        return Err("must not carry a fragment".to_string());
    }
    let host = u.host_str().ok_or_else(|| "has no host".to_string())?;
    let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lc == "metadata.google.internal" || host_lc.ends_with(".metadata.google.internal") {
        return Err("targets a cloud metadata hostname, which is always rejected".to_string());
    }
    let literal_ip: Option<std::net::IpAddr> = match u.host() {
        Some(url::Host::Ipv4(v4)) => Some(v4.into()),
        Some(url::Host::Ipv6(v6)) => Some(v6.into()),
        _ => None,
    };
    let is_localhost = host_lc == "localhost" || host_lc.ends_with(".localhost");
    if let Some(ip) = literal_ip {
        if alert_ip_always_blocked(ip) {
            return Err(
                "targets a link-local/metadata address, which is always rejected".to_string(),
            );
        }
        if alert_ip_non_public(ip) && !allow_private {
            return Err(
                "targets a loopback/private address; set alerts.allow_private_targets =                  true to permit a trusted local receiver"
                    .to_string(),
            );
        }
    } else if is_localhost && !allow_private {
        return Err(
            "targets localhost; set alerts.allow_private_targets = true to permit a              trusted local receiver"
                .to_string(),
        );
    }
    match u.scheme() {
        "https" => Ok(()),
        "http" => {
            let local_shape = is_localhost || literal_ip.is_some_and(alert_ip_non_public);
            if allow_private && local_shape {
                Ok(())
            } else {
                Err(
                    "must use https (plain http is allowed only to a literal                      loopback/private or localhost target with                      alerts.allow_private_targets = true)"
                        .to_string(),
                )
            }
        }
        other => Err(format!(
            "uses scheme `{other}`; only https (or local http, see alerts docs) is allowed"
        )),
    }
}

// ---------------------------------------------------------------------------
// Limits: cooldown + backoff + rate limits
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    #[serde(default)]
    pub cooldown: CooldownConfig,
    #[serde(default)]
    pub backoff: BackoffConfig,
    /// Per-model rate limits, keyed by `provider/model`. Only the
    /// requests-per-minute scope is implemented (see `RateLimitScope`).
    #[serde(default)]
    pub rate_limits: HashMap<String, RateLimitConfig>,
    /// Daily spend cap in micro-dollars (1_000_000 = $1), over the UTC
    /// day, priced from recorded usage. Usage is priced from a
    /// persisted operator rate when one exists, else the model's
    /// declared `price_micros` (config/catalog/runtime), else an
    /// embedded frontier default; a model with no stated price is
    /// unpriced and accrues no spend. Absent/`None` = disabled.
    /// Once today's recorded spend reaches the cap, routing restricts
    /// candidates to known-free models (stated free only — unknown is
    /// not free); with no known-free candidate the request fails with
    /// a 429 budget error instead of silently spending. Zero is a
    /// config error (a typo, not "spend nothing ever" — that is what
    /// removing paid providers is for).
    #[serde(default)]
    pub daily_budget_micros: Option<u64>,
    /// Uniform fairness caps applied to *every* configured
    /// client API key (`server.api_keys` / `server.api_key_env`)
    /// individually: one noisy key cannot consume the whole
    /// global concurrency gate or burn unbounded request rate
    /// while other keys starve. Absent = no per-key caps (the
    /// global gate still applies). There is deliberately no
    /// per-key spend cap here: keys are anonymous slots, not
    /// named clients, and spend attribution needs a client
    /// identity model first (deferred, not approximated).
    #[serde(default)]
    pub per_api_key: Option<PerApiKeyConfig>,
}

/// `[limits.per_api_key]` — uniform per-client-key fairness
/// caps. Every field is optional; at least one must be set
/// (an empty table is a typo, rejected at load), zero is
/// rejected (omit the field to leave that dimension uncapped),
/// and the table itself is rejected when no client keys are
/// configured — caps with nobody to apply to would silently
/// do nothing while reading as protection.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PerApiKeyConfig {
    /// Max concurrently served inference requests per key
    /// (count dimension, held until the response stream ends,
    /// exactly like the global gate). Excess answers `503`
    /// (`client_concurrency_limit`) + `Retry-After: 1`, never
    /// queued.
    #[serde(default)]
    pub max_concurrent_requests: Option<usize>,
    /// Budget in MiB on the summed declared request-body
    /// sizes in flight per key (byte dimension of the same
    /// gate, same charging and lone-request rule as the
    /// global `server.max_concurrent_body_mb`).
    #[serde(default)]
    pub max_concurrent_body_mb: Option<usize>,
    /// Fixed-window requests-per-minute cap per key, exact
    /// (no safety margin: this is the operator's own fairness
    /// policy, not an upstream quota to stay under). Counted
    /// at the permit extractor, so cache hits count too — the
    /// cap bounds client request rate, not upstream spend.
    /// Excess answers `429` (`client_rate_limit_exceeded`) +
    /// `Retry-After` to the window reset. While set,
    /// authenticated inference responses also carry the
    /// presenting key's window state (wave 73 batch B):
    /// `x-ratelimit-limit-requests` /
    /// `-remaining-requests` / `-reset-requests` on the
    /// OpenAI surfaces, `anthropic-ratelimit-requests-*`
    /// on `/v1/messages` and `count_tokens`; absent when
    /// unset, and no token headers ever (no per-key TPM
    /// cap exists to report).
    #[serde(default)]
    pub requests_per_minute: Option<u32>,
}

impl PerApiKeyConfig {
    /// True when no dimension is capped (the empty table).
    pub fn is_empty(&self) -> bool {
        self.max_concurrent_requests.is_none()
            && self.max_concurrent_body_mb.is_none()
            && self.requests_per_minute.is_none()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CooldownConfig {
    /// Cooldown applied to a candidate that failed without a rule-specific one.
    #[serde(default = "default_transient_ms")]
    pub transient_ms: u64,
    /// Never cool down longer than this, even if a provider asks for hours.
    #[serde(default = "default_max_ms")]
    pub max_ms: u64,
}

fn default_transient_ms() -> u64 {
    30_000
}
fn default_max_ms() -> u64 {
    30 * 60_000
}

impl Default for CooldownConfig {
    fn default() -> Self {
        Self {
            transient_ms: default_transient_ms(),
            max_ms: default_max_ms(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BackoffConfig {
    /// Base delay for the first exponential backoff step.
    #[serde(default = "default_backoff_base")]
    pub base_ms: u64,
    /// Ceiling for a single backoff delay.
    #[serde(default = "default_backoff_max")]
    pub max_ms: u64,
    /// Maximum number of successive doublings.
    #[serde(default = "default_backoff_levels")]
    pub max_levels: u32,
}

fn default_backoff_base() -> u64 {
    2_000
}
fn default_backoff_max() -> u64 {
    5 * 60_000
}
fn default_backoff_levels() -> u32 {
    15
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            base_ms: default_backoff_base(),
            max_ms: default_backoff_max(),
            max_levels: default_backoff_levels(),
        }
    }
}

/// Which dimension a rate limit counts.
///
/// v0.1 implements [`RateLimitScope::RequestsPerMinute`] only. The others are
/// reserved: the enum is deliberately exhaustive so adding RPD/TPM/concurrency
/// is a compile-driven audit of every accounting site, not a silent default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum RateLimitScope {
    /// Requests per minute.
    RequestsPerMinute,
    // Reserved for later — do not implement in v0.1:
    //   RequestsPerDay, TokensPerMinute, TokensPerDay, Concurrency
}

/// A rate limit for one model.
///
/// The shape supports the future dimensions (per-minute/per-day, requests/
/// tokens, provider-reported vs configured) without any of them existing yet —
/// v0.1 fills in only `scope` + `limit` + `safety_margin`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    pub scope: RateLimitScope,
    /// The raw limit before the safety margin is applied.
    pub limit: u32,
    /// Fraction of the limit we refuse to exceed, in hundredths: 90 means use
    /// at most 90% of the declared limit. Waiting beats provoking a 429.
    #[serde(default = "default_safety_margin")]
    pub safety_margin_pct: u32,
}

fn default_safety_margin() -> u32 {
    90
}

impl RateLimitConfig {
    /// Effective limit after the safety margin. A limit of 100 at 90% is 90.
    pub fn effective(&self) -> u32 {
        self.limit.saturating_mul(self.safety_margin_pct.min(100)) / 100
    }
}

// ---------------------------------------------------------------------------
// Strategy: retry + failover policy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyConfig {
    /// Default retry attempts per candidate, keyed by status code.
    #[serde(default)]
    pub retry: RetryConfig,
    /// Ceiling on total wall-clock spent on one request across all candidates.
    /// `max_elapsed_ms` is accepted as an alias (set one, not both).
    #[serde(default = "default_request_budget_ms", alias = "max_elapsed_ms")]
    pub request_budget_ms: u64,
    /// Cap on contacted upstream sends for one client request
    /// across the whole combo chain, same-candidate retries
    /// included (multi-key rotation inside one send counts as
    /// that send; blocked/malformed candidates never contacted
    /// do not count). Default 16: a 64-member auto chain of dead
    /// free endpoints must fail bounded, not walk every member
    /// inside the wall-clock budget. `0` is a config error —
    /// raise the cap explicitly for a longer chain.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// Per-candidate wall-clock cap (ms): one combo
    /// member's attempt — sends plus same-candidate retry
    /// sleeps — may spend at most this long before the walk
    /// fails over, bounded by
    /// `min(request_budget_ms deadline, attempt start + cap)`.
    /// Applies only while an untried candidate remains
    /// behind the member; the sole/last member is uncapped,
    /// so the cap hastens failover to a real alternative
    /// and never converts a would-be serve into a terminal
    /// timeout. The native `count_tokens` forward is the
    /// one always-capped send (wave 98 batch B): its
    /// alternative is the local estimate, so a hung head
    /// is cut at the cap and the count estimates instead
    /// of holding for the whole request budget. A capped member also reserves one
    /// contacted send for that alternative: its retries /
    /// key rotation cannot spend the last send and strand
    /// the failover, at the cost of its final retry.
    /// Default 30000 (wave 96 batch A, live daily-free
    /// hang): absent used to mean no cap, so a hung
    /// member ate the full 60s connect timeout (200s
    /// first-chunk streaming, budget-capped) before
    /// failover and two hung members outlived the
    /// client's 120s. `0` disables the cap explicitly.
    #[serde(
        default = "default_max_member_elapsed_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_member_elapsed_ms: Option<u64>,
    /// Opt-in per-candidate contacted-send cap: total sends
    /// to one member, first send included, same-candidate
    /// retries counting against it (multi-key rotation
    /// inside one send counts as that send, like
    /// `max_attempts`). Absent (the default) = no
    /// per-member cap, today's behaviour. Must be
    /// `1..=max_attempts`; anything else is a config error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_member_attempts: Option<u32>,
    /// Time-to-first-byte budget per candidate.
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Budget for the first usable streamed chunk (prefill /
    /// time-to-first-token; comments/envelope do not count).
    #[serde(default = "default_first_chunk_timeout_ms")]
    pub first_chunk_timeout_ms: u64,
    /// Once tokens are flowing, how long a gap between usable
    /// chunks is tolerated (comments/envelope do not reset it).
    #[serde(default = "default_stall_timeout_ms")]
    pub stall_timeout_ms: u64,
    /// Opt-in cap on a single stream's total lifetime, from when
    /// the stream opens (headers received) until it ends. Absent
    /// (the default) = no total cap: a stream that keeps
    /// trickling inside `stall_timeout_ms` may run indefinitely.
    /// When set, a stream still open at the deadline is cut —
    /// partial content, an error event instead of `[DONE]`, a
    /// timeout verdict in health, and a 502 partial usage row.
    /// This is distinct from `request_budget_ms`, which bounds
    /// getting to first byte and deliberately never kills an
    /// opened stream. `0` is a config error (omit to disable).
    #[serde(default)]
    pub stream_total_timeout_ms: Option<u64>,
    /// Cap on how long one request may sleep waiting for the
    /// earliest blocked candidate to reopen when *every*
    /// candidate is cooling down / rate-limited (ms). Default
    /// 2000: a reopen inside the cap (and inside
    /// `request_budget_ms`) waits and retries; a reopen beyond
    /// it fails fast with the terminal 429/503 and an honest
    /// `Retry-After` instead of holding the request (and a
    /// connection) for the whole cooldown — under load that
    /// queueing collapsed throughput. `0` = never wait. Like
    /// every other duration, a nonzero value past 7 days is a
    /// config error (the request budget bounds the actual
    /// sleep, so a larger cap could only be a typo).
    #[serde(default = "default_max_blocked_wait_ms")]
    pub max_blocked_wait_ms: u64,
    /// Opt-in pre-header stream early-commit grace period (ms).
    /// Absent (the default) = the streaming handlers wait for
    /// `route()` to resolve before sending response headers, so a
    /// terminal failure is a real HTTP status with an error
    /// envelope. When set, a streaming request whose routing has
    /// not resolved within this grace commits to `200` SSE with an
    /// immediate keep-alive and heartbeats while routing (incl.
    /// failover) continues; a terminal failure after commit can
    /// then only be an in-stream error frame (followed by `[DONE]`), the
    /// usage row keeps the real terminal status, and telemetry
    /// headers are omitted (unknown at commit). Trades exact
    /// status codes for bounded time-to-first-byte behind
    /// proxies/clients with header timeouts. `0` is a config
    /// error (omit to disable).
    #[serde(default)]
    pub stream_early_commit_ms: Option<u64>,
    /// Cache-aware session affinity (`[strategy.affinity]`):
    /// pin a session to the concrete model that last served
    /// it so the provider-side prompt cache stays warm.
    /// Default off; a per-request `x-vibe-affinity: off`
    /// header always opts one request out, and `on` opts one
    /// in only when `enabled` or `allow_header_override`
    /// permits it.
    #[serde(default)]
    pub affinity: AffinityConfig,
    /// Data-policy requirement (`[strategy.data_policy]`):
    /// the operator floor every routed candidate's declared
    /// provider data policy must satisfy. Absent (the
    /// default) = no restriction, today's behaviour. When
    /// set, a candidate whose provider declares nothing (or
    /// not the needed field) is ineligible — unknown never
    /// satisfies a requirement — and an empty eligible set is
    /// a loud 403 `data_policy`, never a silent fallback.
    /// A per-request `x-vibe-data-policy: no-train,zdr`
    /// header can only tighten this floor, never loosen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_policy: Option<vibe_router_core::DataPolicyRequirement>,
    /// Operator price-ceiling floor, input side
    /// (`strategy.max_price_input_per_mtok`, dollars per 1M
    /// prompt tokens): no candidate whose stated input price
    /// exceeds this may serve any request — primary, every
    /// failover hop, auto combos, direct requests, side
    /// endpoints, pre-warms. Unknown-price candidates are
    /// ineligible while either side is set (unknown is not
    /// cheap); known-free and operator-declared subscription
    /// providers pass any ceiling. Absent (the default) = no
    /// floor on this side, today's behaviour. A per-request
    /// ceiling (`provider.max_price` body field or
    /// `x-vibe-max-price` header) can only tighten this
    /// floor, never loosen it. Negative / non-finite / huge
    /// values are config errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_price_input_per_mtok: Option<f64>,
    /// Operator price-ceiling floor, output side
    /// (`strategy.max_price_output_per_mtok`, dollars per 1M
    /// completion tokens). See
    /// [`Self::max_price_input_per_mtok`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_price_output_per_mtok: Option<f64>,
    /// Honour a client-sent `models[]` fallback list
    /// (`strategy.allow_client_model_lists`, wave 48): an
    /// ordered chain across different models, each entry
    /// resolved like a direct `model` request and
    /// concatenated, with every operator gate (data policy,
    /// price ceiling, daily budget, capability, provider
    /// preference) applied per candidate. Default `false` —
    /// the conservative default from
    /// `docs/design/models-fallback-list.md`, pending the
    /// owner's call: the list grants no new reach (any
    /// authenticated client can address any entry directly),
    /// but it changes spend shape, falling through to a paid
    /// model an operator-curated combo would never have
    /// included, bounded only by the budget gate and price
    /// ceiling. While off, a request carrying `models` (or
    /// the Anthropic-surface `fallbacks` spelling of the
    /// same list, wave 67 batch B) is a loud 400 naming
    /// this switch — never forwarded for an upstream to
    /// reinterpret, never silently dropped.
    #[serde(default)]
    pub allow_client_model_lists: bool,
    /// Honour a per-request client deadline header
    /// (`strategy.allow_client_deadline`, wave 72 batch B,
    /// default `true`): `x-vibe-deadline-ms: <integer>` on
    /// any inference surface tightens the routing bound to
    /// `min(request_budget_ms, header)` — attempts, retry
    /// sleeps, and blocked-candidate waits share the same
    /// clock and scope as the operator budget, an opened
    /// stream is never killed by it, and the response
    /// echoes the effective bound on
    /// `x-vibe-deadline-ms`. A header above the operator
    /// budget clamps (the echo states the effective value);
    /// a malformed one is a loud 400. Tightening only: the
    /// header can never extend a request past
    /// `request_budget_ms`, so it needs no opt-in — but an
    /// operator who wants one uniform bound for every
    /// client can set this `false`, and a request carrying
    /// the header is then a loud 400 naming this switch,
    /// never silently served under a bound the client did
    /// not ask for. Hot-reloadable like the rest of
    /// `[strategy]`.
    #[serde(default = "default_allow_client_deadline")]
    pub allow_client_deadline: bool,
}

impl StrategyConfig {
    /// The operator price-ceiling floor as the routing core
    /// judges it (micro-dollars per 1M tokens, floored from
    /// the stated dollars). Empty when neither side is set.
    /// Infallible after validation; an unvalidated value that
    /// does not convert reads as no cap on that side rather
    /// than panicking a reload path — validation is the loud
    /// boundary, this is the total one.
    pub fn price_ceiling(&self) -> vibe_router_core::PriceCeiling {
        let side = |value: Option<f64>| {
            value.and_then(|dollars| vibe_router_core::dollars_to_micros(dollars).ok())
        };
        vibe_router_core::PriceCeiling {
            prompt_micros: side(self.max_price_input_per_mtok),
            completion_micros: side(self.max_price_output_per_mtok),
        }
    }
}

/// `[strategy.affinity]` — cache-aware session affinity.
///
/// When enabled, a chat request's session identity (the
/// `x-vibe-session` header, else the body's
/// `prompt_cache_key`, else a fingerprint of the stable
/// prompt prefix) is hashed server-side and the concrete
/// model that served the session is remembered in memory
/// for `ttl_seconds`. The session's next request promotes
/// that model to the front of its capability tier — after
/// the capability filter, the daily-budget gate, and
/// latency ordering (a warm prompt cache beats a faster
/// cold prefill; latency ordering still decides the order
/// behind the pin) — so the provider-side prompt/KV cache
/// is reused instead of paying a cold prefill elsewhere.
/// The cost ladders `auto/cheap` / `auto/tiered` are
/// exempt: affinity never spends past a cheaper tier.
/// A blocked pin (cooling down, budget-skipped,
/// capability-demoted) fails over immediately and is kept,
/// not overwritten; only a contacted failure re-pins.
/// Pin total age is capped at 4× `ttl_seconds` from first
/// record: pinned serves and blocked outcomes refresh the
/// TTL only up to that cap, then the pin expires and the
/// session re-probes. The identity itself is never stored
/// or logged — only its truncated hash keys the in-memory
/// store, and only aggregate counters are reported.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AffinityConfig {
    /// Master switch. Default `false`. The
    /// `x-vibe-affinity: off` header always opts one
    /// request out; `on` cannot enable affinity while this
    /// is off unless `allow_header_override` is set — an
    /// inference client must not switch on an operator-off
    /// routing behaviour (and its combo-cache skip) with
    /// one header.
    #[serde(default)]
    pub enabled: bool,
    /// Let the `x-vibe-affinity: on` header opt a single
    /// request in while `enabled` is `false` (the
    /// guardrails `allow_header_override` pattern).
    /// Default `false`: header `on` is then ignored, and
    /// an unrecognized header value is not a 400 while
    /// affinity cannot engage. Header `off` needs no
    /// permission either way.
    #[serde(default)]
    pub allow_header_override: bool,
    /// Pin lifetime from the last record, seconds
    /// (60..=86400, default 600), total age capped at 4×
    /// this from first record. Roughly the provider
    /// prompt-cache horizon: longer pins a session to a
    /// member whose cache is cold anyway.
    #[serde(default = "default_affinity_ttl_seconds")]
    pub ttl_seconds: u64,
    /// Maximum live pins (16..=65536, default 4096);
    /// least-recently-touched pins evict at capacity.
    /// Applies live on config reload.
    #[serde(default = "default_affinity_max_entries")]
    pub max_entries: usize,
}

fn default_affinity_ttl_seconds() -> u64 {
    600
}
fn default_affinity_max_entries() -> usize {
    4096
}

impl Default for AffinityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_header_override: false,
            ttl_seconds: default_affinity_ttl_seconds(),
            max_entries: default_affinity_max_entries(),
        }
    }
}

fn default_allow_client_deadline() -> bool {
    true
}
fn default_request_budget_ms() -> u64 {
    180_000
}
fn default_max_attempts() -> u32 {
    16
}
fn default_max_member_elapsed_ms() -> Option<u64> {
    Some(30_000)
}
fn default_connect_timeout_ms() -> u64 {
    60_000
}
fn default_first_chunk_timeout_ms() -> u64 {
    200_000
}
fn default_stall_timeout_ms() -> u64 {
    360_000
}
fn default_max_blocked_wait_ms() -> u64 {
    2_000
}

impl Default for StrategyConfig {
    fn default() -> Self {
        Self {
            retry: RetryConfig::default(),
            request_budget_ms: default_request_budget_ms(),
            max_attempts: default_max_attempts(),
            max_member_elapsed_ms: default_max_member_elapsed_ms(),
            max_member_attempts: None,
            connect_timeout_ms: default_connect_timeout_ms(),
            first_chunk_timeout_ms: default_first_chunk_timeout_ms(),
            stall_timeout_ms: default_stall_timeout_ms(),
            stream_total_timeout_ms: None,
            stream_early_commit_ms: None,
            max_blocked_wait_ms: default_max_blocked_wait_ms(),
            affinity: AffinityConfig::default(),
            data_policy: None,
            max_price_input_per_mtok: None,
            max_price_output_per_mtok: None,
            allow_client_model_lists: false,
            allow_client_deadline: true,
        }
    }
}

/// Per-status retry attempts and delay. Separated from failover: retry asks
/// "try this candidate again", failover asks "try the next one".
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    /// `{ status: { attempts, delay_ms } }`. Absent status = no retry.
    #[serde(default)]
    pub by_status: HashMap<String, RetryEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetryEntry {
    pub attempts: u32,
    pub delay_ms: u64,
}

// ---------------------------------------------------------------------------
// Error classification rules
// ---------------------------------------------------------------------------

/// One rule in the ordered classification table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorRule {
    #[serde(rename = "match")]
    pub match_: ErrorRuleMatch,
    /// Cool this candidate and move to the next.
    #[serde(default = "default_true")]
    pub fallback: bool,
    /// Use exponential backoff rather than a fixed cooldown.
    #[serde(default)]
    pub backoff: bool,
    /// Fixed cooldown when `backoff` is false; when
    /// `backoff` is true, the floor the backoff cooldown
    /// never drops below (wave 88 batch B2: the default
    /// quota rules carry their 10-minute floor here).
    /// Either way the verdict is capped at
    /// `limits.cooldown.max_ms`.
    pub cooldown_ms: Option<u64>,
    /// Fail over to the next candidate WITHOUT cooling this one
    /// (account-scoped faults like a dead key, 401/403): the
    /// chain continues, but the candidate stays in rotation for
    /// its healthy keys. Takes precedence over `fallback`;
    /// `fallback = false` alone still stops the chain as a
    /// client error.
    #[serde(default)]
    pub failover_without_cooldown: bool,
}

fn default_true() -> bool {
    true
}

/// What a rule matches. Text rules are checked before status rules.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum ErrorRuleMatch {
    /// Case-insensitive substring of the error body.
    Text(String),
    /// An HTTP status code.
    Status(u16),
}

// ---------------------------------------------------------------------------
// Providers and models
// ---------------------------------------------------------------------------

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Unique kebab-case id used in `provider/model` strings.
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub format: WireFormatSerde,
    #[serde(default)]
    pub auth: AuthConfig,
    /// Direct API keys list on provider (alternative / addition to auth.secret / auth.api_keys)
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// Key selection strategy: "round-robin" (default) or "least-loaded"
    #[serde(default)]
    pub key_strategy: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    /// When true, the provider forwards model ids it has not declared
    /// (a gateway pattern: the upstream decides). When false — the
    /// default — unknown models on this provider are rejected at
    /// resolution time rather than being tried and failed.
    #[serde(default)]
    pub passthrough: bool,
    /// Operator-declared billing shape. The only value is
    /// `"subscription"`: this provider is paid for by a flat
    /// subscription the operator already holds, so its marginal
    /// per-request cost is zero *to them* and `auto/tiered`
    /// tries it first. This is an operator declaration only —
    /// never inferred from the provider id, URL, or model names,
    /// and it changes nothing else: stated prices still price
    /// recorded usage and the daily budget exactly as before.
    /// Absent = undeclared (the provider ranks by its models'
    /// stated free/price metadata). An unknown value is a
    /// config parse error, never a silent default.
    #[serde(default)]
    pub billing: Option<ProviderBilling>,
    /// Operator-declared data policy (`[providers.data_policy]`):
    /// whether this upstream trains on request data, how long
    /// it retains it, and where it processes it. Declared by
    /// the operator, NOT verified by the router, and never
    /// inferred from the id, URL, model names, free/paid
    /// state, or loopback-ness; catalog/discovery providers
    /// always read as unknown here. Absent = unknown, which
    /// is ineligible under any `[strategy.data_policy]`
    /// requirement (or `x-vibe-data-policy` header) needing
    /// the unstated field. Differing plans on one upstream
    /// (e.g. a ZDR enterprise tier beside a standard tier)
    /// are two provider entries with different declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_policy: Option<vibe_router_core::DataPolicy>,
    /// Ollama (`format = "ollama"`) only: let inference
    /// clients set `keep_alive` and resource-shaping
    /// `options` (`num_ctx`, `num_gpu`, `num_thread`, …) on
    /// this provider. Default `false` — those knobs pin
    /// models in VRAM and resize context/GPU allocation on
    /// the operator's host, so client values are stripped
    /// (benign sampling options always pass). Set only for a
    /// provider whose clients are trusted to shape it
    /// (wave 31 M7).
    #[serde(default)]
    pub allow_ollama_client_options: bool,
}

/// Provider billing shape (`billing = "subscription"`). One
/// variant on purpose: the enum is the extension point, and an
/// unrecognized spelling rejects at parse instead of silently
/// ranking as undeclared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderBilling {
    /// Flat subscription already paid for; marginal cost zero.
    Subscription,
}

impl ProviderBilling {
    /// Wire/log spelling (`subscription`).
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderBilling::Subscription => "subscription",
        }
    }
}

/// Serde-compatible wrapper around [`vibe_router_core::WireFormat`].
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct WireFormatSerde(pub String);

impl From<WireFormatSerde> for WireFormat {
    fn from(v: WireFormatSerde) -> Self {
        v.0.parse().unwrap_or(WireFormat::OpenAi)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Per-model override of the reasoning-effort capability the remote
    /// catalog advertises (see `vibe_router_core::ModelSpec::effort_levels`
    /// for the semantics: `None` = unknown, `Some(vec![])` = accepts no
    /// explicit `reasoning_effort`). The config file wins over the
    /// catalog: registry overlays never replace a config-declared model,
    /// so this value is the effective one whenever both exist.
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    /// Stated tool/function-call support. Omitted = unknown, never
    /// inferred from the model id.
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Omitted = unknown; only
    /// an explicit `false` lets the capability filter skip this model
    /// for image requests.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    /// Explicit free/keyless statement. Omitted = unknown; a `:free` id
    /// suffix alone is not promoted to a pricing claim.
    #[serde(default)]
    pub free: Option<bool>,
    /// Stated per-million-token price in micro-dollars:
    /// `price_micros = { prompt = 0, completion = 0 }`. The shape
    /// carries no prompt-cache split: reported cache-read /
    /// cache-creation tokens price at 0.1x / 1.25x the prompt rate
    /// (explicit cache rates exist only on persisted operator
    /// rates).
    #[serde(default)]
    pub price_micros: Option<vibe_router_core::PriceMicros>,
    /// Stated quality tier: `"weak"`, `"standard"`, or `"strong"`.
    /// Omitted or unrecognized = unknown; never derived from the id.
    #[serde(default)]
    pub tier: Option<String>,
    /// Stated quality score, 0.0..=1.0. Omitted = unknown; an
    /// out-of-range value is a config error (see validation).
    #[serde(default)]
    pub quality_score: Option<f64>,
    /// Source of the tier/score statement, advertised verbatim.
    #[serde(default)]
    pub quality_source: Option<String>,
    /// Stated capabilities beyond tools/vision, by canonical
    /// name: `embeddings`, `rerank`, `moderations`,
    /// `audio_speech`, `audio_transcriptions`,
    /// `images_generations` (aliases `tts`/`stt`/… parse too;
    /// see `Capability::parse_stated`). This declaration is the
    /// ONLY thing that lets a side endpoint route to this
    /// model — capability is never inferred from the id, and
    /// an unknown name is a config error, not a silent drop.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// `bearer` (default) or a custom header name.
    #[serde(default)]
    pub scheme: AuthScheme,
    /// Single secret: `env:MY_KEY`, `file:/path`, raw key, or empty for no auth.
    #[serde(default)]
    pub secret: String,
    /// Multiple secrets / keys for rotation: `["env:KEY1", "env:KEY2", "sk-live-xxx"]`.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Alternative alias for multiple keys.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// Selection strategy: "round-robin" (default) or "least-loaded".
    #[serde(default)]
    pub strategy: Option<String>,
    /// Cooldown (ms) applied to a key that returns 401/403. Defaults to
    /// 1_800_000 (30 minutes) when unset. Capped at
    /// `limits.cooldown.max_ms` like every other cooldown:
    /// the operator ceiling ("never longer") wins over an
    /// explicit value above it.
    #[serde(default)]
    pub auth_cooldown_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub enum AuthScheme {
    /// `Authorization: Bearer <secret>`
    #[default]
    Bearer,
    /// Custom header named by `header_name`.
    Custom { header_name: String },
}

impl AuthConfig {
    /// Resolve into a vibe-router-core [`Auth`] with multi-key pool support.
    pub fn resolve_with_extras(
        &self,
        extra_keys: &[String],
        extra_strategy: Option<&str>,
    ) -> vibe_router_core::Auth {
        let mut all_raw = Vec::new();
        if !self.secret.trim().is_empty() {
            all_raw.push(self.secret.trim().to_string());
        }
        for s in &self.secrets {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !all_raw.contains(&trimmed.to_string()) {
                all_raw.push(trimmed.to_string());
            }
        }
        for s in &self.api_keys {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !all_raw.contains(&trimmed.to_string()) {
                all_raw.push(trimmed.to_string());
            }
        }
        for s in extra_keys {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !all_raw.contains(&trimmed.to_string()) {
                all_raw.push(trimmed.to_string());
            }
        }

        if all_raw.is_empty() {
            return vibe_router_core::Auth::None;
        }

        let strategy_str = extra_strategy
            .or(self.strategy.as_deref())
            .unwrap_or("round-robin");
        let strategy = vibe_router_core::KeySelectionStrategy::parse(strategy_str);

        // Dedupe after parse, first occurrence wins
        // (wave 94 batch A): the raw-string dedupe above
        // kept case-variant schemes (`env:K` / `ENV:K`,
        // `file:/k` / `FILE:/k`) as duplicate pool slots
        // for one credential, so a mark on one slot left
        // its twin selectable.
        let mut secret_refs: Vec<vibe_router_core::SecretRef> = Vec::new();
        for raw in all_raw {
            let secret_ref = vibe_router_core::SecretRef::parse(&raw);
            if !matches!(secret_ref, vibe_router_core::SecretRef::Empty)
                && !secret_refs.contains(&secret_ref)
            {
                secret_refs.push(secret_ref);
            }
        }

        if secret_refs.is_empty() {
            return vibe_router_core::Auth::None;
        }

        let key_pool = vibe_router_core::KeyPool::new(secret_refs, strategy);

        match self.scheme {
            AuthScheme::Bearer => vibe_router_core::Auth::Bearer { key_pool },
            AuthScheme::Custom { ref header_name } => vibe_router_core::Auth::Header {
                name: header_name.clone(),
                scheme: vibe_router_core::HeaderScheme::Raw,
                key_pool,
            },
        }
    }

    pub fn resolve(&self) -> vibe_router_core::Auth {
        self.resolve_with_extras(&[], None)
    }
}

impl ProviderConfig {
    /// The wire-format transport record the executor builds on.
    pub fn transport(&self) -> vibe_router_core::Transport {
        vibe_router_core::Transport {
            base_url: self.base_url.clone(),
            format: self.format.clone().into(),
            headers: self.headers.clone(),
        }
    }

    pub fn auth(&self) -> vibe_router_core::Auth {
        self.auth
            .resolve_with_extras(&self.api_keys, self.key_strategy.as_deref())
    }

    /// Declared models as core specs.
    pub fn model_specs(&self) -> Vec<vibe_router_core::ModelSpec> {
        self.models
            .iter()
            .map(|m| vibe_router_core::ModelSpec {
                id: m.id.clone(),
                name: m.name.clone(),
                // Validation rejects 0 in the config file; a
                // persisted runtime record carrying 0 (older
                // catalog ingestion) reads as unknown, not as a
                // known-empty window.
                context: m.context.filter(|&v| v > 0),
                max_output: m.max_output.filter(|&v| v > 0),
                capabilities: {
                    // Declared names parse tolerantly here (config
                    // validation already rejected unknowns on the
                    // file path; a persisted runtime record with a
                    // stale name degrades to unstated, not a crash).
                    let mut caps = vibe_router_core::sanitize_capabilities(&m.capabilities);
                    if m.supports_tools == Some(true)
                        && !caps.contains(&vibe_router_core::Capability::Tools)
                    {
                        caps.push(vibe_router_core::Capability::Tools);
                    }
                    if m.supports_vision == Some(true)
                        && !caps.contains(&vibe_router_core::Capability::Vision)
                    {
                        caps.push(vibe_router_core::Capability::Vision);
                    }
                    // Wave 44 audit B6: explicit false strips
                    // a contradicted positive at ingest.
                    if m.supports_tools == Some(false) {
                        caps.retain(|c| *c != vibe_router_core::Capability::Tools);
                    }
                    if m.supports_vision == Some(false) {
                        caps.retain(|c| *c != vibe_router_core::Capability::Vision);
                    }
                    caps
                },
                effort_levels: m
                    .effort_levels
                    .as_ref()
                    .and_then(|l| vibe_router_core::sanitize_effort_levels(l)),
                supports_tools: m.supports_tools,
                supports_vision: m.supports_vision,
                free: m.free,
                price_micros: m.price_micros,
                quality: vibe_router_core::QualitySignal::stated(
                    m.tier
                        .as_deref()
                        .and_then(vibe_router_core::QualityTier::parse),
                    m.quality_score,
                    m.quality_source.clone(),
                ),
                // Config declares no latency figures; stated latency
                // arrives via the catalog overlay only.
                stated_latency: None,
                stated_limits: None,
                stated_offer: None,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Combos
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComboConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub models: Vec<String>,
    /// Selection strategy: absent/`"fallback"` (declared
    /// order is a priority ladder, the default) or
    /// `"round_robin"` (rotate the starting member across
    /// requests so load spreads; `round-robin` also parses).
    /// Unknown values are a config error, never a silent
    /// fallback — see `ComboStrategy::parse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// Round-robin sticky batch: consecutive successes on
    /// the current member before rotation advances (default
    /// 3; `1` rotates per successful request). Only valid
    /// with `strategy = "round_robin"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_limit: Option<u32>,
}

impl ComboConfig {
    /// The parsed selection strategy. Config validation
    /// rejects an unparseable pair at load; a programmatically
    /// built config that bypassed validation surfaces the
    /// same error here instead of silently routing fallback.
    pub fn combo_strategy(&self) -> Result<vibe_router_core::ComboStrategy, String> {
        vibe_router_core::ComboStrategy::parse(self.strategy.as_deref(), self.sticky_limit)
    }
}

// ---------------------------------------------------------------------------
// Roles (Orchestration role assignments, e.g. for Vibe Assembly)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RolesConfig {
    pub boss: Option<RoleConfig>,
    pub code: Option<RoleConfig>,
    pub debug: Option<RoleConfig>,
    pub chat: Option<RoleConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    pub model: String,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub recommended_ticket_size: Option<String>,
}

use crate::error::{ConfigError, ConfigResult};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_config_secrets() {
        let mut cfg = RouterConfig::default();
        cfg.server.api_keys = vec!["SENTINEL_SERVER_KEY".into()];
        cfg.server.admin_keys = vec!["SENTINEL_ADMIN_KEY".into()];
        cfg.server.remote_catalog_url = Some(
            "https://user:SENTINEL_CATALOG_PASS@feed.example/c.json?token=SENTINEL_CATALOG_TOKEN"
                .into(),
        );
        cfg.providers.push(ProviderConfig {
            id: "p".into(),
            display_name: None,
            base_url: "https://user:SENTINEL_BASE_PASS@api.example/v1?key=SENTINEL_BASE_QUERY"
                .into(),
            format: WireFormatSerde::default(),
            auth: AuthConfig {
                scheme: AuthScheme::Bearer,
                secret: "SENTINEL_AUTH_SECRET".into(),
                secrets: vec!["SENTINEL_AUTH_SECRETS".into()],
                api_keys: vec!["SENTINEL_AUTH_KEYS".into()],
                strategy: None,
                auth_cooldown_ms: None,
            },
            api_keys: vec!["SENTINEL_PROVIDER_KEY".into()],
            key_strategy: None,
            headers: vec![("Authorization".into(), "Bearer SENTINEL_HEADER".into())],
            models: Vec::new(),
            passthrough: false,
            billing: None,
            data_policy: None,
            allow_ollama_client_options: false,
        });
        for dbg in [
            format!("{cfg:?}"),
            format!("{:?}", cfg.server),
            format!("{:?}", cfg.providers[0]),
            format!("{:?}", cfg.providers[0].auth),
        ] {
            for sentinel in [
                "SENTINEL_SERVER_KEY",
                "SENTINEL_ADMIN_KEY",
                "SENTINEL_CATALOG_PASS",
                "SENTINEL_CATALOG_TOKEN",
                "SENTINEL_BASE_PASS",
                "SENTINEL_BASE_QUERY",
                "SENTINEL_AUTH_SECRET",
                "SENTINEL_AUTH_SECRETS",
                "SENTINEL_AUTH_KEYS",
                "SENTINEL_PROVIDER_KEY",
                "SENTINEL_HEADER",
            ] {
                assert!(!dbg.contains(sentinel), "{sentinel} leaked in {dbg}");
            }
        }
        // Non-secret shape still shows: host/port, header names, env refs.
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("Authorization"), "{dbg}");
        assert!(dbg.contains("api.example"), "{dbg}");
    }

    const WITH_EFFORT: &str = r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1/chat/completions"
[[providers.models]]
id = "gpt-x"
effort_levels = ["low", "high"]
[[providers.models]]
id = "gpt-plain"
"#;

    #[test]
    fn effort_levels_parse_and_reach_model_specs() {
        let cfg = RouterConfig::parse_str(WITH_EFFORT).expect("valid config");
        let specs = cfg.providers[0].model_specs();
        assert_eq!(
            specs[0].effort_levels,
            Some(vec!["low".to_string(), "high".to_string()])
        );
        // Absent in TOML stays "unknown".
        assert_eq!(specs[1].effort_levels, None);
    }

    #[test]
    fn effort_levels_are_normalized_to_ladder_order() {
        let toml = WITH_EFFORT.replace(
            "effort_levels = [\"low\", \"high\"]",
            "effort_levels = [\"high\", \"low\", \"high\"]",
        );
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(
            cfg.providers[0].model_specs()[0].effort_levels,
            Some(vec!["low".to_string(), "high".to_string()])
        );
    }

    #[test]
    fn contradictory_capability_declaration_strips_positive() {
        // Wave 44 audit B6: `supports_tools = false` beside
        // `capabilities = ["tools"]` left the positive in the
        // advertised capability list (auto ordering, /models)
        // while the tri-state said incapable. The explicit
        // false wins at ingest; unrelated capabilities stay.
        let toml = r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1/chat/completions"
[[providers.models]]
id = "gpt-x"
supports_tools = false
supports_vision = false
capabilities = ["tools", "vision", "embeddings"]
"#;
        let cfg = RouterConfig::parse_str(toml).expect("valid config");
        let specs = cfg.providers[0].model_specs();
        assert_eq!(specs[0].effective_supports_tools(), Some(false));
        assert_eq!(specs[0].effective_supports_vision(), Some(false));
        assert_eq!(
            specs[0].capabilities,
            vec![vibe_router_core::Capability::Embeddings],
            "contradicted positives stripped at ingest"
        );
    }

    #[test]
    fn invalid_header_name_is_a_config_error() {
        let toml = r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1/chat/completions"
headers = [["bad header", "v"]]
[[providers.models]]
id = "gpt-x"
"#;
        let err = RouterConfig::parse_str(toml).expect_err("must reject");
        assert!(
            err.to_string().contains("invalid header name"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn invalid_literal_header_value_is_a_config_error() {
        // A literal value with a control character would panic
        // reqwest's builder at request time; reject at load.
        // (env:/file: references are validated when resolved.)
        let toml = "[[providers]]\nid = \"openai\"\nbase_url = \"https://x.invalid\"\nheaders = [[\"x-a\", \"a\\u0001b\"]]\n[[providers.models]]\nid = \"gpt-x\"\n";
        let err = RouterConfig::parse_str(toml).expect_err("must reject");
        assert!(
            err.to_string().contains("not a valid HTTP header value"),
            "unexpected error: {err}"
        );
        // A secret reference is not a literal: it parses fine here
        // and is validated at request time.
        let toml = r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1/chat/completions"
headers = [["x-api-key", "env:MY_KEY"]]
[[providers.models]]
id = "gpt-x"
"#;
        RouterConfig::parse_str(toml).expect("env reference header is valid config");
    }

    #[test]
    fn unknown_effort_level_is_a_config_error() {
        let toml = WITH_EFFORT.replace(
            "effort_levels = [\"low\", \"high\"]",
            "effort_levels = [\"turbo\"]",
        );
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(
            err.to_string().contains("unknown effort level `turbo`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn empty_effort_levels_mean_known_to_accept_none() {
        let toml = WITH_EFFORT.replace("effort_levels = [\"low\", \"high\"]", "effort_levels = []");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(
            cfg.providers[0].model_specs()[0].effort_levels,
            Some(Vec::<String>::new())
        );
    }

    #[test]
    fn stated_model_metadata_parses_and_reaches_specs() {
        let toml = r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1/chat/completions"
[[providers.models]]
id = "gpt-x"
context = 128000
max_output = 16384
supports_tools = true
free = false
price_micros = { prompt = 100, completion = 200 }
tier = "strong"
quality_score = 0.9
quality_source = "benchmark:coding"
capabilities = ["embeddings", "tts"]
[[providers.models]]
id = "gpt-plain:free"
"#;
        let cfg = RouterConfig::parse_str(toml).expect("valid config");
        let specs = cfg.providers[0].model_specs();
        assert_eq!(specs[0].context, Some(128000));
        assert_eq!(specs[0].max_output, Some(16384));
        assert_eq!(specs[0].effective_supports_tools(), Some(true));
        assert_eq!(specs[0].effective_free(), Some(false));
        assert_eq!(
            specs[0].price_micros,
            Some(vibe_router_core::PriceMicros {
                prompt: 100,
                completion: 200
            })
        );
        let quality = specs[0].quality.as_ref().expect("stated quality");
        assert_eq!(quality.tier, Some(vibe_router_core::QualityTier::Strong));
        assert_eq!(quality.score_milli, Some(900));
        assert_eq!(quality.source.as_deref(), Some("benchmark:coding"));
        assert!(specs[0]
            .capabilities
            .contains(&vibe_router_core::Capability::Embeddings));
        assert!(specs[0]
            .capabilities
            .contains(&vibe_router_core::Capability::AudioSpeech));
        assert!(specs[1].capabilities.is_empty());
        // Omitted metadata stays unknown even with a `:free` suffix.
        assert_eq!(specs[1].effective_supports_tools(), None);
        assert_eq!(specs[1].effective_free(), None);
        assert_eq!(specs[1].price_micros, None);
        assert_eq!(specs[1].quality, None);
    }

    #[test]
    fn auto_combos_default_on_and_opt_out_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(cfg.server.auto_combos, "automatic grouping is the default");
        let toml = format!("[server]\nauto_combos = false\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert!(!cfg.server.auto_combos);
    }

    #[test]
    fn auto_free_only_defaults_off_and_parses() {
        // Wave 35: generated chains include paid/unknown members
        // unless the operator opts into the fail-closed filter.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(!cfg.server.auto_free_only, "absent = off, today's chains");
        let toml = format!("[server]\nauto_free_only = true\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert!(cfg.server.auto_free_only);
    }

    #[test]
    fn price_ceiling_floor_defaults_unset_parses_and_validates() {
        // Wave 40 batch B: absent = no operator floor,
        // today's behaviour.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(cfg.strategy.price_ceiling().is_empty());
        let toml = format!(
            "[strategy]\nmax_price_input_per_mtok = 1.5\n\
             max_price_output_per_mtok = 6\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        let ceiling = cfg.strategy.price_ceiling();
        assert_eq!(ceiling.prompt_micros, Some(1_500_000));
        assert_eq!(ceiling.completion_micros, Some(6_000_000));
        // One side only, zero allowed (free-only floor).
        let toml = format!("[strategy]\nmax_price_input_per_mtok = 0\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.strategy.price_ceiling().prompt_micros, Some(0));
        assert_eq!(cfg.strategy.price_ceiling().completion_micros, None);
        // Negative / non-finite / huge are config errors
        // naming the field, never a clamped ceiling.
        for bad in ["-1", "inf", "nan", "1e30", "1000001"] {
            let toml = format!("[strategy]\nmax_price_output_per_mtok = {bad}\n{MINIMAL_PROVIDER}");
            let err = RouterConfig::parse_str(&toml).expect_err("bad ceiling rejected");
            assert!(
                err.to_string().contains("max_price_output_per_mtok"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn cors_origins_default_off_normalize_and_validate() {
        // Wave 36: CORS is opt-in exact-origin only.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(
            cfg.server.cors_allowed_origins.is_empty(),
            "absent = CORS off"
        );
        let toml = format!(
            "[server]\ncors_allowed_origins = [\"HTTPS://App.Example.com/\", \
             \"http://localhost:3000\", \"https://a.example:443\"]\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("valid origins");
        assert_eq!(
            cfg.server.cors_allowed_origins,
            vec![
                "https://app.example.com".to_string(),
                "http://localhost:3000".to_string(),
                "https://a.example".to_string(),
            ],
            "normalized to browser Origin spelling"
        );
        for bad in [
            "*",
            "https://app.example.com/path",
            "https://user@app.example.com",
            "ftp://app.example.com",
            "app.example.com",
            "https://app.example.com:99999",
            "null",
        ] {
            let toml = format!("[server]\ncors_allowed_origins = [\"{bad}\"]\n{MINIMAL_PROVIDER}");
            let err = RouterConfig::parse_str(&toml).expect_err("bad origin rejected");
            assert!(
                err.to_string().contains("cors_allowed_origins"),
                "{bad}: {err}"
            );
        }
        // Duplicates after normalization collide.
        let toml = format!(
            "[server]\ncors_allowed_origins = [\"https://a.example\", \
             \"HTTPS://A.EXAMPLE/\"]\n{MINIMAL_PROVIDER}"
        );
        assert!(
            RouterConfig::parse_str(&toml).is_err(),
            "duplicate rejected"
        );
    }

    #[test]
    fn price_micros_over_ceiling_rejected() {
        // Wave 36 audit L3: stated price must not exceed the
        // charging ceiling (advertised raw, charged clamped).
        let over = vibe_router_core::MAX_PRICE_MICROS + 1;
        let toml = format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             price_micros = {{ prompt = {over}, completion = 1 }}\n"
        );
        let err = RouterConfig::parse_str(&toml).expect_err("over ceiling rejected");
        assert!(err.to_string().contains("price_micros.prompt"), "{err}");
        let at = vibe_router_core::MAX_PRICE_MICROS;
        let toml = format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             price_micros = {{ prompt = {at}, completion = {at} }}\n"
        );
        RouterConfig::parse_str(&toml).expect("boundary passes");
    }

    #[test]
    fn auto_name_reserved_for_provider_and_combo() {
        // Provider id `auto`: reserved for the generated model.
        let toml = "[[providers]]\nid = \"auto\"\nbase_url = \"https://api.example.test/v1/chat/completions\"\n[[providers.models]]\nid = \"coding\"\n";
        let err = RouterConfig::parse_str(toml).expect_err("provider `auto` must reject");
        assert!(err.to_string().contains("reserved"), "{err}");
        // Provider ids `combo` / `alias`: reserved as the
        // `owned_by` values of virtual entries, so a real
        // provider is never filtered out as one.
        for reserved in ["combo", "alias"] {
            let toml = format!(
                "[[providers]]\nid = \"{reserved}\"\nbase_url = \"https://api.example.test/v1/chat/completions\"\n[[providers.models]]\nid = \"m\"\n"
            );
            let err = RouterConfig::parse_str(&toml)
                .expect_err(&format!("provider `{reserved}` must reject"));
            assert!(
                err.to_string().contains("reserved") && err.to_string().contains(reserved),
                "{err}"
            );
        }
        // Combo name `auto`: same reservation.
        let toml =
            format!("{MINIMAL_PROVIDER}[[combos]]\nname = \"auto\"\nmodels = [\"openai/gpt-x\"]\n");
        let err = RouterConfig::parse_str(&toml).expect_err("combo `auto` must reject");
        assert!(err.to_string().contains("reserved"), "{err}");
        // Combo members naming any of the five auto models reject
        // by name (not as an unknown provider).
        for member in vibe_router_core::AUTO_MODELS {
            let toml =
                format!("{MINIMAL_PROVIDER}[[combos]]\nname = \"mine\"\nmodels = [\"{member}\"]\n");
            let err = RouterConfig::parse_str(&toml).expect_err("auto member must reject");
            assert!(
                err.to_string().contains("generated auto model"),
                "{member}: {err}"
            );
        }
    }

    #[test]
    fn combo_strategy_parses_and_validates_loudly() {
        use vibe_router_core::ComboStrategy;
        // Absent = fallback, the pre-existing behaviour.
        let toml = format!(
            "{MINIMAL_PROVIDER}[[combos]]\nname = \"plain\"\nmodels = [\"openai/gpt-x\"]\n"
        );
        let cfg = RouterConfig::parse_str(&toml).unwrap();
        assert_eq!(cfg.combos[0].combo_strategy(), Ok(ComboStrategy::Fallback));
        // Round-robin with the default sticky batch, and with
        // an explicit one (both spellings).
        let toml = format!(
            "{MINIMAL_PROVIDER}[[combos]]\nname = \"spread\"\nmodels = [\"openai/gpt-x\"]\n\
             strategy = \"round_robin\"\n"
        );
        let cfg = RouterConfig::parse_str(&toml).unwrap();
        assert_eq!(
            cfg.combos[0].combo_strategy(),
            Ok(ComboStrategy::RoundRobin { sticky_limit: 3 })
        );
        let toml = format!(
            "{MINIMAL_PROVIDER}[[combos]]\nname = \"spread\"\nmodels = [\"openai/gpt-x\"]\n\
             strategy = \"round-robin\"\nsticky_limit = 1\n"
        );
        let cfg = RouterConfig::parse_str(&toml).unwrap();
        assert_eq!(
            cfg.combos[0].combo_strategy(),
            Ok(ComboStrategy::RoundRobin { sticky_limit: 1 })
        );
        // Loud rejections: unknown strategy, zero batch, and a
        // batch size without round-robin never silently
        // become fallback.
        for (extra, needle) in [
            ("strategy = \"weighted\"\n", "unknown combo strategy"),
            (
                "strategy = \"round_robin\"\nsticky_limit = 0\n",
                "at least 1",
            ),
            ("sticky_limit = 5\n", "only applies"),
            (
                "strategy = \"fallback\"\nsticky_limit = 5\n",
                "only applies",
            ),
        ] {
            let toml = format!(
                "{MINIMAL_PROVIDER}[[combos]]\nname = \"spread\"\n\
                 models = [\"openai/gpt-x\"]\n{extra}"
            );
            let err =
                RouterConfig::parse_str(&toml).expect_err("invalid combo strategy must reject");
            assert!(
                err.to_string().contains("spread") && err.to_string().contains(needle),
                "{extra}: {err}"
            );
        }
    }

    #[test]
    fn auto_models_allowed_as_role_models() {
        for model in vibe_router_core::AUTO_MODELS {
            let toml = format!("{MINIMAL_PROVIDER}[roles.code]\nmodel = \"{model}\"\n");
            RouterConfig::parse_str(&toml)
                .unwrap_or_else(|e| panic!("role model {model} must parse: {e}"));
        }
        // Even with generation off: the role reports unavailable at
        // runtime rather than failing config load.
        let toml = format!(
            "[server]\nauto_combos = false\n{MINIMAL_PROVIDER}[roles.chat]\nmodel = \"auto/fast\"\n"
        );
        RouterConfig::parse_str(&toml).expect("role auto/fast parses with auto_combos off");
        // A genuinely unknown role model still rejects.
        let toml = format!("{MINIMAL_PROVIDER}[roles.code]\nmodel = \"auto/nope\"\n");
        assert!(RouterConfig::parse_str(&toml).is_err());
    }

    #[test]
    fn sort_suffixed_role_models_parse_wave140() {
        // Wave 140 batch B: a `:nitro` / `:floor` suffix
        // on a known base is a valid request spelling
        // ingress serves, so a role carrying one must
        // load (assignment judges the base); a suffix on
        // an unknown or chained base still rejects.
        for model in [
            "openai/gpt-x:nitro",
            "openai/gpt-x:floor",
            "auto/fast:nitro",
        ] {
            let toml = format!("{MINIMAL_PROVIDER}[roles.boss]\nmodel = \"{model}\"\n");
            RouterConfig::parse_str(&toml)
                .unwrap_or_else(|e| panic!("role model {model} must parse: {e}"));
        }
        let toml = format!(
            "{MINIMAL_PROVIDER}[[combos]]\nname = \"spread\"\n\
             models = [\"openai/gpt-x\"]\n[roles.boss]\nmodel = \"spread:floor\"\n"
        );
        RouterConfig::parse_str(&toml).expect("suffixed combo role parses");
        for model in [
            "openai/gpt-y:nitro",
            "openai/gpt-x:nitro:floor",
            "nope:nitro",
        ] {
            let toml = format!("{MINIMAL_PROVIDER}[roles.boss]\nmodel = \"{model}\"\n");
            assert!(
                RouterConfig::parse_str(&toml).is_err(),
                "role model {model} must reject"
            );
        }
    }

    #[test]
    fn combo_latency_ordering_defaults_off_and_opt_in_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(
            !cfg.server.combo_latency_ordering,
            "latency ordering is opt-in"
        );
        let toml = format!("[server]\ncombo_latency_ordering = true\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert!(cfg.server.combo_latency_ordering);
    }

    #[test]
    fn client_model_lists_default_off_and_opt_in_parses() {
        // Wave 48: `models[]` is honoured only on operator
        // opt-in (conservative default pending owner call).
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(
            !cfg.strategy.allow_client_model_lists,
            "client model lists are opt-in"
        );
        let toml = format!("[strategy]\nallow_client_model_lists = true\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert!(cfg.strategy.allow_client_model_lists);
    }

    #[test]
    fn client_deadline_defaults_on_and_opt_out_parses() {
        // Wave 72 batch B: `x-vibe-deadline-ms` only ever
        // tightens the operator budget, so it is honoured
        // by default; the operator can refuse it outright.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(
            cfg.strategy.allow_client_deadline,
            "client deadlines are on by default"
        );
        let toml = format!("[strategy]\nallow_client_deadline = false\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert!(!cfg.strategy.allow_client_deadline);
        // A non-boolean is a config error, never a silent
        // truthy reading of the switch.
        let toml = format!("[strategy]\nallow_client_deadline = \"yes\"\n{MINIMAL_PROVIDER}");
        assert!(RouterConfig::parse_str(&toml).is_err());
    }

    #[test]
    fn bounded_failover_defaults_and_alias_parse() {
        // Wave 31: wall-clock bound is request_budget_ms (alias
        // max_elapsed_ms); attempt cap defaults to 16.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(cfg.strategy.request_budget_ms, 180_000);
        assert_eq!(cfg.strategy.max_attempts, 16);
        let toml =
            format!("[strategy]\nmax_elapsed_ms = 45000\nmax_attempts = 4\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("alias parses");
        assert_eq!(cfg.strategy.request_budget_ms, 45_000);
        assert_eq!(cfg.strategy.max_attempts, 4);
        for bad in [
            "[strategy]\nmax_attempts = 0\n",
            "[strategy]\nmax_attempts = 1025\n",
        ] {
            let toml = format!("{bad}{MINIMAL_PROVIDER}");
            let err = RouterConfig::parse_str(&toml).expect_err("must reject");
            assert!(err.to_string().contains("max_attempts"), "{err}");
        }
    }

    #[test]
    fn member_budget_opt_ins_default_absent_parse_and_validate() {
        // Wave 96 batch A (live daily-free hang): the
        // per-member elapsed cap defaults ON at 30s so a
        // hung candidate fails over instead of eating
        // the 60s connect timeout per member until the
        // client gives up; explicit 0 disables it. The
        // send cap stays opt-in.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(cfg.strategy.max_member_elapsed_ms, Some(30_000));
        assert_eq!(cfg.strategy.max_member_attempts, None);
        let toml = format!("[strategy]\nmax_member_elapsed_ms = 0\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("0 disables the member cap");
        assert_eq!(cfg.strategy.max_member_elapsed_ms, Some(0));
        let toml = format!(
            "[strategy]\nmax_member_elapsed_ms = 30000\nmax_member_attempts = 2\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("opt-ins parse");
        assert_eq!(cfg.strategy.max_member_elapsed_ms, Some(30_000));
        assert_eq!(cfg.strategy.max_member_attempts, Some(2));
        // A member send cap equal to the global cap binds
        // exactly at it and is allowed.
        let toml =
            format!("[strategy]\nmax_attempts = 3\nmax_member_attempts = 3\n{MINIMAL_PROVIDER}");
        RouterConfig::parse_str(&toml).expect("member cap == global cap parses");
        for (bad, needle) in [
            (
                "[strategy]\nmax_member_attempts = 0\n",
                "max_member_attempts",
            ),
            (
                // Above the global cap it could never bind:
                // a dead bound reading as protection.
                "[strategy]\nmax_attempts = 2\nmax_member_attempts = 3\n",
                "max_member_attempts",
            ),
            (
                "[strategy]\nmax_member_elapsed_ms = 604800001\n",
                "max_member_elapsed_ms",
            ),
        ] {
            let toml = format!("{bad}{MINIMAL_PROVIDER}");
            let err = RouterConfig::parse_str(&toml).expect_err("must reject");
            assert!(err.to_string().contains(needle), "{err}");
        }
    }

    #[test]
    fn body_read_timeout_defaults_60s_and_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.server.body_read_timeout_ms, 60_000,
            "absent = 60s body-collection deadline"
        );
        let toml = format!("[server]\nbody_read_timeout_ms = 5000\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.server.body_read_timeout_ms, 5_000);
    }

    #[test]
    fn zero_body_read_timeout_is_rejected() {
        let toml = format!("[server]\nbody_read_timeout_ms = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero deadline is not a policy");
        assert!(
            err.to_string()
                .contains("server.body_read_timeout_ms must be > 0"),
            "{err}"
        );
    }

    #[test]
    fn max_concurrent_requests_absent_defers_and_explicit_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.server.max_concurrent_requests, None,
            "absent = defer to the hardware profile"
        );
        let toml = format!("[server]\nmax_concurrent_requests = 7\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.server.max_concurrent_requests, Some(7));
    }

    #[test]
    fn zero_max_concurrent_requests_is_rejected() {
        let toml = format!("[server]\nmax_concurrent_requests = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero cap is not a policy");
        assert!(
            err.to_string()
                .contains("server.max_concurrent_requests must be > 0"),
            "{err}"
        );
    }

    #[test]
    fn max_concurrent_body_mb_absent_defers_and_explicit_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.server.max_concurrent_body_mb, None,
            "absent = defer to the hardware profile"
        );
        let toml = format!("[server]\nmax_concurrent_body_mb = 96\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.server.max_concurrent_body_mb, Some(96));
    }

    #[test]
    fn zero_max_concurrent_body_mb_is_rejected() {
        let toml = format!("[server]\nmax_concurrent_body_mb = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero budget is not a policy");
        assert!(
            err.to_string()
                .contains("server.max_concurrent_body_mb must be > 0"),
            "{err}"
        );
    }

    #[test]
    fn max_connections_absent_defers_and_explicit_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.server.max_connections, None,
            "absent = defer to the hardware profile"
        );
        let toml = format!("[server]\nmax_connections = 7\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.server.max_connections, Some(7));
    }

    #[test]
    fn zero_max_connections_is_rejected() {
        let toml = format!("[server]\nmax_connections = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero cap is not a policy");
        assert!(
            err.to_string()
                .contains("server.max_connections must be > 0"),
            "{err}"
        );
    }

    #[test]
    fn stream_total_timeout_defaults_disabled_and_opt_in_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.strategy.stream_total_timeout_ms, None,
            "absent = no total stream cap"
        );
        let toml = format!("[strategy]\nstream_total_timeout_ms = 600000\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.strategy.stream_total_timeout_ms, Some(600_000));
    }

    #[test]
    fn stream_early_commit_defaults_disabled_and_opt_in_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.strategy.stream_early_commit_ms, None,
            "absent = headers wait for routing (exact status codes)"
        );
        let toml = format!("[strategy]\nstream_early_commit_ms = 5000\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.strategy.stream_early_commit_ms, Some(5_000));
    }

    #[test]
    fn affinity_defaults_off_and_opt_in_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(!cfg.strategy.affinity.enabled, "affinity is opt-in");
        assert!(
            !cfg.strategy.affinity.allow_header_override,
            "header `on` cannot enable an operator-off affinity by default"
        );
        assert_eq!(cfg.strategy.affinity.ttl_seconds, 600);
        assert_eq!(cfg.strategy.affinity.max_entries, 4096);
        let toml = format!(
            "[strategy.affinity]\nenabled = true\nallow_header_override = true\nttl_seconds = 60\nmax_entries = 16\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("bounds are inclusive");
        assert!(cfg.strategy.affinity.enabled);
        assert!(cfg.strategy.affinity.allow_header_override);
        assert_eq!(cfg.strategy.affinity.ttl_seconds, 60);
        assert_eq!(cfg.strategy.affinity.max_entries, 16);
        let toml = format!(
            "[strategy.affinity]\nttl_seconds = 86400\nmax_entries = 65536\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("upper bounds inclusive");
        assert_eq!(cfg.strategy.affinity.ttl_seconds, 86_400);
        assert_eq!(cfg.strategy.affinity.max_entries, 65_536);
    }

    #[test]
    fn affinity_out_of_range_and_unknown_key_are_config_errors() {
        // Bounds are typo guards, checked even while disabled
        // (the per-request header can enable affinity).
        for (field, value) in [
            ("ttl_seconds", 0),
            ("ttl_seconds", 59),
            ("ttl_seconds", 86_401),
            ("max_entries", 0),
            ("max_entries", 15),
            ("max_entries", 65_537),
        ] {
            let toml = format!("[strategy.affinity]\n{field} = {value}\n{MINIMAL_PROVIDER}");
            let err = RouterConfig::parse_str(&toml)
                .expect_err(&format!("{field} = {value} must reject"));
            assert!(
                err.to_string()
                    .contains(&format!("strategy.affinity.{field}")),
                "{err}"
            );
        }
        let toml = format!("[strategy.affinity]\nenabeld = true\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("unknown key rejects");
        assert!(err.to_string().contains("enabeld"), "{err}");
    }

    #[test]
    fn max_blocked_wait_defaults_2s_zero_and_large_parse() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.strategy.max_blocked_wait_ms, 2_000,
            "default caps the all-blocked sleep at 2s"
        );
        // 0 is a policy (never wait), not a typo.
        let toml = format!("[strategy]\nmax_blocked_wait_ms = 0\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("zero = never wait");
        assert_eq!(cfg.strategy.max_blocked_wait_ms, 0);
        // Large explicit values are allowed; the request budget
        // still bounds the actual sleep.
        let toml = format!("[strategy]\nmax_blocked_wait_ms = 180000\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("large explicit cap");
        assert_eq!(cfg.strategy.max_blocked_wait_ms, 180_000);
    }

    #[test]
    fn zero_stream_early_commit_is_rejected() {
        let toml = format!("[strategy]\nstream_early_commit_ms = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero grace is a typo, not a policy");
        assert!(
            err.to_string()
                .contains("stream_early_commit_ms must be > 0"),
            "{err}"
        );
    }

    #[test]
    fn zero_stream_total_timeout_is_rejected() {
        let toml = format!("[strategy]\nstream_total_timeout_ms = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero cap is a typo, not a policy");
        assert!(
            err.to_string()
                .contains("stream_total_timeout_ms must be > 0"),
            "{err}"
        );
    }

    #[test]
    fn alerts_default_off_and_parse() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(!cfg.alerts.enabled(), "absent webhook_url = off");
        assert_eq!(cfg.alerts.budget_threshold_pct, 80);
        assert!(cfg.alerts.budget_events);
        assert!(cfg.alerts.provider_events);
        assert!(!cfg.alerts.allow_private_targets);
        let toml = format!(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/vibe\"\n\
             webhook_secret = \"env:VIBE_WEBHOOK_SECRET\"\nbudget_threshold_pct = 90\n\
             {MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("valid alerts config");
        assert!(cfg.alerts.enabled());
        assert_eq!(cfg.alerts.budget_threshold_pct, 90);
        // Debug redacts the literal secret and the URL query.
        let toml = format!(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/vibe?token=SENTINEL_Q\"\n\
             webhook_secret = \"SENTINEL_ALERT_SECRET\"\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("valid alerts config");
        let dbg = format!("{:?}", cfg.alerts);
        assert!(!dbg.contains("SENTINEL_ALERT_SECRET"), "{dbg}");
        assert!(!dbg.contains("SENTINEL_Q"), "{dbg}");
    }

    #[test]
    fn alerts_webhook_url_ssrf_rejections() {
        // (url, allow_private, should_pass)
        let cases: &[(&str, bool, bool)] = &[
            ("https://hooks.example.com/vibe", false, true),
            ("https://8.8.8.8/hook", false, true),
            // Plain http to a public target: never.
            ("http://hooks.example.com/vibe", false, false),
            ("http://hooks.example.com/vibe", true, false),
            ("http://8.8.8.8/hook", true, false),
            // Loopback/private need the explicit opt-in.
            ("https://127.0.0.1:9000/hook", false, false),
            ("https://127.0.0.1:9000/hook", true, true),
            ("http://127.0.0.1:9000/hook", true, true),
            ("http://localhost:9000/hook", true, true),
            ("https://localhost:9000/hook", false, false),
            ("https://192.168.1.10/hook", false, false),
            ("https://192.168.1.10/hook", true, true),
            ("https://[::1]:9000/hook", false, false),
            ("https://[::ffff:127.0.0.1]/hook", false, false),
            ("https://100.64.0.1/hook", false, false),
            // Metadata / link-local: always, even opted in.
            ("https://169.254.169.254/latest/meta-data", false, false),
            ("https://169.254.169.254/latest/meta-data", true, false),
            ("http://169.254.169.254/", true, false),
            (
                "https://metadata.google.internal/computeMetadata/v1",
                true,
                false,
            ),
            ("https://[fd00:ec2::254]/", true, false),
            ("https://[fe80::1]/hook", true, false),
            // Wave 56 audit: IPv4-embedding forms dress the
            // metadata address as IPv6; unwrapping must apply
            // to the always-blocked table too, not only the
            // non-public one allow_private waives.
            ("https://[64:ff9b::a9fe:a9fe]/", true, false),
            ("https://[64:ff9b::a9fe:a9fe]/", false, false),
            ("https://[2002:a9fe:a9fe::1]/", true, false),
            ("https://[2002:a9fe:a9fe::1]/", false, false),
            ("https://[64:ff9b:1::a9fe:a9fe]/", true, false),
            // Embeddings of a public address stay public.
            ("https://[64:ff9b::808:808]/hook", false, true),
            ("https://[2002:808:808::1]/hook", false, true),
            // Credentials, fragments, other schemes.
            ("https://user:pass@hooks.example.com/hook", false, false),
            ("https://hooks.example.com/hook#frag", false, false),
            ("ftp://hooks.example.com/hook", false, false),
            ("not a url", false, false),
            ("", false, false),
        ];
        for (url, allow_private, should_pass) in cases {
            let result = validate_alert_webhook_url(url, *allow_private);
            assert_eq!(
                result.is_ok(),
                *should_pass,
                "{url} allow_private={allow_private}: {result:?}"
            );
            if let Err(e) = &result {
                assert!(!e.contains("pass@"), "error must not echo credentials: {e}");
            }
        }
        // The same rejection surfaces at config load, naming
        // the field.
        let toml =
            format!("[alerts]\nwebhook_url = \"https://169.254.169.254/x\"\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("metadata target rejected at load");
        assert!(err.to_string().contains("alerts.webhook_url"), "{err}");
    }

    #[test]
    fn alerts_resolved_fake_ip_placeholders_allowed_literals_blocked() {
        // Wave 55 audit A2: webhook delivery judged DNS
        // answers with the literal table, so a fake-IP
        // resolver answering a public webhook host from
        // 198.18.0.0/15 (or a documentation range) was
        // refused, unlike the upstream guard. Resolved
        // answers get the guard's exemption; literals and
        // reachable non-public answers do not.
        let ip = |s: &str| s.parse::<std::net::IpAddr>().expect("ip");
        for placeholder in [
            "198.18.0.1",
            "198.19.255.254",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            "::ffff:198.18.0.1",
            "64:ff9b::c612:1", // NAT64 embedding 198.18.0.1
        ] {
            assert!(
                !alert_ip_non_public_resolved(ip(placeholder)),
                "resolved placeholder {placeholder} allowed"
            );
            assert!(
                alert_ip_non_public(ip(placeholder)),
                "literal placeholder {placeholder} still blocked"
            );
        }
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "100.64.0.1",         // CGNAT: reachable, not a placeholder
            "169.254.169.254",    // metadata: always
            "fd00:ec2::254",      // metadata v6: always
            "fe80::1",            // link-local: always
            "::ffff:127.0.0.1",   // mapped loopback
            "64:ff9b::a9fe:a9fe", // NAT64 embedding 169.254.169.254
            "2001:2::1",          // v6 benchmarking: not a fake-IP range
        ] {
            assert!(
                alert_ip_non_public_resolved(ip(blocked)),
                "resolved {blocked} still blocked"
            );
        }
        // Wave 56 audit: a DNS answer embedding the metadata
        // address is always-blocked (the delivery check that
        // allow_private cannot waive), in every embedding
        // form the upstream guard unwraps.
        for metadata in [
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",   // NAT64 well-known
            "64:ff9b:1::a9fe:a9fe", // NAT64 local-use
            "2002:a9fe:a9fe::1",    // 6to4
        ] {
            assert!(
                alert_ip_always_blocked(ip(metadata)),
                "resolved {metadata} always blocked"
            );
            assert!(
                alert_ip_non_public_resolved(ip(metadata)),
                "resolved {metadata} non-public"
            );
        }
        // Embeddings of public / loopback addresses are not
        // always-blocked: loopback stays an allow_private
        // decision, exactly like the literal.
        assert!(!alert_ip_always_blocked(ip("64:ff9b::808:808")));
        assert!(!alert_ip_always_blocked(ip("2002:808:808::1")));
        assert!(!alert_ip_always_blocked(ip("64:ff9b::7f00:1")));
        assert!(!alert_ip_always_blocked(ip("2002:7f00:1::1")));
        assert!(!alert_ip_non_public_resolved(ip("8.8.8.8")));
        // The literal URL table is unchanged: a placeholder
        // written in the URL still needs allow_private.
        assert!(validate_alert_webhook_url("https://198.18.0.1/hook", false).is_err());
    }

    #[test]
    fn alerts_threshold_and_secret_shape_validated() {
        for bad in ["0", "100", "101"] {
            let toml = format!("[alerts]\nbudget_threshold_pct = {bad}\n{MINIMAL_PROVIDER}");
            assert!(
                RouterConfig::parse_str(&toml).is_err(),
                "threshold {bad} must reject"
            );
        }
        let toml = format!(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/x\"\n\
             webhook_secret = \"env:\"\n{MINIMAL_PROVIDER}"
        );
        let err = RouterConfig::parse_str(&toml).expect_err("empty secret ref rejected");
        assert!(err.to_string().contains("alerts.webhook_secret"), "{err}");
        // Wave 58 audit: an empty/whitespace *literal* secret
        // passed load and then dropped every alert at
        // resolve time. It is a config error, like the empty
        // reference; a stated literal still parses.
        for bad in ["", "   ", "\t "] {
            let toml = format!(
                "[alerts]\nwebhook_url = \"https://hooks.example.com/x\"\n\
                 webhook_secret = \"{bad}\"\n{MINIMAL_PROVIDER}"
            );
            let err = RouterConfig::parse_str(&toml).expect_err("blank literal secret rejected");
            assert!(err.to_string().contains("alerts.webhook_secret"), "{err}");
        }
        let toml = format!(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/x\"\n\
             webhook_secret = \"literal-secret\"\n{MINIMAL_PROVIDER}"
        );
        assert!(RouterConfig::parse_str(&toml).is_ok());
        // Unknown key rejects (deny_unknown_fields).
        let toml = format!("[alerts]\nwebhook_urll = \"https://x.example\"\n{MINIMAL_PROVIDER}");
        assert!(RouterConfig::parse_str(&toml).is_err());
    }

    #[test]
    fn daily_budget_defaults_disabled_and_parses() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(cfg.limits.daily_budget_micros, None, "absent = disabled");
        let toml = format!("[limits]\ndaily_budget_micros = 5000000\n{MINIMAL_PROVIDER}");
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        assert_eq!(cfg.limits.daily_budget_micros, Some(5_000_000));
    }

    #[test]
    fn usage_retention_days_defaults_parses_and_validates() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(
            cfg.storage.usage_retention_days, None,
            "absent = storage default (90 days)"
        );
        for (toml_value, expected) in [("0", Some(0)), ("30", Some(30)), ("36500", Some(36_500))] {
            let toml =
                format!("[storage]\nusage_retention_days = {toml_value}\n{MINIMAL_PROVIDER}");
            let cfg = RouterConfig::parse_str(&toml).expect("valid config");
            assert_eq!(cfg.storage.usage_retention_days, expected);
        }
        // 0 is keep-forever, not an error; absurd values are a typo.
        let toml = format!("[storage]\nusage_retention_days = 36501\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("century-plus retention is a typo");
        assert!(err.to_string().contains("usage_retention_days"), "{err}");
    }

    #[test]
    fn per_api_key_caps_parse_and_default_absent() {
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert_eq!(cfg.limits.per_api_key, None, "absent = no per-key caps");
        let toml = format!(
            "[server]\napi_keys = [\"sk-a\", \"sk-b\"]\n\
             [limits.per_api_key]\nmax_concurrent_requests = 4\n\
             max_concurrent_body_mb = 16\nrequests_per_minute = 60\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("valid config");
        let caps = cfg.limits.per_api_key.expect("caps present");
        assert_eq!(caps.max_concurrent_requests, Some(4));
        assert_eq!(caps.max_concurrent_body_mb, Some(16));
        assert_eq!(caps.requests_per_minute, Some(60));
        // Each dimension is independently optional; api_key_env
        // alone also satisfies the key requirement.
        let toml = format!(
            "[server]\napi_key_env = [\"VIBE_TEST_KEY\"]\n\
             [limits.per_api_key]\nrequests_per_minute = 5\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).expect("rpm-only caps");
        assert_eq!(
            cfg.limits.per_api_key.unwrap().max_concurrent_requests,
            None
        );
    }

    #[test]
    fn per_api_key_invalid_tables_are_rejected() {
        let keys = "[server]\napi_keys = [\"sk-a\"]\n";
        for (toml, needle) in [
            // Empty table caps nothing.
            (
                format!("{keys}[limits.per_api_key]\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key sets no caps",
            ),
            // Zero in any dimension is a typo for "omit it".
            (
                format!("{keys}[limits.per_api_key]\nmax_concurrent_requests = 0\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key.max_concurrent_requests must be > 0",
            ),
            (
                format!("{keys}[limits.per_api_key]\nmax_concurrent_body_mb = 0\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key.max_concurrent_body_mb must be > 0",
            ),
            (
                format!("{keys}[limits.per_api_key]\nrequests_per_minute = 0\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key.requests_per_minute must be > 0",
            ),
            // Ceilings mirror the global gate's typo guards.
            (
                format!("{keys}[limits.per_api_key]\nmax_concurrent_requests = 100001\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key.max_concurrent_requests",
            ),
            (
                format!("{keys}[limits.per_api_key]\nmax_concurrent_body_mb = 65537\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key.max_concurrent_body_mb",
            ),
            // No client keys: nobody to cap (open mode).
            (
                format!("[limits.per_api_key]\nrequests_per_minute = 5\n{MINIMAL_PROVIDER}"),
                "limits.per_api_key requires client keys",
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("must reject");
            assert!(err.to_string().contains(needle), "{toml}: {err}");
        }
        // Unknown field rejects (deny_unknown_fields): no
        // per-key spend knob exists to approximate with.
        let toml =
            format!("{keys}[limits.per_api_key]\ndaily_budget_micros = 100\n{MINIMAL_PROVIDER}");
        assert!(RouterConfig::parse_str(&toml).is_err());
    }

    #[test]
    fn zero_daily_budget_is_rejected() {
        let toml = format!("[limits]\ndaily_budget_micros = 0\n{MINIMAL_PROVIDER}");
        let err = RouterConfig::parse_str(&toml).expect_err("zero cap is a typo, not a policy");
        assert!(
            err.to_string().contains("daily_budget_micros must be > 0"),
            "{err}"
        );
    }

    const MINIMAL_PROVIDER: &str = r#"
[[providers]]
id = "openai"
base_url = "https://api.openai.com/v1/chat/completions"
[[providers.models]]
id = "gpt-x"
"#;

    #[test]
    fn invalid_base_url_host_and_key_strategy_are_rejected() {
        let toml = "[[providers]]\nid = \"openai\"\nbase_url = \"not a url\"\n";
        let err = RouterConfig::parse_str(toml).expect_err("must reject");
        assert!(err.to_string().contains("not a valid http(s) URL"), "{err}");

        let toml = "[server]\nhost = \"999.999.999.999\"\n";
        let err = RouterConfig::parse_str(toml).expect_err("must reject");
        assert!(
            err.to_string()
                .contains("not a valid IP address or hostname"),
            "{err}"
        );

        let toml = "[[providers]]\nid = \"openai\"\nbase_url = \"https://api.openai.com/v1\"\nkey_strategy = \"bogus\"\n";
        let err = RouterConfig::parse_str(toml).expect_err("must reject");
        assert!(
            err.to_string().contains("unknown key_strategy `bogus`"),
            "{err}"
        );

        // Valid spellings still parse.
        let toml = "[server]\nhost = \"0.0.0.0\"\n[[providers]]\nid = \"openai\"\nbase_url = \"https://api.openai.com/v1/chat/completions\"\nkey_strategy = \"least-loaded\"\n";
        RouterConfig::parse_str(toml).expect("valid config parses");

        // Wave 80 batch C: impossible authorities passed the
        // old prefix check (port past u16, unterminated IPv6
        // bracket, port 0) while a valid uppercase scheme
        // was rejected. A real URL parser judges all three.
        for bad in [
            "https://api.example.com:99999/v1",
            "https://[::1",
            "https://api.example.com:0/v1",
            "https:///v1",
            "ftp://api.example.com/v1",
        ] {
            let toml = format!("[[providers]]\nid = \"openai\"\nbase_url = \"{bad}\"\n");
            let err = RouterConfig::parse_str(&toml).expect_err(&format!("must reject {bad}"));
            assert!(
                err.to_string().contains("not a valid http(s) URL"),
                "{bad}: {err}"
            );
        }
        for good in [
            "HTTPS://api.example.com/v1",
            "Http://127.0.0.1:11434/v1",
            "https://[::1]:8443/v1",
            "http://my_host.local:8080/v1",
        ] {
            let toml = format!("[[providers]]\nid = \"openai\"\nbase_url = \"{good}\"\n");
            RouterConfig::parse_str(&toml)
                .unwrap_or_else(|e| panic!("valid base_url parses: {good}: {e}"));
        }
        // Wave 90 batch C: the invalid-URL error echoed the
        // stated base_url verbatim, userinfo/query secret
        // included. The error names the provider and the
        // redacted URL only.
        let secret = "s3cr3t-value-wave90c";
        let toml = format!(
            "[[providers]]\nid = \"openai\"\nbase_url = \"https://user:{secret}@api.example.com:99999/v1?key={secret}\"\n"
        );
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(err.to_string().contains("not a valid http(s) URL"), "{err}");
        assert!(!err.to_string().contains(secret), "secret echoed: {err}");
    }

    #[test]
    fn bind_host_trailing_dot_and_underscore_labels_parse() {
        // Wave 80 batch C: `localhost.` (FQDN root dot) and
        // underscore LAN names from hosts files were rejected
        // although the resolver accepts both.
        for good in ["localhost.", "my_host", "nas_box.lan.", "_service.local"] {
            let toml = format!("[server]\nhost = \"{good}\"\n");
            RouterConfig::parse_str(&toml)
                .unwrap_or_else(|e| panic!("valid bind host parses: {good}: {e}"));
            assert!(valid_bind_host(good), "{good}");
        }
        for bad in [
            "localhost..",
            ".localhost",
            "a..b",
            "-bad.example",
            "bad-.example",
            "999.999.999.999.",
        ] {
            assert!(!valid_bind_host(bad), "{bad} must stay rejected");
        }
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_path_tilde_expands_to_home() {
        // Wave 80 batch C: `~/...` created a literal `~`
        // directory under the config dir.
        let home = std::env::var("HOME").expect("HOME set in test environment");
        for (raw, want) in [
            ("~/data/router.db", format!("{home}/data/router.db")),
            ("~", home.clone()),
        ] {
            let toml = format!("[storage]\nsqlite_path = \"{raw}\"\n");
            let cfg = RouterConfig::parse_str(&toml).expect("tilde path parses");
            assert_eq!(cfg.storage.sqlite_path, want, "{raw}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_tilde_expands_to_home_wave85() {
        // Wave 85 batch B: `file:~/key` never home-expanded
        // (left literal), and `file:~` / `file:~\key` were
        // anchored to the config directory. All three anchor
        // to home like sqlite_path; plain relative refs keep
        // anchoring to the config dir.
        let home = std::env::var("HOME").expect("HOME set in test environment");
        let dir = Path::new("/tmp/vr-config-dir-wave85");
        for (raw, want) in [
            ("file:~/keys/k", format!("file:{home}/keys/k")),
            ("file:~", format!("file:{home}")),
            ("file:~\\key", format!("file:{home}/key")),
            (" FILE:~/keys/k ", format!("file:{home}/keys/k")),
            (
                "file:keys/k",
                "file:/tmp/vr-config-dir-wave85/keys/k".to_string(),
            ),
            ("file:/abs/k", "file:/abs/k".to_string()),
            ("env:MY_KEY", "env:MY_KEY".to_string()),
        ] {
            let mut value = raw.to_string();
            resolve_secret_ref(&mut value, dir);
            assert_eq!(value, want, "{raw}");
        }
    }

    #[test]
    fn tilde_path_without_home_is_loud() {
        // Wave 80 batch C: no HOME means no expansion, and
        // that must fail naming the field instead of
        // creating a literal `~` directory.
        let err = expand_tilde_path("~/data/router.db", None).expect_err("no home");
        assert!(err.contains("HOME is not set"), "{err}");
        assert!(err.contains("storage.sqlite_path"), "{err}");
        assert_eq!(
            expand_tilde_path("~user/data.db", None).unwrap(),
            "~user/data.db",
            "~user is not expanded"
        );
        assert_eq!(
            expand_tilde_path("relative.db", None).unwrap(),
            "relative.db"
        );
    }

    #[test]
    fn duplicate_model_ids_are_rejected() {
        let toml = format!("{MINIMAL_PROVIDER}[[providers.models]]\nid = \"gpt-x\"\n");
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(
            err.to_string().contains("declares model `gpt-x` twice"),
            "{err}"
        );
    }

    #[test]
    fn duplicate_combo_names_are_rejected() {
        let toml = format!(
            "{MINIMAL_PROVIDER}[[combos]]\nname = \"fast\"\nmodels = [\"openai/gpt-x\"]\n[[combos]]\nname = \"fast\"\nmodels = [\"openai/gpt-x\"]\n"
        );
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(err.to_string().contains("duplicate combo name"), "{err}");
    }

    #[test]
    fn caveman_config_defaults_parse_and_directive() {
        // Absent section: off, medium, no override.
        let cfg = RouterConfig::parse_str("").unwrap();
        assert!(!cfg.caveman.enabled);
        assert_eq!(cfg.caveman.level, CavemanLevel::Medium);
        assert!(cfg.caveman.prompt.is_none());
        // Explicit section.
        let cfg = RouterConfig::parse_str("[caveman]\nenabled = true\nlevel = \"full\"\n").unwrap();
        assert!(cfg.caveman.enabled);
        assert_eq!(cfg.caveman.level, CavemanLevel::Full);
        // Built-in directives carry the exactness guardrails at
        // every level and make no savings claim.
        for level in [
            CavemanLevel::Light,
            CavemanLevel::Medium,
            CavemanLevel::Full,
        ] {
            let d = cfg.caveman.directive(level);
            assert!(d.contains("code, JSON, tool arguments"), "{d}");
            assert!(d.contains("numbers exact"), "{d}");
            assert!(!d.contains('%'), "no savings claim: {d}");
        }
        // Override replaces the built-in at every level.
        let cfg =
            RouterConfig::parse_str("[caveman]\nenabled = true\nprompt = \"Be brief.\"\n").unwrap();
        assert_eq!(cfg.caveman.directive(CavemanLevel::Light), "Be brief.");
        assert_eq!(cfg.caveman.directive(CavemanLevel::Full), "Be brief.");
    }

    #[test]
    fn caveman_invalid_level_and_prompt_are_rejected() {
        // Unknown level: parse error, never a silent default.
        let err = RouterConfig::parse_str("[caveman]\nlevel = \"extreme\"\n")
            .expect_err("unknown level must reject");
        assert!(err.to_string().contains("extreme"), "{err}");
        // Empty / control-char / over-cap overrides reject by field.
        for toml in [
            "[caveman]\nprompt = \"  \"\n".to_string(),
            "[caveman]\nprompt = \"bad\\u0007bell\"\n".to_string(),
            format!(
                "[caveman]\nprompt = \"{}\"\n",
                "x".repeat(CAVEMAN_PROMPT_MAX_BYTES + 1)
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("must reject");
            assert!(err.to_string().contains("caveman.prompt"), "{err}");
        }
        // Unknown key in the section rejects (deny_unknown_fields).
        assert!(RouterConfig::parse_str("[caveman]\nsavings = 65\n").is_err());
    }

    #[test]
    fn rtk_config_defaults_and_parse() {
        let cfg = RouterConfig::parse_str("").unwrap();
        assert!(!cfg.rtk.enabled, "off by default");
        assert_eq!(cfg.rtk.min_bytes, 16_384);
        assert_eq!(cfg.rtk.head_bytes, 6_144);
        assert_eq!(cfg.rtk.tail_bytes, 6_144);
        assert!(cfg.rtk.dedupe_repeated_lines);
        assert!(cfg.rtk.keep_latest);

        let cfg = RouterConfig::parse_str(
            "[rtk]\nenabled = true\nmin_bytes = 8192\nhead_bytes = 2048\ntail_bytes = 1024\ndedupe_repeated_lines = false\nkeep_latest = false\n",
        )
        .unwrap();
        assert!(cfg.rtk.enabled);
        assert_eq!(cfg.rtk.min_bytes, 8_192);
        assert_eq!(cfg.rtk.head_bytes, 2_048);
        assert_eq!(cfg.rtk.tail_bytes, 1_024);
        assert!(!cfg.rtk.dedupe_repeated_lines);
        assert!(!cfg.rtk.keep_latest);
    }

    #[test]
    fn rtk_invalid_bounds_and_unknown_keys_are_rejected() {
        for (toml, needle) in [
            // Below the 1 KiB floor.
            ("[rtk]\nmin_bytes = 512\n", "rtk.min_bytes"),
            ("[rtk]\nhead_bytes = 100\n", "rtk.head_bytes"),
            ("[rtk]\ntail_bytes = 0\n", "rtk.tail_bytes"),
            // Above the ceilings.
            ("[rtk]\nmin_bytes = 8388608\n", "rtk.min_bytes"),
            ("[rtk]\nhead_bytes = 2097152\n", "rtk.head_bytes"),
            // head + tail + 512 must stay below min_bytes
            // (6144 + 6144 + 512 = 12800 >= 8192), even disabled.
            (
                "[rtk]\nmin_bytes = 8192\n",
                "rtk.head_bytes + rtk.tail_bytes",
            ),
            (
                "[rtk]\nmin_bytes = 12800\n",
                "rtk.head_bytes + rtk.tail_bytes",
            ),
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("must reject");
            assert!(err.to_string().contains(needle), "{toml}: {err}");
        }
        // Boundary: head + tail + 512 == min - 1 parses.
        RouterConfig::parse_str("[rtk]\nmin_bytes = 12801\n").unwrap();
        // Unknown key rejects (deny_unknown_fields): no savings
        // percentage knob exists to claim.
        assert!(RouterConfig::parse_str("[rtk]\nsavings_pct = 65\n").is_err());
    }

    #[test]
    fn guardrails_config_defaults_and_parse() {
        let cfg = RouterConfig::parse_str("").unwrap();
        assert!(!cfg.guardrails.enabled, "off by default");
        assert!(
            !cfg.guardrails.allow_header_override,
            "header cannot bypass enforcement by default"
        );
        assert!(cfg.guardrails.scan_pii);
        assert_eq!(cfg.guardrails.pii_action, GuardrailsPiiAction::Warn);
        assert!(cfg.guardrails.scan_injection);
        assert_eq!(
            cfg.guardrails.injection_action,
            GuardrailsInjectionAction::Warn
        );

        let cfg = RouterConfig::parse_str(
            "[guardrails]\nenabled = true\npii_action = \"redact\"\ninjection_action = \"block\"\nallow_header_override = true\n",
        )
        .unwrap();
        assert!(cfg.guardrails.enabled);
        assert_eq!(cfg.guardrails.pii_action, GuardrailsPiiAction::Redact);
        assert_eq!(cfg.guardrails.pii_action.as_str(), "redact");
        assert_eq!(
            cfg.guardrails.injection_action,
            GuardrailsInjectionAction::Block
        );
        assert_eq!(cfg.guardrails.injection_action.as_str(), "block");
        assert!(cfg.guardrails.allow_header_override);

        let cfg = RouterConfig::parse_str(
            "[guardrails]\nenabled = true\nscan_pii = false\npii_action = \"block\"\n",
        )
        .unwrap();
        assert!(!cfg.guardrails.scan_pii);
        assert_eq!(cfg.guardrails.pii_action, GuardrailsPiiAction::Block);
    }

    #[test]
    fn guardrails_invalid_actions_and_both_scanners_off_are_rejected() {
        // Unknown action spellings are parse errors, never a
        // silent default — including `redact` for injection,
        // which does not exist.
        for toml in [
            "[guardrails]\npii_action = \"shred\"\n",
            "[guardrails]\ninjection_action = \"redact\"\n",
            "[guardrails]\nstrict = true\n",
        ] {
            assert!(RouterConfig::parse_str(toml).is_err(), "{toml}");
        }
        // Both scanners off: enabled-but-scanning-nothing is a
        // typo, rejected even while disabled.
        let err =
            RouterConfig::parse_str("[guardrails]\nscan_pii = false\nscan_injection = false\n")
                .expect_err("must reject");
        assert!(err.to_string().contains("guardrails.scan_pii"), "{err}");
    }

    #[test]
    fn response_healing_config_defaults_and_parse() {
        let cfg = RouterConfig::parse_str("").unwrap();
        assert!(!cfg.response_healing.enabled, "off by default");
        let cfg = RouterConfig::parse_str("[response_healing]\nenabled = true\n").unwrap();
        assert!(cfg.response_healing.enabled);
        // Unknown keys are parse errors, never silent.
        assert!(RouterConfig::parse_str("[response_healing]\nstrict = true\n").is_err());
    }

    #[test]
    fn trace_context_config_defaults_on_and_parse() {
        let cfg = RouterConfig::parse_str("").unwrap();
        assert!(cfg.trace_context.enabled, "on by default");
        let cfg = RouterConfig::parse_str("[trace_context]\nenabled = false\n").unwrap();
        assert!(!cfg.trace_context.enabled);
        let cfg = RouterConfig::parse_str("[trace_context]\n").unwrap();
        assert!(cfg.trace_context.enabled, "bare section keeps the default");
        // Unknown keys are parse errors, never silent.
        assert!(RouterConfig::parse_str("[trace_context]\nstrict = true\n").is_err());
    }

    #[test]
    fn usage_record_request_tags_defaults_on_and_parse() {
        let cfg = RouterConfig::parse_str("").unwrap();
        assert!(cfg.usage.record_request_tags, "on by default");
        let cfg = RouterConfig::parse_str("[usage]\nrecord_request_tags = false\n").unwrap();
        assert!(!cfg.usage.record_request_tags);
        let cfg = RouterConfig::parse_str("[usage]\n").unwrap();
        assert!(
            cfg.usage.record_request_tags,
            "bare section keeps the default"
        );
        // Unknown keys and non-bool values are parse
        // errors, never silent.
        assert!(RouterConfig::parse_str("[usage]\nstrict = true\n").is_err());
        assert!(RouterConfig::parse_str("[usage]\nrecord_request_tags = \"yes\"\n").is_err());
    }

    #[test]
    fn provider_billing_subscription_parses_and_unknown_rejects() {
        let toml = "[[providers]]\nid = \"sub\"\nbase_url = \"https://api.example/v1\"\nbilling = \"subscription\"\n[[providers.models]]\nid = \"m\"\n";
        let cfg = RouterConfig::parse_str(toml).unwrap();
        assert_eq!(
            cfg.providers[0].billing,
            Some(ProviderBilling::Subscription)
        );
        assert_eq!(ProviderBilling::Subscription.as_str(), "subscription");

        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).unwrap();
        assert_eq!(cfg.providers[0].billing, None, "absent = undeclared");

        for bad in ["free", "paid", "Subscription", "sub"] {
            let toml = format!(
                "[[providers]]\nid = \"sub\"\nbase_url = \"https://api.example/v1\"\nbilling = \"{bad}\"\n"
            );
            assert!(
                RouterConfig::parse_str(&toml).is_err(),
                "billing = {bad:?} must reject, never rank as undeclared"
            );
        }
    }

    #[test]
    fn data_policy_declaration_and_requirement_parse() {
        // Wave 39 batch B: [providers.data_policy] +
        // [strategy.data_policy]; absent = unknown / no
        // restriction (today's behaviour).
        let toml = "[strategy.data_policy]\nrequire_no_training = true\n\
                    max_retention = \"safety_only\"\nregions = [\"EU\", \"eu\"]\n\
                    [[providers]]\nid = \"zdrco\"\nbase_url = \"https://api.example/v1\"\n\
                    [providers.data_policy]\ntraining = false\nretention = \"zero\"\n\
                    regions = [\"EU\"]\nsource = \"https://example.test/dpa\"\n\
                    as_of = \"2026-12-19\"\n[[providers.models]]\nid = \"m\"\n";
        let cfg = RouterConfig::parse_str(toml).unwrap();
        let requirement = cfg.strategy.data_policy.as_ref().unwrap();
        assert!(requirement.require_no_training);
        assert_eq!(
            requirement.max_retention,
            Some(vibe_router_core::Retention::SafetyOnly)
        );
        assert_eq!(requirement.regions, Some(vec!["eu".to_string()]));
        let policy = cfg.providers[0].data_policy.as_ref().unwrap();
        assert_eq!(policy.training, Some(false));
        assert_eq!(policy.retention, Some(vibe_router_core::Retention::Zero));
        assert_eq!(policy.regions, Some(vec!["eu".to_string()]));
        assert_eq!(policy.as_of.as_deref(), Some("2026-12-19"));

        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).unwrap();
        assert_eq!(cfg.strategy.data_policy, None, "absent = no restriction");
        assert_eq!(cfg.providers[0].data_policy, None, "absent = unknown");
    }

    #[test]
    fn data_policy_malformed_declarations_reject() {
        // Unknown enum spelling / unknown field: parse errors,
        // never a silent unknown.
        for toml in [
            "[[providers]]\nid = \"p\"\nbase_url = \"https://api.example/v1\"\n[providers.data_policy]\nretention = \"forever\"\n",
            "[[providers]]\nid = \"p\"\nbase_url = \"https://api.example/v1\"\n[providers.data_policy]\nprivate = true\n",
            "[strategy.data_policy]\nmax_retention = \"none\"\n",
            "[strategy.data_policy]\nstrict = true\n",
        ] {
            assert!(RouterConfig::parse_str(toml).is_err(), "{toml}");
        }
        // retention_days only with retained.
        let err = RouterConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://api.example/v1\"\n\
             [providers.data_policy]\nretention = \"zero\"\nretention_days = 30\n",
        )
        .expect_err("must reject");
        assert!(err.to_string().contains("retention_days"), "{err}");
        // Empty requirement regions is a typo, not a spelling.
        let err = RouterConfig::parse_str("[strategy.data_policy]\nregions = []\n")
            .expect_err("must reject");
        assert!(err.to_string().contains("regions"), "{err}");
        // Bad as_of date.
        assert!(RouterConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://api.example/v1\"\n\
             [providers.data_policy]\nas_of = \"last week\"\n"
        )
        .is_err());
    }

    #[test]
    fn duplicate_combo_members_are_rejected() {
        let toml = format!(
            "{MINIMAL_PROVIDER}[[combos]]\nname = \"fast\"\nmodels = [\"openai/gpt-x\", \"openai/gpt-x\"]\n"
        );
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(
            err.to_string().contains("lists model `openai/gpt-x` twice"),
            "{err}"
        );
    }

    #[test]
    fn provider_id_with_slash_or_whitespace_is_rejected() {
        for bad in ["open/ai", " openai", "openai "] {
            let toml = MINIMAL_PROVIDER.replace("id = \"openai\"", &format!("id = \"{bad}\""));
            let err = RouterConfig::parse_str(&toml).expect_err("must reject");
            assert!(
                err.to_string().contains("must not contain `/`"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn zero_timeouts_budgets_and_limits_are_rejected() {
        for (key, toml) in [
            (
                "strategy.request_budget_ms",
                "[strategy]\nrequest_budget_ms = 0\n",
            ),
            (
                "strategy.connect_timeout_ms",
                "[strategy]\nconnect_timeout_ms = 0\n",
            ),
            (
                "limits.cooldown.transient_ms",
                "[limits.cooldown]\ntransient_ms = 0\n",
            ),
            (
                "limits.backoff.max_levels",
                "[limits.backoff]\nmax_levels = 0\n",
            ),
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("must reject {key}");
            assert!(err.to_string().contains("must be > 0"), "{key}: {err}");
        }
        let toml = "[limits.rate_limits]\n[limits.rate_limits.\"openai/gpt-x\"]\nscope = \"RequestsPerMinute\"\nlimit = 0\n";
        let err = RouterConfig::parse_str(toml).expect_err("must reject zero limit");
        assert!(err.to_string().contains("must be > 0"), "{err}");
    }

    #[test]
    fn unknown_toml_keys_are_rejected() {
        let toml = "[server]\nport = 20128\ntypo_key = true\n";
        let err = RouterConfig::parse_str(toml).expect_err("must reject");
        assert!(err.to_string().contains("typo_key"), "{err}");
    }

    #[test]
    fn admin_keys_parse() {
        let toml = "[server]\napi_keys = [\"sk-infer\"]\nadmin_keys = [\"sk-admin\"]\nadmin_key_env = [\"VIBE_ROUTER_ADMIN_KEY\"]\n";
        let cfg = RouterConfig::parse_str(toml).expect("valid config");
        assert_eq!(cfg.server.admin_keys, vec!["sk-admin".to_string()]);
        assert_eq!(
            cfg.server.admin_key_env,
            vec!["VIBE_ROUTER_ADMIN_KEY".to_string()]
        );
    }
    #[test]
    fn unknown_provider_format_is_a_config_error() {
        // A typo used to silently become OpenAI.
        let toml = MINIMAL_PROVIDER.replace("base_url =", "format = \"anthroipc\"\nbase_url =");
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(
            err.to_string().contains("unknown format `anthroipc`"),
            "{err}"
        );
        // Every spelling the parser accepts today stays valid, and
        // absent/empty keeps the OpenAI default.
        for ok in [
            "openai",
            "openai-chat",
            "chat",
            "anthropic",
            "anthropic-messages",
            "messages",
            "claude",
            " Anthropic ",
            "ollama",
            "",
        ] {
            let toml =
                MINIMAL_PROVIDER.replace("base_url =", &format!("format = \"{ok}\"\nbase_url ="));
            RouterConfig::parse_str(&toml)
                .unwrap_or_else(|e| panic!("format {ok:?} must parse: {e}"));
        }
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).unwrap();
        assert_eq!(cfg.providers[0].transport().format, WireFormat::OpenAi);
        // Near-miss spellings are typos, not aliases.
        for bad in ["google", "gemini-chat", "ollama-chat"] {
            let toml =
                MINIMAL_PROVIDER.replace("base_url =", &format!("format = \"{bad}\"\nbase_url ="));
            assert!(RouterConfig::parse_str(&toml).is_err(), "{bad}");
        }
        // The error names all four formats.
        let toml = MINIMAL_PROVIDER.replace("base_url =", "format = \"bogus\"\nbase_url =");
        let err = RouterConfig::parse_str(&toml).expect_err("must reject");
        assert!(
            err.to_string()
                .contains("`openai`, `anthropic`, `gemini`, or `ollama`"),
            "{err}"
        );
    }

    #[test]
    fn gemini_and_ollama_provider_formats_parse_and_validate() {
        // Gemini: base_url is the prefix; the transport appends
        // the model verb. A complete endpoint, the
        // OpenAI-compatible path, or a query/fragment rejects.
        let gemini = |base_url: &str| {
            MINIMAL_PROVIDER.replace(
                "base_url = \"https://api.openai.com/v1/chat/completions\"",
                &format!("format = \"gemini\"\nbase_url = \"{base_url}\""),
            )
        };
        let cfg =
            RouterConfig::parse_str(&gemini("https://generativelanguage.googleapis.com/v1beta"))
                .expect("gemini prefix parses");
        assert_eq!(cfg.providers[0].transport().format, WireFormat::Gemini);
        for bad in [
            "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent",
            "https://generativelanguage.googleapis.com/v1beta/models/m:streamGenerateContent",
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            "https://generativelanguage.googleapis.com/v1beta?key=x",
            "https://generativelanguage.googleapis.com/v1beta#frag",
        ] {
            let err = RouterConfig::parse_str(&gemini(bad)).expect_err("must reject");
            assert!(err.to_string().contains("gemini base_url"), "{bad}: {err}");
        }
        // Ollama: base_url is the full /api/chat endpoint.
        let toml = MINIMAL_PROVIDER.replace(
            "base_url = \"https://api.openai.com/v1/chat/completions\"",
            "format = \"ollama\"\nbase_url = \"http://localhost:11434/api/chat\"",
        );
        let cfg = RouterConfig::parse_str(&toml).expect("ollama parses");
        assert_eq!(cfg.providers[0].transport().format, WireFormat::Ollama);
    }

    #[test]
    fn merge_error_rules_custom_first_dedup_by_match() {
        let custom = vec![
            ErrorRule {
                match_: ErrorRuleMatch::Status(503),
                fallback: false,
                backoff: false,
                cooldown_ms: Some(1),
                failover_without_cooldown: false,
            },
            ErrorRule {
                match_: ErrorRuleMatch::Text("custom".into()),
                fallback: true,
                backoff: false,
                cooldown_ms: None,
                failover_without_cooldown: false,
            },
        ];
        let merged = merge_error_rules(custom, false);
        // Custom rules lead, in order.
        assert_eq!(merged[0].match_, ErrorRuleMatch::Status(503));
        assert!(!merged[0].fallback, "custom 503 rule wins over default");
        assert_eq!(merged[1].match_, ErrorRuleMatch::Text("custom".into()));
        // The default 503 is not duplicated; other defaults follow.
        assert_eq!(
            merged
                .iter()
                .filter(|r| r.match_ == ErrorRuleMatch::Status(503))
                .count(),
            1
        );
        assert!(merged
            .iter()
            .any(|r| r.match_ == ErrorRuleMatch::Status(401) && !r.fallback));
        assert_eq!(merged.len(), 2 + default_error_rules().len() - 1);
    }

    #[test]
    fn replace_default_error_rules_uses_only_custom() {
        let custom = vec![ErrorRule {
            match_: ErrorRuleMatch::Status(429),
            fallback: true,
            backoff: true,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }];
        let replaced = merge_error_rules(custom, true);
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].match_, ErrorRuleMatch::Status(429));
        // Via TOML: replace + one rule = exactly that rule, no defaults.
        let toml = format!(
            "replace_default_error_rules = true\n[[error_rules]]\nmatch = {{ Status = 429 }}\nfallback = true\nbackoff = true\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).unwrap();
        assert_eq!(cfg.error_rules.len(), 1);
        assert_eq!(cfg.error_rules[0].match_, ErrorRuleMatch::Status(429));
        // Without replace, the same file merges defaults behind it.
        let toml = format!(
            "[[error_rules]]\nmatch = {{ Status = 429 }}\nfallback = true\nbackoff = true\n{MINIMAL_PROVIDER}"
        );
        let cfg = RouterConfig::parse_str(&toml).unwrap();
        assert!(cfg.error_rules.len() > 1);
        assert_eq!(cfg.error_rules[0].match_, ErrorRuleMatch::Status(429));
    }

    #[test]
    fn resolve_with_extras_orders_dedups_and_trims() {
        let auth = AuthConfig {
            scheme: AuthScheme::Bearer,
            secret: " env:MAIN ".into(),
            secrets: vec!["env:MAIN".into(), "sk-two".into(), "  ".into()],
            api_keys: vec!["sk-two".into(), "file:/tmp/k".into()],
            strategy: Some("least-loaded".into()),
            auth_cooldown_ms: None,
        };
        // secret, then secrets, then api_keys, then extras; duplicates
        // and blanks dropped, values trimmed.
        let resolved = auth.resolve_with_extras(&["sk-extra".into(), "sk-two".into()], None);
        let vibe_router_core::Auth::Bearer { key_pool } = resolved else {
            panic!("expected bearer auth");
        };
        assert_eq!(
            key_pool.keys,
            vec![
                vibe_router_core::SecretRef::Env("MAIN".into()),
                vibe_router_core::SecretRef::Literal("sk-two".into()),
                vibe_router_core::SecretRef::File("/tmp/k".into()),
                vibe_router_core::SecretRef::Literal("sk-extra".into()),
            ]
        );
        assert_eq!(
            key_pool.strategy,
            vibe_router_core::KeySelectionStrategy::LeastLoaded
        );
        // An explicit extra strategy wins over the configured one.
        let resolved = auth.resolve_with_extras(&[], Some("weighted"));
        let vibe_router_core::Auth::Bearer { key_pool } = resolved else {
            panic!("expected bearer auth");
        };
        assert_eq!(
            key_pool.strategy,
            vibe_router_core::KeySelectionStrategy::Weighted
        );
    }

    #[test]
    fn resolve_with_extras_dedupes_case_variant_secret_schemes_wave94() {
        // Wave 94 batch A: raw-string dedupe kept
        // `env:K` and `ENV:K` as two pool slots for one
        // credential (the scheme parses
        // case-insensitively), so a mark on one slot
        // left its twin selectable. Dedupe after
        // SecretRef parse, first occurrence wins.
        let auth = AuthConfig {
            scheme: AuthScheme::Bearer,
            secret: "env:MAIN".into(),
            secrets: vec!["sk-two".into(), "ENV:MAIN".into(), "file:/tmp/k".into()],
            api_keys: vec!["FILE:/tmp/k".into(), "Env: OTHER".into()],
            strategy: None,
            auth_cooldown_ms: None,
        };
        let resolved = auth.resolve_with_extras(&["env:OTHER".into(), "sk-two".into()], None);
        let vibe_router_core::Auth::Bearer { key_pool } = resolved else {
            panic!("expected bearer auth");
        };
        assert_eq!(
            key_pool.keys,
            vec![
                vibe_router_core::SecretRef::Env("MAIN".into()),
                vibe_router_core::SecretRef::Literal("sk-two".into()),
                vibe_router_core::SecretRef::File("/tmp/k".into()),
                vibe_router_core::SecretRef::Env("OTHER".into()),
            ]
        );
    }

    #[test]
    fn resolve_with_extras_empty_is_none_and_custom_header_kept() {
        let empty = AuthConfig::default();
        assert_eq!(empty.resolve(), vibe_router_core::Auth::None);
        assert_eq!(
            empty.resolve_with_extras(&["  ".into()], None),
            vibe_router_core::Auth::None
        );
        let custom = AuthConfig {
            scheme: AuthScheme::Custom {
                header_name: "x-api-key".into(),
            },
            secret: "sk-1".into(),
            ..AuthConfig::default()
        };
        match custom.resolve() {
            vibe_router_core::Auth::Header { name, key_pool, .. } => {
                assert_eq!(name, "x-api-key");
                assert_eq!(key_pool.keys.len(), 1);
            }
            other => panic!("expected header auth, got {other:?}"),
        }
    }
    #[test]
    fn canonical_example_config_parses_and_validates() {
        // The one canonical example at the repo root must always load:
        // schema drift (renamed/removed keys, rejected values) fails
        // here instead of in a user's first run.
        let raw = include_str!("../../../vibe-router.toml.example");
        let cfg = RouterConfig::parse_str(raw).expect("example config must parse");
        assert!(
            !cfg.server.allow_local_upstreams,
            "example must not enable local upstreams by default"
        );
        assert!(!cfg.providers.is_empty());
        assert!(!cfg.combos.is_empty());
        // Wave 103 batch C: the example is copy-paste
        // first-touch, so its declared model ids must be
        // ids the upstream still serves. Retired ids a
        // stranger would 404 on (verified 2026-12-24:
        // gemini-2.0-flash shut down 2026-06-01,
        // gemini-1.5-pro earlier, Claude 3.5 Sonnet
        // snapshots retired 2025-10-28 and the bare
        // claude-3-5-sonnet was never an Anthropic API
        // id, gpt-4o/gpt-4o-mini shut down 2027-01-14)
        // must not come back.
        for provider in &cfg.providers {
            for model in &provider.models {
                assert!(
                    !matches!(
                        model.id.as_str(),
                        "gemini-2.0-flash"
                            | "gemini-1.5-pro"
                            | "claude-3-5-sonnet"
                            | "claude-3-5-haiku"
                            | "gpt-4o"
                            | "gpt-4o-mini"
                    ),
                    "example declares retired model id {}",
                    model.id
                );
            }
        }
        assert!(
            cfg.limits
                .rate_limits
                .contains_key("openrouter/meta-llama/llama-3.3-70b-instruct"),
            "rate-limit examples are part of the canonical example"
        );
        // Wave 89 batch C: every top-level config section
        // is documented in the example (live or commented),
        // so a new section cannot ship undocumented. Keys
        // come from the serialized default, not a hand list.
        let default_value =
            serde_json::to_value(RouterConfig::default()).expect("default serializes");
        for key in default_value.as_object().expect("object").keys() {
            let documented = raw.lines().any(|line| {
                let line = line.trim();
                line == format!("[{key}]")
                    || line == format!("[[{key}]]")
                    || line == format!("# [{key}]")
                    || line.starts_with(&format!("[{key}."))
                    || line.starts_with(&format!("# [{key}."))
                    || line.starts_with(&format!("{key} ="))
                    || line.starts_with(&format!("# {key} ="))
            });
            assert!(
                documented,
                "example config must document top-level section `{key}`"
            );
        }
        assert!(
            raw.contains("# [trace_context]"),
            "trace_context documented commented (on by default)"
        );
        assert!(
            raw.contains("log_dir is accepted for compatibility but IGNORED"),
            "log_dir ignored note"
        );
        assert!(
            raw.contains("GET /v1/models/{id}"),
            "admin key read-only models/{{id}} stated"
        );
        // 401/403 stay key faults in the example, never candidate cooldowns.
        for rule in &cfg.error_rules {
            if matches!(rule.match_, ErrorRuleMatch::Status(401 | 403)) {
                assert!(!rule.fallback, "401/403 must not fall back: {rule:?}");
            }
        }
    }

    #[test]
    fn demo_example_config_parses_and_validates() {
        // The zero-key demo config is user-facing documentation
        // too: schema drift must fail here, not in a first run of
        // examples/demo/demo.sh.
        let raw = include_str!("../../../examples/demo/vibe-router.toml");
        let cfg = RouterConfig::parse_str(raw).expect("demo config must parse");
        assert_eq!(cfg.providers.len(), 3);
        assert_eq!(cfg.combos.len(), 2);
        assert_eq!(
            cfg.combos[1].combo_strategy(),
            Ok(vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 1 }),
            "demo round-robin combo must parse as stated"
        );
        assert!(cfg.server.api_keys.is_empty(), "demo is zero-key");
    }

    #[test]
    fn validation_batch_typos_are_config_errors() {
        // Each case used to load silently and misbehave at request
        // time (or never apply at all).
        let cases: &[(&str, &str)] = &[
            ("auth.strategy", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[providers.auth]\nstrategy = \"roundrobin\"\n"),
            ("unknown tier", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"m\"\ntier = \"strongg\"\n"),
            ("unknown capability", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"m\"\ncapabilities = [\"embeding\"]\n"),
            ("quality_score", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"m\"\nquality_score = 1.7\n"),
            ("quality_score", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"m\"\nquality_score = -0.1\n"),
            ("context must be > 0", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"m\"\ncontext = 0\n"),
            ("max_output must be > 0", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"m\"\nmax_output = 0\n"),
            ("must not contain whitespace", "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n[[providers.models]]\nid = \"my model\"\n"),
            ("rate limit for unknown model", "[limits.rate_limits.\"nope/m\"]\nscope = \"RequestsPerMinute\"\nlimit = 10\n"),
            ("safety_margin_pct", &format!("[limits.rate_limits.\"openai/gpt-x\"]\nscope = \"RequestsPerMinute\"\nlimit = 10\nsafety_margin_pct = 0\n{MINIMAL_PROVIDER}")),
            ("safety_margin_pct", &format!("[limits.rate_limits.\"openai/gpt-x\"]\nscope = \"RequestsPerMinute\"\nlimit = 10\nsafety_margin_pct = 900\n{MINIMAL_PROVIDER}")),
            ("not an HTTP status", "[strategy.retry.by_status.bogus]\nattempts = 1\ndelay_ms = 1\n"),
            ("not an HTTP status", "[strategy.retry.by_status.999]\nattempts = 1\ndelay_ms = 1\n"),
            ("attempts", "[strategy.retry.by_status.503]\nattempts = 0\ndelay_ms = 1\n"),
            ("attempts", "[strategy.retry.by_status.503]\nattempts = 99\ndelay_ms = 1\n"),
            ("request_budget_ms", "[strategy]\nrequest_budget_ms = 999999999999\n"),
            ("delay_ms", "[strategy.retry.by_status.503]\nattempts = 1\ndelay_ms = 999999999999\n"),
            ("text match is empty", "[[error_rules]]\nmatch = { Text = \"  \" }\n"),
            ("not an HTTP status", "[[error_rules]]\nmatch = { Status = 0 }\n"),
            ("cooldown_ms must be > 0", "[[error_rules]]\nmatch = { Status = 503 }\ncooldown_ms = 0\n"),
            ("cache.max_memory_mb", "[cache]\nmax_memory_mb = 0\n"),
            ("cache.ttl_seconds", "[cache]\nttl_seconds = 0\n"),
            ("remote_catalog_url", "[server]\nremote_catalog_url = \"not a url\"\n"),
            ("combo name", &format!("{MINIMAL_PROVIDER}[[combos]]\nname = \"my combo\"\nmodels = [\"openai/gpt-x\"]\n")),
            ("combo name", &format!("{MINIMAL_PROVIDER}[[combos]]\nname = \"a/b\"\nmodels = [\"openai/gpt-x\"]\n")),
            ("context_window must be > 0", &format!("{MINIMAL_PROVIDER}[roles.boss]\nmodel = \"openai/gpt-x\"\ncontext_window = 0\n")),
        ];
        for (needle, toml) in cases {
            let err = RouterConfig::parse_str(toml).expect_err(&format!("must reject: {toml}"));
            assert!(
                err.to_string().contains(needle),
                "expected `{needle}` in error for {toml:?}: {err}"
            );
        }
        // Boundary values still load.
        let ok = format!(
            "[server]\nremote_catalog_url = \"https://example.test/feed.json\"\n[cache]\nmax_memory_mb = 1\nttl_seconds = 1\n[limits.rate_limits.\"openai/gpt-x\"]\nscope = \"RequestsPerMinute\"\nlimit = 10\nsafety_margin_pct = 100\n[strategy.retry.by_status.503]\nattempts = 10\ndelay_ms = 0\n{MINIMAL_PROVIDER}"
        );
        RouterConfig::parse_str(&ok).expect("boundary values are valid");
    }

    #[test]
    fn unknown_combo_and_role_models_name_the_fix_wave101() {
        // Wave 101 batch C: a combo member naming a bare
        // model id, an undeclared provider, or an undeclared
        // model on a declared provider all answered the same
        // "refers to unknown model" with no expected form and
        // no declared names to compare against — the three
        // classic first-config typos left the operator
        // guessing. Each now states the form and the bounded
        // declared set it should have matched.
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "bare model id",
                "[[combos]]\nname = \"c\"\nmodels = [\"gpt-x\"]\n",
                &["provider/model", "openai/gpt-x"],
            ),
            (
                "undeclared provider",
                "[[combos]]\nname = \"c\"\nmodels = [\"opemai/gpt-x\"]\n",
                &["no provider `opemai`", "openai"],
            ),
            (
                "undeclared model",
                "[[combos]]\nname = \"c\"\nmodels = [\"openai/gpt-y\"]\n",
                &["provider `openai` declares", "gpt-x"],
            ),
            (
                "role bare id",
                "[roles.boss]\nmodel = \"gpt-x\"\n",
                &["provider/model", "openai/gpt-x"],
            ),
        ];
        for (name, extra, needles) in cases {
            let toml = format!("{MINIMAL_PROVIDER}{extra}");
            let err = RouterConfig::parse_str(&toml).expect_err(name);
            let message = err.to_string();
            for needle in *needles {
                assert!(
                    message.contains(needle),
                    "{name}: expected `{needle}` in: {message}"
                );
            }
        }
    }

    #[test]
    fn cache_partition_by_client_key_defaults_off_and_parses() {
        // Wave 57 batch C: opt-in, default off (shared cache,
        // zero behaviour change); explicit true parses; an
        // unknown [cache] key stays a loud parse error, never
        // a silently ignored partition the operator believes
        // is on.
        let cfg = RouterConfig::parse_str(MINIMAL_PROVIDER).expect("valid config");
        assert!(
            !cfg.cache.partition_by_client_key,
            "absent [cache] defaults the partition off"
        );
        let cfg = RouterConfig::parse_str(&format!(
            "[cache]\npartition_by_client_key = true\n{MINIMAL_PROVIDER}"
        ))
        .expect("explicit true parses");
        assert!(cfg.cache.partition_by_client_key);
        let cfg = RouterConfig::parse_str(&format!(
            "[cache]\npartition_by_client_key = false\n{MINIMAL_PROVIDER}"
        ))
        .expect("explicit false parses");
        assert!(!cfg.cache.partition_by_client_key);
        let err = RouterConfig::parse_str(&format!(
            "[cache]\npartition_by_client = true\n{MINIMAL_PROVIDER}"
        ))
        .expect_err("unknown [cache] key must be loud");
        assert!(
            err.to_string().contains("partition_by_client"),
            "error names the unknown key: {err}"
        );
    }

    #[test]
    fn relative_paths_resolve_against_config_dir_not_cwd() {
        // MCP/TUI/CLI hosts launch with an arbitrary CWD: a relative
        // sqlite_path (or file: secret) in a config loaded by absolute
        // path must anchor to the config file's directory, or the
        // process opens a different (empty) database than the server.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-cfg-relpath-{}", std::process::id()));
        let cfg_dir = dir.join("conf");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("vibe-router.toml");
        std::fs::write(
            &cfg_path,
            "[storage]\nsqlite_path = \"data/router.db\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:keys/p.key\", \"file:/abs/k.key\", \"env:MY_KEY\"]\n\
             headers = [[\"x-a\", \"file:keys/h.key\"]]\n\
             [providers.auth]\nsecret = \"file:keys/main.key\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .unwrap();
        let cfg = RouterConfig::load(cfg_path.to_str().unwrap()).unwrap();
        // Anchoring canonicalizes the config path (wave 87
        // batch C), so expectations use the canonical dir.
        let canon_dir = std::fs::canonicalize(&cfg_dir).unwrap();
        let expect = |rel: &str| canon_dir.join(rel).to_string_lossy().into_owned();
        assert_eq!(cfg.storage.sqlite_path, expect("data/router.db"));
        let p = &cfg.providers[0];
        assert_eq!(p.auth.secret, format!("file:{}", expect("keys/main.key")));
        assert_eq!(p.api_keys[0], format!("file:{}", expect("keys/p.key")));
        assert_eq!(p.api_keys[1], "file:/abs/k.key", "absolute refs untouched");
        assert_eq!(p.api_keys[2], "env:MY_KEY", "env refs untouched");
        assert_eq!(p.headers[0].1, format!("file:{}", expect("keys/h.key")));

        // The default sqlite_path anchors too; ephemeral and portable
        // placeholders must not be rewritten.
        for (toml, want) in [
            ("", expect("vibe-router.db")),
            (
                "[storage]\nsqlite_path = \":memory:\"\n",
                ":memory:".to_string(),
            ),
            ("[storage]\nsqlite_path = \"\"\n", String::new()),
            (
                "[storage]\nsqlite_path = \"{{PORTABLE_ROOT}}/data/router.db\"\n",
                "{{PORTABLE_ROOT}}/data/router.db".to_string(),
            ),
            (
                "[storage]\nsqlite_path = \"/abs/router.db\"\n",
                "/abs/router.db".to_string(),
            ),
        ] {
            std::fs::write(&cfg_path, toml).unwrap();
            let cfg = RouterConfig::load(cfg_path.to_str().unwrap()).unwrap();
            assert_eq!(cfg.storage.sqlite_path, want, "toml: {toml:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_config_file_is_rejected_before_reading() {
        // Wave 39 audit L3: config load read the whole file
        // unbounded (and the watcher stamped it the same
        // way). A file over the 4 MiB cap is refused from
        // metadata, before its content is read or parsed —
        // valid TOML padding does not save it.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-cfg-oversized-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("vibe-router.toml");
        let mut raw = String::from("#");
        raw.push_str(&"x".repeat(4 * 1024 * 1024));
        raw.push('\n');
        std::fs::write(&cfg_path, &raw).unwrap();
        let err = RouterConfig::load(cfg_path.to_str().unwrap()).expect_err("over cap");
        assert!(
            err.to_string().contains("4 MiB"),
            "cap named in the error: {err}"
        );
        // At the cap it still loads (a comment-only config).
        let mut raw = String::from("#");
        raw.push_str(&"x".repeat(4 * 1024 * 1024 - 2));
        raw.push('\n');
        assert_eq!(raw.len(), 4 * 1024 * 1024);
        std::fs::write(&cfg_path, &raw).unwrap();
        RouterConfig::load(cfg_path.to_str().unwrap()).expect("at cap loads");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_regular_config_file_is_refused_not_hung_on() {
        // Wave 78 batch C: a FIFO as the config path blocked
        // forever on open with no message. A directory proves
        // the same guard without hanging the pre-fix code;
        // on unix a real FIFO is checked too.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-cfg-nonregular-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = RouterConfig::load(dir.to_str().unwrap()).expect_err("directory refused");
        assert!(err.to_string().contains("regular file"), "{err}");
        #[cfg(unix)]
        {
            let fifo = dir.join("config.fifo");
            let _ = std::fs::remove_file(&fifo);
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo runs");
            assert!(status.success());
            let err =
                RouterConfig::load(fifo.to_str().unwrap()).expect_err("FIFO refused, not hung");
            assert!(err.to_string().contains("regular file"), "{err}");
            assert!(err.to_string().contains("config.fifo"), "{err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_config_anchors_relative_paths_to_target_dir_wave87() {
        // Wave 87 batch C: `--config link/vibe-router.toml`
        // where the file is a symlink into another directory
        // anchored relative sqlite/secret paths to the
        // link's directory, opening a different (empty)
        // database than the config's own directory names.
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-cfg-symlink-anchor-{}",
            std::process::id()
        ));
        let real_dir = dir.join("real");
        let link_dir = dir.join("link");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();
        let real = real_dir.join("vibe-router.toml");
        std::fs::write(
            &real,
            "[storage]\nsqlite_path = \"data/router.db\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:keys/p.key\"]\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .unwrap();
        let link = link_dir.join("vibe-router.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let cfg = RouterConfig::load(link.to_str().unwrap()).unwrap();
        let canon = std::fs::canonicalize(&real_dir).unwrap();
        assert_eq!(
            cfg.storage.sqlite_path,
            canon.join("data/router.db").to_string_lossy(),
            "sqlite anchors to the target dir, not the link dir"
        );
        assert_eq!(
            cfg.providers[0].api_keys[0],
            format!("file:{}", canon.join("keys/p.key").to_string_lossy()),
            "secret anchors to the target dir, not the link dir"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absurd_cooldown_and_backoff_durations_are_rejected() {
        // An extra-zeros cooldown (limits.cooldown.max_ms huge)
        // used to pass validation and panic Instant arithmetic
        // on the request path. Same 7-day bound as the request
        // budget, for every duration that becomes a cooldown.
        const HUGE: u64 = 9_999_999_999_999;
        for (key, toml) in [
            (
                "limits.cooldown.transient_ms",
                format!("[limits.cooldown]\ntransient_ms = {HUGE}\n"),
            ),
            (
                "limits.cooldown.max_ms",
                format!("[limits.cooldown]\nmax_ms = {HUGE}\n"),
            ),
            (
                "limits.backoff.base_ms",
                format!("[limits.backoff]\nbase_ms = {HUGE}\n"),
            ),
            (
                "limits.backoff.max_ms",
                format!("[limits.backoff]\nmax_ms = {HUGE}\n"),
            ),
            (
                "error_rules cooldown_ms",
                format!(
                    "[[error_rules]]\nmatch = {{ Status = 503 }}\ncooldown_ms = {HUGE}\n"
                ),
            ),
            (
                "auth_cooldown_ms",
                format!(
                    "[[providers]]\nid = \"openai\"\nbase_url = \"https://api.openai.com/v1\"\nauth = {{ auth_cooldown_ms = {HUGE} }}\n[[providers.models]]\nid = \"gpt-x\"\n"
                ),
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("must reject {key}");
            assert!(
                err.to_string().contains("maximum"),
                "{key}: {err}"
            );
        }
        // The bound itself is still accepted.
        let toml = "[limits.cooldown]\nmax_ms = 604800000\n";
        RouterConfig::parse_str(toml).expect("7 days is within the bound");
    }

    #[test]
    fn absurd_strategy_durations_are_rejected_wave83() {
        // Wave 83 batch C: connect / first-chunk timeouts and
        // the opt-in blocked-wait / early-commit caps sat
        // outside the 7-day ceiling every other duration
        // obeys, so an i64-max value validated and disabled
        // the bound it named.
        const HUGE: u64 = 9_223_372_036_854_775_807; // i64::MAX
        for (key, toml) in [
            (
                "strategy.connect_timeout_ms",
                format!("[strategy]\nconnect_timeout_ms = {HUGE}\n"),
            ),
            (
                "strategy.first_chunk_timeout_ms",
                format!("[strategy]\nfirst_chunk_timeout_ms = {HUGE}\n"),
            ),
            (
                "strategy.max_blocked_wait_ms",
                format!("[strategy]\nmax_blocked_wait_ms = {HUGE}\n"),
            ),
            (
                "strategy.stream_early_commit_ms",
                format!("[strategy]\nstream_early_commit_ms = {HUGE}\n"),
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("must reject {key}");
            assert!(
                err.to_string().contains(key) && err.to_string().contains("maximum"),
                "{key}: {err}"
            );
        }
        // The ceiling itself, the opt-out spellings, and the
        // defaults all still parse: 0 blocked-wait is
        // never-wait, absent early-commit is off.
        RouterConfig::parse_str(
            "[strategy]\nconnect_timeout_ms = 604800000\n\
             first_chunk_timeout_ms = 604800000\n\
             max_blocked_wait_ms = 604800000\n\
             stream_early_commit_ms = 604800000\n",
        )
        .expect("7 days is within the bound");
        RouterConfig::parse_str("[strategy]\nmax_blocked_wait_ms = 0\n")
            .expect("0 = never wait stays valid");
        RouterConfig::parse_str("[strategy]\n").expect("absent early-commit stays valid");
    }

    #[test]
    fn zero_auth_cooldown_is_rejected() {
        // Batch C audit: auth_cooldown_ms = 0 was the one duration
        // validation accepted at zero (every other cooldown/
        // timeout rejects it); it silently meant "use the
        // default" downstream instead of failing at load.
        let toml = "[[providers]]\nid = \"openai\"\n\
                    base_url = \"https://api.openai.com/v1\"\n\
                    auth = { auth_cooldown_ms = 0 }\n\
                    [[providers.models]]\nid = \"gpt-x\"\n";
        let err = RouterConfig::parse_str(toml).expect_err("zero must reject");
        assert!(
            err.to_string().contains("auth_cooldown_ms"),
            "error names the field: {err}"
        );
        // A positive value still parses.
        let toml = toml.replace("auth_cooldown_ms = 0", "auth_cooldown_ms = 1000");
        RouterConfig::parse_str(&toml).expect("positive cooldown parses");
    }

    #[test]
    fn empty_server_key_entries_are_rejected() {
        // An explicit-but-empty key used to be filtered downstream,
        // silently turning an intended-auth server open.
        for (field, toml) in [
            ("server.api_keys", "[server]\napi_keys = [\"\"]\n"),
            (
                "server.api_keys",
                "[server]\napi_keys = [\"sk-real\", \"  \"]\n",
            ),
            ("server.admin_keys", "[server]\nadmin_keys = [\"\"]\n"),
            ("server.admin_keys", "[server]\nadmin_keys = [\" \\t\"]\n"),
            ("server.api_key_env", "[server]\napi_key_env = [\"\"]\n"),
            (
                "server.admin_key_env",
                "[server]\nadmin_key_env = [\"  \"]\n",
            ),
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("empty entry must reject");
            assert!(err.to_string().contains(field), "{field}: {err}");
        }
        // Empty lists stay the documented open/keyless spelling.
        RouterConfig::parse_str("[server]\napi_keys = []\nadmin_keys = []\n")
            .expect("empty lists are valid");
    }

    #[test]
    fn invalid_env_names_are_rejected_at_load_wave88() {
        // Wave 88 batch A: `env:A=B` (or a NUL-bearing name)
        // loaded cleanly, then never resolved. Every
        // env-name position rejects a name
        // that is not a valid environment variable name at
        // load, naming the field, never echoing the name
        // (it may carry control characters).
        let provider = |extra: &str| {
            format!(
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n{extra}\n[[providers.models]]\nid = \"m\"\n"
            )
        };
        for (field, toml) in [
            (
                "server.api_key_env",
                "[server]\napi_key_env = [\"A=B\"]\n".to_string(),
            ),
            (
                "server.admin_key_env",
                "[server]\nadmin_key_env = [\"A\\u0000B\"]\n".to_string(),
            ),
            (
                "server.api_key_env",
                "[server]\napi_key_env = [\"1KEY\"]\n".to_string(),
            ),
            (
                "server.admin_key_env",
                "[server]\nadmin_key_env = [\" MY_KEY \"]\n".to_string(),
            ),
            (
                "auth.secret",
                provider("[providers.auth]\nsecret = \"env:A=B\""),
            ),
            (
                "auth.secrets",
                provider("[providers.auth]\nsecrets = [\"env:MY-KEY\"]"),
            ),
            (
                "auth.api_keys",
                provider("[providers.auth]\napi_keys = [\"env:A=B\"]"),
            ),
            ("api_keys", provider("api_keys = [\"env:A=B\"]")),
            (
                "header `x-a`",
                provider("headers = [[\"x-a\", \"env:A=B\"]]"),
            ),
            (
                "alerts.webhook_secret",
                "[alerts]\nwebhook_secret = \"env:A=B\"\n".to_string(),
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("invalid env name must reject");
            let message = err.to_string();
            assert!(message.contains(field), "{field}: {message}");
            assert!(
                message.contains("not a valid environment variable name"),
                "{field}: {message}"
            );
            assert!(!message.contains("A=B"), "name echoed: {message}");
            assert!(!message.contains('\0'), "control echoed: {message:?}");
        }
        // Valid names in every position still load.
        RouterConfig::parse_str(
            "[server]\napi_key_env = [\"_MY_KEY1\"]\nadmin_key_env = [\"ADMIN_KEY\"]\n\
             [alerts]\nwebhook_secret = \"env:HOOK_KEY\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:P_KEY\"]\nheaders = [[\"x-a\", \"env:H_KEY\"]]\n\
             [providers.auth]\nsecret = \"env:MAIN_KEY\"\n[[providers.models]]\nid = \"m\"\n",
        )
        .expect("valid env names load");
    }

    #[test]
    fn padded_sqlite_path_normalizes_at_load_wave88() {
        // Wave 88 batch A: a padded sqlite_path was judged
        // trimmed (relative anchoring, `:memory:`) but stored
        // padded, so serve opened the trimmed database while
        // CLI raw consumers opened a padded-name file (split
        // DB). One trim at load, like relative-path anchoring
        // already applied.
        for (raw, want) in [
            ("  /abs/router.db  ", "/abs/router.db"),
            (" :memory: ", ":memory:"),
            ("   ", ""),
            (
                " {{PORTABLE_ROOT}}/data/router.db ",
                "{{PORTABLE_ROOT}}/data/router.db",
            ),
            (" data/router.db ", "data/router.db"),
        ] {
            let toml = format!("[storage]\nsqlite_path = \"{raw}\"\n");
            let cfg = RouterConfig::parse_str(&toml).expect("padded path parses");
            assert_eq!(cfg.storage.sqlite_path, want, "{raw:?}");
        }
        // Through `load` too: padded absolute and padded
        // `:memory:` survive relative-path anchoring trimmed.
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-cfg-padded-sqlite-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("vibe-router.toml");
        for (toml, want) in [
            (
                "[storage]\nsqlite_path = \"  /abs/router.db  \"\n",
                "/abs/router.db",
            ),
            ("[storage]\nsqlite_path = \" :memory: \"\n", ":memory:"),
        ] {
            std::fs::write(&cfg_path, toml).unwrap();
            let cfg = RouterConfig::load(cfg_path.to_str().unwrap()).unwrap();
            assert_eq!(cfg.storage.sqlite_path, want, "toml: {toml:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_secret_references_are_rejected_everywhere() {
        // `env:`/`file:` with nothing after the scheme used to parse
        // as Empty and silently mean anonymous.
        let provider = |extra: &str| {
            format!(
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n{extra}\n[[providers.models]]\nid = \"m\"\n"
            )
        };
        for (field, toml) in [
            (
                "auth.secret",
                provider("[providers.auth]\nsecret = \"env:\""),
            ),
            (
                "auth.secret",
                provider("[providers.auth]\nsecret = \" FILE:  \""),
            ),
            (
                "auth.secrets",
                provider("[providers.auth]\nsecrets = [\"sk-real\", \"env: \"]"),
            ),
            (
                "auth.api_keys",
                provider("[providers.auth]\napi_keys = [\"file:\"]"),
            ),
            ("api_keys", provider("api_keys = [\"Env:\"]")),
            ("header `x-a`", provider("headers = [[\"x-a\", \" env:\"]]")),
            (
                "header `x-a`",
                provider("headers = [[\"x-a\", \"FILE: \"]]"),
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("empty ref must reject");
            assert!(err.to_string().contains(field), "{field}: {err}");
        }
        // `secret = ""` stays the documented keyless spelling, and a
        // real reference (any case, padded) still parses.
        RouterConfig::parse_str(&provider("[providers.auth]\nsecret = \"\""))
            .expect("empty secret is keyless");
        RouterConfig::parse_str(&provider(
            "headers = [[\"x-a\", \" ENV:MY_KEY \"]]\n[providers.auth]\nsecret = \"env:MY_KEY\"",
        ))
        .expect("real references parse");
    }

    #[test]
    fn absurd_magnitudes_are_rejected_and_boundaries_accepted() {
        // No-off-switch bounds were disabled by magnitude: a huge
        // timeout/cap is the off switch with extra zeros.
        const WEEK_MS: u64 = 604_800_000;
        for (field, toml) in [
            (
                "server.body_read_timeout_ms",
                format!("[server]\nbody_read_timeout_ms = {}\n", WEEK_MS + 1),
            ),
            (
                "strategy.stall_timeout_ms",
                format!("[strategy]\nstall_timeout_ms = {}\n", WEEK_MS + 1),
            ),
            (
                "strategy.stream_total_timeout_ms",
                format!("[strategy]\nstream_total_timeout_ms = {}\n", WEEK_MS + 1),
            ),
            (
                "server.max_concurrent_requests",
                "[server]\nmax_concurrent_requests = 100001\n".to_string(),
            ),
            (
                "server.max_connections",
                "[server]\nmax_connections = 100001\n".to_string(),
            ),
            (
                "server.max_concurrent_body_mb",
                "[server]\nmax_concurrent_body_mb = 65537\n".to_string(),
            ),
            (
                "cache.max_memory_mb",
                "[cache]\nmax_memory_mb = 65537\n".to_string(),
            ),
            (
                "cache.ttl_seconds",
                "[cache]\nttl_seconds = 604801\n".to_string(),
            ),
            (
                "server.remote_catalog_interval_secs",
                "[server]\nremote_catalog_interval_secs = 604801\n".to_string(),
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("absurd value must reject");
            assert!(err.to_string().contains(field), "{field}: {err}");
        }
        // Every boundary value itself is accepted.
        let toml = format!(
            "[server]\nbody_read_timeout_ms = {WEEK_MS}\nmax_concurrent_requests = 100000\n\
             max_connections = 100000\nmax_concurrent_body_mb = 65536\n\
             remote_catalog_interval_secs = 604800\n\
             [strategy]\nstall_timeout_ms = {WEEK_MS}\nstream_total_timeout_ms = {WEEK_MS}\n\
             [cache]\nmax_memory_mb = 65536\nttl_seconds = 604800\n"
        );
        RouterConfig::parse_str(&toml).expect("boundary values are valid");
    }

    #[test]
    fn retry_status_keys_must_be_canonical() {
        // `"0429"`/`" 429 "` passed validation but never matched the
        // classifier's `status.to_string()` lookup.
        for key in ["0429", " 429", "429 ", "+429"] {
            let toml = format!(
                "[strategy.retry.by_status]\n\"{key}\" = {{ attempts = 2, delay_ms = 100 }}\n"
            );
            let err = RouterConfig::parse_str(&toml).expect_err("non-canonical key must reject");
            assert!(
                err.to_string().contains("strategy.retry.by_status"),
                "{key:?}: {err}"
            );
        }
        let toml = "[strategy.retry.by_status]\n\"429\" = { attempts = 2, delay_ms = 100 }\n";
        RouterConfig::parse_str(toml).expect("canonical key parses");
    }

    #[test]
    fn duplicate_and_reserved_provider_headers_are_rejected() {
        let provider = |extra: &str| {
            format!(
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n{extra}\n[[providers.models]]\nid = \"m\"\n"
            )
        };
        for (needle, toml) in [
            (
                "X-A",
                provider("headers = [[\"x-a\", \"1\"], [\"X-A\", \"2\"]]"),
            ),
            ("Content-Type", provider("headers = [[\"Content-Type\", \"text/plain\"]]")),
            ("content-length", provider("headers = [[\"content-length\", \"3\"]]")),
            ("Host", provider("headers = [[\"Host\", \"other.test\"]]")),
            // Auth header collision when a credential will be sent.
            (
                "Authorization",
                provider(
                    "headers = [[\"Authorization\", \"Bearer pinned\"]]\n[providers.auth]\nsecret = \"sk-real\"",
                ),
            ),
            (
                "X-Api-Key",
                provider(
                    "headers = [[\"X-Api-Key\", \"pinned\"]]\n[providers.auth]\nscheme = { Custom = { header_name = \"x-api-key\" } }\nsecret = \"sk-real\"",
                ),
            ),
        ] {
            let err = RouterConfig::parse_str(&toml).expect_err("header collision must reject");
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        }
        // A pinned Authorization header with NO configured secret is
        // the credential mechanism itself; it stays valid.
        RouterConfig::parse_str(&provider(
            "headers = [[\"Authorization\", \"Bearer pinned\"]]",
        ))
        .expect("pinned auth header without a secret is valid");
    }

    #[test]
    fn host_whitespace_rejected_and_bracketed_ipv6_normalized() {
        for host in [" 127.0.0.1", "127.0.0.1 ", " localhost", "[::1] "] {
            let toml = format!("[server]\nhost = \"{host}\"\n");
            let err = RouterConfig::parse_str(&toml).expect_err("padded host must reject");
            assert!(err.to_string().contains("server.host"), "{host:?}: {err}");
        }
        let cfg = RouterConfig::parse_str("[server]\nhost = \"[::1]\"\n")
            .expect("bracketed IPv6 is accepted");
        assert_eq!(cfg.server.host, "::1", "brackets normalized away");
        RouterConfig::parse_str("[server]\nhost = \"::1\"\n").expect("bare IPv6 parses");
        let err = RouterConfig::parse_str("[server]\nhost = \"[127.0.0.1]\"\n")
            .expect_err("bracketed IPv4 is not a host");
        assert!(err.to_string().contains("server.host"), "{err}");
        // Wave 77 batch C: invalid DNS labels reject at
        // validate time naming server.host; valid hostnames,
        // IPs, and localhost are unchanged. Wave 80 batch C:
        // one trailing root dot and underscore labels are
        // valid (hosts-file/LAN reality), so they moved to
        // the valid list below.
        for host in [
            "-bad.example.com",
            "bad-.example.com",
            ".example.com",
            "example.com..",
            "a..b",
            "-",
            ".",
        ] {
            let toml = format!("[server]\nhost = \"{host}\"\n");
            let err = RouterConfig::parse_str(&toml).expect_err("invalid label must reject");
            assert!(err.to_string().contains("server.host"), "{host:?}: {err}");
        }
        for host in [
            "localhost",
            "localhost.",
            "example.com",
            "example.com.",
            "my_host",
            "host_name.example.com",
            "a-b.c-d.example",
            "127.0.0.1",
            "0.0.0.0",
            "::1",
        ] {
            let toml = format!("[server]\nhost = \"{host}\"\n");
            RouterConfig::parse_str(&toml).unwrap_or_else(|e| panic!("{host} must parse: {e}"));
        }
    }

    #[test]
    fn unpresentable_server_keys_are_rejected() {
        // Wave 77 batch C: a key with non-ASCII, a control
        // character, or an inner space can never be presented
        // in a header; it used to configure cleanly and lock
        // every client out. The error names the field and
        // never echoes the key.
        for (field, toml) in [
            ("server.api_keys", "[server]\napi_keys = [\"sk-é\"]\n"),
            ("server.api_keys", "[server]\napi_keys = [\"sk two\"]\n"),
            (
                "server.admin_keys",
                "[server]\nadmin_keys = [\"sk\\ttwo\"]\n",
            ),
            (
                "server.admin_keys",
                "[server]\nadmin_keys = [\"sk\\u0001two\"]\n",
            ),
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("unpresentable key must reject");
            assert!(err.to_string().contains(field), "{field}: {err}");
            assert!(!err.to_string().contains("sk"), "key must not echo: {err}");
        }
        // Visible-ASCII keys, including surrounding whitespace
        // both sides trim, stay valid.
        RouterConfig::parse_str("[server]\napi_keys = [\"  sk-good_123!  \"]\n")
            .expect("presentable key parses");
    }

    #[test]
    fn unpresentable_literal_provider_auth_secrets_are_rejected() {
        // Wave 81 batch C: a literal provider key with an
        // inner space/newline configured cleanly and then
        // failed every request on an invalid auth header.
        // Every auth position is checked; the value never
        // echoes. Header literals keep internal spaces.
        for (field, toml) in [
            (
                "auth.secret",
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
                 [providers.auth]\nsecret = \"sk two\"\n",
            ),
            (
                "auth.secrets",
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
                 [providers.auth]\nsecrets = [\"sk-ok\", \"sk\\nbad\"]\n",
            ),
            (
                "auth.api_keys",
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
                 [providers.auth]\napi_keys = [\"sk-é\"]\n",
            ),
            (
                "api_keys",
                "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
                 api_keys = [\"sk\\ttwo\"]\n",
            ),
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("unpresentable key must reject");
            assert!(err.to_string().contains(field), "{field}: {err}");
            assert!(err.to_string().contains("cannot be presented"), "{err}");
            assert!(!err.to_string().contains("sk"), "key must not echo: {err}");
        }
        // Padded literal, env/file references, keyless empty,
        // and a header value with internal spaces stay valid.
        RouterConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"  sk-padded  \", \"env:VR_KEY\", \"file:/tmp/k\", \"\"]\n\
             headers = [[\"x-a\", \"tenant a b\"]]\n",
        )
        .expect("presentable provider config parses");
    }

    #[test]
    fn reference_shaped_server_keys_are_rejected_wave84() {
        // Wave 84 batch C (HIGH): `env:NAME` in
        // server.api_keys / `file:/path` in
        // server.admin_keys configured cleanly and the
        // reference text itself became the literal,
        // guessable key. Every spelling the shared parser
        // recognises must reject, naming the *_key_env
        // field that does resolve, never echoing the value.
        for (field, env_field, toml) in [
            (
                "server.api_keys",
                "server.api_key_env",
                "[server]\napi_keys = [\"env:FAKE_NAME\"]\n",
            ),
            (
                "server.api_keys",
                "server.api_key_env",
                "[server]\napi_keys = [\"sk-real-fake\", \" file:/tmp/fake-key \"]\n",
            ),
            (
                "server.admin_keys",
                "server.admin_key_env",
                "[server]\nadmin_keys = [\"file:/tmp/fake-admin\"]\n",
            ),
            (
                "server.admin_keys",
                "server.admin_key_env",
                "[server]\nadmin_keys = [\"ENV:FAKE_ADMIN\"]\n",
            ),
            (
                "server.api_keys",
                "server.api_key_env",
                "[server]\napi_keys = [\"env:\"]\n",
            ),
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("reference key must reject");
            let text = err.to_string();
            assert!(text.contains(field), "{field}: {text}");
            assert!(text.contains(env_field), "points at {env_field}: {text}");
            assert!(!text.contains("FAKE"), "value must not echo: {text}");
            assert!(!text.contains("fake-key"), "value must not echo: {text}");
        }
        // The resolving spellings and plain literals (even
        // ones merely containing the words) stay valid, and
        // provider references are untouched.
        RouterConfig::parse_str(
            "[server]\napi_keys = [\"sk-fake-literal\"]\napi_key_env = [\"FAKE_NAME\"]\n\
             admin_key_env = [\"FAKE_ADMIN\"]\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:FAKE_PROVIDER\", \"file:/tmp/fake-provider\"]\n",
        )
        .expect("env-name lists and provider references parse");
    }

    #[test]
    fn parse_errors_redact_literal_keys_wave84() {
        // Wave 84 batch C: a syntax or type error on a
        // secret-bearing line echoed the literal key in the
        // TOML snippet (and again in the type message).
        for toml in [
            "[server]\napi_keys = [\"FAKE-SYNTAX-KEY\" \n",
            "[server]\nadmin_keys = \"FAKE-TYPE-KEY\"\n",
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"FAKE-PROVIDER-KEY\" \n",
            "[alerts]\nwebhook_secret = [\"FAKE-WEBHOOK\" \n",
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             [providers.auth]\nsecret = [\"FAKE-AUTH-SECRET\" \n",
        ] {
            let err = RouterConfig::parse_str(toml).expect_err("broken TOML must reject");
            let text = err.to_string();
            assert!(!text.contains("FAKE-"), "key echoed: {text}");
            assert!(text.contains("line"), "position kept: {text}");
            assert!(text.contains("<redacted>"), "redaction marked: {text}");
        }
    }
}
