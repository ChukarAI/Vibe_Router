//! Command-line interface for Vibe Router.
//!
//! Subcommands:
//!   * `serve` — start the HTTP router and dashboard.
//!   * `config validate` — check TOML syntax, provider models, and combo resolution.
//!   * `providers list` — list configured providers and endpoints.
//!   * `models` — list addressable models (live server first,
//!     labelled config-only fallback).
//!   * `combos` — list combos with origin (live first, same fallback).
//!   * `rates` — inspect/set/unset persisted pricing rates via the
//!     running server's admin API.
//!   * `status` — inspect local storage totals and usage.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use vibe_router_config::AppConfig;
use vibe_router_server::state::AppState;
use vibe_router_storage::StorageBackend;

const DEFAULT_CONFIG: &str = "vibe-router.toml";

#[derive(Parser)]
#[command(
    name = "vibe-router",
    version,
    about = "Single-binary, lightweight, Rust-native LLM router with health-aware failover.",
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    #[command(flatten)]
    pub serve_opts: ServeArgs,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Start the OpenAI-compatible proxy server and dashboard (default)
    Serve(ServeArgs),

    /// Inspect and validate configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },

    /// Inspect upstream providers
    Providers {
        #[command(subcommand)]
        command: ProviderCommands,
    },

    /// List addressable models: live from the running server when
    /// reachable, otherwise a labelled config-only view (runtime,
    /// catalog, and alias entries are live-only)
    Models {
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },

    /// List combos with origin/auto/shadowed provenance: live from
    /// the running server when reachable, otherwise a labelled
    /// config-only view (file + auto combos)
    Combos {
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },

    /// Inspect and edit persisted pricing rates (admin API of the
    /// running server; frontier estimates are flagged)
    Rates {
        #[command(subcommand)]
        command: RateCommands,
    },

    /// Display usage and storage status
    Status(CommonArgs),

    /// Display USD cost breakdown and latency metrics
    Costs(CommonArgs),

    /// Manage virtual model aliases
    Alias {
        #[command(subcommand)]
        command: AliasCommands,
    },

    /// Manage tagged proxies
    Proxy {
        #[command(subcommand)]
        command: ProxyCommands,
    },

    /// Cloudflare Worker Reverse-Proxy Relay utilities
    Relay {
        #[command(subcommand)]
        command: RelayCommands,
    },

    /// Print client environment variables (Claude Code, etc.)
    Env {
        #[command(subcommand)]
        command: EnvCommands,
    },

    /// Live terminal status dashboard (alias: top)
    #[command(alias = "top")]
    Tui(TuiArgs),

    /// Model Context Protocol (MCP) stdio JSON-RPC 2.0 server
    Mcp(CommonArgs),

    /// Inspect and manage the in-memory prompt cache
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },
}

#[derive(Subcommand)]
pub enum EnvCommands {
    /// Print environment export commands for Claude Code integration
    ClaudeCode {
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
}

#[derive(Args, Clone, Default)]
pub struct TuiArgs {
    #[command(flatten)]
    pub args: CommonArgs,

    /// Refresh interval in seconds (default 1s, minimum 1s)
    #[arg(short, long, default_value_t = 1)]
    pub interval: u64,

    /// Render once and exit immediately
    #[arg(long)]
    pub once: bool,
}

#[derive(Subcommand)]
pub enum AliasCommands {
    /// Set or update a virtual model alias
    Set {
        alias: String,
        target: String,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// List all registered model aliases
    List(CommonArgs),
}

#[derive(Subcommand)]
pub enum ProxyCommands {
    /// Add a proxy endpoint with tier tag
    Add {
        url: String,
        /// Tier tag: cf-worker, datacenter, residential, direct
        #[arg(long, default_value = "cf-worker")]
        tag: String,
        /// Optional proxy id (generated if omitted)
        #[arg(long)]
        id: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// List registered proxy endpoints
    List(CommonArgs),
    /// Remove a registered proxy endpoint by id
    Remove {
        /// Proxy id to remove
        id: String,
        #[command(flatten)]
        args: CommonArgs,
    },
}

#[derive(Subcommand)]
pub enum RelayCommands {
    /// Print the ready-to-deploy Cloudflare Worker JavaScript relay script
    WorkerScript,
}

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// Validate configuration file and resolve environment secrets
    Validate(CommonArgs),
}

#[derive(Subcommand)]
pub enum ProviderCommands {
    /// List configured providers
    List(CommonArgs),

    /// Manage a provider's API key pool
    Keys {
        #[command(subcommand)]
        command: KeyCommands,
    },
}

#[derive(Subcommand)]
pub enum KeyCommands {
    /// Add an API key to a provider's rotation pool
    Add {
        /// Provider id (e.g. `groq`)
        provider_id: String,
        /// The API key, or a reference like `env:GROQ_KEY_2`
        api_key: String,
        #[command(flatten)]
        args: CommonArgs,
    },

    /// List a provider's configured keys (masked)
    List {
        provider_id: String,
        #[command(flatten)]
        args: CommonArgs,
    },
}

#[derive(Subcommand)]
pub enum CacheCommands {
    /// Drop every cached prompt and response
    Purge {
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        /// Path to configuration file (for admin-key resolution)
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Show cache hit/miss/eviction metrics
    Stats {
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        /// Path to configuration file (for admin-key resolution)
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum RateCommands {
    /// Show how every concrete model is priced (persisted /
    /// declared / ~frontier-estimate / unpriced)
    List {
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Set a persisted rate (micro-dollars per 1M tokens; 0 = free)
    Set {
        /// Concrete `provider/model` id, or a bare id pricing matches
        model: String,
        /// Micro-dollars per 1M prompt tokens
        prompt_micros: u64,
        /// Micro-dollars per 1M completion tokens
        completion_micros: u64,
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Remove a persisted rate (pricing falls back to declared,
    /// then the frontier estimate)
    Unset {
        /// Stored rate key (`provider/model` or bare id)
        model: String,
        /// Base URL of the running Vibe Router server
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
}

#[derive(Args, Clone, Default)]
pub struct CommonArgs {
    /// Path to configuration file
    #[arg(short, long, default_value = DEFAULT_CONFIG, global = true)]
    pub config: PathBuf,

    /// Output raw unformatted JSON instead of human-readable text
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Args, Clone, Default)]
pub struct ServeArgs {
    /// Path to configuration file
    #[arg(short, long, default_value = DEFAULT_CONFIG)]
    pub config: PathBuf,

    /// Bind host address (overrides config)
    #[arg(long)]
    pub host: Option<String>,

    /// Bind port (overrides config)
    #[arg(short, long)]
    pub port: Option<u16>,

    /// Operating hardware profile: auto, vps, portable, workstation.
    /// Portable is RAM-first: run only one portable process per
    /// database file, and avoid direct CLI writes to that file
    /// while it runs — a changed file makes its snapshot flush
    /// refuse rather than overwrite the other write, so portable
    /// state stops persisting until it restarts and re-hydrates.
    #[arg(long)]
    pub profile: Option<String>,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Serve(args)) => cmd_serve(args),
        Some(Commands::Config { command }) => match command {
            ConfigCommands::Validate(args) => cmd_config_validate(args),
        },
        Some(Commands::Providers { command }) => match command {
            ProviderCommands::List(args) => cmd_providers_list(args),
            ProviderCommands::Keys { command } => match command {
                KeyCommands::Add {
                    provider_id,
                    api_key,
                    args,
                } => cmd_provider_keys_add(provider_id, api_key, args),
                KeyCommands::List { provider_id, args } => {
                    cmd_provider_keys_list(provider_id, args)
                }
            },
        },
        Some(Commands::Models { endpoint, args }) => cmd_models(endpoint, args),
        Some(Commands::Combos { endpoint, args }) => cmd_combos(endpoint, args),
        Some(Commands::Rates { command }) => match command {
            RateCommands::List { endpoint, args } => cmd_rates_list(endpoint, args),
            RateCommands::Set {
                model,
                prompt_micros,
                completion_micros,
                endpoint,
                args,
            } => cmd_rates_set(model, prompt_micros, completion_micros, endpoint, args),
            RateCommands::Unset {
                model,
                endpoint,
                args,
            } => cmd_rates_unset(model, endpoint, args),
        },
        Some(Commands::Status(args)) => cmd_status(args),
        Some(Commands::Costs(args)) => cmd_costs(args),
        Some(Commands::Alias { command }) => match command {
            AliasCommands::Set {
                alias,
                target,
                args,
            } => cmd_alias_set(alias, target, args),
            AliasCommands::List(args) => cmd_alias_list(args),
        },
        Some(Commands::Proxy { command }) => match command {
            ProxyCommands::Add { url, tag, id, args } => cmd_proxy_add(url, tag, id, args),
            ProxyCommands::List(args) => cmd_proxy_list(args),
            ProxyCommands::Remove { id, args } => cmd_proxy_remove(id, args),
        },
        Some(Commands::Relay { command }) => match command {
            RelayCommands::WorkerScript => cmd_relay_worker_script(),
        },
        Some(Commands::Env { command }) => match command {
            EnvCommands::ClaudeCode { endpoint, args } => cmd_env_claude_code(endpoint, args),
        },
        Some(Commands::Tui(args)) => cmd_tui(args),
        Some(Commands::Mcp(args)) => cmd_mcp(args),
        Some(Commands::Cache { command }) => match command {
            CacheCommands::Purge { endpoint, config } => cmd_cache_purge(endpoint, config),
            CacheCommands::Stats {
                endpoint,
                config,
                json,
            } => cmd_cache_stats(endpoint, config, json),
        },
        None => cmd_serve(cli.serve_opts),
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,vibe_router_server=info,vibe_router_routing=info")
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// The config loader takes `&str`; a non-UTF8 path must error here
/// rather than fall back to the default file and silently load a
/// different configuration than the operator named.
fn config_path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "config path {} is not valid UTF-8; rename it or pass a UTF-8 path",
            path.display()
        )
    })
}

fn load_config_or_default(path: &Path) -> Result<AppConfig> {
    if path.exists() {
        AppConfig::load(config_path_str(path)?)
            .with_context(|| format!("Failed to load config from {}", path.display()))
    } else {
        if path != Path::new(DEFAULT_CONFIG) {
            anyhow::bail!("Config file not found: {}", path.display());
        }
        // eprintln, not tracing: non-serve commands never init
        // tracing, so a tracing::warn here was invisible and the
        // command fabricated an empty-config answer silently.
        eprintln!(
            "warning: config file {} not found; using minimal empty configuration \
             (defaults: {}:{}, database {})",
            path.display(),
            vibe_router_config::ServerConfig::default().host,
            vibe_router_config::ServerConfig::default().port,
            vibe_router_config::StorageConfig::default().sqlite_path
        );
        Ok(AppConfig::minimal())
    }
}

/// A config loaded for a non-serve command, with the same
/// `{{PORTABLE_ROOT}}` expansion `serve` applies (previously only
/// serve expanded it, so every other command opened a literal
/// `{{PORTABLE_ROOT}}/...` path — a different, empty database).
struct CliConfig {
    cfg: AppConfig,
    config_existed: bool,
    hardware: vibe_router_core::HardwareProfile,
}

/// Expand `{{PORTABLE_ROOT}}` in a config-declared path. The detected
/// portable root wins; with none detected, the config file's own
/// directory is the root — a portable config travels beside its
/// data, and that is deterministic where the old silent `.` rebase
/// depended on the process working directory.
fn expand_config_path(
    hardware: &vibe_router_core::HardwareProfile,
    config_path: &Path,
    raw: &str,
) -> String {
    if hardware.portable_root.is_some() || !raw.contains("{{PORTABLE_ROOT}}") {
        return hardware.expand_path(raw);
    }
    let config_dir = config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| ".".to_string());
    vibe_router_core::expand_portable_path(raw, Some(&config_dir))
}

fn load_cli_config(path: &Path) -> Result<CliConfig> {
    let config_existed = path.exists();
    let mut cfg = load_config_or_default(path)?;
    let hardware = vibe_router_core::HardwareProfile::detect(None);
    cfg.storage.sqlite_path = expand_config_path(&hardware, path, &cfg.storage.sqlite_path);
    Ok(CliConfig {
        cfg,
        config_existed,
        hardware,
    })
}

/// True when storage is ephemeral: writes vanish with the process
/// and reads see a fresh empty store.
fn is_ephemeral_storage(sqlite_path: &str) -> bool {
    let path = sqlite_path.trim();
    path.is_empty() || path == ":memory:"
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DbAccess {
    Read,
    Write,
    /// A write that only makes sense against an existing
    /// database (remove, add-key-to-existing): like `Read` for
    /// existence (never creates the file), like `Write` for
    /// ephemeral refusal and the portable clobber warning.
    WriteExisting,
}

/// Guard a direct-database CLI/MCP access against fabrication:
/// * ephemeral storage (`""` / `:memory:`) refuses both reads
///   (a fresh empty store would report fabricated zeros) and
///   writes (they would vanish while printing success);
/// * a read never creates the database file — a missing DB is an
///   error naming the path, not an empty answer;
/// * with neither config nor database present, both reads and
///   writes refuse: there is nothing real to inspect or persist
///   to, and inventing a default database is how aliases/keys
///   ended up in a file no server ever opened;
/// * a write in portable RAM-first mode warns that a running
///   server holds state in RAM: its snapshot flush now refuses
///   to overwrite a file changed under it, so this direct write
///   blocks portable persistence until the server restarts and
///   re-hydrates (it is not merged into the running state).
fn ensure_direct_db(cli: &CliConfig, access: DbAccess, what: &str) -> Result<()> {
    let path = cli.cfg.storage.sqlite_path.trim();
    if is_ephemeral_storage(path) {
        anyhow::bail!(
            "storage.sqlite_path is {} (ephemeral): {what} would {} — \
             set a real sqlite_path in the config, or use the running server's API",
            if path.is_empty() {
                "empty"
            } else {
                "`:memory:`"
            },
            match access {
                DbAccess::Read => "report a fresh empty database",
                DbAccess::Write | DbAccess::WriteExisting => {
                    "vanish when this process exits"
                }
            }
        );
    }
    let db_exists = Path::new(path).exists();
    if !cli.config_existed && !db_exists {
        anyhow::bail!(
            "no config file and no database at {path}: refusing to {what} against \
             invented defaults — pass -c <config> or run `serve` first"
        );
    }
    if matches!(access, DbAccess::Read | DbAccess::WriteExisting) && !db_exists {
        anyhow::bail!(
            "database {path} does not exist: refusing to create it for a read \
             (an empty database would fabricate zero totals) — run `serve` first"
        );
    }
    if matches!(access, DbAccess::Write | DbAccess::WriteExisting)
        && cli.hardware.memory_first_storage
    {
        eprintln!(
            "warning: portable RAM-first mode: a running server holds {path} in RAM \
             and snapshots it periodically — this direct write will make its next \
             snapshot refuse (portable state then stops persisting until it \
             restarts and re-hydrates); prefer the server's admin API while it runs"
        );
    }
    Ok(())
}

/// Client endpoint for cache/env commands: the explicit flag wins,
/// otherwise the config's host/port (previously hardcoded
/// 127.0.0.1:20128, so a server on any other port was unreachable
/// without the flag the help implied was optional). Wildcard binds
/// map to loopback; IPv6 literals are bracketed.
fn resolve_endpoint(explicit: Option<String>, cfg: &AppConfig) -> String {
    if let Some(endpoint) = explicit {
        return endpoint.trim_end_matches('/').to_string();
    }
    let host = cfg.server.host.trim();
    let host = match host {
        "0.0.0.0" | "" => "127.0.0.1".to_string(),
        "::" => "[::1]".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    format!("http://{host}:{}", cfg.server.port)
}

/// Render the serve banner box sized to its widest line (the
/// Endpoint line used to overflow the fixed-width box whenever
/// the bound address was longer than the assumed one).
fn render_banner(lines: &[String]) -> String {
    let width = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    out.push_str(&format!("┌{}┐\n", "─".repeat(width + 2)));
    for (i, line) in lines.iter().enumerate() {
        if i == 1 {
            out.push_str(&format!("├{}┤\n", "─".repeat(width + 2)));
        }
        out.push_str(&format!("│ {line:<width$} │\n"));
    }
    out.push_str(&format!("└{}┘", "─".repeat(width + 2)));
    out
}

/// Delay before the next remote-catalog sync attempt: the full
/// interval after a success; after failures, a short backoff
/// (30s doubling, capped at the interval) so a mirror that was
/// not up yet at startup is retried soon instead of leaving the
/// registry nearly empty for a whole 900s interval.
fn catalog_sync_delay(interval_secs: u64, consecutive_failures: u32) -> std::time::Duration {
    if consecutive_failures == 0 {
        return std::time::Duration::from_secs(interval_secs);
    }
    let shift = (consecutive_failures - 1).min(5);
    std::time::Duration::from_secs((30u64 << shift).min(interval_secs.max(30)))
}

/// Change-detection hash for the persisted catalog snapshot
/// payload: re-saving an identical payload every sync interval
/// would churn the database (and portable-mode snapshots) for
/// nothing. Not a security hash — collision only risks a skipped
/// save, healed by the next changed payload.
fn catalog_payload_hash(payload: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    payload.hash(&mut hasher);
    hasher.finish()
}

/// Replay the persisted catalog snapshot before the first feed
/// fetch, so a restart serves the catalog it already had instead
/// of starting nearly empty while the feed mirror is down.
/// Returns the saved payload's hash (so an unchanged first sync
/// does not re-save it), or `None` when nothing replayed.
///
/// Only a snapshot saved from this exact feed URL replays:
/// repointing the feed must not resurrect the old feed's
/// providers, and its watermark must not reject the new feed —
/// on a URL mismatch the snapshot is ignored *and* the watermark
/// is not seeded. The payload's embedded URL must match too, an
/// over-cap payload is ignored whole (load-side cap, in storage
/// and again in the replay), and a far-future stored watermark
/// is clamped on seed so it cannot freeze sync. A corrupt
/// payload warns and starts empty; the first live sync
/// repopulates and re-saves.
async fn replay_catalog_snapshot(
    state: &AppState,
    url: &str,
    tracked: &mut vibe_router_providers::CatalogTracked,
) -> Option<u64> {
    match state.backend.get_catalog_snapshot().await {
        Ok(Some(snapshot)) if snapshot.url == url => {
            let before = state.registry.identity_fingerprint();
            match vibe_router_providers::apply_catalog_snapshot(
                &state.registry,
                tracked,
                &snapshot.payload,
                url,
            )
            .await
            {
                Ok(n) => {
                    // Seed the stale-feed guard with the stored
                    // watermark too: the replayed payload's own
                    // timestamp may be older than the newest feed
                    // applied before shutdown.
                    tracked.seed_feed_generated_at(snapshot.generated_at);
                    state.purge_cache_on_identity_change(&before);
                    state.refresh_declared_rates();
                    tracing::info!("remote catalog snapshot replayed: {n} providers");
                    Some(catalog_payload_hash(&snapshot.payload))
                }
                Err(e) => {
                    tracing::warn!("remote catalog snapshot replay failed, starting empty: {e}");
                    None
                }
            }
        }
        Ok(Some(snapshot)) => {
            // Redacted: a feed URL can carry credentials
            // (userinfo, ?api_key=...), and this log line is not
            // the place to echo them back.
            tracing::info!(
                "remote catalog snapshot ignored: saved from a different feed URL ({})",
                vibe_router_providers::redact_url_for_log(&snapshot.url)
            );
            None
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("remote catalog snapshot load failed: {e}");
            None
        }
    }
}

/// Persist the catalog snapshot for the next restart, only when
/// the payload changed since the last save/replay. A save failure
/// is warn-only: the live sync already succeeded, and the next
/// changed payload retries the save. An over-cap payload cannot
/// be saved, so any previously saved snapshot is deleted instead
/// of left in place: a restart replaying the stale row would
/// resurrect providers the live catalog has since delisted,
/// where starting from the first fetch is the documented
/// over-cap behaviour. The saved hash resets on a successful
/// delete so a later under-cap payload saves again even when it
/// equals the pre-delete payload. Nothing applied yet leaves
/// any saved snapshot alone.
async fn save_catalog_snapshot_if_changed(
    state: &AppState,
    url: &str,
    tracked: &vibe_router_providers::CatalogTracked,
    saved_payload_hash: &mut Option<u64>,
) {
    let payload = match tracked.snapshot_payload_checked(url) {
        vibe_router_providers::CatalogSnapshotPayload::Payload(payload) => payload,
        vibe_router_providers::CatalogSnapshotPayload::NothingApplied => return,
        vibe_router_providers::CatalogSnapshotPayload::OverCap => {
            match state.backend.delete_catalog_snapshot().await {
                Ok(()) => *saved_payload_hash = None,
                Err(e) => tracing::warn!("remote catalog snapshot delete failed: {e}"),
            }
            return;
        }
    };
    let hash = catalog_payload_hash(&payload);
    if *saved_payload_hash == Some(hash) {
        return;
    }
    let snapshot = vibe_router_storage::CatalogSnapshot {
        url: url.to_string(),
        generated_at: tracked.feed_generated_at(),
        saved_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        payload,
    };
    match state.backend.save_catalog_snapshot(&snapshot).await {
        Ok(()) => *saved_payload_hash = Some(hash),
        Err(e) => tracing::warn!("remote catalog snapshot save failed: {e}"),
    }
}

/// `--profile` is strict: a typo errors instead of silently falling
/// back to auto-detection.
fn parse_profile_override(raw: Option<&str>) -> Result<Option<vibe_router_core::RuntimeProfile>> {
    match raw {
        None => Ok(None),
        Some(p) => p
            .parse::<vibe_router_core::RuntimeProfile>()
            .map(Some)
            .map_err(|e| {
                anyhow::anyhow!(
                    "{e} (valid: auto, vps, portable, workstation; aliases: low-ram, disk-first, ram-first, usb, desktop, server)"
                )
            }),
    }
}

/// Identity of the config file at a moment: mtime, length, and
/// a content hash. Mtime alone misses edits that preserve the
/// timestamp (touch -r, some editors, coarse filesystem ticks,
/// a same-tick rewrite), so the watcher compares content.
#[derive(Clone, PartialEq, Eq, Debug)]
struct ConfigStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    hash: u64,
}

impl ConfigStamp {
    /// Stamp the file as it is now; `None` when it cannot be
    /// read (absent/unreadable is itself a state to compare).
    fn read(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Some(Self {
            modified,
            len: bytes.len() as u64,
            hash: hasher.finish(),
        })
    }
}

/// Hot-reload bookkeeping: which config stamp is live, and which
/// failed stamp has already been warned about.
///
/// The stamp is recorded only after a successful load+swap. The
/// old loop recorded the mtime *before* loading, so a parse
/// failure (an editor caught mid-write, a half-saved file) was
/// never retried. A failed stamp is retried on the next tick —
/// but warned about only once, so a persistently broken file
/// does not spam the log every poll.
struct ReloadWatcher {
    /// Stamp of the config currently live (or last successfully
    /// swapped in).
    loaded: Option<ConfigStamp>,
    /// Stamp whose load/swap failure was already logged.
    warned: Option<ConfigStamp>,
}

impl ReloadWatcher {
    fn new(loaded: Option<ConfigStamp>) -> Self {
        Self {
            loaded,
            warned: None,
        }
    }

    /// Attempt a reload whenever the file's stamp differs from
    /// the live one — including a retry of a stamp that failed
    /// before, and a same-mtime edit caught by the content hash.
    fn should_attempt(&self, stamp: &Option<ConfigStamp>) -> bool {
        stamp != &self.loaded
    }

    fn record_success(&mut self, stamp: Option<ConfigStamp>) {
        self.loaded = stamp;
        self.warned = None;
    }

    /// Record a failed attempt; returns true when the caller
    /// should log it (first failure for this stamp only).
    fn record_failure(&mut self, stamp: Option<ConfigStamp>) -> bool {
        if self.warned == stamp {
            return false;
        }
        self.warned = stamp;
        true
    }
}

fn cmd_serve(args: ServeArgs) -> Result<()> {
    init_tracing();
    // Stamp BEFORE the initial load: the watcher seeds from
    // this, so an edit landing between load and watcher spawn
    // is still seen (its stamp differs from the seed).
    let initial_config_stamp = ConfigStamp::read(&args.config);
    let mut cfg = load_config_or_default(&args.config)?;

    let profile_override = parse_profile_override(args.profile.as_deref())?;
    let hardware_profile = vibe_router_core::HardwareProfile::detect(profile_override);

    if hardware_profile.is_portable {
        vibe_router_core::setup_portable_temp(hardware_profile.portable_root.as_deref());
    }

    // Expand {{PORTABLE_ROOT}} in database and config paths
    cfg.storage.sqlite_path =
        expand_config_path(&hardware_profile, &args.config, &cfg.storage.sqlite_path);

    if let Some(h) = args.host {
        cfg.server.host = h;
    }
    if let Some(p) = args.port {
        cfg.server.port = p;
    }

    let bind_addr = cfg.bind_addr();
    let config_path = if args.config.exists() {
        Some(args.config.display().to_string())
    } else {
        None
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to build Tokio runtime")?;

    rt.block_on(async move {
        let state = Arc::new(
            AppState::build(&cfg, profile_override)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .with_config_path(config_path.clone()),
        );

        let (bound, server_handle) = vibe_router_server::serve(state.clone(), &bind_addr)
            .await
            .map_err(|e| anyhow::anyhow!("Server failed to bind to {bind_addr}: {e}"))?;

        {
            let title = "VIBE ROUTER v0.1.0";
            let mut lines = vec![
                format!("{title:^58}"),
                format!("Endpoint:  http://{bound}/v1"),
                format!("Claude:    http://{bound}/v1/messages"),
                format!("Dashboard: http://{bound}/"),
                if state.auth.lock().enabled() {
                    "Auth:      API Key required".to_string()
                } else {
                    "Auth:      Open (no API key required)".to_string()
                },
                format!(
                    "Profile:   {} (RAM: {}MB, Cores: {})",
                    state.hardware_profile.profile,
                    state.hardware_profile.total_ram_mb,
                    state.hardware_profile.cpu_cores
                ),
                format!("Providers: {}", state.registry.provider_ids().len()),
                format!(
                    "Storage:   {}",
                    if state.hardware_profile.memory_first_storage {
                        format!("{} (RAM-First, Zero-Wear)", cfg.storage.sqlite_path)
                    } else {
                        cfg.storage.sqlite_path.clone()
                    }
                ),
            ];
            // Center the title over the final box width.
            let width = lines.iter().map(|l| l.chars().count()).max().unwrap_or(58);
            lines[0] = format!("{title:^width$}");
            println!("{}", render_banner(&lines));
        }
        if state.registry.provider_ids().is_empty() {
            // Zero providers can only 404/503 every model: say so
            // up front and point at the zero-key demo and the
            // commented reference config instead of letting the
            // first request discover it.
            eprintln!(
                "warning: no providers configured — every model request will fail.\n\
                 Try the zero-key demo: examples/demo/demo.sh (mock upstreams, no API keys),\n\
                 or copy vibe-router.toml.example to vibe-router.toml and add a provider."
            );
        }
        println!("Press Ctrl+C to stop.");

        // RAM-first portable mode: periodically snapshot dirty in-memory state
        // back to disk so a crash loses at most one interval of writes, while
        // normal traffic never touches the flash.
        let portable = state.hardware_profile.memory_first_storage
            && !cfg.storage.sqlite_path.trim().is_empty()
            && cfg.storage.sqlite_path != ":memory:";
        if portable {
            let snap_state = state.clone();
            let snap_path = cfg.storage.sqlite_path.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    if snap_state.sqlite.is_dirty() {
                        if let Err(e) = snap_state.backend.sync_to_disk(&snap_path).await {
                            tracing::warn!("periodic portable snapshot failed: {e}");
                        }
                    }
                }
            });
        }

        // Hot reload: watch the config file's stamp (mtime +
        // content hash) and swap the router/auth/
        // registry on change. In-flight requests finish on their old snapshot;
        // health and storage are preserved. A parse/validation failure keeps
        // the previous config rather than breaking the running server.
        if let Some(path) = config_path.clone() {
            let reload_state = state.clone();
            tokio::spawn(async move {
                let mut watcher = ReloadWatcher::new(initial_config_stamp);
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    // Stamp before loading: if the file changes
                    // again during the load, the next tick's stamp
                    // differs from the recorded one and reloads.
                    let stamp = ConfigStamp::read(Path::new(&path));
                    if !watcher.should_attempt(&stamp) {
                        continue;
                    }
                    // The stamp is recorded only on success: a failed
                    // load/swap retries next tick (the file may have
                    // been caught mid-write), warning once per stamp.
                    match vibe_router_config::AppConfig::load(&path) {
                        Ok(mut fresh) => {
                            // Same {{PORTABLE_ROOT}} expansion the
                            // startup load got, so the reload compares
                            // (and swaps) the path the store was
                            // actually built with.
                            fresh.storage.sqlite_path = expand_config_path(
                                &reload_state.hardware_profile,
                                Path::new(&path),
                                &fresh.storage.sqlite_path,
                            );
                            match reload_state.swap_config(&fresh) {
                                Ok(_) => {
                                    watcher.record_success(stamp);
                                    tracing::info!("config hot-reloaded from {path}");
                                }
                                Err(e) => {
                                    if watcher.record_failure(stamp.clone()) {
                                        tracing::warn!("config reload rejected: {e}");
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            if watcher.record_failure(stamp.clone()) {
                                tracing::warn!("config reload parse failed: {e}");
                            }
                        }
                    }
                }
            });
        }

        // Proactive health maintenance: advance circuit-breaker state machines
        // (OPEN -> HALF_OPEN) on a timer so recovery does not depend on the next
        // request arriving, and surface circuit state in the logs.
        {
            let health_state = state.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    let _ = health_state.health.circuit_snapshots();
                    // Reap stale health entries/circuits (client-
                    // minted passthrough names) on the timer, so
                    // reaping does not depend on request traffic
                    // triggering the amortized sweep. Full scan of
                    // both maps every 15s; entries are small and
                    // the maps are config-plus-recent-names sized
                    // once pruning runs.
                    health_state.health.prune();
                }
            });
        }

        // Measured-stats feed: refresh trailing-window aggregates
        // into the registry every 60s so combo latency ordering
        // and auto-combo member ordering work without anyone
        // listing /v1/models or reading /v1/assignment (the reads
        // also feed, opportunistically). The refresh itself is a
        // no-op unless combo_latency_ordering or auto_combos is
        // enabled — checked per tick, so a config reload toggling
        // either switch takes effect without a restart — and a
        // storage error is non-fatal (previous stats stand until
        // they expire at 2h). First tick is immediate: ordering
        // should not wait a minute after startup for its feed.
        {
            let stats_state = state.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    stats_state.refresh_measured_stats().await;
                }
            });
        }

