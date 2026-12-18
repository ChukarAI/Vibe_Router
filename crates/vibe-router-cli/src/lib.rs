//! Command-line interface for Vibe Router.
//!
//! Subcommands:
//!   * `serve` — start the HTTP router and dashboard.
//!   * `config validate` — check TOML syntax, provider models, and combo resolution.
//!   * `providers list` — list configured providers and endpoints.
//!   * `models` — list all addressable models and combos.
//!   * `combos` — list configured combos and fallback chains.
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

    /// List all addressable models and combos
    Models(CommonArgs),

    /// List configured combos and fallback chains
    Combos(CommonArgs),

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
        #[arg(long, default_value = "http://127.0.0.1:20128")]
        endpoint: String,
        #[command(flatten)]
        args: CommonArgs,
    },
}

#[derive(Args, Clone, Default)]
pub struct TuiArgs {
    #[command(flatten)]
    pub args: CommonArgs,

    /// Refresh interval in seconds (default 1s)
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
        #[arg(long, default_value = "http://127.0.0.1:20128")]
        endpoint: String,
        /// Path to configuration file (for admin-key resolution)
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Show cache hit/miss/eviction metrics
    Stats {
        /// Base URL of the running Vibe Router server
        #[arg(long, default_value = "http://127.0.0.1:20128")]
        endpoint: String,
        /// Path to configuration file (for admin-key resolution)
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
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

    /// Operating hardware profile: auto, vps, portable, workstation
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
        Some(Commands::Models(args)) => cmd_models(args),
        Some(Commands::Combos(args)) => cmd_combos(args),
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
        tracing::warn!(
            "Config file {} not found; starting with minimal empty configuration",
            path.display()
        );
        Ok(AppConfig::minimal())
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
    cfg.storage.sqlite_path = hardware_profile.expand_path(&cfg.storage.sqlite_path);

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

        println!("┌──────────────────────────────────────────────────────────┐");
        println!("│                    VIBE ROUTER v0.1.0                    │");
        println!("├──────────────────────────────────────────────────────────┤");
        println!("│ Endpoint:  http://{bound}/v1                        │");
        println!("│ Claude:    http://{bound}/v1/messages               │");
        println!("│ Dashboard: http://{bound}/                          │");
        if state.auth.lock().enabled() {
            println!("│ Auth:      API Key required                              │");
        } else {
            println!("│ Auth:      Open (no API key required)                    │");
        }
        println!(
            "│ Profile:   {:<46}│",
            format!(
                "{} (RAM: {}MB, Cores: {})",
                state.hardware_profile.profile,
                state.hardware_profile.total_ram_mb,
                state.hardware_profile.cpu_cores
            )
        );
        println!("│ Providers: {:<46}│", state.registry.provider_ids().len());
        println!(
            "│ Storage:   {:<46}│",
            if state.hardware_profile.memory_first_storage {
                format!("{} (RAM-First, Zero-Wear)", cfg.storage.sqlite_path)
            } else {
                cfg.storage.sqlite_path.clone()
            }
        );
        println!("└──────────────────────────────────────────────────────────┘");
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
                            fresh.storage.sqlite_path = reload_state
                                .hardware_profile
                                .expand_path(&fresh.storage.sqlite_path);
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
                let client = reqwest::Client::new();
                let mut tracked = vibe_router_providers::CatalogTracked::default();
                // Purge the prompt cache only when the sync changed
                // routing identity — not on every refresh tick.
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
                        tracing::info!("remote catalog synced: {n} providers");
                    }
                    Err(e) => tracing::warn!("initial remote catalog sync failed: {e}"),
                }
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(interval));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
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
                            cat_state.refresh_declared_rates();
                            tracing::debug!("remote catalog refreshed: {n} providers");
                        }
                        Err(e) => tracing::warn!("remote catalog sync failed: {e}"),
                    }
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
        state.sqlite.flush().await;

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

fn cmd_config_validate(args: CommonArgs) -> Result<()> {
    let cfg = AppConfig::load(config_path_str(&args.config)?)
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
    Ok(())
}

fn cmd_providers_list(args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    if args.json {
        let json_list: Vec<serde_json::Value> = cfg
            .providers
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "display_name": p.display_name,
                    "base_url": p.base_url,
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
        let base = if p.base_url.len() > 34 {
            format!("{}...", p.base_url.chars().take(31).collect::<String>())
        } else {
            p.base_url.clone()
        };
        println!("{:<18} {:<10} {:<36} {}", p.id, auth_str, base, models_str);
    }
    Ok(())
}

fn cmd_models(args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    let registry = vibe_router_providers::Registry::from_config(&cfg);
    use vibe_router_core::ModelRegistry;
    let list = registry.list();
    if args.json {
        let json_models: Vec<serde_json::Value> = list
            .iter()
            .map(|m| {
                serde_json::json!({
                    "id": m.id,
                    "owned_by": m.owned_by,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_models)?);
        return Ok(());
    }

    if list.is_empty() {
        println!("No models or combos available.");
        return Ok(());
    }
    println!("{:<36} TYPE / OWNER", "MODEL ID");
    println!("{}", "-".repeat(50));
    for m in list {
        let owner = if m.owned_by == "combo" {
            "combo".to_string()
        } else {
            format!("provider ({})", m.owned_by)
        };
        println!("{:<36} {}", m.id, owner);
    }
    Ok(())
}

fn cmd_combos(args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    if args.json {
        let json_combos: Vec<serde_json::Value> = cfg
            .combos
            .iter()
            .map(|c| {
                serde_json::json!({
                    "name": c.name,
                    "description": c.description,
                    "models": c.models,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_combos)?);
        return Ok(());
    }

    if cfg.combos.is_empty() {
        println!("No combos configured in {}", args.config.display());
        return Ok(());
    }
    println!("{:<20} CHAIN", "COMBO NAME");
    println!("{}", "-".repeat(60));
    for c in &cfg.combos {
        let desc = c
            .description
            .as_deref()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        println!("{:<20} {}{}", c.name, c.models.join(" -> "), desc);
    }
    Ok(())
}

fn cmd_status(args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime for status inspection")?;

    rt.block_on(async {
        let store = vibe_router_storage::open(&cfg.storage.sqlite_path)?;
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
    })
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
    let cfg = load_config_or_default(&args.config)?;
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
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;

    rt.block_on(async {
        let store = vibe_router_storage::open(&cfg.storage.sqlite_path)?;
        let runtime = store
            .list_providers()?
            .into_iter()
            .find(|p| p.id == provider_id);
        let file = cfg.providers.iter().find(|p| p.id == provider_id);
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
    })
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

fn configured_admin_key(config: &Path) -> Option<String> {
    let cfg = load_config_or_default(config).ok()?;
    admin_key_from_config(&cfg, |name| std::env::var(name).ok())
}

fn cmd_cache_purge(endpoint: String, config: PathBuf) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{}/api/cache/purge", endpoint.trim_end_matches('/'));
        let mut req = reqwest::Client::new()
            .post(&url)
            .header("X-Vibe-Admin", "1");
        if let Some(key) = configured_admin_key(&config) {
            req = req.bearer_auth(key);
        }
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

fn cmd_cache_stats(endpoint: String, config: PathBuf, json: bool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{}/api/cache/stats", endpoint.trim_end_matches('/'));
        let mut req = reqwest::Client::new().get(&url).header("X-Vibe-Admin", "1");
        if let Some(key) = configured_admin_key(&config) {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("cannot reach Vibe Router at {endpoint}"))?;
        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("server returned {status}"))?;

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
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime for costs inspection")?;

    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        let breakdown = backend.get_cost_breakdown().await?;
        let metrics = backend.get_usage_metrics().await?;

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
    })
}

/// Shared alias validation for the CLI and MCP surfaces, mirroring
/// `POST /api/aliases`: trim, non-empty, no `/` in the alias, no
/// combo shadowing or cycles (stored aliases included), and the
/// target must resolve to a known model/combo/alias chain.
async fn validate_alias_input(
    cfg: &AppConfig,
    backend: &vibe_router_storage::SqliteAsyncBackend,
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
    let registry = vibe_router_providers::Registry::from_config(cfg);
    if let Ok(stored) = backend.get_aliases().await {
        for (a, t) in stored {
            registry.set_alias(a, t);
        }
    }
    registry.validate_alias(&alias, &target)?;
    if registry.resolve(&target).is_err() {
        return Err(format!(
            "alias target `{target}` does not resolve to a known model or combo"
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
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        // Same validation as POST /api/aliases and the MCP tool.
        let (alias, target) = validate_alias_input(&cfg, &backend, &alias, &target)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        backend.save_alias(&alias, &target).await?;
        println!(
            "Saved alias `{alias}` -> `{target}` in {}",
            cfg.storage.sqlite_path
        );
        Ok(())
    })
}

fn cmd_alias_list(args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        let aliases = backend.get_aliases().await?;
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
    })
}

fn cmd_proxy_add(url: String, tag_str: String, id: Option<String>, args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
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
        println!("✓ Added proxy `{proxy_id}` [{tag}] -> `{url}`");
        println!(
            "  Persisted to {}. Restart the server to load it.",
            cfg.storage.sqlite_path
        );
        Ok(())
    })
}

fn cmd_proxy_list(args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        let proxies = backend.get_proxies().await?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&proxies)?);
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
    })
}