        // Vibe Local node discovery: an initial pass on startup, then a periodic
        // rescan alongside the health loop so LAN pocket workers that come online
        // (or thermal-pause and drop off) are reflected in the registry.
        if cfg.server.auto_discover_local {
            let disc_state = state.clone();
            tokio::spawn(async move {
                let mut tracked = std::collections::HashSet::new();
                // Purge the prompt cache only when discovery actually
                // changed routing identity (node appeared/vanished/
                // moved) — not on every 15s rescan.
                let before = disc_state.registry.identity_fingerprint();
                vibe_router_providers::discovery::scan_and_reconcile(
                    &disc_state.registry,
                    &mut tracked,
                )
                .await;
                disc_state.purge_cache_on_identity_change(&before);
                // Discovered declarations may state prices; pricing
                // must see them.
                disc_state.refresh_declared_rates();
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    let before = disc_state.registry.identity_fingerprint();
                    vibe_router_providers::discovery::scan_and_reconcile(
                        &disc_state.registry,
                        &mut tracked,
                    )
                    .await;
                    disc_state.purge_cache_on_identity_change(&before);
                    disc_state.refresh_declared_rates();
                }
            });
        }

        // Remote model catalog (Vibe_Radar): an initial non-fatal sync on
        // startup, then a periodic refresh that merges advertised models,
        // registers new public providers, and rebuilds the `daily-free` combo.
        if let Some(url) = cfg.server.remote_catalog_url.clone() {
            let cat_state = state.clone();
            let interval = cfg.server.remote_catalog_interval_secs.max(30);
            tokio::spawn(async move {
                // No redirects: a 3xx from the feed host must not
                // bounce the sync to an unvetted URL (sync error +
                // backoff instead).
                let client = vibe_router_providers::default_client();
                let mut tracked = vibe_router_providers::CatalogTracked::default();
                let mut consecutive_failures: u32 = 0;
                // Replay the persisted snapshot before the first
                // fetch, so a restart serves the catalog it already
                // had instead of starting nearly empty while the
                // feed mirror is down. Only a snapshot saved from
                // this exact feed URL replays: repointing the feed
                // must not resurrect the old feed's providers, and
                // its watermark must not reject the new feed.
                let mut saved_payload_hash =
                    replay_catalog_snapshot(&cat_state, &url, &mut tracked).await;
                loop {
                    // Purge the prompt cache only when the sync
                    // changed routing identity — not on every tick.
                    let before = cat_state.registry.identity_fingerprint();
                    match vibe_router_providers::catalog::sync_remote_catalog(
                        &client,
                        &cat_state.registry,
                        &url,
                        &mut tracked,
                    )
                    .await
                    {
                        Ok(n) => {
                            cat_state.purge_cache_on_identity_change(&before);
                            // Catalog declarations may state prices;
                            // pricing must see them.
                            cat_state.refresh_declared_rates();
                            save_catalog_snapshot_if_changed(
                                &cat_state,
                                &url,
                                &tracked,
                                &mut saved_payload_hash,
                            )
                            .await;
                            if consecutive_failures > 0 {
                                tracing::info!(
                                    "remote catalog synced after {consecutive_failures} failed attempt(s): {n} providers"
                                );
                            } else {
                                tracing::debug!("remote catalog synced: {n} providers");
                            }
                            consecutive_failures = 0;
                        }
                        Err(e) => {
                            consecutive_failures += 1;
                            // Retry soon (30s backoff) instead of
                            // waiting the full interval: a mirror
                            // that was not up at startup used to
                            // leave the registry nearly empty for
                            // 900s (live incident).
                            tracing::warn!(
                                "remote catalog sync failed (attempt {consecutive_failures}, retrying in {:?}): {e}",
                                catalog_sync_delay(interval, consecutive_failures)
                            );
                        }
                    }
                    tokio::time::sleep(catalog_sync_delay(interval, consecutive_failures)).await;
                }
            });
        }

        // Wait for SIGINT (Ctrl-C) or SIGTERM, then drain and flush. The
        // server task is awaited with a bounded drain instead of the old
        // detached spawn + fixed 500 ms sleep: the sleep neither waited
        // for in-flight requests nor flushed anything, so a shutdown
        // could lose queued usage rows.
        shutdown_signal().await;
        tracing::info!("Shutdown signal received, draining in-flight requests...");
        match tokio::time::timeout(std::time::Duration::from_secs(10), server_handle).await {
            Ok(Ok(())) => tracing::info!("server drained cleanly"),
            Ok(Err(e)) => tracing::warn!("server task ended with error: {e}"),
            Err(_) => tracing::warn!("server drain timed out after 10s; exiting anyway"),
        }

        if portable {
            tracing::info!("Syncing in-memory SQLite state to disk...");
            if let Err(e) = state.backend.sync_to_disk(&cfg.storage.sqlite_path).await {
                tracing::warn!("Failed to flush final snapshot to disk: {e}");
            }
        }
        // Flush queued usage rows unconditionally, not only in portable
        // mode: the writer queue can hold rows on a disk-backed store too.
        // A flush error means accepted rows were dropped: say so
        // loudly at shutdown instead of exiting as if all landed.
        if let Err(e) = state.sqlite.flush().await {
            tracing::warn!("Failed to flush queued usage rows at shutdown: {e}");
        }

        Ok::<(), anyhow::Error>(())
    })
}

/// Resolve when the process is asked to stop: Ctrl-C on every platform, plus
/// SIGTERM on Unix so container/service managers trigger the same clean flush.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    ctrl_c.await;
                    return;
                }
            };
        tokio::select! {
            _ = ctrl_c => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c.await;
    }
}

/// Every environment-secret reference in the config, as
/// `(where, var_name)`: `server.api_key_env` / `admin_key_env`
/// name lists, and `env:NAME` values in provider secrets and
/// header values. Values are never read into output — only
/// presence is checked.
fn env_secret_refs(cfg: &AppConfig) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    for name in &cfg.server.api_key_env {
        refs.push(("server.api_key_env".to_string(), name.clone()));
    }
    for name in &cfg.server.admin_key_env {
        refs.push(("server.admin_key_env".to_string(), name.clone()));
    }
    let mut push_ref = |where_: String, value: &str| {
        if let Some(name) = value.trim().strip_prefix("env:") {
            refs.push((where_, name.trim().to_string()));
        }
    };
    for p in &cfg.providers {
        push_ref(format!("provider `{}` auth.secret", p.id), &p.auth.secret);
        for v in &p.auth.secrets {
            push_ref(format!("provider `{}` auth.secrets", p.id), v);
        }
        for v in &p.auth.api_keys {
            push_ref(format!("provider `{}` auth.api_keys", p.id), v);
        }
        for v in &p.api_keys {
            push_ref(format!("provider `{}` api_keys", p.id), v);
        }
        for (name, value) in &p.headers {
            push_ref(format!("provider `{}` header `{name}`", p.id), value);
        }
    }
    refs
}