fn cmd_proxy_remove(id: String, args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        if backend.delete_proxy(&id).await? {
            println!("✓ Removed proxy `{id}`");
        } else {
            println!("No proxy `{id}` found in {}", cfg.storage.sqlite_path);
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

fn cmd_env_claude_code(endpoint: String, args: CommonArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.config)?;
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

fn cmd_tui(args: TuiArgs) -> Result<()> {
    let cfg = load_config_or_default(&args.args.config)?;
    let hp = vibe_router_core::HardwareProfile::detect(None);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let render = || -> Result<()> {
        rt.block_on(async {
            let backend =
                vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
            // A storage failure bails: a dashboard of fabricated
            // zeros looks exactly like a fresh install.
            let totals = backend.get_usage_metrics().await?;
            let costs = backend.get_cost_breakdown().await?;
            let aliases = backend.get_aliases().await?;

            println!("┌────────────────────────────────────────────────────────────────────────┐");
            println!("│                        VIBE ROUTER DASHBOARD                           │");
            println!("├────────────────────────────────────────────────────────────────────────┤");
            println!(
                "│ Profile:   {:<60}│",
                format!(
                    "{} (RAM: {}MB | Cores: {})",
                    hp.profile, hp.total_ram_mb, hp.cpu_cores
                )
            );
            println!(
                "│ Storage:   {:<60}│",
                if hp.memory_first_storage {
                    format!("{} (RAM-First, Zero-Wear)", cfg.storage.sqlite_path)
                } else {
                    cfg.storage.sqlite_path.clone()
                }
            );
            println!("├────────────────────────────────────────────────────────────────────────┤");
            println!(
                "│ REQUESTS:  {:<12} ({} ok / {} err)                               │",
                totals.requests, totals.succeeded, totals.failed
            );
            println!(
                "│ SPEND:     ${:<12.4} ({} µ$)                                        │",
                (costs.total_micros as f64) / 1_000_000.0,
                costs.total_micros
            );
            println!(
                "│ LATENCY:   avg {}ms | p50: {}ms | p95: {}ms | p99: {}ms{:>20}│",
                totals.avg_latency_ms,
                totals.p50_latency_ms,
                totals.p95_latency_ms,
                totals.p99_latency_ms,
                ""
            );
            println!("├────────────────────────────────────────────────────────────────────────┤");
            println!(
                "│ CONFIGURED PROVIDERS: ({})                                              │",
                cfg.providers.len()
            );
            for p in &cfg.providers {
                println!(
                    "│ • {:<18} ({:>2} declared models)                                │",
                    p.id,
                    p.models.len()
                );
            }
            if !aliases.is_empty() {
                println!(
                    "├────────────────────────────────────────────────────────────────────────┤"
                );
                println!(
                    "│ VIRTUAL ALIASES: ({})                                                  │",
                    aliases.len()
                );
                for (a, target) in aliases.iter().take(6) {
                    println!("│ • {:<20} -> {:<41}│", a, target);
                }
            }
            println!("└────────────────────────────────────────────────────────────────────────┘");
            Ok(())
        })
    };

    if args.once {
        return render();
    }

    println!("\x1B[2J\x1B[1;1H");
    render()?;
    println!(
        "\nPress Ctrl+C to exit (refreshing every {}s)...",
        args.interval
    );

    let sleep_dur = std::time::Duration::from_secs(args.interval.max(1));
    loop {
        std::thread::sleep(sleep_dur);
        println!("\x1B[2J\x1B[1;1H");
        if let Err(e) = render() {
            eprintln!("Error rendering dashboard: {e}");
        }
        println!(
            "\nPress Ctrl+C to exit (refreshing every {}s)...",
            args.interval
        );
    }
}

/// JSON-RPC parse-error response for a malformed MCP input line.
fn mcp_parse_error_response(detail: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": -32700,
            "message": format!("Parse error: {detail}")
        }
    })
}