/// Resolve every env-secret reference against `env_lookup`:
/// the help text always claimed `config validate` resolves
/// environment secrets, but it never looked — a missing
/// `api_key_env` variable passed validation and failed serve.
/// Returns how many references resolved.
fn validate_env_secrets(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<usize> {
    let refs = env_secret_refs(cfg);
    let mut problems = Vec::new();
    for (where_, name) in &refs {
        if !is_valid_env_name(name) {
            problems.push(format!(
                "{where_} names invalid environment variable `{name}`"
            ));
        } else {
            match env_lookup(name) {
                Some(v) if !v.trim().is_empty() => {}
                Some(_) => {
                    problems.push(format!("{where_} names `{name}`, which is set but empty"))
                }
                None => problems.push(format!(
                    "{where_} names `{name}`, which is not set in the environment"
                )),
            }
        }
    }
    if problems.is_empty() {
        Ok(refs.len())
    } else {
        anyhow::bail!(
            "unresolved environment secrets:\n  - {}",
            problems.join("\n  - ")
        )
    }
}

fn cmd_config_validate(args: CommonArgs) -> Result<()> {
    let mut cfg = AppConfig::load(config_path_str(&args.config)?)
        .with_context(|| format!("Configuration invalid in {}", args.config.display()))?;
    // Same {{PORTABLE_ROOT}} expansion serve applies, so the
    // reported storage path is the one that will be opened.
    let hardware = vibe_router_core::HardwareProfile::detect(None);
    cfg.storage.sqlite_path = expand_config_path(&hardware, &args.config, &cfg.storage.sqlite_path);
    let resolved = validate_env_secrets(&cfg, |name| std::env::var(name).ok())
        .with_context(|| format!("Configuration invalid in {}", args.config.display()))?;

    println!("✓ Configuration is valid ({})", args.config.display());
    println!("  Providers configured: {}", cfg.providers.len());
    for p in &cfg.providers {
        println!("    - {:<16} ({} declared models)", p.id, p.models.len());
    }
    println!("  Combos configured:    {}", cfg.combos.len());
    for c in &cfg.combos {
        println!("    - {:<16} [{}]", c.name, c.models.join(" -> "));
    }
    println!("  Error rules:          {}", cfg.router.error_rules.len());
    println!("  Storage SQLite:       {}", cfg.storage.sqlite_path);
    println!("  Env secrets resolved: {resolved}");
    Ok(())
}

fn cmd_providers_list(args: CommonArgs) -> Result<()> {
    let cfg = load_cli_config(&args.config)?.cfg;
    if args.json {
        let json_list: Vec<serde_json::Value> = cfg
            .providers
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "display_name": p.display_name,
                    "base_url": vibe_router_providers::redact_proxy_url(&p.base_url),
                    "passthrough": p.passthrough,
                    "models": p.models.iter().map(|m| &m.id).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_list)?);
        return Ok(());
    }

    if cfg.providers.is_empty() {
        println!("No providers configured in {}", args.config.display());
        return Ok(());
    }
    println!(
        "{:<18} {:<10} {:<36} MODELS",
        "PROVIDER", "AUTH", "BASE URL"
    );
    println!("{}", "-".repeat(78));
    for p in &cfg.providers {
        let auth_str = match &p.auth.scheme {
            vibe_router_config::AuthScheme::Bearer => "bearer",
            vibe_router_config::AuthScheme::Custom { header_name } => header_name.as_str(),
        };
        let models_str = if p.models.is_empty() {
            if p.passthrough {
                "(all / passthrough)".to_string()
            } else {
                "(none declared)".to_string()
            }
        } else {
            p.models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let redacted = vibe_router_providers::redact_proxy_url(&p.base_url);
        let base = if redacted.len() > 34 {
            format!("{}...", redacted.chars().take(31).collect::<String>())
        } else {
            redacted
        };
        println!("{:<18} {:<10} {:<36} {}", p.id, auth_str, base, models_str);
    }
    Ok(())
}

/// Write to stdout, treating a closed pipe (`| head`) as a clean
/// exit instead of the `println!` panic on EPIPE.
fn emit(text: &str) -> Result<()> {
    emit_closed(text).map(|_| ())
}

/// Like [`emit`], but reports whether stdout is a closed pipe
/// so looping callers (TUI refresh) exit instead of spinning
/// forever writing into the void.
fn emit_closed(text: &str) -> Result<bool> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match lock.write_all(text.as_bytes()).and_then(|()| lock.flush()) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// Truncate to `width` chars with an ellipsis marker.
fn truncate_chars(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(width - 1).collect();
    out.push('…');
    out
}

/// HTTP client for admin/live CLI calls: bounded timeout (the
/// cache commands used to hang forever on a wedged endpoint),
/// no redirects, and no env proxy — the admin key must not be
/// offered to a proxy for what is usually a loopback server.
fn admin_client(timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .connect_timeout(std::time::Duration::from_secs(timeout_secs))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("reqwest client")
}

fn admin_req(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    admin_key: &Option<String>,
) -> reqwest::RequestBuilder {
    let mut req = client.request(method, url).header("X-Vibe-Admin", "1");
    if let Some(key) = admin_key {
        req = req.bearer_auth(key);
    }
    req
}

/// Detail from an admin error envelope, for CLI error messages.
fn admin_error_detail(body: &serde_json::Value) -> String {
    body.get("error")
        .and_then(|e| e.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(|d| format!(": {d}"))
        .unwrap_or_default()
}

/// Outcome of a live-server fetch for `models`/`combos`.
enum LiveFetch {
    Live(serde_json::Value),
    /// Server unreachable in a way that permits the labelled
    /// config-only fallback; carries the reason for the warning.
    Fallback(String),
}

/// True for connection-refused anywhere in the error chain
/// (reqwest wraps the io error; `is_connect` alone also covers
/// DNS failures, which must not silently fall back).
fn is_connection_refused(err: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::ConnectionRefused {
                return true;
            }
        }
        source = e.source();
    }
    false
}

/// Fetch `path` from the live server (~2s bound). Fallback policy:
/// connection-refused/timeout always falls back (labelled by the
/// caller); a non-2xx or unparseable answer falls back only when
/// the endpoint was implicit — an explicit `--endpoint` that
/// answers 401/500 is an error, not a silent config view.
async fn fetch_live(
    endpoint: &str,
    admin_key: &Option<String>,
    path: &str,
    explicit: bool,
) -> Result<LiveFetch> {
    let url = format!("{endpoint}{path}");
    let resp = match admin_req(&admin_client(2), reqwest::Method::GET, &url, admin_key)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) if e.is_timeout() || is_connection_refused(&e) => {
            return Ok(LiveFetch::Fallback(format!(
                "cannot reach {endpoint} ({})",
                if e.is_timeout() {
                    "timed out after 2s"
                } else {
                    "connection refused"
                }
            )));
        }
        Err(e) => {
            return Err(
                anyhow::Error::new(e).context(format!("cannot reach Vibe Router at {endpoint}"))
            );
        }
    };
    let status = resp.status();
    let body: serde_json::Value = match resp.json().await {
        Ok(body) => body,
        Err(e) => {
            if explicit {
                return Err(anyhow::anyhow!(
                    "server at {endpoint} returned {status} with an unparseable body: {e}"
                ));
            }
            return Ok(LiveFetch::Fallback(format!(
                "server at {endpoint} returned {status} with an unparseable body"
            )));
        }
    };
    if !status.is_success() {
        let detail = admin_error_detail(&body);
        if explicit {
            anyhow::bail!("server at {endpoint} returned {status}{detail}");
        }
        return Ok(LiveFetch::Fallback(format!(
            "server at {endpoint} returned {status}{detail}"
        )));
    }
    Ok(LiveFetch::Live(body))
}

/// Config-only model entries shaped like `GET /v1/models` rows,
/// so one renderer serves live and fallback. RPM state and
/// persisted prices are live-only: null here, never invented.
fn config_model_entries(cfg: &AppConfig) -> Vec<serde_json::Value> {
    use vibe_router_core::ModelRegistry;
    let registry = vibe_router_providers::Registry::from_config(cfg);
    registry
        .list()
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "owned_by": m.owned_by,
                "name": m.name,
                "context_length": m.context_length,
                "max_output": m.max_output,
                "supports_tools": m.supports_tools,
                "supports_vision": m.supports_vision,
                "free": m.free,
                "price_micros": m.price_micros.map(|p| serde_json::json!({
                    "prompt": p.prompt,
                    "completion": p.completion,
                })),
                "tier": m.tier.map(|t| t.as_str()),
                "quality_score": m.quality_score_milli.map(|s| f64::from(s) / 1000.0),
                "quality_source": m.quality_source,
                "rpm_used": null,
                "rpm_limit": null,
                "models": m.models,
            })
        })
        .collect()
}

/// Config-only combo entries shaped like `GET /api/combos` rows:
/// file combos plus generated auto-combos (the old `combos`
/// command hid auto-combos that `models` showed). Nothing is
/// runtime here, so nothing is shadowed.
fn config_combo_entries(cfg: &AppConfig) -> Vec<serde_json::Value> {
    use vibe_router_core::ModelRegistry;
    let registry = vibe_router_providers::Registry::from_config(cfg);
    let auto: std::collections::HashSet<String> = registry.auto_combo_names().into_iter().collect();
    registry
        .list()
        .iter()
        .filter(|m| m.owned_by == "combo")
        .filter_map(|m| registry.combo(&m.id))
        .map(|c| {
            let is_auto = auto.contains(&c.name) && !registry.is_file_combo(&c.name);
            serde_json::json!({
                "name": c.name,
                "description": c.description,
                "models": c.models,
                "from_file": !is_auto,
                "auto": is_auto,
                "origin": if is_auto { "auto" } else { "file" },
                "shadowed_file": false,
            })
        })
        .collect()
}

fn render_models_table(entries: &[serde_json::Value]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<38} {:<14} {:<22} {:<6} {:<12} {}\n",
        "MODEL ID", "OWNER", "PRICE µ$/1M p/c", "FREE", "RPM used/lim", "TIER"
    ));
    out.push_str(&format!("{}\n", "-".repeat(104)));
    if entries.is_empty() {
        out.push_str("(none)\n");
        return out;
    }
    for m in entries {
        let id = m["id"].as_str().unwrap_or("?");
        let owner = m["owned_by"].as_str().unwrap_or("?");
        let price = match (
            m["price_micros"]["prompt"].as_u64(),
            m["price_micros"]["completion"].as_u64(),
        ) {
            (Some(p), Some(c)) => format!("{p}/{c}"),
            _ => "—".to_string(),
        };
        let free = match m["free"].as_bool() {
            Some(true) => "yes",
            Some(false) => "no",
            None => "—",
        };
        let rpm = match (m["rpm_used"].as_u64(), m["rpm_limit"].as_u64()) {
            (Some(u), Some(l)) => format!("{u}/{l}"),
            (Some(u), None) => format!("{u}/—"),
            _ => "—".to_string(),
        };
        let tier = m["tier"].as_str().unwrap_or("—");
        out.push_str(&format!(
            "{:<38} {:<14} {:<22} {:<6} {:<12} {}\n",
            truncate_chars(id, 38),
            truncate_chars(owner, 14),
            price,
            free,
            rpm,
            tier
        ));
    }
    out
}

fn render_combos_table(entries: &[serde_json::Value]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<24} {:<9} {:<6} {:<10} {}\n",
        "COMBO", "ORIGIN", "AUTO", "SHADOWED", "CHAIN"
    ));
    out.push_str(&format!("{}\n", "-".repeat(104)));
    if entries.is_empty() {
        out.push_str("(none)\n");
        return out;
    }
    for c in entries {
        let name = c["name"].as_str().unwrap_or("?");
        let origin = c["origin"].as_str().unwrap_or("?");
        let auto = if c["auto"].as_bool() == Some(true) {
            "yes"
        } else {
            "no"
        };
        let shadowed = if c["shadowed_file"].as_bool() == Some(true) {
            "file"
        } else {
            "—"
        };
        let chain = c["models"]
            .as_array()
            .map(|ms| {
                ms.iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" -> ")
            })
            .unwrap_or_default();
        let desc = c["description"]
            .as_str()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{:<24} {:<9} {:<6} {:<10} {}{}\n",
            truncate_chars(name, 24),
            origin,
            auto,
            shadowed,
            chain,
            desc
        ));
    }
    out
}

/// Shared live-first flow for `models`/`combos`: render the live
/// payload, or the labelled config-only fallback. `extract` pulls
/// the entry array out of the live body (`None` = wrong shape,
/// handled like a bad answer: explicit endpoint errors, implicit
/// falls back).
fn cmd_live_or_config(
    endpoint_flag: Option<String>,
    args: &CommonArgs,
    path: &str,
    noun: &str,
    extract: fn(&serde_json::Value) -> Option<Vec<serde_json::Value>>,
    config_entries: fn(&AppConfig) -> Vec<serde_json::Value>,
    render: fn(&[serde_json::Value]) -> String,
) -> Result<String> {
    let cfg = load_cli_config(&args.config)?.cfg;
    let (endpoint, admin_key, explicit) = admin_command_target(endpoint_flag, &cfg);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    let fetched = rt.block_on(fetch_live(&endpoint, &admin_key, path, explicit))?;
    let (source, entries) = match fetched {
        LiveFetch::Live(body) => match extract(&body) {
            Some(entries) => ("live", entries),
            None if explicit => {
                anyhow::bail!(
                    "server at {endpoint} returned an unexpected {path} shape; \
                     is it a Vibe Router server?"
                );
            }
            None => {
                eprintln!(
                    "warning: server at {endpoint} returned an unexpected {path} shape; \
                     showing config-only {noun} (runtime/catalog entries and aliases \
                     are not included)"
                );
                ("config", config_entries(&cfg))
            }
        },
        LiveFetch::Fallback(reason) => {
            eprintln!(
                "warning: {reason}; showing config-only {noun} \
                 (runtime/catalog entries and aliases are not included)"
            );
            ("config", config_entries(&cfg))
        }
    };
    if args.json {
        let wrapped = serde_json::json!({
            "source": source,
            "endpoint": endpoint,
            noun: entries,
        });
        return Ok(format!("{}\n", serde_json::to_string_pretty(&wrapped)?));
    }
    let header = if source == "live" {
        format!("{} (live from {endpoint}):\n", capitalize(noun))
    } else {
        format!(
            "{} (config-only; live server not used):\n",
            capitalize(noun)
        )
    };
    Ok(format!("{header}{}", render(&entries)))
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn cmd_models(endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    emit(&cmd_live_or_config(
        endpoint,
        &args,
        "/v1/models",
        "models",
        |body| body["data"].as_array().cloned(),
        config_model_entries,
        render_models_table,
    )?)
}

fn cmd_combos(endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    emit(&cmd_live_or_config(
        endpoint,
        &args,
        "/api/combos",
        "combos",
        |body| body.as_array().cloned(),
        config_combo_entries,
        render_combos_table,
    )?)
}

/// Percent-encode one URL path segment (rate keys contain `/`,
/// which stays a path separator for the wildcard route; each
/// segment is encoded on its own).
fn encode_path_segment(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn encode_model_path(model: &str) -> String {
    model
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// One admin-API call for the `rates` commands: no config
/// fallback (rates live on the server), non-2xx is an error
/// carrying the server's detail.
fn rates_admin_call(
    endpoint_flag: Option<String>,
    args: &CommonArgs,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<(String, u16, serde_json::Value)> {
    let cfg = load_cli_config(&args.config)?.cfg;
    let (endpoint, admin_key, _explicit) = admin_command_target(endpoint_flag, &cfg);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{endpoint}{path}");
        let mut req = admin_req(&admin_client(5), method, &url, &admin_key);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("cannot reach Vibe Router at {endpoint}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let parsed: serde_json::Value =
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            anyhow::bail!(
                "server at {endpoint} returned {status}{}",
                admin_error_detail(&parsed)
            );
        }
        Ok((endpoint, status.as_u16(), parsed))
    })
}

fn render_rates_table(entries: &[serde_json::Value]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<38} {:<20} {}\n",
        "MODEL", "SOURCE", "EFFECTIVE µ$/1M p/c"
    ));
    out.push_str(&format!("{}\n", "-".repeat(84)));
    if entries.is_empty() {
        out.push_str("(none — no concrete models registered)\n");
        return out;
    }
    for r in entries {
        let id = r["id"].as_str().unwrap_or("?");
        // Frontier figures are estimates that gate the daily
        // budget, not stated prices: flag them every time.
        let source = match r["source"].as_str().unwrap_or("?") {
            "frontier" => "~frontier-estimate",
            other => other,
        };
        let effective = match (
            r["effective"]["prompt_micros"].as_u64(),
            r["effective"]["completion_micros"].as_u64(),
        ) {
            (Some(p), Some(c)) => format!("{p}/{c}"),
            _ => "— (unpriced)".to_string(),
        };
        out.push_str(&format!(
            "{:<38} {:<20} {}\n",
            truncate_chars(id, 38),
            source,
            effective
        ));
    }
    out
}

fn cmd_rates_list(endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    let (endpoint, _status, body) =
        rates_admin_call(endpoint, &args, reqwest::Method::GET, "/api/rates", None)?;
    if args.json {
        return emit(&format!("{}\n", serde_json::to_string_pretty(&body)?));
    }
    let entries = body["rates"].as_array().cloned().unwrap_or_default();
    emit(&format!(
        "Rates (live from {endpoint}; ~frontier-estimate = embedded estimate, not a stated price):\n{}",
        render_rates_table(&entries)
    ))
}

fn cmd_rates_set(
    model: String,
    prompt_micros: u64,
    completion_micros: u64,
    endpoint: Option<String>,
    args: CommonArgs,
) -> Result<()> {
    // Client-side ceiling, before any network call: the same
    // bound the API and storage enforce, so an absurd rate fails
    // here with the reason instead of pricing usage at a cost
    // that wraps the budget gate off.
    vibe_router_storage::Rates {
        prompt_micros,
        completion_micros,
    }
    .validate()
    .map_err(|e| anyhow::anyhow!(e))?;
    let (_endpoint, _status, body) = rates_admin_call(
        endpoint,
        &args,
        reqwest::Method::POST,
        "/api/rates",
        Some(serde_json::json!({
            "model": model,
            "prompt_micros": prompt_micros,
            "completion_micros": completion_micros,
        })),
    )?;
    if args.json {
        return emit(&format!("{}\n", serde_json::to_string_pretty(&body)?));
    }
    emit(&format!(
        "✓ Persisted rate for `{model}`: {prompt_micros}/{completion_micros} µ$/1M prompt/completion{}\n",
        if prompt_micros == 0 && completion_micros == 0 {
            " (explicitly free)"
        } else {
            ""
        }
    ))
}

fn cmd_rates_unset(model: String, endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    let path = format!("/api/rates/{}", encode_model_path(&model));
    rates_admin_call(endpoint, &args, reqwest::Method::DELETE, &path, None)?;
    if args.json {
        return emit(&format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::json!({"model": model, "deleted": true}))?
        ));
    }
    emit(&format!(
        "✓ Removed persisted rate for `{model}` (falls back to declared, then ~frontier-estimate)\n"
    ))
}

fn cmd_status(args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Read, "read status")?;
    let cfg = cli.cfg;
    // Truly read-only: status must never create the file, run
    // migrations/DDL, prune, or spawn the writer thread against
    // a database it only inspects (a missing DB already refused
    // above; an old/newer schema is a named error here, not
    // fabricated zeros).
    let store = vibe_router_storage::open_readonly(&cfg.storage.sqlite_path)?;
    let totals = store.totals()?;
    if args.json {
        let json_status = serde_json::json!({
            "database": cfg.storage.sqlite_path,
            "requests": totals.requests,
            "succeeded": totals.succeeded,
            "failed": totals.failed,
            "prompt_tokens": totals.prompt_tokens,
            "completion_tokens": totals.completion_tokens,
            "estimated_usage_rows": totals.estimated_usage_rows,
        });
        println!("{}", serde_json::to_string_pretty(&json_status)?);
        return Ok(());
    }

    println!("Database:          {}", cfg.storage.sqlite_path);
    println!("Requests total:    {}", totals.requests);
    println!("  Succeeded (2xx): {}", totals.succeeded);
    println!("  Failed (4xx/5xx):{}", totals.failed);
    println!(
        "Tokens:            {} prompt / {} completion",
        totals.prompt_tokens, totals.completion_tokens
    );
    if totals.estimated_usage_rows > 0 {
        println!("  (estimated rows: {})", totals.estimated_usage_rows);
    }
    Ok(())
}