fn cmd_mcp(args: CommonArgs) -> Result<()> {
    use std::io::{self, BufRead, Write};
    let cfg = load_config_or_default(&args.config)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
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
                let err = mcp_parse_error_response(&e.to_string());
                writeln!(stdout, "{}", serde_json::to_string(&err)?)?;
                stdout.flush()?;
                continue;
            }
        };

        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");

        match method {
            "initialize" => {
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "vibe-router",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                });
                writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
                stdout.flush()?;
            }
            "notifications/initialized" => {}
            "ping" => {
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                });
                writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
                stdout.flush()?;
            }
            "tools/list" => {
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [
                            {
                                "name": "vibe_router_status",
                                "description": "Request and token totals from stored usage metrics.",
                                "inputSchema": { "type": "object", "properties": {} }
                            },
                            {
                                "name": "vibe_router_costs",
                                "description": "Total recorded spend (micro-dollars) and latency percentiles.",
                                "inputSchema": { "type": "object", "properties": {} }
                            },
                            {
                                "name": "vibe_router_health",
                                "description": "List configured provider ids (live circuit state is on GET /api/health of a running server).",
                                "inputSchema": { "type": "object", "properties": {} }
                            },
                            {
                                "name": "vibe_router_set_alias",
                                "description": "Register or update a virtual model alias.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "alias": { "type": "string" },
                                        "target": { "type": "string" }
                                    },
                                    "required": ["alias", "target"]
                                }
                            },
                            {
                                "name": "vibe_router_add_proxy",
                                "description": "Register a tagged proxy endpoint (cf-worker, datacenter, residential, direct).",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "url": { "type": "string" },
                                        "tag": { "type": "string", "default": "cf-worker" },
                                        "id": { "type": "string" }
                                    },
                                    "required": ["url"]
                                }
                            }
                        ]
                    }
                });
                writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
                stdout.flush()?;
            }
            "tools/call" => {
                let params = req
                    .get("params")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let tool_name = params
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or(serde_json::json!({}));

                let (tool_result_text, is_error) =
                    rt.block_on(async { execute_mcp_tool(&cfg, tool_name, &arguments).await });

                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [
                            {
                                "type": "text",
                                "text": tool_result_text
                            }
                        ],
                        "isError": is_error
                    }
                });
                writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
                stdout.flush()?;
            }
            _ => {
                if !id.is_null() {
                    let err = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32601,
                            "message": format!("Method not found: {method}")
                        }
                    });
                    writeln!(stdout, "{}", serde_json::to_string(&err)?)?;
                    stdout.flush()?;
                }
            }
        }
    }
    Ok(())
}

async fn execute_mcp_tool(
    cfg: &AppConfig,
    tool_name: &str,
    arguments: &serde_json::Value,
) -> (String, bool) {
    let backend =
        match vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await {
            Ok(b) => b,
            Err(e) => return (format!("Storage error: {e}"), true),
        };

    let text = match tool_name {
        "vibe_router_status" | "vr_status" => {
            let m = match backend.get_usage_metrics().await {
                Ok(m) => m,
                Err(e) => return (format!("Storage error: {e}"), true),
            };
            format!(
                "Requests: {} (succeeded: {}, failed: {}), Tokens: {} (prompt: {}, comp: {})",
                m.requests,
                m.succeeded,
                m.failed,
                m.total_tokens(),
                m.prompt_tokens,
                m.completion_tokens
            )
        }
        "vibe_router_costs" | "vr_costs" => {
            let b = match backend.get_cost_breakdown().await {
                Ok(b) => b,
                Err(e) => return (format!("Storage error: {e}"), true),
            };
            let m = match backend.get_usage_metrics().await {
                Ok(m) => m,
                Err(e) => return (format!("Storage error: {e}"), true),
            };
            format!(
                "Total cost: ${:.4} ({} µ$), Latencies: avg {}ms, p50: {}ms, p95: {}ms, p99: {}ms",
                (b.total_micros as f64) / 1_000_000.0,
                b.total_micros,
                m.avg_latency_ms,
                m.p50_latency_ms,
                m.p95_latency_ms,
                m.p99_latency_ms
            )
        }
        "vibe_router_health" | "vr_health" => {
            let providers: Vec<_> = cfg.providers.iter().map(|p| p.id.as_str()).collect();
            format!("Tracked providers: {}", providers.join(", "))
        }
        "vibe_router_set_alias" | "vr_set_alias" => {
            let alias = arguments
                .get("alias")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let target = arguments
                .get("target")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            // Same validation as POST /api/aliases and the CLI.
            match validate_alias_input(cfg, &backend, alias, target).await {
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
        _ => format!("Unknown tool: {tool_name}"),
    };
    let is_error = text.starts_with("Error") || text.starts_with("Unknown tool");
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

    fn mcp_cfg() -> AppConfig {
        AppConfig::parse_str(
            r#"
[storage]
sqlite_path = ":memory:"

[[providers]]
id = "good"
base_url = "https://example.test/v1"

[[providers.models]]
id = "m"
"#,
        )
        .expect("fixture config")
    }

    #[tokio::test]
    async fn mcp_alias_dispatch_validates_like_the_api() {
        let cfg = mcp_cfg();
        let call = |args: serde_json::Value| {
            let cfg = cfg.clone();
            async move {
                execute_mcp_tool(&cfg, "vibe_router_set_alias", &args)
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
        let cfg = mcp_cfg();
        let call = |args: serde_json::Value| {
            let cfg = cfg.clone();
            async move {
                execute_mcp_tool(&cfg, "vibe_router_add_proxy", &args)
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
}