/// Mask a key for display: keep a short prefix and suffix only.
fn mask_key(key: &str) -> String {
    if let Some(rest) = key.strip_prefix("env:") {
        return format!("env:{rest}");
    }
    if let Some(rest) = key.strip_prefix("file:") {
        return format!("file:{rest}");
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// The key pool that actually serves for a provider id, under
/// registry precedence: a file-declared provider wins over a runtime
/// registration of the same id. Returns the keys, their source, and
/// whether a shadowed runtime registration also exists.
fn serving_keys(
    file: Option<&vibe_router_config::ProviderConfig>,
    runtime: Option<&vibe_router_storage::RuntimeProvider>,
) -> Option<(Vec<String>, &'static str, bool)> {
    if let Some(fp) = file {
        let mut keys = fp.api_keys.clone();
        if !fp.auth.secret.trim().is_empty() {
            keys.push(fp.auth.secret.clone());
        }
        keys.extend(fp.auth.secrets.clone());
        keys.extend(fp.auth.api_keys.clone());
        return Some((keys, "config file", runtime.is_some()));
    }
    let rp = runtime?;
    let mut keys = rp.api_keys.clone();
    if let Some(secret) = &rp.auth_secret {
        if !secret.trim().is_empty() {
            keys.push(secret.clone());
        }
    }
    Some((keys, "runtime store", false))
}

fn cmd_provider_keys_add(provider_id: String, api_key: String, args: CommonArgs) -> Result<()> {
    if api_key.trim().is_empty() {
        anyhow::bail!("api_key cannot be empty");
    }
    let cli = load_cli_config(&args.config)?;
    let cfg = &cli.cfg;
    // A file-declared provider wins over any runtime registration of
    // the same id (registry precedence, and `POST /api/providers`
    // rejects the shadow for the same reason). Seeding a runtime
    // copy here would persist a key that never serves — and copy
    // the file provider's `env:`/`file:` secret references into the
    // database — behind a success message. Refuse, like the API.
    if cfg.providers.iter().any(|p| p.id == provider_id) {
        anyhow::bail!(
            "provider `{provider_id}` is declared in the config file and cannot be \
             overridden at runtime; add the key to its `api_keys` in vibe-router.toml \
             (a runtime copy would be shadowed by the file provider and never serve)"
        );
    }
    ensure_direct_db(&cli, DbAccess::WriteExisting, "add a provider key")?;
    let cfg = cli.cfg;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;

    rt.block_on(async {
        let store = vibe_router_storage::open(&cfg.storage.sqlite_path)?;

        let mut rp = store
            .list_providers()?
            .into_iter()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no provider `{provider_id}` in the runtime store; \
                     add it first via `POST /api/providers`, or declare it in vibe-router.toml"
                )
            })?;
        if !rp.api_keys.contains(&api_key) {
            rp.api_keys.push(api_key.clone());
        }
        // If the single-secret field held the only key, fold it into the pool
        // so nothing is silently dropped when the pool takes over.
        if let Some(secret) = rp.auth_secret.take() {
            if !secret.trim().is_empty() && !rp.api_keys.contains(&secret) {
                rp.api_keys.push(secret);
            }
        }
        store.upsert_provider(&rp)?;

        println!(
            "✓ Added key {} to provider `{}` ({} keys total)",
            mask_key(&api_key),
            provider_id,
            rp.api_keys.len()
        );
        println!(
            "  Persisted to {}. Restart the server to apply.",
            cfg.storage.sqlite_path
        );
        Ok(())
    })
}

fn cmd_provider_keys_list(provider_id: String, args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    // A file-declared provider's keys come from the config; the
    // database only adds the shadowed-runtime note. Opening it
    // unconditionally created the DB file on a pure read and
    // fabricated an empty runtime store for ephemeral paths.
    let db_readable = ensure_direct_db(&cli, DbAccess::Read, "list provider keys").is_ok();
    if !db_readable && !cli.cfg.providers.iter().any(|p| p.id == provider_id) {
        ensure_direct_db(&cli, DbAccess::Read, "list provider keys")?;
    }
    if !db_readable {
        eprintln!(
            "warning: database {} not readable; showing config-file keys only",
            cli.cfg.storage.sqlite_path
        );
    }
    let cfg = cli.cfg;
    let file = cfg.providers.iter().find(|p| p.id == provider_id);
    // Truly read-only: listing keys must never create the file,
    // migrate, prune, or spawn the writer thread. When the
    // serving keys come from the config file, an unreadable
    // database (missing raced away, old/newer schema) only
    // costs the shadowed-runtime note — warn and show the
    // config keys, exactly like the missing-DB path above.
    // Without a file provider the database error is the answer:
    // never a fabricated "no provider found".
    let runtime = if db_readable {
        match vibe_router_storage::open_readonly(&cfg.storage.sqlite_path)
            .and_then(|store| store.list_providers())
        {
            Ok(providers) => providers.into_iter().find(|p| p.id == provider_id),
            Err(e) if file.is_some() => {
                eprintln!(
                    "warning: database {} not readable ({e}); showing config-file keys only",
                    cfg.storage.sqlite_path
                );
                None
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        None
    };
    let Some((keys, source, shadowed_runtime)) = serving_keys(file, runtime.as_ref()) else {
        anyhow::bail!("no provider `{provider_id}` found");
    };

    if args.json {
        let masked: Vec<String> = keys.iter().map(|k| mask_key(k)).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "provider": provider_id,
                "count": keys.len(),
                "keys": masked,
                "source": source,
                "shadowed_runtime": shadowed_runtime,
            }))?
        );
        return Ok(());
    }

    if keys.is_empty() {
        println!("Provider `{provider_id}` has no keys configured ({source}).");
    } else {
        println!(
            "Provider `{provider_id}` — {} key(s) serving from {source}:",
            keys.len()
        );
        for k in &keys {
            println!("  - {}", mask_key(k));
        }
    }
    if shadowed_runtime {
        println!(
            "  note: a runtime registration of `{provider_id}` also exists but is \
             shadowed by the config file and does not serve; delete it via \
             DELETE /api/providers/{provider_id} or remove the file provider."
        );
    }
    Ok(())
}

/// The cache is per-process, so the CLI reaches the *running* server's cache
/// over its admin API rather than opening a second, empty one.
/// Resolve a configured admin key (literal first, then env reference) so CLI
/// commands can authenticate against the protected `/api` surface. The value
/// is used internally and never printed.
/// Admin-key precedence for CLI admin calls: distinct admin keys
/// first (`admin_keys`, then `admin_key_env`), then the inference
/// fallback the server itself uses (`api_keys`, `api_key_env`).
/// `env_lookup` is injected so tests never mutate process env.
fn admin_key_from_config(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let literal = |keys: &[String]| {
        keys.iter()
            .find(|k| !k.trim().is_empty())
            .map(|k| k.trim().to_string())
    };
    let from_env = |names: &[String]| {
        names.iter().find_map(|name| {
            env_lookup(name).and_then(|v| {
                let v = v.trim().to_string();
                (!v.is_empty()).then_some(v)
            })
        })
    };
    literal(&cfg.server.admin_keys)
        .or_else(|| from_env(&cfg.server.admin_key_env))
        .or_else(|| literal(&cfg.server.api_keys))
        .or_else(|| from_env(&cfg.server.api_key_env))
}

fn configured_admin_key(cfg: &AppConfig) -> Option<String> {
    admin_key_from_config(cfg, |name| std::env::var(name).ok())
}

/// Resolve an admin/live command's target from the loaded
/// config: explicit `--endpoint` wins, else the config's
/// host/port. Returns `(endpoint, admin_key, explicit)` — the
/// explicit flag drives the models/combos fallback policy (an
/// explicitly named server that answers 401/500 is an error).
fn admin_command_target(
    endpoint: Option<String>,
    cfg: &AppConfig,
) -> (String, Option<String>, bool) {
    let explicit = endpoint.is_some();
    (
        resolve_endpoint(endpoint, cfg),
        configured_admin_key(cfg),
        explicit,
    )
}

fn cmd_cache_purge(endpoint: Option<String>, config: PathBuf) -> Result<()> {
    let cfg = load_cli_config(&config)?.cfg;
    let (endpoint, admin_key, _explicit) = admin_command_target(endpoint, &cfg);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{endpoint}/api/cache/purge");
        let req = admin_req(&admin_client(5), reqwest::Method::POST, &url, &admin_key);
        let resp = req
            .send()
            .await
            .with_context(|| format!("cannot reach Vibe Router at {endpoint}"))?;
        if !resp.status().is_success() {
            anyhow::bail!("server returned {}", resp.status());
        }
        println!("✓ Prompt cache purged ({url})");
        Ok(())
    })
}

fn cmd_cache_stats(endpoint: Option<String>, config: PathBuf, json: bool) -> Result<()> {
    let cfg = load_cli_config(&config)?.cfg;
    let (endpoint, admin_key, _explicit) = admin_command_target(endpoint, &cfg);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{endpoint}/api/cache/stats");
        let req = admin_req(&admin_client(5), reqwest::Method::GET, &url, &admin_key);
        let resp = req
            .send()
            .await
            .with_context(|| format!("cannot reach Vibe Router at {endpoint}"))?;
        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("server returned {status}"))?;
        // A 401/500 error envelope parses as JSON just fine; the
        // old code then printed it (or zeros derived from it) and
        // exited 0. Non-2xx is a failure, full stop.
        if !status.is_success() {
            let detail = body
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            anyhow::bail!(
                "server returned {status}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }

        if json {
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(());
        }

        let g = |k: &str| body.get(k).cloned().unwrap_or(serde_json::Value::Null);
        let hits = g("hits").as_u64().unwrap_or(0);
        let misses = g("misses").as_u64().unwrap_or(0);
        let rate = g("hit_rate").as_f64().unwrap_or(0.0) * 100.0;
        println!("Cache statistics ({url})");
        println!("  Hits:          {hits}");
        println!("  Misses:        {misses}");
        println!("  Hit rate:      {rate:.1}%");
        println!("  Evictions:     {}", g("evictions").as_u64().unwrap_or(0));
        println!(
            "  Cached prompts:{}",
            g("cached_prompts").as_u64().unwrap_or(0)
        );
        let used = g("memory_bytes").as_u64().unwrap_or(0);
        let max = g("max_memory_bytes").as_u64().unwrap_or(0);
        println!(
            "  Memory:        {:.2} MB / {:.2} MB",
            used as f64 / 1_048_576.0,
            max as f64 / 1_048_576.0
        );
        Ok(())
    })
}

fn cmd_costs(args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Read, "read costs")?;
    let cfg = cli.cfg;
    // Same read set as the TUI: truly read-only open, no writer
    // or schema setup against a database being inspected.
    let backend = vibe_router_storage::open_readonly(&cfg.storage.sqlite_path)?;
    let breakdown = backend.cost_breakdown()?;
    let metrics = backend.usage_metrics()?;

    if args.json {
        let json_costs = serde_json::json!({
            "database": cfg.storage.sqlite_path,
            "total_cost_usd": (breakdown.total_micros as f64) / 1_000_000.0,
            "total_cost_micros": breakdown.total_micros,
            "metrics": {
                "requests": metrics.requests,
                "succeeded": metrics.succeeded,
                "failed": metrics.failed,
                "prompt_tokens": metrics.prompt_tokens,
                "completion_tokens": metrics.completion_tokens,
                "total_tokens": metrics.total_tokens(),
                "avg_latency_ms": metrics.avg_latency_ms,
                "p50_latency_ms": metrics.p50_latency_ms,
                "p95_latency_ms": metrics.p95_latency_ms,
                "p99_latency_ms": metrics.p99_latency_ms,
                "estimated_rows": metrics.estimated_rows,
            },
            "by_provider": breakdown.by_provider,
            "by_model": breakdown.by_model,
            "unpriced_rows": breakdown.unpriced_rows,
        });
        println!("{}", serde_json::to_string_pretty(&json_costs)?);
        return Ok(());
    }

    println!("Database:   {}", cfg.storage.sqlite_path);
    println!(
        "Total Cost: ${:.4} ({} µ$)",
        (breakdown.total_micros as f64) / 1_000_000.0,
        breakdown.total_micros
    );
    println!(
        "Requests:   {} ({} succeeded, {} failed)",
        metrics.requests, metrics.succeeded, metrics.failed
    );
    println!(
        "Tokens:     {} total ({} prompt, {} completion)",
        metrics.total_tokens(),
        metrics.prompt_tokens,
        metrics.completion_tokens
    );
    println!(
        "Latency:    avg {}ms | p50: {}ms | p95: {}ms | p99: {}ms",
        metrics.avg_latency_ms,
        metrics.p50_latency_ms,
        metrics.p95_latency_ms,
        metrics.p99_latency_ms
    );
    if breakdown.unpriced_rows > 0 {
        println!(
            "Unpriced:   {} requests served without declared pricing rate",
            breakdown.unpriced_rows
        );
    }

    if !breakdown.by_provider.is_empty() {
        println!(
            "\n{:<20} {:<10} {:<14} {:<12}",
            "PROVIDER", "REQUESTS", "TOKENS", "COST (USD)"
        );
        println!("{}", "-".repeat(60));
        for (p, line) in &breakdown.by_provider {
            println!(
                "{:<20} {:<10} {:<14} ${:.4}",
                p,
                line.requests,
                line.prompt_tokens + line.completion_tokens,
                (line.cost_micros as f64) / 1_000_000.0
            );
        }
    }
    Ok(())
}

/// Shared alias validation for the CLI and MCP surfaces, mirroring
/// `POST /api/aliases`: trim, non-empty, no `/` in the alias, no
/// combo shadowing or cycles (stored aliases included), and the
/// target must resolve to a known model/combo/alias chain.
/// Alias validation shared by CLI and MCP, mirroring
/// `POST /api/aliases` — except scope: the registry here is
/// config-only, so catalog/runtime/`daily-free` targets known
/// only to a running server cannot resolve, and the error says
/// so instead of implying the target does not exist. `stored`
/// is the caller's `get_aliases` result: a storage error fails
/// the call (it used to be swallowed, validating against an
/// empty alias set and risking a cycle/shadow the stored
/// aliases would have caught).
fn validate_alias_input(
    cfg: &AppConfig,
    stored: std::result::Result<std::collections::HashMap<String, String>, String>,
    alias: &str,
    target: &str,
) -> std::result::Result<(String, String), String> {
    use vibe_router_core::ModelRegistry;
    let alias = alias.trim().to_string();
    let target = target.trim().to_string();
    if alias.is_empty() || target.is_empty() {
        return Err("alias and target cannot be empty".into());
    }
    if alias.contains('/') {
        return Err("alias names cannot contain `/`".into());
    }
    let stored = stored.map_err(|e| format!("storage error reading aliases: {e}"))?;
    let registry = vibe_router_providers::Registry::from_config(cfg);
    for (a, t) in stored {
        registry.set_alias(a, t);
    }
    registry.validate_alias(&alias, &target)?;
    if registry.resolve(&target).is_err() {
        return Err(format!(
            "alias target `{target}` does not resolve to a known model or combo \
             in the config file (config-only check: catalog/runtime/daily-free \
             models known only to a running server cannot be targeted here — \
             use POST /api/aliases against the server for those)"
        ));
    }
    Ok((alias, target))
}

/// Shared proxy validation for the CLI and MCP surfaces, mirroring
/// `POST /api/proxies`: tag parses, id/url trimmed and non-empty,
/// and the URL passes the SSRF policy for this config
/// (`server.allow_local_upstreams`).
async fn validate_proxy_input(
    cfg: &AppConfig,
    url: &str,
    tag: &str,
    id: Option<&str>,
) -> std::result::Result<(String, String, vibe_router_providers::ProxyTag), String> {
    let tag: vibe_router_providers::ProxyTag = tag.parse()?;
    let url = url.trim().to_string();
    let id = match id {
        Some(id) => id.trim().to_string(),
        None => url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .replace(['/', ':', '.'], "-"),
    };
    if id.is_empty() {
        return Err("proxy id is required".into());
    }
    vibe_router_server::guard::validate_upstream_url(&url, cfg.server.allow_local_upstreams)
        .await?;
    Ok((id, url, tag))
}

fn cmd_alias_set(alias: String, target: String, args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Write, "save an alias")?;
    let cfg = cli.cfg;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        // Same validation as POST /api/aliases and the MCP tool.
        let stored = backend.get_aliases().await.map_err(|e| e.to_string());
        let (alias, target) =
            validate_alias_input(&cfg, stored, &alias, &target).map_err(|e| anyhow::anyhow!(e))?;
        backend.save_alias(&alias, &target).await?;
        println!(
            "Saved alias `{alias}` -> `{target}` in {}",
            cfg.storage.sqlite_path
        );
        Ok(())
    })
}

fn cmd_alias_list(args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Read, "list aliases")?;
    let cfg = cli.cfg;
    // Same read set as the TUI: truly read-only open.
    let backend = vibe_router_storage::open_readonly(&cfg.storage.sqlite_path)?;
    let aliases = backend.aliases()?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&aliases)?);
        return Ok(());
    }
    if aliases.is_empty() {
        println!("No model aliases configured in {}", cfg.storage.sqlite_path);
        return Ok(());
    }
    println!("{:<24} TARGET", "ALIAS");
    println!("{}", "-".repeat(60));
    for (a, target) in &aliases {
        println!("{:<24} {}", a, target);
    }
    Ok(())
}

fn cmd_proxy_add(url: String, tag_str: String, id: Option<String>, args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Write, "add a proxy")?;
    let cfg = cli.cfg;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        // Same validation as POST /api/proxies and the MCP tool
        // (tag, trimmed id/url, SSRF policy).
        let (proxy_id, url, tag) = validate_proxy_input(&cfg, &url, &tag_str, id.as_deref())
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        let record = vibe_router_storage::ProxyRecord {
            id: proxy_id.clone(),
            url: url.clone(),
            tag: tag.to_string(),
            enabled: true,
            weight: 1,
        };
        backend.save_proxy(&record).await?;
        println!(
            "✓ Added proxy `{proxy_id}` [{tag}] -> `{}`",
            vibe_router_providers::redact_proxy_url(&url)
        );
        println!(
            "  Persisted to {}. Restart the server to load it.",
            cfg.storage.sqlite_path
        );
        Ok(())
    })
}

fn cmd_proxy_list(args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Read, "list proxies")?;
    let cfg = cli.cfg;
    // Truly read-only: listing proxies must never create the
    // file, migrate, prune, or spawn the writer thread.
    let backend = vibe_router_storage::open_readonly(&cfg.storage.sqlite_path)?;
    let proxies = backend.proxies()?;
    if args.json {
        // Proxy URLs embed credentials; the JSON surface must
        // redact userinfo exactly like the text table does.
        let redacted: Vec<_> = proxies
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p.url = vibe_router_providers::redact_proxy_url(&p.url);
                p
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&redacted)?);
        return Ok(());
    }
    if proxies.is_empty() {
        println!("No proxies registered in {}", cfg.storage.sqlite_path);
        println!("(Add proxies via `vibe-router proxy add <URL> --tag <TAG>`)");
        return Ok(());
    }
    println!("{:<20} {:<14} URL", "ID", "TAG");
    println!("{}", "-".repeat(60));
    for p in proxies {
        println!(
            "{:<20} {:<14} {}",
            p.id,
            p.tag,
            vibe_router_providers::redact_proxy_url(&p.url)
        );
    }
    Ok(())
}

fn cmd_proxy_remove(id: String, args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::WriteExisting, "remove a proxy")?;
    let cfg = cli.cfg;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        if backend.delete_proxy(&id).await? {
            println!("✓ Removed proxy `{id}`");
        } else {
            anyhow::bail!("no proxy `{id}` found in {}", cfg.storage.sqlite_path);
        }
        Ok(())
    })
}

fn cmd_relay_worker_script() -> Result<()> {
    println!("{}", vibe_router_providers::CLOUDFLARE_WORKER_SCRIPT);
    Ok(())
}

/// Escape a value for a POSIX-shell double-quoted string: `\`, `"`,
/// `$`, and backtick would otherwise break out of the quotes or
/// trigger expansion/command substitution when the operator pastes
/// the emitted `export` line.
fn sh_dq_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Escape a value for a PowerShell double-quoted string, where the
/// escape character is the backtick and `$` starts expansion.
fn ps_dq_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '`' | '"' | '$') {
            out.push('`');
        }
        out.push(c);
    }
    out
}

/// A name safe to interpolate as `$NAME` / `$env:NAME`: anything
/// else could smuggle shell syntax through `server.api_key_env`.
fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn cmd_env_claude_code(endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    let cfg = load_cli_config(&args.config)?.cfg;
    let endpoint = resolve_endpoint(endpoint, &cfg);
    let clean_endpoint = endpoint.trim_end_matches('/');
    // The endpoint/model are interpolated into shell lines the
    // operator pastes: control characters (a newline above all)
    // cannot be escaped inside double quotes, so refuse them.
    if clean_endpoint.chars().any(char::is_control) {
        anyhow::bail!("endpoint contains control characters; refusing to emit shell exports");
    }
    let auth = vibe_router_server::Auth::from_config(&cfg).map_err(|e| anyhow::anyhow!("{e}"))?;

    // Emit a key expression that actually authenticates. Never echo a literal
    // secret: reference the configured env var, or instruct the operator to
    // substitute their configured key. Open mode accepts any placeholder.
    let (bash_key, ps_key, note) = if !auth.enabled() {
        (
            "vibe-router".to_string(),
            "vibe-router".to_string(),
            "Server is open (no API key required); any value works.",
        )
    } else if let Some(envname) = cfg
        .server
        .api_key_env
        .first()
        .filter(|name| is_valid_env_name(name))
    {
        (
            format!("${envname}"),
            format!("$env:{envname}"),
            "Using the configured server.api_key_env reference.",
        )
    } else {
        (
            "<your-configured-api-key>".to_string(),
            "<your-configured-api-key>".to_string(),
            "Server requires a key: substitute a configured server.api_keys value (not printed here).",
        )
    };

    // Claude Code asks for claude-* model names; without ANTHROPIC_MODEL
    // (or an alias for those names) requests 404. Point it at the first
    // configured combo, else the first declared provider/model.
    let model = cfg.combos.first().map(|c| c.name.clone()).or_else(|| {
        cfg.providers
            .iter()
            .find_map(|p| p.models.first().map(|m| format!("{}/{}", p.id, m.id)))
    });

    if model
        .as_deref()
        .is_some_and(|m| m.chars().any(char::is_control))
    {
        anyhow::bail!("model name contains control characters; refusing to emit shell exports");
    }

    println!("# Vibe Router Environment for Claude Code");
    println!("# {note}");
    println!("# Run these commands in your shell before starting `claude`:\n");
    println!("# Bash / Zsh");
    println!(
        "export ANTHROPIC_BASE_URL=\"{}\"",
        sh_dq_escape(clean_endpoint)
    );
    println!("export ANTHROPIC_API_KEY=\"{bash_key}\"");
    if let Some(model) = &model {
        println!("export ANTHROPIC_MODEL=\"{}\"", sh_dq_escape(model));
    }
    println!();
    println!("# Windows PowerShell");
    println!(
        "$env:ANTHROPIC_BASE_URL = \"{}\"",
        ps_dq_escape(clean_endpoint)
    );
    println!("$env:ANTHROPIC_API_KEY = \"{ps_key}\"");
    if let Some(model) = &model {
        println!("$env:ANTHROPIC_MODEL = \"{}\"", ps_dq_escape(model));
    }
    Ok(())
}

/// One dashboard snapshot, rendered as text box or JSON.
struct TuiState {
    profile: String,
    total_ram_mb: u64,
    cpu_cores: usize,
    storage_path: String,
    ram_first_storage: bool,
    requests: u64,
    succeeded: u64,
    failed: u64,
    spend_micros: u64,
    unpriced_rows: u64,
    avg_latency_ms: u64,
    p50_latency_ms: u64,
    p95_latency_ms: u64,
    p99_latency_ms: u64,
    /// Config-file providers only (labelled as such): runtime /
    /// catalog providers on a running server are not visible here.
    providers: Vec<(String, usize)>,
    aliases: Vec<(String, String)>,
    interval_secs: u64,
}

fn tui_json(state: &TuiState) -> serde_json::Value {
    serde_json::json!({
        "profile": state.profile,
        "total_ram_mb": state.total_ram_mb,
        "cpu_cores": state.cpu_cores,
        "storage_path": state.storage_path,
        "ram_first_storage": state.ram_first_storage,
        "requests": state.requests,
        "succeeded": state.succeeded,
        "failed": state.failed,
        "spend_micros": state.spend_micros,
        "unpriced_rows": state.unpriced_rows,
        // No requests = no latency evidence: null, not 0ms.
        "latency_ms": if state.requests == 0 {
            serde_json::Value::Null
        } else {
            serde_json::json!({
                "avg": state.avg_latency_ms,
                "p50": state.p50_latency_ms,
                "p95": state.p95_latency_ms,
                "p99": state.p99_latency_ms,
            })
        },
        "providers_source": "config-only",
        "providers": state.providers.iter().map(|(id, models)| {
            serde_json::json!({"id": id, "declared_models": models})
        }).collect::<Vec<_>>(),
        "aliases": state.aliases.iter().map(|(a, t)| {
            serde_json::json!({"alias": a, "target": t})
        }).collect::<Vec<_>>(),
        "interval_secs": state.interval_secs,
    })
}

/// Width-aware box rendering (like `render_banner`, but sized to
/// the terminal and truncating long lines so borders always
/// align instead of overflowing a fixed 72-char box).
fn render_tui(state: &TuiState, width: usize) -> String {
    let width = width.clamp(40, 160);
    let inner = width - 4; // "│ " + content + " │"
    let mut lines: Vec<Option<String>> = Vec::new(); // None = separator
    let title = "VIBE ROUTER DASHBOARD";
    let pad = inner.saturating_sub(title.len()) / 2;
    lines.push(Some(format!("{}{title}", " ".repeat(pad))));
    lines.push(None);
    lines.push(Some(format!(
        "Profile:   {} (RAM: {}MB | Cores: {})",
        state.profile, state.total_ram_mb, state.cpu_cores
    )));
    lines.push(Some(format!(
        "Storage:   {}{}",
        state.storage_path,
        if state.ram_first_storage {
            " (RAM-First, Zero-Wear)"
        } else {
            ""
        }
    )));
    lines.push(None);
    lines.push(Some(format!(
        "REQUESTS:  {} ({} ok / {} err)",
        state.requests, state.succeeded, state.failed
    )));
    lines.push(Some(format!(
        "SPEND:     ${:.4} ({} µ$)",
        state.spend_micros as f64 / 1_000_000.0,
        state.spend_micros
    )));
    if state.unpriced_rows > 0 {
        lines.push(Some(format!(
            "UNPRICED:  {} requests unpriced — spend understated",
            state.unpriced_rows
        )));
    }
    lines.push(Some(if state.requests == 0 {
        "LATENCY:   — (no requests yet)".to_string()
    } else {
        format!(
            "LATENCY:   avg {}ms | p50: {}ms | p95: {}ms | p99: {}ms",
            state.avg_latency_ms, state.p50_latency_ms, state.p95_latency_ms, state.p99_latency_ms
        )
    }));
    lines.push(None);
    lines.push(Some(format!(
        "CONFIGURED PROVIDERS (config-only): ({})",
        state.providers.len()
    )));
    if state.providers.is_empty() {
        lines.push(Some("• none".to_string()));
    }
    for (id, models) in &state.providers {
        lines.push(Some(format!("• {id} ({models} declared models)")));
    }
    lines.push(None);
    lines.push(Some(format!("VIRTUAL ALIASES: ({})", state.aliases.len())));
    if state.aliases.is_empty() {
        lines.push(Some("• none".to_string()));
    }
    for (alias, target) in state.aliases.iter().take(6) {
        lines.push(Some(format!("• {alias} -> {target}")));
    }
    if state.aliases.len() > 6 {
        lines.push(Some(format!("• +{} more", state.aliases.len() - 6)));
    }

    let mut out = String::new();
    out.push_str(&format!("┌{}┐\n", "─".repeat(width - 2)));
    for line in lines {
        match line {
            None => out.push_str(&format!("├{}┤\n", "─".repeat(width - 2))),
            Some(text) => {
                let text = truncate_chars(&text, inner);
                out.push_str(&format!("│ {text:<inner$} │\n"));
            }
        }
    }
    out.push_str(&format!("└{}┘\n", "─".repeat(width - 2)));
    out
}

/// Terminal width for the TUI box: `COLUMNS` when set (shells
/// and test harnesses provide it), else 80. No new dependency
/// for one ioctl.
fn tui_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|w| *w > 0)
        .unwrap_or(80)
}

fn cmd_tui(args: TuiArgs) -> Result<()> {
    let cli = load_cli_config(&args.args.config)?;
    ensure_direct_db(&cli, DbAccess::Read, "render the dashboard")?;
    let cfg = cli.cfg;
    let hp = vibe_router_core::HardwareProfile::detect(None);
    // --interval 0 used to display "every 0s" while sleeping 1s.
    let interval_secs = args.interval.max(1);
    if args.interval == 0 {
        eprintln!("warning: --interval 0 clamped to 1s (minimum refresh interval)");
    }

    // Open the store once and reuse it across refreshes (it used
    // to reopen per frame). Truly read-only: no writer thread, no
    // WAL/schema setup, no directory creation — the dashboard
    // must never mutate (or fabricate) the database it inspects.
    // The ensure_direct_db guard above already refuses a missing
    // DB; open_readonly additionally names an old/newer schema
    // instead of reporting fabricated zeros.
    let backend = vibe_router_storage::open_readonly(&cfg.storage.sqlite_path)?;

    let snapshot = || -> Result<TuiState> {
        // A storage failure bails: a dashboard of fabricated
        // zeros looks exactly like a fresh install.
        let totals = backend.usage_metrics()?;
        let costs = backend.cost_breakdown()?;
        let mut aliases: Vec<(String, String)> = backend.aliases()?.into_iter().collect();
        aliases.sort();
        Ok(TuiState {
            profile: hp.profile.to_string(),
            total_ram_mb: hp.total_ram_mb,
            cpu_cores: hp.cpu_cores,
            storage_path: cfg.storage.sqlite_path.clone(),
            ram_first_storage: hp.memory_first_storage,
            requests: totals.requests,
            succeeded: totals.succeeded,
            failed: totals.failed,
            spend_micros: costs.total_micros,
            unpriced_rows: costs.unpriced_rows,
            avg_latency_ms: totals.avg_latency_ms,
            p50_latency_ms: totals.p50_latency_ms,
            p95_latency_ms: totals.p95_latency_ms,
            p99_latency_ms: totals.p99_latency_ms,
            providers: cfg
                .providers
                .iter()
                .map(|p| (p.id.clone(), p.models.len()))
                .collect(),
            aliases,
            interval_secs,
        })
    };

    let render = |state: &TuiState| -> Result<bool> {
        if args.args.json {
            // --json is honored (it used to be silently ignored):
            // pretty for --once, one compact object per refresh
            // in the loop so consumers can stream-parse.
            let value = tui_json(state);
            let text = if args.once {
                serde_json::to_string_pretty(&value)?
            } else {
                serde_json::to_string(&value)?
            };
            emit_closed(&format!("{text}\n"))
        } else {
            emit_closed(&render_tui(state, tui_width()))
        }
    };

    if args.once {
        render(&snapshot()?)?;
        return Ok(());
    }

    // ANSI clear only on a real terminal: piped output must stay
    // plain text (and `tui --once | head` exits cleanly via
    // emit's broken-pipe handling).
    let clear = if std::io::IsTerminal::is_terminal(&std::io::stdout()) && !args.args.json {
        "\x1B[2J\x1B[1;1H"
    } else {
        ""
    };
    loop {
        match snapshot() {
            Ok(state) => {
                if emit_closed(clear)? || render(&state)? {
                    return Ok(()); // stdout pipe closed (`| head`)
                }
                if !args.args.json
                    && emit_closed(&format!(
                        "\nPress Ctrl+C to exit (refreshing every {interval_secs}s)...\n"
                    ))?
                {
                    return Ok(());
                }
            }
            Err(e) => eprintln!("Error rendering dashboard: {e}"),
        }
        std::thread::sleep(std::time::Duration::from_secs(interval_secs));
    }
}

/// JSON-RPC parse-error response for a malformed MCP input line.
fn mcp_parse_error_response(detail: &str) -> serde_json::Value {
    mcp_error_response(
        serde_json::Value::Null,
        -32700,
        format!("Parse error: {detail}"),
    )
}

fn mcp_error_response(id: serde_json::Value, code: i64, message: String) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

/// MCP protocol versions this server speaks. `initialize` echoes
/// the client's requested version when supported (negotiation),
/// otherwise answers with the newest supported version so the
/// client can decide whether to proceed — it used to always
/// claim 2024-11-05 regardless of what was asked.
const MCP_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

fn mcp_negotiated_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) => MCP_PROTOCOL_VERSIONS
            .iter()
            .find(|known| **known == v)
            .copied()
            .unwrap_or(MCP_PROTOCOL_VERSIONS[MCP_PROTOCOL_VERSIONS.len() - 1]),
        None => MCP_PROTOCOL_VERSIONS[0],
    }
}

/// Tool argument schemas: `(name, [(arg, type, required)])`.
/// The same list drives `tools/list` (`additionalProperties:
/// false`, `required`) and call-time validation — unknown keys,
/// wrong types, and missing required arguments are all rejected
/// with the argument named (a numeric `alias` used to surface
/// as a misleading "cannot be empty").
/// `(arg name, JSON type, required)` for one MCP tool argument.
type McpArgSchema = (&'static str, &'static str, bool);

const MCP_TOOLS: [(&str, &[McpArgSchema]); 5] = [
    ("vibe_router_status", &[]),
    ("vibe_router_costs", &[]),
    ("vibe_router_health", &[]),
    (
        "vibe_router_set_alias",
        &[("alias", "string", true), ("target", "string", true)],
    ),
    (
        "vibe_router_add_proxy",
        &[
            ("url", "string", true),
            ("tag", "string", false),
            ("id", "string", false),
        ],
    ),
];

fn mcp_canonical_tool(tool_name: &str) -> &str {
    match tool_name {
        "vr_status" => "vibe_router_status",
        "vr_costs" => "vibe_router_costs",
        "vr_health" => "vibe_router_health",
        "vr_set_alias" => "vibe_router_set_alias",
        "vr_add_proxy" => "vibe_router_add_proxy",
        other => other,
    }
}

/// Write tools mutate stored state; they must never run as
/// notifications (no `id` = no result channel, so a write would
/// be invisible to the caller).
fn mcp_is_write_tool(tool_name: &str) -> bool {
    matches!(
        mcp_canonical_tool(tool_name),
        "vibe_router_set_alias" | "vibe_router_add_proxy"
    )
}

fn mcp_tool_schema(tool_name: &str) -> Option<&'static [McpArgSchema]> {
    let canonical = mcp_canonical_tool(tool_name);
    MCP_TOOLS
        .iter()
        .find(|(name, _)| *name == canonical)
        .map(|(_, args)| *args)
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Validate a tools/call against the tool's schema *before* any
/// storage is opened: unknown tool, unknown argument, wrong
/// argument type, and missing required argument all fail here
/// with the offender named.
fn validate_mcp_arguments(
    tool_name: &str,
    arguments: &serde_json::Value,
) -> std::result::Result<(), String> {
    let Some(schema) = mcp_tool_schema(tool_name) else {
        return Err(format!(
            "unknown tool `{tool_name}` (known: {})",
            MCP_TOOLS
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    let Some(obj) = arguments.as_object() else {
        return Err(format!(
            "arguments for tool `{tool_name}` must be a JSON object (got {})",
            json_type_name(arguments)
        ));
    };
    for key in obj.keys() {
        if !schema.iter().any(|(name, _, _)| name == key) {
            return Err(format!(
                "unknown argument `{key}` for tool `{tool_name}` (allowed: {})",
                if schema.is_empty() {
                    "none".to_string()
                } else {
                    schema
                        .iter()
                        .map(|(name, _, _)| *name)
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ));
        }
    }
    for (name, ty, required) in schema {
        match obj.get(*name) {
            None if *required => {
                return Err(format!(
                    "missing required argument `{name}` for tool `{tool_name}`"
                ));
            }
            Some(value) if json_type_name(value) != *ty => {
                return Err(format!(
                    "argument `{name}` for tool `{tool_name}` must be a {ty} (got {})",
                    json_type_name(value)
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn mcp_tools_list() -> serde_json::Value {
    let schema = |props: serde_json::Value, required: &[&str]| {
        let mut s = serde_json::json!({
            "type": "object",
            "properties": props,
            "additionalProperties": false
        });
        if !required.is_empty() {
            s["required"] = serde_json::json!(required);
        }
        s
    };
    serde_json::json!([
        {
            "name": "vibe_router_status",
            "description": "Request and token totals from stored usage metrics.",
            "inputSchema": schema(serde_json::json!({}), &[])
        },
        {
            "name": "vibe_router_costs",
            "description": "Total recorded spend (micro-dollars) and latency percentiles.",
            "inputSchema": schema(serde_json::json!({}), &[])
        },
        {
            "name": "vibe_router_health",
            "description": "List config-file provider ids only (this stdio process has no live health state; tracked models/circuits are on GET /api/health of a running server).",
            "inputSchema": schema(serde_json::json!({}), &[])
        },
        {
            "name": "vibe_router_set_alias",
            "description": "Register or update a virtual model alias.",
            "inputSchema": schema(
                serde_json::json!({
                    "alias": { "type": "string" },
                    "target": { "type": "string" }
                }),
                &["alias", "target"]
            )
        },
        {
            "name": "vibe_router_add_proxy",
            "description": "Register a tagged proxy endpoint (cf-worker, datacenter, residential, direct).",
            "inputSchema": schema(
                serde_json::json!({
                    "url": { "type": "string" },
                    "tag": { "type": "string", "default": "cf-worker" },
                    "id": { "type": "string" }
                }),
                &["url"]
            )
        }
    ])
}

/// Handle one JSON-RPC request object. `None` means notification
/// (no `id` member): no response is sent, per JSON-RPC. A missing
/// or non-string `method` is an Invalid Request (-32600), not
/// "method not found" for the empty string.
fn handle_mcp_request(
    cli: &CliConfig,
    rt: &tokio::runtime::Runtime,
    req: &serde_json::Value,
) -> Option<serde_json::Value> {
    let Some(obj) = req.as_object() else {
        return Some(mcp_error_response(
            serde_json::Value::Null,
            -32600,
            "Invalid Request: expected a JSON-RPC request object".into(),
        ));
    };
    let is_notification = !obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let Some(method) = obj.get("method").and_then(serde_json::Value::as_str) else {
        if is_notification {
            return None;
        }
        return Some(mcp_error_response(
            id,
            -32600,
            "Invalid Request: missing or non-string `method`".into(),
        ));
    };
    let respond = |result: serde_json::Value| -> Option<serde_json::Value> {
        if is_notification {
            None
        } else {
            Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}))
        }
    };
    match method {
        "initialize" => {
            let requested = req
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(serde_json::Value::as_str);
            respond(serde_json::json!({
                "protocolVersion": mcp_negotiated_version(requested),
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "vibe-router",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }))
        }
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => respond(serde_json::json!({})),
        "tools/list" => respond(serde_json::json!({ "tools": mcp_tools_list() })),
        "tools/call" => {
            let params = req
                .get("params")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let Some(tool_name) = params.get("name").and_then(serde_json::Value::as_str) else {
                if is_notification {
                    eprintln!(
                        "vibe-router mcp: ignoring tools/call notification without a string `name`"
                    );
                    return None;
                }
                return respond(serde_json::json!({
                    "content": [{ "type": "text", "text": "Error: tools/call requires a string `name`" }],
                    "isError": true
                }));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            if is_notification {
                // No id = no result channel: never execute tools
                // as notifications. Writes especially must not
                // land invisibly.
                eprintln!(
                    "vibe-router mcp: refusing {} tool `{tool_name}` sent as a notification (no id); resend as a request",
                    if mcp_is_write_tool(tool_name) { "write" } else { "read" }
                );
                return None;
            }
            let (tool_result_text, is_error) = match validate_mcp_arguments(tool_name, &arguments) {
                Ok(()) => rt.block_on(async { execute_mcp_tool(cli, tool_name, &arguments).await }),
                Err(e) => (format!("Error: {e}"), true),
            };
            respond(serde_json::json!({
                "content": [{ "type": "text", "text": tool_result_text }],
                "isError": is_error
            }))
        }
        _ => {
            if is_notification {
                None
            } else {
                Some(mcp_error_response(
                    id,
                    -32601,
                    format!("Method not found: {method}"),
                ))
            }
        }
    }
}

/// Handle one input line's parsed JSON: a single request, or a
/// JSON-RPC batch array (answered with an array of the
/// non-notification responses; an empty batch is one -32600).
/// Returns the value to write, or `None` for pure notifications.
fn handle_mcp_message(
    cli: &CliConfig,
    rt: &tokio::runtime::Runtime,
    req: &serde_json::Value,
) -> Option<serde_json::Value> {
    if let Some(batch) = req.as_array() {
        if batch.is_empty() {
            return Some(mcp_error_response(
                serde_json::Value::Null,
                -32600,
                "Invalid Request: empty batch".into(),
            ));
        }
        let responses: Vec<serde_json::Value> = batch
            .iter()
            .filter_map(|item| handle_mcp_request(cli, rt, item))
            .collect();
        if responses.is_empty() {
            None
        } else {
            Some(serde_json::Value::Array(responses))
        }
    } else {
        handle_mcp_request(cli, rt, req)
    }
}

/// Cap on one MCP stdin line. Tool calls are small; an unbounded
/// `lines()` read let a hostile/buggy client grow memory without
/// limit (and invalid UTF-8 silently ended the process with
/// exit 0).
const MCP_MAX_LINE_BYTES: usize = 1024 * 1024;

fn cmd_mcp(args: CommonArgs) -> Result<()> {
    let cli = load_cli_config(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_mcp_loop(&cli, &rt, stdin.lock(), stdout.lock())
}

fn run_mcp_loop(
    cli: &CliConfig,
    rt: &tokio::runtime::Runtime,
    mut input: impl std::io::BufRead,
    mut output: impl std::io::Write,
) -> Result<()> {
    use std::io::{BufRead, Read};
    // Write one response line; a closed stdout pipe is a clean
    // shutdown, not an error.
    macro_rules! respond {
        ($value:expr) => {
            match writeln!(output, "{}", serde_json::to_string(&$value)?)
                .and_then(|()| output.flush())
            {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        };
    }
    loop {
        // Read at most cap+1 bytes: enough to detect an overlong
        // line without buffering it whole.
        let mut buf: Vec<u8> = Vec::new();
        let read = input
            .by_ref()
            .take((MCP_MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut buf)
            .context("reading MCP stdin")?;
        if read == 0 {
            return Ok(());
        }
        if buf.len() > MCP_MAX_LINE_BYTES && !buf.ends_with(b"\n") {
            // Discard the rest of the overlong line in chunks so
            // the next line parses cleanly.
            loop {
                let mut chunk: Vec<u8> = Vec::new();
                let n = input
                    .by_ref()
                    .take(64 * 1024)
                    .read_until(b'\n', &mut chunk)
                    .context("reading MCP stdin")?;
                if n == 0 || chunk.ends_with(b"\n") {
                    break;
                }
            }
            eprintln!("vibe-router mcp: ignoring line over the {MCP_MAX_LINE_BYTES}-byte limit");
            respond!(mcp_parse_error_response(&format!(
                "line exceeds the {MCP_MAX_LINE_BYTES}-byte limit"
            )));
            continue;
        }
        let line = match String::from_utf8(buf) {
            Ok(line) => line,
            Err(e) => {
                // Never silently exit: log + parse-error response,
                // then keep serving.
                eprintln!("vibe-router mcp: ignoring invalid UTF-8 line: {e}");
                respond!(mcp_parse_error_response("invalid UTF-8"));
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                // Never silently skip: log to stderr (stdout is the
                // protocol channel) and answer with a JSON-RPC parse
                // error so the client sees the failure.
                eprintln!("vibe-router mcp: ignoring malformed JSON line: {e}");
                respond!(mcp_parse_error_response(&e.to_string()));
                continue;
            }
        };
        if let Some(resp) = handle_mcp_message(cli, rt, &req) {
            respond!(resp);
        }
    }
}

async fn execute_mcp_tool(
    cli: &CliConfig,
    tool_name: &str,
    arguments: &serde_json::Value,
) -> (String, bool) {
    let cfg = &cli.cfg;
    // Unknown tools fail before any storage is opened.
    if mcp_tool_schema(tool_name).is_none() {
        return (format!("Error: unknown tool `{tool_name}`"), true);
    }
    // Health is config-only: it must not open (and thereby
    // create) the database.
    if matches!(tool_name, "vibe_router_health" | "vr_health") {
        // Config-file only, and labelled so: this stdio process
        // has no live health tracker, and runtime/catalog
        // providers registered on a running server are absent.
        // ("Tracked providers" overclaimed both.)
        let providers: Vec<_> = cfg.providers.iter().map(|p| p.id.as_str()).collect();
        return (
            format!(
                "Config-file providers ({}): {}. Live tracked models/circuits: GET /api/health on a running server.",
                providers.len(),
                if providers.is_empty() {
                    "none".to_string()
                } else {
                    providers.join(", ")
                }
            ),
            false,
        );
    }
    // Direct-DB honesty, same guard as the CLI: ephemeral or
    // missing storage refuses instead of fabricating zeros or
    // persisting into a store that vanishes.
    let access = match tool_name {
        "vibe_router_set_alias" | "vr_set_alias" | "vibe_router_add_proxy" | "vr_add_proxy" => {
            DbAccess::Write
        }
        _ => DbAccess::Read,
    };
    if let Err(e) = ensure_direct_db(cli, access, &format!("run MCP tool `{tool_name}`")) {
        return (format!("Error: {e}"), true);
    }
    // Read tools open truly read-only, per call: a status/costs
    // poll must never create the file, run migrations/DDL,
    // prune, or spawn the writer thread (the writable open did
    // all four on every call). Only the write tools below open
    // the writable store.
    if matches!(
        tool_name,
        "vibe_router_status" | "vr_status" | "vibe_router_costs" | "vr_costs"
    ) {
        let backend = match vibe_router_storage::open_readonly(&cfg.storage.sqlite_path) {
            Ok(b) => b,
            Err(e) => return (format!("Storage error: {e}"), true),
        };
        let text = match tool_name {
            "vibe_router_status" | "vr_status" => {
                let m = match backend.usage_metrics() {
                    Ok(m) => m,
                    Err(e) => return (format!("Storage error: {e}"), true),
                };
                format!(
                    "Requests: {} (succeeded: {}, failed: {}), Tokens: {} (prompt: {}, comp: {}){}",
                    m.requests,
                    m.succeeded,
                    m.failed,
                    m.total_tokens(),
                    m.prompt_tokens,
                    m.completion_tokens,
                    if m.estimated_rows > 0 {
                        format!(
                            " ({} rows estimated, not provider-reported)",
                            m.estimated_rows
                        )
                    } else {
                        String::new()
                    }
                )
            }
            "vibe_router_costs" | "vr_costs" => {
                let b = match backend.cost_breakdown() {
                    Ok(b) => b,
                    Err(e) => return (format!("Storage error: {e}"), true),
                };
                let m = match backend.usage_metrics() {
                    Ok(m) => m,
                    Err(e) => return (format!("Storage error: {e}"), true),
                };
                format!(
                    "Total cost: ${:.4} ({} µ$), Latencies: avg {}ms, p50: {}ms, p95: {}ms, p99: {}ms{}",
                    (b.total_micros as f64) / 1_000_000.0,
                    b.total_micros,
                    m.avg_latency_ms,
                    m.p50_latency_ms,
                    m.p95_latency_ms,
                    m.p99_latency_ms,
                    if b.unpriced_rows > 0 {
                        format!(
                            " — warning: {} unpriced requests served without a declared pricing rate; spend is understated",
                            b.unpriced_rows
                        )
                    } else {
                        String::new()
                    }
                )
            }
            _ => unreachable!("read tools matched above"),
        };
        let is_error = text.starts_with("Error");
        return (text, is_error);
    }
    let backend =
        match vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await {
            Ok(b) => b,
            Err(e) => return (format!("Storage error: {e}"), true),
        };

    let text = match tool_name {
        "vibe_router_set_alias" | "vr_set_alias" => {
            let alias = arguments
                .get("alias")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let target = arguments
                .get("target")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            // Same validation as POST /api/aliases and the CLI
            // (config-only target scope; storage errors fail).
            let stored = backend.get_aliases().await.map_err(|e| e.to_string());
            match validate_alias_input(cfg, stored, alias, target) {
                Ok((alias, target)) => match backend.save_alias(&alias, &target).await {
                    Ok(_) => format!(
                        "Success: set alias `{alias}` -> `{target}` (restart the server to apply)"
                    ),
                    Err(e) => format!("Error saving alias: {e}"),
                },
                Err(e) => format!("Error: {e}"),
            }
        }
        "vibe_router_add_proxy" | "vr_add_proxy" => {
            let url = arguments
                .get("url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let tag = arguments
                .get("tag")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("cf-worker");
            let id = arguments.get("id").and_then(serde_json::Value::as_str);
            // Same validation as POST /api/proxies and the CLI
            // (tag parses, SSRF policy, trimmed id/url).
            match validate_proxy_input(cfg, url, tag, id).await {
                Ok((id, url, tag)) => {
                    let record = vibe_router_storage::ProxyRecord {
                        id: id.clone(),
                        url: url.clone(),
                        tag: tag.to_string(),
                        enabled: true,
                        weight: 1,
                    };
                    match backend.save_proxy(&record).await {
                        Ok(_) => format!(
                            "Success: proxy `{id}` [{tag}] persisted (restart the server to apply)"
                        ),
                        Err(e) => format!("Error saving proxy: {e}"),
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        _ => format!("Error: unknown tool `{tool_name}`"),
    };
    let is_error = text.starts_with("Error");
    (text, is_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_watcher_retries_failed_stamp_and_warns_once() {
        // Regression (batch 4a): the watcher recorded the mtime
        // before loading, so a parse failure was never retried.
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        let stamp = |secs: u64, hash: u64| {
            Some(ConfigStamp {
                modified: Some(t0 + std::time::Duration::from_secs(secs)),
                len: 10,
                hash,
            })
        };
        let mut watcher = ReloadWatcher::new(stamp(0, 1));
        assert!(
            !watcher.should_attempt(&stamp(0, 1)),
            "live stamp: no reload"
        );
        assert!(
            watcher.should_attempt(&stamp(10, 2)),
            "changed stamp: reload"
        );
        // Load fails: same stamp retries next tick, warns once.
        assert!(watcher.record_failure(stamp(10, 2)), "first failure logs");
        assert!(
            watcher.should_attempt(&stamp(10, 2)),
            "failed stamp retries"
        );
        assert!(
            !watcher.record_failure(stamp(10, 2)),
            "retry does not re-warn"
        );
        // Retry succeeds (mid-write completed): stamp goes live.
        watcher.record_success(stamp(10, 2));
        assert!(!watcher.should_attempt(&stamp(10, 2)));
        // Same mtime, different content: the hash catches the edit
        // mtime-only comparison missed.
        assert!(
            watcher.should_attempt(&stamp(10, 3)),
            "same-mtime edit must reload"
        );
        assert!(
            watcher.record_failure(stamp(10, 3)),
            "new content warns again"
        );
        // File appearing/disappearing is a change too.
        assert!(watcher.should_attempt(&None));
    }

    #[test]
    fn config_stamp_tracks_content_not_just_mtime() {
        let dir =
            std::env::temp_dir().join(format!("vibe-router-stamp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vibe-router.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        let first = ConfigStamp::read(&path).expect("stamp");
        // Same length, different content, rewritten immediately
        // (mtime may not tick).
        std::fs::write(&path, "a = 2\n").unwrap();
        let second = ConfigStamp::read(&path).expect("stamp");
        assert_ne!(first, second, "content change must change the stamp");
        assert_eq!(ConfigStamp::read(&dir.join("missing.toml")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mask_key_masks_secrets_but_shows_references() {
        assert_eq!(mask_key(""), "");
        assert_eq!(mask_key("abc"), "***");
        assert_eq!(mask_key("12345678"), "********");
        assert_eq!(mask_key("sk-1234567890abcd"), "sk-1…abcd");
        // References are shown as references, never resolved.
        assert_eq!(mask_key("env:GROQ_KEY"), "env:GROQ_KEY");
        assert_eq!(mask_key("file:/run/secrets/k"), "file:/run/secrets/k");
    }

    #[test]
    fn profile_override_is_strict() {
        assert_eq!(parse_profile_override(None).unwrap(), None);
        for (raw, want) in [
            ("auto", "auto"),
            ("vps", "vps"),
            ("low-ram", "vps"),
            ("portable", "portable"),
            ("usb", "portable"),
            ("workstation", "workstation"),
            ("server", "workstation"),
        ] {
            assert_eq!(
                parse_profile_override(Some(raw))
                    .unwrap()
                    .unwrap()
                    .to_string(),
                want,
                "{raw}"
            );
        }
        let err = parse_profile_override(Some("workstatoin")).unwrap_err();
        assert!(err.to_string().contains("workstatoin"), "{err}");
    }

    #[test]
    fn admin_key_resolution_prefers_admin_then_inference() {
        let mut cfg = AppConfig::minimal();
        cfg.server.api_keys = vec!["sk-inference".into()];
        cfg.server.api_key_env = vec!["INFER_ENV".into()];
        cfg.server.admin_key_env = vec!["ADMIN_ENV".into()];
        let env = |name: &str| match name {
            "ADMIN_ENV" => Some("sk-admin-env".to_string()),
            "INFER_ENV" => Some("sk-infer-env".to_string()),
            _ => None,
        };
        // Admin env beats inference literal.
        assert_eq!(
            admin_key_from_config(&cfg, env).as_deref(),
            Some("sk-admin-env")
        );
        // Admin literal beats admin env.
        cfg.server.admin_keys = vec!["  ".into(), "sk-admin".into()];
        assert_eq!(
            admin_key_from_config(&cfg, env).as_deref(),
            Some("sk-admin")
        );
        // No admin keys: inference fallback, literal before env.
        cfg.server.admin_keys.clear();
        cfg.server.admin_key_env.clear();
        assert_eq!(
            admin_key_from_config(&cfg, env).as_deref(),
            Some("sk-inference")
        );
        cfg.server.api_keys.clear();
        assert_eq!(
            admin_key_from_config(&cfg, env).as_deref(),
            Some("sk-infer-env")
        );
        cfg.server.api_key_env.clear();
        assert_eq!(admin_key_from_config(&cfg, env), None);
    }

    fn mcp_cli() -> CliConfig {
        // Real (temp) database file: ephemeral storage now refuses
        // MCP writes instead of reporting success into the void.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let db = std::env::temp_dir().join(format!("vr-cli-mcp-{}-{n}.db", std::process::id()));
        let cfg = AppConfig::parse_str(&format!(
            "[storage]\nsqlite_path = {:?}\n\n[[providers]]\nid = \"good\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m\"\n",
            db.to_string_lossy()
        ))
        .expect("fixture config");
        CliConfig {
            cfg,
            config_existed: true,
            hardware: vibe_router_core::HardwareProfile::detect(None),
        }
    }

    #[tokio::test]
    async fn mcp_alias_dispatch_validates_like_the_api() {
        let cli = std::sync::Arc::new(mcp_cli());
        let call = |args: serde_json::Value| {
            let cli = cli.clone();
            async move {
                execute_mcp_tool(&cli, "vibe_router_set_alias", &args)
                    .await
                    .0
            }
        };
        let out = call(serde_json::json!({"alias": "bad/name", "target": "good/m"})).await;
        assert!(out.contains("cannot contain"), "{out}");
        let out = call(serde_json::json!({"alias": "fast", "target": "nope/m"})).await;
        assert!(out.contains("does not resolve"), "{out}");
        let out = call(serde_json::json!({"alias": "  ", "target": "good/m"})).await;
        assert!(out.contains("cannot be empty"), "{out}");
        let out = call(serde_json::json!({"alias": "fast", "target": "good/m"})).await;
        assert!(out.starts_with("Success"), "{out}");
    }

    #[tokio::test]
    async fn mcp_proxy_dispatch_validates_like_the_api() {
        let cli = std::sync::Arc::new(mcp_cli());
        let call = |args: serde_json::Value| {
            let cli = cli.clone();
            async move {
                execute_mcp_tool(&cli, "vibe_router_add_proxy", &args)
                    .await
                    .0
            }
        };
        let out = call(serde_json::json!({"url": "https://93.184.216.34", "tag": "bogus"})).await;
        assert!(out.contains("unknown proxy tag"), "{out}");
        // Loopback is SSRF-blocked while allow_local_upstreams is off.
        let out = call(serde_json::json!({"url": "http://127.0.0.1:9999"})).await;
        assert!(out.contains("loopback"), "{out}");
        let out = call(serde_json::json!({"url": "ftp://93.184.216.34"})).await;
        assert!(out.contains("unsupported scheme"), "{out}");
        // Public IP literal: no DNS needed, passes validation.
        let out = call(serde_json::json!({"url": "https://93.184.216.34", "tag": "direct"})).await;
        assert!(out.starts_with("Success"), "{out}");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vr-cli-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Adding a key to a file-declared provider must refuse: the
    /// runtime copy it used to seed is shadowed by the file provider
    /// (file wins), so the key would never serve despite the ✓.
    #[test]
    fn keys_add_refuses_file_declared_provider() {
        let dir = temp_dir("keys-add");
        let db = dir.join("router.db");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!(
                "[storage]\nsqlite_path = {:?}\n\n[[providers]]\nid = \"groq\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m\"\n",
                db.to_string_lossy()
            ),
        )
        .unwrap();
        let err = cmd_provider_keys_add(
            "groq".into(),
            "sk-new-key".into(),
            CommonArgs {
                config,
                json: false,
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("config file"), "{msg}");
        assert!(msg.contains("vibe-router.toml"), "{msg}");
        assert!(
            !db.exists(),
            "refusal must not seed a shadowed runtime copy"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A non-UTF8 config path must error, not silently load the
    /// default `vibe-router.toml` instead.
    #[cfg(unix)]
    #[test]
    fn non_utf8_config_path_errors_instead_of_loading_default() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("nonutf8");
        let name = std::ffi::OsString::from_vec(b"cfg-\xff.toml".to_vec());
        let path = dir.join(name);
        std::fs::write(&path, "[storage]\nsqlite_path = \":memory:\"\n").unwrap();
        let err = load_config_or_default(&path).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Keys list follows serving precedence: file pool shown, the
    /// shadowed runtime pool only noted — never presented as serving.
    #[test]
    fn serving_keys_prefers_file_and_notes_shadow() {
        let cfg = AppConfig::parse_str(
            r#"
[[providers]]
id = "groq"
base_url = "https://example.test/v1"
api_keys = ["sk-file-key"]

[[providers.models]]
id = "m"
"#,
        )
        .unwrap();
        let runtime: vibe_router_storage::RuntimeProvider =
            serde_json::from_value(serde_json::json!({
                "id": "groq",
                "base_url": "https://example.test/v1",
                "api_keys": ["sk-runtime-key"],
            }))
            .unwrap();
        let (keys, source, shadowed) = serving_keys(cfg.providers.first(), Some(&runtime)).unwrap();
        assert_eq!(keys, vec!["sk-file-key".to_string()]);
        assert_eq!(source, "config file");
        assert!(shadowed);

        let (keys, source, shadowed) = serving_keys(None, Some(&runtime)).unwrap();
        assert_eq!(keys, vec!["sk-runtime-key".to_string()]);
        assert_eq!(source, "runtime store");
        assert!(!shadowed);

        assert!(serving_keys(None, None).is_none());
    }

    /// Hostile endpoint/model values cannot break out of the emitted
    /// double-quoted shell exports.
    #[test]
    fn env_export_escaping_neutralizes_hostile_values() {
        let hostile = r#"https://x.test/$(touch pwned)`id`" ; rm -rf ~ #\"#;
        let sh = sh_dq_escape(hostile);
        assert!(!sh.contains("/$("), "unescaped expansion: {sh}");
        assert!(sh.contains("\\$(touch"), "{sh}");
        assert!(sh.contains("\\`id\\`"), "{sh}");
        assert!(sh.contains("\\\""), "{sh}");
        assert!(sh.ends_with("\\\\"), "{sh}");

        let ps = ps_dq_escape(hostile);
        assert!(ps.contains("`$(touch"), "{ps}");
        assert!(ps.contains("``id``"), "{ps}");
        assert!(ps.contains("`\""), "{ps}");

        assert!(is_valid_env_name("GROQ_API_KEY"));
        assert!(!is_valid_env_name("X; rm -rf ~"));
        assert!(!is_valid_env_name("1ABC"));
        assert!(!is_valid_env_name(""));
    }

    #[test]
    fn mcp_parse_error_response_shape() {
        let v = mcp_parse_error_response("expected value");
        assert_eq!(v["jsonrpc"], "2.0");
        assert!(v["id"].is_null());
        assert_eq!(v["error"]["code"], -32700);
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expected value"));
    }

    fn cli_config(sqlite_path: &str, config_existed: bool) -> CliConfig {
        let mut cfg = AppConfig::minimal();
        cfg.storage.sqlite_path = sqlite_path.to_string();
        CliConfig {
            cfg,
            config_existed,
            hardware: vibe_router_core::HardwareProfile::detect(None),
        }
    }

    #[test]
    fn direct_db_guard_refuses_ephemeral_and_missing() {
        for path in ["", ":memory:", "  "] {
            let cli = cli_config(path, true);
            for access in [DbAccess::Read, DbAccess::Write] {
                let err = ensure_direct_db(&cli, access, "test").unwrap_err();
                assert!(err.to_string().contains("ephemeral"), "{err}");
            }
        }
        // Missing config + missing DB: refuse both.
        let dir = temp_dir("guard-missing");
        let db = dir.join("nope.db");
        let cli = cli_config(&db.to_string_lossy(), false);
        assert!(ensure_direct_db(&cli, DbAccess::Read, "test").is_err());
        assert!(ensure_direct_db(&cli, DbAccess::Write, "test").is_err());
        assert!(!db.exists(), "guard must not create the DB");
        // Config exists, DB missing: read refuses (no creation),
        // write may create.
        let cli = cli_config(&db.to_string_lossy(), true);
        let err = ensure_direct_db(&cli, DbAccess::Read, "test").unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!db.exists());
        ensure_direct_db(&cli, DbAccess::Write, "test").unwrap();
        // Existing DB + missing config: readable.
        std::fs::write(&db, b"").unwrap();
        let cli = cli_config(&db.to_string_lossy(), false);
        ensure_direct_db(&cli, DbAccess::Read, "test").unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn status_read_does_not_create_database() {
        let dir = temp_dir("status-nocreate");
        let db = dir.join("router.db");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!("[storage]\nsqlite_path = {:?}\n", db.to_string_lossy()),
        )
        .unwrap();
        let err = cmd_status(CommonArgs { config, json: true }).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!db.exists(), "a read must not create the database file");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Regression (audit F1): status / provider-keys list /
    /// proxy list / MCP status+costs opened the database
    /// writable — migrations, WAL switch, writer thread — to
    /// answer pure reads. Seed a rollback-journal image (a
    /// portable snapshot): a writable reopen would switch it
    /// to WAL, changing the file bytes and creating -wal/-shm
    /// sidecars; the read-only paths must leave it untouched.
    #[test]
    fn read_commands_and_mcp_reads_do_not_mutate_database() {
        use vibe_router_storage::ProviderStore as _;
        let dir = temp_dir("reads-readonly");
        let db = dir.join("router.db");
        let db_str = db.to_string_lossy().into_owned();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let store = vibe_router_storage::SqliteStore::open_portable(&db).unwrap();
            let record = vibe_router_storage::UsageRecord {
                requested_model: "chain".into(),
                served_model: "p/m1".into(),
                provider: "p".into(),
                status: 200,
                prompt_tokens: 10,
                completion_tokens: 5,
                ..Default::default()
            };
            store.record_usage(&record).await.unwrap();
            store
                .save_proxy(&vibe_router_storage::ProxyRecord {
                    id: "px".into(),
                    url: "https://proxy.example.test".into(),
                    tag: "direct".into(),
                    enabled: true,
                    weight: 1,
                })
                .await
                .unwrap();
            let runtime: vibe_router_storage::RuntimeProvider =
                serde_json::from_value(serde_json::json!({
                    "id": "groq",
                    "base_url": "https://example.test/v1",
                    "api_keys": ["sk-runtime-key"],
                }))
                .unwrap();
            store.upsert_provider(&runtime).unwrap();
            store.sync_to_disk(&db_str).await.unwrap();
        });
        let config = dir.join("vibe-router.toml");
        std::fs::write(&config, format!("[storage]\nsqlite_path = {:?}\n", db_str)).unwrap();
        let bytes_before = std::fs::read(&db).unwrap();
        let assert_untouched = |what: &str| {
            assert_eq!(
                std::fs::read(&db).unwrap(),
                bytes_before,
                "{what} mutated the database file"
            );
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(
                    !dir.join(format!("router.db{suffix}")).exists(),
                    "{what} created a {suffix} sidecar"
                );
            }
        };

        cmd_status(CommonArgs {
            config: config.clone(),
            json: true,
        })
        .unwrap();
        assert_untouched("status");

        cmd_proxy_list(CommonArgs {
            config: config.clone(),
            json: true,
        })
        .unwrap();
        assert_untouched("proxy list");

        cmd_provider_keys_list(
            "groq".into(),
            CommonArgs {
                config: config.clone(),
                json: true,
            },
        )
        .unwrap();
        assert_untouched("provider keys list");

        let cli = load_cli_config(&config).unwrap();
        for tool in ["vibe_router_status", "vibe_router_costs"] {
            let (text, is_error) =
                rt.block_on(execute_mcp_tool(&cli, tool, &serde_json::json!({})));
            assert!(!is_error, "{tool}: {text}");
            assert!(
                text.contains("Requests: 1") || text.contains("Total cost:"),
                "{tool}: {text}"
            );
            assert_untouched(tool);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Missing database on a read is a clean error that creates
    /// nothing — never fabricated zeros/empty lists. The one
    /// exception stays: keys list for a file-declared provider
    /// answers from the config (with a warning) and still
    /// creates nothing.
    #[test]
    fn read_commands_missing_database_error_and_create_nothing() {
        let dir = temp_dir("reads-missing");
        let db = dir.join("router.db");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!(
                "[storage]\nsqlite_path = {:?}\n\n[[providers]]\nid = \"groq\"\nbase_url = \"https://example.test/v1\"\napi_keys = [\"sk-file-key\"]\n\n[[providers.models]]\nid = \"m\"\n",
                db.to_string_lossy()
            ),
        )
        .unwrap();

        let err = cmd_proxy_list(CommonArgs {
            config: config.clone(),
            json: true,
        })
        .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!db.exists(), "proxy list must not create the database");

        // Runtime-only provider: no config fallback, clean error.
        let err = cmd_provider_keys_list(
            "runtime-only".into(),
            CommonArgs {
                config: config.clone(),
                json: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!db.exists(), "keys list must not create the database");

        // File-declared provider: config keys, still no file.
        cmd_provider_keys_list(
            "groq".into(),
            CommonArgs {
                config: config.clone(),
                json: true,
            },
        )
        .unwrap();
        assert!(!db.exists(), "keys list must not create the database");

        // MCP read tools likewise.
        let cli = load_cli_config(&config).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for tool in ["vibe_router_status", "vibe_router_costs"] {
            let (text, is_error) =
                rt.block_on(execute_mcp_tool(&cli, tool, &serde_json::json!({})));
            assert!(is_error, "{tool} on missing DB must error: {text}");
            assert!(text.contains("does not exist"), "{tool}: {text}");
            assert!(!db.exists(), "{tool} must not create the database");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn portable_root_expanded_for_cli_commands() {
        let dir = temp_dir("portable-expand");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            "[storage]\nsqlite_path = \"{{PORTABLE_ROOT}}/data/router.db\"\n",
        )
        .unwrap();
        let cli = load_cli_config(&config).unwrap();
        assert!(
            !cli.cfg.storage.sqlite_path.contains("{{PORTABLE_ROOT}}"),
            "expanded like serve: {}",
            cli.cfg.storage.sqlite_path
        );
        // No portable marker in the test env: the root falls back
        // to the config file's directory, never the process cwd.
        assert_eq!(
            cli.cfg.storage.sqlite_path,
            format!(
                "{}/data/router.db",
                dir.to_string_lossy().replace('\\', "/")
            )
        );
        assert!(cli.config_existed);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn endpoint_defaults_from_config_host_port() {
        let mut cfg = AppConfig::minimal();
        cfg.server.host = "127.0.0.1".into();
        cfg.server.port = 9999;
        assert_eq!(resolve_endpoint(None, &cfg), "http://127.0.0.1:9999");
        cfg.server.host = "0.0.0.0".into();
        assert_eq!(resolve_endpoint(None, &cfg), "http://127.0.0.1:9999");
        cfg.server.host = "::1".into();
        assert_eq!(resolve_endpoint(None, &cfg), "http://[::1]:9999");
        assert_eq!(
            resolve_endpoint(Some("http://example.test:1/".into()), &cfg),
            "http://example.test:1",
            "explicit flag wins"
        );
    }

    #[test]
    fn banner_box_aligns_for_long_endpoint() {
        let lines = vec![
            "VIBE ROUTER v0.1.0".to_string(),
            "Endpoint:  http://192.168.100.200:20128/v1".to_string(),
            "Claude:    http://192.168.100.200:20128/v1/messages".to_string(),
            "Storage:   /very/long/path/to/the/database/vibe-router.db".to_string(),
        ];
        let banner = render_banner(&lines);
        let widths: std::collections::HashSet<usize> =
            banner.lines().map(|l| l.chars().count()).collect();
        assert_eq!(widths.len(), 1, "every banner line same width:\n{banner}");
    }

    #[test]
    fn catalog_retry_delay_backs_off_from_30s() {
        use std::time::Duration;
        assert_eq!(catalog_sync_delay(900, 0), Duration::from_secs(900));
        assert_eq!(catalog_sync_delay(900, 1), Duration::from_secs(30));
        assert_eq!(catalog_sync_delay(900, 2), Duration::from_secs(60));
        assert_eq!(catalog_sync_delay(900, 3), Duration::from_secs(120));
        assert_eq!(
            catalog_sync_delay(900, 99),
            Duration::from_secs(900),
            "capped at the interval"
        );
        assert_eq!(catalog_sync_delay(30, 1), Duration::from_secs(30));
    }

    #[test]
    fn env_secret_validation_resolves_references() {
        let cfg = AppConfig::parse_str(
            "[server]\napi_key_env = [\"VR_TEST_KEY\"]\nadmin_key_env = [\"VR_TEST_ADMIN\"]\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\napi_keys = [\"env:VR_TEST_PROVIDER\", \"sk-literal\"]\n\
             headers = [[\"x-a\", \"env:VR_TEST_HEADER\"]]\n",
        )
        .unwrap();
        let all = |_: &str| Some("secret".to_string());
        assert_eq!(validate_env_secrets(&cfg, all).unwrap(), 4);
        let missing = |name: &str| (name != "VR_TEST_PROVIDER").then(|| "x".to_string());
        let err = validate_env_secrets(&cfg, missing).unwrap_err();
        assert!(err.to_string().contains("VR_TEST_PROVIDER"), "{err}");
        assert!(err.to_string().contains("not set"), "{err}");
        let empty = |_: &str| Some("  ".to_string());
        assert!(validate_env_secrets(&cfg, empty).is_err());
    }

    #[test]
    fn mcp_batch_missing_method_and_version_negotiation() {
        let cli = mcp_cli();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Batch: responses array, notifications omitted.
        let batch = serde_json::json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "initialize",
             "params": {"protocolVersion": "2025-03-26"}}
        ]);
        let resp = handle_mcp_message(&cli, &rt, &batch).unwrap();
        let arr = resp.as_array().unwrap();
        assert_eq!(arr.len(), 2, "{resp}");
        assert_eq!(arr[1]["result"]["protocolVersion"], "2025-03-26", "echoed");
        // Empty batch: single -32600.
        let resp = handle_mcp_message(&cli, &rt, &serde_json::json!([])).unwrap();
        assert_eq!(resp["error"]["code"], -32600);
        // Missing method: -32600, not -32601 for "".
        let resp =
            handle_mcp_message(&cli, &rt, &serde_json::json!({"jsonrpc": "2.0", "id": 7})).unwrap();
        assert_eq!(resp["error"]["code"], -32600);
        assert_eq!(resp["id"], 7);
        // Unsupported version: answer newest supported.
        let resp = handle_mcp_message(
            &cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 8, "method": "initialize",
                                "params": {"protocolVersion": "1999-01-01"}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["protocolVersion"], "2025-06-18");
        // Unknown tool argument rejected; schema says so too.
        let resp = handle_mcp_message(
            &cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
                                "params": {"name": "vibe_router_status",
                                           "arguments": {"bogus": 1}}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown argument `bogus`"),
            "{resp}"
        );
        let tools = mcp_tools_list();
        for tool in tools.as_array().unwrap() {
            assert_eq!(
                tool["inputSchema"]["additionalProperties"], false,
                "{}",
                tool["name"]
            );
        }
        // Ephemeral storage: MCP write refuses.
        let mut ephemeral = mcp_cli();
        ephemeral.cfg.storage.sqlite_path = ":memory:".into();
        let resp = handle_mcp_message(
            &ephemeral,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call",
                                "params": {"name": "vibe_router_set_alias",
                                           "arguments": {"alias": "a", "target": "good/m"}}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ephemeral"),
            "{resp}"
        );
    }

    /// Cache stats against a stub server: 401/500 must exit
    /// non-zero (Err), 200 succeeds. Also proves the endpoint
    /// comes from the config when no flag is given.
    #[test]
    fn cache_stats_checks_http_status_and_config_endpoint() {
        use std::io::{Read, Write};
        let serve_once = |status: &str, body: &str| -> (u16, std::thread::JoinHandle<()>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let status = status.to_string();
            let body = body.to_string();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            (port, handle)
        };
        let dir = temp_dir("cache-stats");
        for (status, body, ok) in [
            (
                "401 Unauthorized",
                r#"{"error":{"message":"bad key"}}"#,
                false,
            ),
            (
                "500 Internal Server Error",
                r#"{"error":{"message":"boom"}}"#,
                false,
            ),
            (
                "200 OK",
                r#"{"hits":1,"misses":2,"hit_rate":0.33,"evictions":0,"cached_prompts":1,"memory_bytes":10,"max_memory_bytes":100}"#,
                true,
            ),
        ] {
            let (port, handle) = serve_once(status, body);
            let config = dir.join("vibe-router.toml");
            std::fs::write(
                &config,
                format!("[server]\nhost = \"127.0.0.1\"\nport = {port}\n"),
            )
            .unwrap();
            // No --endpoint: config host/port must be used.
            let result = cmd_cache_stats(None, config, true);
            handle.join().unwrap();
            if ok {
                result.unwrap();
            } else {
                let err = result.unwrap_err();
                assert!(
                    err.to_string().contains("server returned"),
                    "{status}: {err}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// One-shot stub HTTP server: captures the request, answers
    /// with `status`/`body`. Returns (endpoint, request receiver).
    fn stub_server(status: &str, body: &str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let status = status.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    fn live_fixture_config(dir: &Path) -> PathBuf {
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            r#"
[[providers]]
id = "openrouter"
base_url = "https://example.test/v1"
[[providers.models]]
id = "deepseek/deepseek-chat"

[[providers]]
id = "deepseek"
base_url = "https://example.test/v1"
[[providers.models]]
id = "deepseek-chat"

[[combos]]
name = "mine"
models = ["deepseek/deepseek-chat"]
"#,
        )
        .unwrap();
        config
    }

    #[test]
    fn models_combos_live_first_with_runtime_and_auto() {
        let dir = temp_dir("live-models");
        let config = live_fixture_config(&dir);
        // Live models include a runtime-only entry with price/rpm/tier.
        let (endpoint, rx) = stub_server(
            "200 OK",
            r#"{"object":"list","data":[{"id":"runtime/only","owned_by":"runtime","free":false,"price_micros":{"prompt":10,"completion":20},"tier":"strong","rpm_used":3,"rpm_limit":60}]}"#,
        );
        let out = cmd_live_or_config(
            Some(endpoint.clone()),
            &CommonArgs {
                config: config.clone(),
                json: false,
            },
            "/v1/models",
            "models",
            |body| body["data"].as_array().cloned(),
            config_model_entries,
            render_models_table,
        )
        .unwrap();
        assert!(
            rx.recv().unwrap().starts_with("GET /v1/models"),
            "live path"
        );
        assert!(out.contains("live from"), "{out}");
        assert!(out.contains("runtime/only"), "{out}");
        assert!(out.contains("10/20"), "price rendered: {out}");
        assert!(out.contains("3/60"), "rpm rendered: {out}");
        assert!(out.contains("strong"), "tier rendered: {out}");

        // Live combos render origin/auto/shadowed.
        let (endpoint, _rx) = stub_server(
            "200 OK",
            r#"[{"name":"deepseek-chat","models":["a/x","b/x"],"origin":"auto","auto":true,"shadowed_file":false},{"name":"mine","models":["a/x"],"origin":"runtime","auto":false,"shadowed_file":true}]"#,
        );
        let out = cmd_live_or_config(
            Some(endpoint),
            &CommonArgs {
                config: config.clone(),
                json: true,
            },
            "/api/combos",
            "combos",
            |body| body.as_array().cloned(),
            config_combo_entries,
            render_combos_table,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["source"], "live");
        assert_eq!(v["combos"][0]["origin"], "auto");
        assert_eq!(v["combos"][1]["shadowed_file"], true);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn models_combos_refused_falls_back_labelled_and_agree_on_auto() {
        let dir = temp_dir("fallback-models");
        let config = live_fixture_config(&dir);
        // Bind then drop: connection refused.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let endpoint = format!("http://127.0.0.1:{port}");
        let args = CommonArgs {
            config: config.clone(),
            json: true,
        };
        let out = cmd_live_or_config(
            Some(endpoint.clone()),
            &args,
            "/api/combos",
            "combos",
            |body| body.as_array().cloned(),
            config_combo_entries,
            render_combos_table,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["source"], "config", "fallback labelled in JSON: {out}");
        assert_eq!(v["endpoint"], endpoint);
        let names: Vec<&str> = v["combos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"mine"), "{names:?}");
        assert!(
            names.contains(&"deepseek-chat"),
            "config combos include the auto-combo models shows: {names:?}"
        );
        let auto = v["combos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "deepseek-chat")
            .unwrap();
        assert_eq!(auto["origin"], "auto");
        assert_eq!(auto["auto"], true);

        // Text fallback is labelled config-only too.
        let out = cmd_live_or_config(
            Some(endpoint),
            &CommonArgs {
                config,
                json: false,
            },
            "/v1/models",
            "models",
            |body| body["data"].as_array().cloned(),
            config_model_entries,
            render_models_table,
        )
        .unwrap();
        assert!(out.contains("config-only"), "{out}");
        assert!(out.contains("deepseek/deepseek-chat"), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn models_explicit_endpoint_401_errors_implicit_falls_back() {
        let dir = temp_dir("explicit-401");
        let config = live_fixture_config(&dir);
        let (endpoint, _rx) = stub_server("401 Unauthorized", r#"{"error":{"message":"bad key"}}"#);
        let err = cmd_live_or_config(
            Some(endpoint),
            &CommonArgs {
                config: config.clone(),
                json: false,
            },
            "/v1/models",
            "models",
            |body| body["data"].as_array().cloned(),
            config_model_entries,
            render_models_table,
        )
        .unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
        assert!(err.to_string().contains("bad key"), "{err}");

        // Implicit endpoint (from config host/port) answering 401
        // falls back, labelled.
        let (endpoint, _rx) = stub_server("401 Unauthorized", r#"{"error":{"message":"bad key"}}"#);
        let port: u16 = endpoint.rsplit(':').next().unwrap().parse().unwrap();
        let implicit_config = dir.join("implicit.toml");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text = format!("[server]\nhost = \"127.0.0.1\"\nport = {port}\n{text}");
        std::fs::write(&implicit_config, text).unwrap();
        let out = cmd_live_or_config(
            None,
            &CommonArgs {
                config: implicit_config,
                json: true,
            },
            "/v1/models",
            "models",
            |body| body["data"].as_array().cloned(),
            config_model_entries,
            render_models_table,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["source"], "config", "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rates_cli_list_flags_frontier_and_set_unset_hit_admin_api() {
        let dir = temp_dir("rates-cli");
        let config = live_fixture_config(&dir);
        let args = CommonArgs {
            config,
            json: false,
        };

        let (endpoint, rx) = stub_server(
            "200 OK",
            r#"{"rates":[{"id":"a/gpt-4o","source":"frontier","effective":{"prompt_micros":2500000,"completion_micros":10000000}},{"id":"a/m","source":"unpriced","effective":null}]}"#,
        );
        let (_ep, _status, body) = rates_admin_call(
            Some(endpoint),
            &args,
            reqwest::Method::GET,
            "/api/rates",
            None,
        )
        .unwrap();
        assert!(rx.recv().unwrap().starts_with("GET /api/rates"));
        let table = render_rates_table(body["rates"].as_array().unwrap());
        assert!(table.contains("~frontier-estimate"), "{table}");
        assert!(table.contains("2500000/10000000"), "{table}");
        assert!(table.contains("unpriced"), "{table}");

        let (endpoint, rx) = stub_server("201 Created", r#"{"model":"a/m","source":"persisted"}"#);
        cmd_rates_set("a/m".into(), 0, 0, Some(endpoint), args.clone()).unwrap();
        let req = rx.recv().unwrap();
        assert!(req.starts_with("POST /api/rates"), "{req}");
        assert!(
            req.contains("\"prompt_micros\":0"),
            "zero = free sent: {req}"
        );

        let (endpoint, rx) = stub_server("204 No Content", "");
        cmd_rates_unset("a/vendor/model".into(), Some(endpoint), args).unwrap();
        let req = rx.recv().unwrap();
        assert!(
            req.starts_with("DELETE /api/rates/a/vendor/model"),
            "wildcard path keeps slashes: {req}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rates_cli_set_rejects_over_ceiling_before_any_network_call() {
        // Regression (audit): `rates set` forwarded u64::MAX to
        // the API. The ceiling now fails client-side — the
        // endpoint here is unreachable, so a network error would
        // prove validation ran too late.
        let dir = temp_dir("rates-cli-ceiling");
        let args = CommonArgs {
            config: live_fixture_config(&dir),
            json: false,
        };
        let err = cmd_rates_set(
            "a/m".into(),
            u64::MAX,
            0,
            Some("http://127.0.0.1:1".into()),
            args,
        )
        .expect_err("over-ceiling rate refused");
        assert!(err.to_string().contains("maximum rate"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn catalog_snapshot_caps_agree_across_crates() {
        // The providers save/replay cap and the storage load cap
        // are the same bound stated in two leaf crates; pin them
        // together so one cannot drift from the other.
        assert_eq!(
            vibe_router_providers::MAX_SNAPSHOT_PAYLOAD_BYTES,
            vibe_router_storage::MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES
        );
    }

    #[test]
    fn mcp_validation_types_required_unknown_and_notification_writes() {
        // Wrong type names the argument and both types.
        let err = validate_mcp_arguments(
            "vibe_router_set_alias",
            &serde_json::json!({"alias": 123, "target": "good/m"}),
        )
        .unwrap_err();
        assert!(err.contains("`alias`"), "{err}");
        assert!(err.contains("must be a string (got number)"), "{err}");
        // Missing required.
        let err = validate_mcp_arguments(
            "vibe_router_set_alias",
            &serde_json::json!({"alias": "fast"}),
        )
        .unwrap_err();
        assert!(err.contains("missing required argument `target`"), "{err}");
        // Unknown tool fails validation (before any DB open).
        let err = validate_mcp_arguments("nope_tool", &serde_json::json!({})).unwrap_err();
        assert!(err.contains("unknown tool `nope_tool`"), "{err}");
        // Non-object arguments name the got-type.
        let err =
            validate_mcp_arguments("vibe_router_status", &serde_json::json!([1])).unwrap_err();
        assert!(err.contains("must be a JSON object (got array)"), "{err}");

        let cli = mcp_cli();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Unknown tool via dispatch: error result, no DB created
        // side effect needed to prove ordering — validation text.
        let resp = handle_mcp_message(
            &cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                "params": {"name": "nope_tool", "arguments": {}}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown tool"),
            "{resp}"
        );
        // Write tool as notification: refused, nothing persisted.
        let resp = handle_mcp_message(
            &cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "method": "tools/call",
                                "params": {"name": "vibe_router_set_alias",
                                           "arguments": {"alias": "sneaky", "target": "good/m"}}}),
        );
        assert!(resp.is_none(), "notification gets no response");
        let aliases = rt.block_on(async {
            let backend =
                vibe_router_storage::SqliteAsyncBackend::open(&cli.cfg.storage.sqlite_path)
                    .await
                    .unwrap();
            backend.get_aliases().await.unwrap()
        });
        assert!(
            !aliases.contains_key("sneaky"),
            "notification write must not persist: {aliases:?}"
        );
        // Health labels config-only scope with a count.
        let (text, is_error) = rt.block_on(execute_mcp_tool(
            &cli,
            "vibe_router_health",
            &serde_json::json!({}),
        ));
        assert!(!is_error);
        assert!(text.contains("Config-file providers (1): good"), "{text}");
        assert!(text.contains("/api/health"), "{text}");
    }

    #[test]
    fn mcp_alias_storage_error_fails_and_scope_is_honest() {
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"good\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m\"\n",
        )
        .unwrap();
        // Storage error is not swallowed.
        let err =
            validate_alias_input(&cfg, Err("disk gone".to_string()), "fast", "good/m").unwrap_err();
        assert!(err.contains("storage error reading aliases"), "{err}");
        // Catalog/daily-free style target: config-only scope stated.
        let err = validate_alias_input(
            &cfg,
            Ok(std::collections::HashMap::new()),
            "fast",
            "daily-free",
        )
        .unwrap_err();
        assert!(err.contains("config-only"), "{err}");
        assert!(err.contains("POST /api/aliases"), "{err}");
    }

    #[test]
    fn mcp_loop_caps_lines_and_survives_invalid_utf8() {
        let cli = mcp_cli();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(b"\xff\xfe not utf8\n");
        input.extend(std::iter::repeat_n(b'x', MCP_MAX_LINE_BYTES + 10));
        input.push(b'\n');
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n");
        let mut output: Vec<u8> = Vec::new();
        run_mcp_loop(&cli, &rt, std::io::Cursor::new(input), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert!(
            lines[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("UTF-8"),
            "{lines:?}"
        );
        assert_eq!(lines[1]["error"]["code"], -32700);
        assert!(
            lines[1]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("limit"),
            "{lines:?}"
        );
        assert_eq!(lines[2]["id"], 9, "loop keeps serving after bad lines");
    }

    fn tui_fixture() -> TuiState {
        TuiState {
            profile: "vps".into(),
            total_ram_mb: 4096,
            cpu_cores: 4,
            storage_path: "/very/long/path/that/keeps/going/and/going/router.db".into(),
            ram_first_storage: false,
            requests: 0,
            succeeded: 0,
            failed: 0,
            spend_micros: 0,
            unpriced_rows: 0,
            avg_latency_ms: 0,
            p50_latency_ms: 0,
            p95_latency_ms: 0,
            p99_latency_ms: 0,
            providers: vec![],
            aliases: (0..8)
                .map(|i| (format!("alias-{i}"), "good/m".to_string()))
                .collect(),
            interval_secs: 1,
        }
    }

    #[test]
    fn tui_render_aligns_truncates_and_states_zero_honestly() {
        let state = tui_fixture();
        for width in [40usize, 60, 80, 120] {
            let out = render_tui(&state, width);
            let widths: std::collections::HashSet<usize> =
                out.lines().map(|l| l.chars().count()).collect();
            assert_eq!(widths.len(), 1, "width {width} borders align:\n{out}");
            assert_eq!(*widths.iter().next().unwrap(), width.clamp(40, 160));
        }
        let out = render_tui(&state, 60);
        assert!(out.contains("LATENCY:   — (no requests yet)"), "{out}");
        assert!(!out.contains("0ms"), "no fabricated 0ms: {out}");
        assert!(
            out.contains("CONFIGURED PROVIDERS (config-only): (0)"),
            "{out}"
        );
        assert!(out.contains("• none"), "zero providers say none: {out}");
        assert!(out.contains("+2 more"), "alias truncation counted: {out}");
        assert!(out.contains('…'), "long storage path truncated: {out}");

        let json = tui_json(&state);
        assert!(json["latency_ms"].is_null(), "JSON latency null: {json}");
        assert_eq!(json["providers_source"], "config-only");
        assert_eq!(json["interval_secs"], 1);
        assert_eq!(json["aliases"].as_array().unwrap().len(), 8);
    }

    #[tokio::test]
    async fn catalog_snapshot_replay_url_match_mismatch_and_corrupt() {
        let cfg = AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").expect("fixture");
        let state = AppState::build(&cfg, None).await.expect("state builds");
        let payload = serde_json::json!({
            "url": "https://feed.example/catalog.json",
            "generated_at": 1_700_000_000,
            "providers": [
                {"id":"catpub","base_url":"https://api.catpub.example/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        })
        .to_string();
        state
            .backend
            .save_catalog_snapshot(&vibe_router_storage::CatalogSnapshot {
                url: "https://feed.example/catalog.json".to_string(),
                // Stored watermark newer than the payload's own
                // timestamp: seeding must take the max.
                generated_at: Some(1_700_100_000),
                saved_at: 1_700_100_100,
                payload: payload.clone(),
            })
            .await
            .unwrap();

        // URL mismatch: ignored entirely — no providers, and the
        // watermark is NOT seeded (it must not reject the new feed).
        let mut tracked = vibe_router_providers::CatalogTracked::default();
        let hash =
            replay_catalog_snapshot(&state, "https://other.example/feed.json", &mut tracked).await;
        assert_eq!(hash, None);
        assert!(state.registry.provider("catpub").is_none());
        assert_eq!(tracked.feed_generated_at(), None);

        // Matching URL: replayed, watermark seeded to the max.
        let hash =
            replay_catalog_snapshot(&state, "https://feed.example/catalog.json", &mut tracked)
                .await;
        assert_eq!(hash, Some(catalog_payload_hash(&payload)));
        assert!(state.registry.provider("catpub").is_some());
        assert_eq!(tracked.feed_generated_at(), Some(1_700_100_000));

        // Save-on-change: the replayed payload re-snapshots to the
        // same hash, so no save happens (saved_at untouched); a
        // changed tracked state saves.
        save_catalog_snapshot_if_changed(
            &state,
            "https://feed.example/catalog.json",
            &tracked,
            &mut hash.clone(),
        )
        .await;
        let stored = state.backend.get_catalog_snapshot().await.unwrap().unwrap();
        assert_eq!(
            stored.saved_at, 1_700_100_100,
            "unchanged payload not re-saved"
        );

        // Corrupt payload: warn + empty start, no panic.
        let cfg2 = AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").expect("fixture");
        let state2 = AppState::build(&cfg2, None).await.expect("state builds");
        state2
            .backend
            .save_catalog_snapshot(&vibe_router_storage::CatalogSnapshot {
                url: "https://feed.example/catalog.json".to_string(),
                generated_at: Some(1_700_000_000),
                saved_at: 1,
                payload: "not json".to_string(),
            })
            .await
            .unwrap();
        let mut tracked2 = vibe_router_providers::CatalogTracked::default();
        let hash =
            replay_catalog_snapshot(&state2, "https://feed.example/catalog.json", &mut tracked2)
                .await;
        assert_eq!(hash, None);
        assert!(state2.registry.provider("catpub").is_none());
        assert_eq!(tracked2.feed_generated_at(), None);
    }

    #[tokio::test]
    async fn catalog_snapshot_replay_bounds_oversized_embedded_mismatch_and_watermark() {
        // Regression (audit), end to end through the CLI replay:
        // load-side bounds on the persisted row.
        let url = "https://feed.example/catalog.json";
        let payload_for = |embedded: &str| {
            serde_json::json!({
                "url": embedded,
                "generated_at": 1_700_000_000,
                "providers": [
                    {"id":"catpub","base_url":"https://api.catpub.example/v1/chat/completions",
                     "models":[{"id":"m1"}]}
                ]
            })
            .to_string()
        };
        let fresh_state = || async {
            let cfg = AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").expect("fixture");
            AppState::build(&cfg, None).await.expect("state builds")
        };

        // Embedded url disagrees with the row/config url: ignored
        // whole, watermark not seeded, empty start.
        let state = fresh_state().await;
        state
            .backend
            .save_catalog_snapshot(&vibe_router_storage::CatalogSnapshot {
                url: url.to_string(),
                generated_at: Some(1_700_000_000),
                saved_at: 1,
                payload: payload_for("https://evil.example/c.json"),
            })
            .await
            .unwrap();
        let mut tracked = vibe_router_providers::CatalogTracked::default();
        assert_eq!(
            replay_catalog_snapshot(&state, url, &mut tracked).await,
            None
        );
        assert!(state.registry.provider("catpub").is_none());
        assert_eq!(tracked.feed_generated_at(), None);

        // Far-future stored watermark: replay succeeds but the
        // seed clamps to now+skew instead of freezing sync.
        let state = fresh_state().await;
        state
            .backend
            .save_catalog_snapshot(&vibe_router_storage::CatalogSnapshot {
                url: url.to_string(),
                generated_at: Some(i64::MAX),
                saved_at: 1,
                payload: payload_for(url),
            })
            .await
            .unwrap();
        let mut tracked = vibe_router_providers::CatalogTracked::default();
        assert!(replay_catalog_snapshot(&state, url, &mut tracked)
            .await
            .is_some());
        assert!(state.registry.provider("catpub").is_some());
        let seeded = tracked.feed_generated_at().expect("seeded");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(seeded <= now + 300, "seeded {seeded} clamped (now {now})");

        // Oversized row: storage refuses the load, replay warns
        // and starts empty. (Save path refuses it too, so write
        // the row the way a hand-edited database would hold it —
        // via a second store on the same in-memory backend is not
        // possible; instead assert the save refusal here and rely
        // on the storage load test for the row itself.)
        let state = fresh_state().await;
        let err = state
            .backend
            .save_catalog_snapshot(&vibe_router_storage::CatalogSnapshot {
                url: url.to_string(),
                generated_at: None,
                saved_at: 1,
                payload: "x".repeat(vibe_router_storage::MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES + 1),
            })
            .await
            .expect_err("over-cap snapshot refused");
        assert!(err.to_string().contains("cap"), "{err}");
        let mut tracked = vibe_router_providers::CatalogTracked::default();
        assert_eq!(
            replay_catalog_snapshot(&state, url, &mut tracked).await,
            None
        );
        assert!(state.registry.provider("catpub").is_none());
    }

    #[tokio::test]
    async fn over_cap_snapshot_deletes_prior_row_and_resets_saved_hash() {
        // Regression (audit): when the retained snapshot grew over
        // the payload cap, saving was skipped but the previous row
        // stayed — a restart replayed it and resurrected providers
        // the live catalog had since delisted. Over-cap must delete
        // the row (restart starts from the first fetch) and reset
        // the saved hash so a later under-cap payload saves again
        // even when it equals the pre-delete payload.
        let url = "https://feed.example/catalog.json";
        let cfg = AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").expect("fixture");
        let state = AppState::build(&cfg, None).await.expect("state builds");

        // A small snapshot saves and records its hash.
        let small_payload = serde_json::json!({
            "url": url,
            "providers": [
                {"id":"catpub","base_url":"https://api.catpub.example/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ]
        })
        .to_string();
        let mut small_tracked = vibe_router_providers::CatalogTracked::default();
        vibe_router_providers::apply_catalog_snapshot(
            &state.registry,
            &mut small_tracked,
            &small_payload,
            url,
        )
        .await
        .expect("small snapshot applies");
        let mut saved_hash: Option<u64> = None;
        save_catalog_snapshot_if_changed(&state, url, &small_tracked, &mut saved_hash).await;
        assert!(saved_hash.is_some(), "small snapshot saved");
        assert!(state
            .backend
            .get_catalog_snapshot()
            .await
            .unwrap()
            .is_some());

        // Retained collections accumulate across partial feeds past
        // the 8 MiB cap (each apply stays under it).
        let big = "x".repeat(1_800_000);
        let mut big_tracked = vibe_router_providers::CatalogTracked::default();
        for doc in [
            serde_json::json!({"url": url, "providers": [
                {"id":"catpub","display_name":big.as_str(),
                 "base_url":"https://api.catpub.example/v1/chat/completions",
                 "models":[{"id":"m1"}]}]}),
            serde_json::json!({"url": url, "daily_free_chain": [big.as_str()]}),
            serde_json::json!({"url": url, "provider_models": [{"id": big.as_str()}]}),
            serde_json::json!({"url": url, "keyless_endpoints": [
                {"name":big.as_str(),"base_url":"https://foo.example/v1","models":["a"]}]}),
            serde_json::json!({"url": url, "providers_catalog": [
                {"provider_id":"freeprov","name":big.as_str(),
                 "base_url":"https://api.freeprov.example/v1",
                 "access_section":"truly_free","requires_key":false,
                 "wire_format":"openai_compat","models":[{"id":"model-a"}]}]}),
        ] {
            vibe_router_providers::apply_catalog_snapshot(
                &state.registry,
                &mut big_tracked,
                &doc.to_string(),
                url,
            )
            .await
            .expect("partial snapshot applies");
        }
        assert_eq!(
            big_tracked.snapshot_payload(url),
            None,
            "accumulated snapshot is over cap"
        );

        save_catalog_snapshot_if_changed(&state, url, &big_tracked, &mut saved_hash).await;
        assert_eq!(
            state.backend.get_catalog_snapshot().await.unwrap(),
            None,
            "over-cap snapshot must delete the prior row, not leave it to resurrect"
        );
        assert_eq!(saved_hash, None, "saved hash reset after delete");

        // Restart replay finds nothing.
        let mut replay_tracked = vibe_router_providers::CatalogTracked::default();
        assert_eq!(
            replay_catalog_snapshot(&state, url, &mut replay_tracked).await,
            None,
            "restart replay is empty after over-cap delete"
        );

        // A later under-cap payload identical to the pre-delete one
        // saves again (the hash reset is what allows this).
        save_catalog_snapshot_if_changed(&state, url, &small_tracked, &mut saved_hash).await;
        assert!(saved_hash.is_some(), "under-cap payload saves again");
        assert!(state
            .backend
            .get_catalog_snapshot()
            .await
            .unwrap()
            .is_some());
    }
}
