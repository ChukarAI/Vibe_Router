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
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, CommandFactory, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use vibe_router_config::connect::{valid_env_name as is_valid_env_name, ConnectTool};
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
    /// Start the OpenAI/Anthropic/Responses proxy server and dashboard (default)
    Serve(ServeArgs),

    /// Validate configuration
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
        /// (a path prefix is kept; a trailing /v1 is stripped)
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
        /// (a path prefix is kept; a trailing /v1 is stripped)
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

    /// Print a client connection snippet (claude-code, codex, cursor, cline, opencode, openai)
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

    /// Check whether a newer release is available (never installs)
    Update {
        /// Only check and report; this is currently the only mode
        #[arg(long)]
        check: bool,
        /// Rejected by name: update has no JSON form
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum EnvCommands {
    /// Print environment export commands for Claude Code integration
    ClaudeCode {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Print a Codex config.toml snippet (Responses API, /v1/responses)
    Codex {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Print Cursor GUI setup steps (needs a public HTTPS endpoint)
    Cursor {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Print Cline OpenAI Compatible provider fields
    Cline {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Print an OpenCode provider config snippet (v2, v1 fallback)
    Opencode {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
        #[arg(long)]
        endpoint: Option<String>,
        #[command(flatten)]
        args: CommonArgs,
    },
    /// Print OpenAI-compatible environment exports
    Openai {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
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
        /// Alias name clients will send as the model
        alias: String,
        /// Combo, provider/model, or alias it resolves to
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
        /// Proxy endpoint URL (e.g. http://127.0.0.1:7890)
        url: String,
        /// Tier tag: cf-worker, datacenter, residential, direct
        /// (default cf-worker for a new proxy; an existing proxy
        /// keeps its tag when omitted)
        #[arg(long)]
        tag: Option<String>,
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
    WorkerScript {
        /// Rejected by name: the relay script has no JSON form
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Clone, Default)]
pub struct ValidateArgs {
    #[command(flatten)]
    pub args: CommonArgs,

    /// Hard-fail on every unresolvable secret reference.
    /// By default validate mirrors serve: server/admin
    /// secret problems fail, provider and webhook secret
    /// problems warn and validate still exits 0.
    #[arg(long)]
    pub strict: bool,
}

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// Validate configuration file and resolve secrets
    /// (provider/webhook problems warn like serve;
    /// --strict hard-fails them too)
    Validate(ValidateArgs),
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
        /// (prefer the reference: a literal key on the command
        /// line is visible in `ps` and shell history)
        api_key: String,
        #[command(flatten)]
        args: CommonArgs,
    },

    /// List a provider's configured keys (masked)
    List {
        /// Provider id (e.g. `groq`)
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
        /// (a path prefix is kept; a trailing /v1 is stripped)
        /// (default: http://<server.host>:<server.port> from the config)
        #[arg(long)]
        endpoint: Option<String>,
        /// Path to configuration file (for admin-key resolution)
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Rejected by name: cache purge has no JSON form
        #[arg(long)]
        json: bool,
    },
    /// Show cache hit/miss/eviction metrics
    Stats {
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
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
        /// (a path prefix is kept; a trailing /v1 is stripped)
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
        /// Micro-dollars per 1M cache-read prompt tokens
        /// (default: 0.1x the prompt rate)
        #[arg(long)]
        cache_read_micros: Option<u64>,
        /// Micro-dollars per 1M cache-creation prompt tokens
        /// (default: 1.25x the prompt rate)
        #[arg(long)]
        cache_creation_micros: Option<u64>,
        /// Micro-dollars per returned image (side unit rate;
        /// absent = unstated, a stated image count then books
        /// unpriced; 0 states images free)
        #[arg(long)]
        image_micros: Option<u64>,
        /// Micro-dollars per 1M speech input characters
        #[arg(long)]
        speech_char_micros: Option<u64>,
        /// Micro-dollars per transcription second
        #[arg(long)]
        transcription_second_micros: Option<u64>,
        /// Micro-dollars per rerank search unit
        #[arg(long)]
        search_unit_micros: Option<u64>,
        /// Base URL of the running Vibe Router server
        /// (a path prefix is kept; a trailing /v1 is stripped)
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
        /// (a path prefix is kept; a trailing /v1 is stripped)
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

    /// Output raw JSON where this command has a JSON form;
    /// commands without one reject --json by name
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

    /// Rejected by name: serve has no JSON form
    #[arg(long)]
    pub json: bool,
}

pub fn run() -> Result<()> {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    match Cli::try_parse_from(&argv) {
        Ok(cli) => dispatch(cli),
        Err(err) => {
            // Same rendering/exit contract as `Cli::parse`
            // (help/version to stdout, exit 0; errors to
            // stderr, exit 2), plus the did-you-mean tip
            // below.
            let lossy: Vec<String> = argv
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let rendered = render_cli_error(&err, &lossy);
            if err.use_stderr() {
                eprint!("{rendered}");
            } else {
                print!("{rendered}");
            }
            std::process::exit(err.exit_code());
        }
    }
}

/// Clap's own did-you-mean needs its `suggestions`
/// feature, which pulls a new third-party crate (strsim)
/// into a zero-new-deps workspace (wave-118 batch C
/// deferred). The same tip is computable from what clap
/// already hands back: the error context names the
/// rejected subcommand/argument, and the command tree
/// names every candidate. A hand-rolled edit distance
/// over those candidates is the whole feature.
fn render_cli_error(err: &clap::Error, argv: &[String]) -> String {
    // Clap echoes the rejected token/value verbatim
    // (wave 121 batch C): a newline in a subcommand or
    // `--port=` value injected fake lines into the
    // error log and an ESC carried terminal escapes,
    // the class every script surface already refuses.
    // Replace each control-carrying argv piece (the
    // whole token and its `=value` half, which clap
    // echoes alone) with its inert spelling, then
    // sweep any remaining control/bidi characters;
    // the render's own newlines/tabs survive.
    let mut text = err.render().to_string();
    for token in argv.iter().skip(1) {
        let value = token.split_once('=').map(|(_, v)| v).unwrap_or("");
        for piece in [token.as_str(), value] {
            if !piece.is_empty() && piece.chars().any(|c| {
                c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            }) && text.contains(piece)
            {
                text = text.replace(piece, &sanitize_terminal(piece));
            }
        }
    }
    let text = sanitize_terminal_multiline(&text);
    let Some(tip) = cli_error_tip(err, argv) else {
        return text;
    };
    match text.find("\n\nUsage:") {
        Some(pos) => format!("{}\n\n  tip: {tip}{}", &text[..pos], &text[pos..]),
        None => format!("{text}  tip: {tip}\n"),
    }
}

fn cli_error_tip(err: &clap::Error, argv: &[String]) -> Option<String> {
    let context_string = |kind: ContextKind| {
        err.context().find_map(|(k, v)| match (k, v) {
            (k, ContextValue::String(value)) if k == kind => Some(value.clone()),
            _ => None,
        })
    };
    let mut root = Cli::command();
    root.build();
    let cmd = command_at(&root, argv);
    match err.kind() {
        ErrorKind::InvalidSubcommand => {
            let invalid = context_string(ContextKind::InvalidSubcommand)?;
            let mut candidates: Vec<String> = cmd
                .get_subcommands()
                .flat_map(|sub| {
                    std::iter::once(sub.get_name().to_string())
                        .chain(sub.get_all_aliases().map(str::to_string))
                })
                .collect();
            // `help <typo>` walks into the generated help
            // command, whose own subcommands are not the
            // candidates; clap's context list is.
            for (kind, value) in err.context() {
                if kind == ContextKind::ValidSubcommand {
                    if let ContextValue::Strings(list) = value {
                        for name in list {
                            if !candidates.contains(name) {
                                candidates.push(name.clone());
                            }
                        }
                    }
                }
            }
            if !candidates.iter().any(|name| name == "help") {
                candidates.push("help".to_string());
            }
            closest_name(&invalid, &candidates)
                .map(|name| format!("a similar subcommand exists: '{name}'"))
        }
        ErrorKind::UnknownArgument => {
            let invalid = context_string(ContextKind::InvalidArg)?;
            let Some(long) = invalid.strip_prefix("--") else {
                // A case-slip short flag (`-P` for `-p`,
                // wave 121 batch C) earned no tip while
                // its long twin did. Only the case slip
                // is named: any other single letter is
                // one edit from every short flag, so
                // naming one would be a coin flip.
                let short = invalid.strip_prefix('-')?;
                let mut chars = short.chars();
                let letter = chars.next()?;
                if chars.next().is_some() || !letter.is_ascii_alphabetic() {
                    return None;
                }
                let mut matches = cmd
                    .get_arguments()
                    .filter_map(|arg| arg.get_short())
                    .filter(|short| short.eq_ignore_ascii_case(&letter) && *short != letter);
                let only = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                return Some(format!("a similar argument exists: '-{only}'"));
            };
            let long = long.split('=').next()?;
            if long.is_empty() {
                return None;
            }
            let candidates: Vec<String> = cmd
                .get_arguments()
                .filter_map(|arg| arg.get_long_and_visible_aliases())
                .flatten()
                .map(str::to_string)
                .collect();
            closest_name(long, &candidates)
                .map(|name| format!("a similar argument exists: '--{name}'"))
        }
        _ => None,
    }
}

/// The deepest command the argv plainly entered, for
/// candidate selection: subcommand tokens descend, flag
/// values are skipped (a `--config models` value is not
/// the `models` subcommand), and the first positional
/// that matches no subcommand stops the walk with the
/// command already entered (`alias set <name> --confg`
/// judges against `set`'s flags).
fn command_at<'a>(root: &'a clap::Command, argv: &[String]) -> &'a clap::Command {
    let mut cmd = root;
    let mut i = 1;
    while i < argv.len() {
        let token = &argv[i];
        if token == "--" {
            break;
        }
        if let Some(long) = token.strip_prefix("--") {
            if !long.contains('=') {
                let name = long;
                let takes_value = cmd
                    .get_arguments()
                    .any(|arg| arg.get_long() == Some(name) && arg.get_action().takes_values());
                if takes_value {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            // A short cluster whose last letter takes a
            // value consumes the next token (`-c file`).
            if let Some(last) = token[1..].chars().last() {
                let takes_value = cmd
                    .get_arguments()
                    .any(|arg| arg.get_short() == Some(last) && arg.get_action().takes_values());
                if takes_value {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        match cmd.get_subcommands().find(|sub| {
            sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token)
        }) {
            Some(sub) => {
                cmd = sub;
                i += 1;
            }
            None => break,
        }
    }
    cmd
}

/// The candidate a typo plainly meant, if any: edit
/// distance 1 always, 2 for inputs of 4+ characters, or
/// a plain prefix of 3+ characters either way
/// (`provid` -> `providers`). Case slips count as
/// distance 0 (`Serve` -> `serve`). Anything further is
/// no suggestion rather than a wrong one.
fn closest_name<'a>(input: &str, candidates: &'a [String]) -> Option<&'a str> {
    let lowered = input.to_ascii_lowercase();
    let mut best: Option<(usize, &str)> = None;
    let mut tied = false;
    for candidate in candidates {
        if candidate == input {
            continue;
        }
        let cand_lowered = candidate.to_ascii_lowercase();
        let prefix = lowered.len() >= 3
            && (cand_lowered.starts_with(&lowered) || lowered.starts_with(&cand_lowered));
        // A typo far longer than the candidate cannot be
        // within edit distance 2 of it (wave 126 batch
        // C): building the quadratic table anyway made a
        // 120k-character subcommand allocate a row per
        // character per candidate before answering. The
        // endpoint hint caps its input the same way; a
        // long prefix spelling (`serveeeee…`) still tips
        // through the prefix arm without the table.
        let distance = if lowered == cand_lowered {
            0
        } else if prefix {
            1
        } else if lowered.len() > cand_lowered.len() + 2 {
            continue;
        } else {
            edit_distance(&lowered, &cand_lowered)
        };
        let plausible = distance <= 1 || (distance == 2 && lowered.len() >= 4);
        if !plausible {
            continue;
        }
        // Unique closest only (wave 121 batch C, the
        // endpoint-hint rule): `--post` is one slip
        // from both `--host` and `--port`, and naming
        // whichever candidate came first sent the
        // operator to the wrong flag half the time.
        match best {
            Some((best_distance, _)) if distance > best_distance => {}
            Some((best_distance, _)) if distance == best_distance => tied = true,
            _ => {
                best = Some((distance, candidate));
                tied = false;
            }
        }
    }
    if tied {
        None
    } else {
        best.map(|(_, name)| name)
    }
}

/// Optimal-string-alignment edit distance (Levenshtein
/// plus one adjacent transposition, so `--prot` is one
/// slip from `--port`, not two).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows: Vec<Vec<usize>> = (0..=a.len())
        .map(|i| {
            let mut row = vec![0; b.len() + 1];
            row[0] = i;
            row
        })
        .collect();
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let substitution = usize::from(a[i - 1] != b[j - 1]);
            rows[i][j] = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + substitution);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                rows[i][j] = rows[i][j].min(rows[i - 2][j - 2] + 1);
            }
        }
    }
    rows[a.len()][b.len()]
}

/// Top-level serve flags (`--host`/`--port`/`--profile` before
/// the subcommand) only apply to the implicit-serve form
/// (`vibe-router --port 1234`). Combined with a subcommand they
/// used to be parsed and silently ignored — `vibe-router --port
/// 1234 models` exited 0 having never bound anything. Refuse
/// loudly instead; the flag belongs after `serve`.
///
/// `-c/--config` is subtler: `CommonArgs::config` is a clap
/// *global* arg, so `-c other.toml models` and `models -c
/// other.toml` both reach the subcommand (verified by test) and
/// are fine. But `serve`, `cache`, and `relay` carry their own
/// (or no) config arg, so a top-level `-c` before them would be
/// silently dropped in favour of the default — refuse that.
fn check_top_level_serve_flags(cli: &Cli) -> Result<()> {
    let opts = &cli.serve_opts;
    let mut present: Vec<&str> = Vec::new();
    if opts.host.is_some() {
        present.push("--host");
    }
    if opts.port.is_some() {
        present.push("--port/-p");
    }
    if opts.profile.is_some() {
        present.push("--profile");
    }
    let config_ignored = opts.config != Path::new(DEFAULT_CONFIG)
        && matches!(
            cli.command,
            Some(
                Commands::Serve(_)
                    | Commands::Cache { .. }
                    | Commands::Relay { .. }
                    | Commands::Update { .. },
            )
        );
    if config_ignored {
        present.push("--config/-c");
    }
    if present.is_empty() {
        return Ok(());
    }
    // A bogus profile value is named too, so the operator fixes
    // both problems in one pass instead of discovering the typo
    // after moving the flag.
    let profile_note = match parse_profile_override(opts.profile.as_deref()) {
        Err(e) => format!(" (also: {})", sanitize_terminal(&e.to_string())),
        Ok(_) => String::new(),
    };
    anyhow::bail!(
        "top-level serve flag(s) {} cannot be combined with a subcommand: \
         they would be ignored. Put serve flags after `serve` \
         (e.g. `vibe-router serve --port 1234`), or pass the subcommand's \
         own config as `<subcommand> -c <path>`{profile_note}",
        present.join(", ")
    )
}

/// `--json` is global, but several commands have no JSON form;
/// accepting and ignoring it made scripts parse human text (or
/// shell exports) as JSON and fail far from the cause. Those
/// commands refuse it by name.
fn reject_json(args: &CommonArgs, what: &str) -> Result<()> {
    if args.json {
        anyhow::bail!("--json is not supported for {what}; remove --json");
    }
    Ok(())
}

/// The named `--json` rejection for every subcommand without
/// a JSON form (wave 83 batch C). Commands carrying
/// [`CommonArgs`] already rejected it by name (exit 1 via
/// `main`), but `serve` / `cache purge` / `relay
/// worker-script` / `update` defined no `--json` at all, so
/// clap answered exit 2 with a usage dump — scripts could
/// not tell "no JSON form" from a typo. Those four now
/// parse `--json` only to refuse it here, by name, like the
/// rest; the per-handler [`reject_json`] calls stay as
/// defence in depth. A top-level `--json` (the implicit
/// serve form's flag) before a subcommand is named too:
/// refused for the subcommand when it has no JSON form, and
/// pointed after the subcommand when it has one, never
/// silently dropped.
fn reject_unsupported_json(cli: &Cli) -> Result<()> {
    // (command name, has a JSON form, --json was given to it)
    let (what, supported, given): (String, bool, bool) = match &cli.command {
        None => ("serve".into(), false, cli.serve_opts.json),
        Some(Commands::Serve(args)) => ("serve".into(), false, args.json),
        Some(Commands::Config {
            command: ConfigCommands::Validate(args),
        }) => ("config validate".into(), false, args.args.json),
        Some(Commands::Providers { command }) => match command {
            ProviderCommands::List(args) => ("providers list".into(), true, args.json),
            ProviderCommands::Keys { command } => match command {
                KeyCommands::Add { args, .. } => ("providers keys add".into(), false, args.json),
                KeyCommands::List { args, .. } => ("providers keys list".into(), true, args.json),
            },
        },
        Some(Commands::Models { args, .. }) => ("models".into(), true, args.json),
        Some(Commands::Combos { args, .. }) => ("combos".into(), true, args.json),
        Some(Commands::Rates { command }) => match command {
            RateCommands::List { args, .. } => ("rates list".into(), true, args.json),
            RateCommands::Set { args, .. } => ("rates set".into(), true, args.json),
            RateCommands::Unset { args, .. } => ("rates unset".into(), true, args.json),
        },
        Some(Commands::Status(args)) => ("status".into(), true, args.json),
        Some(Commands::Costs(args)) => ("costs".into(), true, args.json),
        Some(Commands::Alias { command }) => match command {
            AliasCommands::Set { args, .. } => ("alias set".into(), false, args.json),
            AliasCommands::List(args) => ("alias list".into(), true, args.json),
        },
        Some(Commands::Proxy { command }) => match command {
            ProxyCommands::Add { args, .. } => ("proxy add".into(), false, args.json),
            ProxyCommands::List(args) => ("proxy list".into(), true, args.json),
            ProxyCommands::Remove { args, .. } => ("proxy remove".into(), false, args.json),
        },
        Some(Commands::Relay { command }) => match command {
            RelayCommands::WorkerScript { json } => ("relay worker-script".into(), false, *json),
        },
        Some(Commands::Env { command }) => {
            let (tool, args) = match command {
                EnvCommands::ClaudeCode { args, .. } => (ConnectTool::ClaudeCode, args),
                EnvCommands::Codex { args, .. } => (ConnectTool::Codex, args),
                EnvCommands::Cursor { args, .. } => (ConnectTool::Cursor, args),
                EnvCommands::Cline { args, .. } => (ConnectTool::Cline, args),
                EnvCommands::Opencode { args, .. } => (ConnectTool::OpenCode, args),
                EnvCommands::Openai { args, .. } => (ConnectTool::OpenAi, args),
            };
            (format!("env {}", tool.id()), false, args.json)
        }
        Some(Commands::Tui(args)) => ("tui".into(), true, args.args.json),
        Some(Commands::Mcp(args)) => ("mcp".into(), false, args.json),
        Some(Commands::Cache { command }) => match command {
            CacheCommands::Purge { json, .. } => ("cache purge".into(), false, *json),
            CacheCommands::Stats { json, .. } => ("cache stats".into(), true, *json),
        },
        Some(Commands::Update { json, .. }) => ("update".into(), false, *json),
    };
    if given && !supported {
        anyhow::bail!("--json is not supported for {what}; remove --json");
    }
    // `given` first: CommonArgs' --json is a clap global,
    // so one occurrence after the subcommand also fills the
    // top-level field — that is the subcommand's own flag,
    // not a top-level one. Only a top-level --json the
    // subcommand did not itself receive lands here.
    if cli.command.is_some() && cli.serve_opts.json && !given {
        if supported {
            anyhow::bail!(
                "--json before `{what}` would be ignored; put --json after the subcommand"
            );
        }
        anyhow::bail!("--json is not supported for {what}; remove --json");
    }
    Ok(())
}

fn dispatch(cli: Cli) -> Result<()> {
    reject_unsupported_json(&cli)?;
    if cli.command.is_some() {
        check_top_level_serve_flags(&cli)?;
    }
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
                cache_read_micros,
                cache_creation_micros,
                image_micros,
                speech_char_micros,
                transcription_second_micros,
                search_unit_micros,
                endpoint,
                args,
            } => cmd_rates_set(
                model,
                vibe_router_storage::Rates {
                    prompt_micros,
                    completion_micros,
                    cache_read_micros,
                    cache_creation_micros,
                    image_micros,
                    speech_char_micros,
                    transcription_second_micros,
                    search_unit_micros,
                },
                endpoint,
                args,
            ),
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
            RelayCommands::WorkerScript { json: _ } => cmd_relay_worker_script(),
        },
        Some(Commands::Env { command }) => match command {
            EnvCommands::ClaudeCode { endpoint, args } => {
                cmd_env_tool(ConnectTool::ClaudeCode, endpoint, args)
            }
            EnvCommands::Codex { endpoint, args } => {
                cmd_env_tool(ConnectTool::Codex, endpoint, args)
            }
            EnvCommands::Cursor { endpoint, args } => {
                cmd_env_tool(ConnectTool::Cursor, endpoint, args)
            }
            EnvCommands::Cline { endpoint, args } => {
                cmd_env_tool(ConnectTool::Cline, endpoint, args)
            }
            EnvCommands::Opencode { endpoint, args } => {
                cmd_env_tool(ConnectTool::OpenCode, endpoint, args)
            }
            EnvCommands::Openai { endpoint, args } => {
                cmd_env_tool(ConnectTool::OpenAi, endpoint, args)
            }
        },
        Some(Commands::Tui(args)) => cmd_tui(args),
        Some(Commands::Mcp(args)) => cmd_mcp(args),
        Some(Commands::Cache { command }) => match command {
            CacheCommands::Purge {
                endpoint,
                config,
                json: _,
            } => cmd_cache_purge(endpoint, config),
            CacheCommands::Stats {
                endpoint,
                config,
                json,
            } => cmd_cache_stats(endpoint, config, json),
        },
        Some(Commands::Update { check: _, json: _ }) => cmd_update_check(),
        None => cmd_serve(cli.serve_opts),
    }
}

/// Bounded non-blocking log writer (wave 90 incident
/// batch D): fmt events are buffered per event and handed
/// to a dedicated writer thread over a bounded channel,
/// so a slow/blocked stderr (full pipe, stalled journal)
/// can never stall a tokio worker — the incident's load
/// spike had every worker able to block on log I/O. A
/// full queue drops the line and counts it rather than
/// blocking; ordering is channel order. Zero new deps
/// (std channel + thread; tracing-appender is not in the
/// tree). Residual: lines still queued at process exit
/// may be lost, and drops are counted, not reported
/// (reporting would itself log).
struct NonBlockingLogWriter {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

/// One event's buffer; the send happens on drop, when
/// the fmt layer is done writing the event.
struct LogEventWriter {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
    buf: Vec<u8>,
}

impl std::io::Write for LogEventWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LogEventWriter {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        if self.tx.try_send(std::mem::take(&mut self.buf)).is_err() {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for NonBlockingLogWriter {
    type Writer = LogEventWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogEventWriter {
            tx: self.tx.clone(),
            dropped: self.dropped.clone(),
            buf: Vec::new(),
        }
    }
}

fn non_blocking_stderr() -> Option<NonBlockingLogWriter> {
    use std::io::Write as _;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1024);
    let writer = NonBlockingLogWriter {
        tx,
        dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let spawned = std::thread::Builder::new()
        .name("vibe-log-writer".to_string())
        .spawn(move || {
            let stderr = std::io::stderr();
            while let Ok(line) = rx.recv() {
                let mut handle = stderr.lock();
                let _ = handle.write_all(&line);
                let _ = handle.flush();
            }
        });
    spawned.ok().map(|_| writer)
}

/// The serve log filter from `RUST_LOG`, plus a warning
/// when the operator set a value that does not parse
/// (wave 108 batch C): a typo'd filter used to fall
/// back to the default silently, so the operator who
/// asked for debug/trace got info with no hint why.
/// The value itself is never echoed.
fn parse_log_filter(raw: Option<&str>) -> (EnvFilter, Option<&'static str>) {
    let default = || EnvFilter::new("info,vibe_router_server=info,vibe_router_routing=info");
    match raw {
        None => (default(), None),
        Some(value) if value.trim().is_empty() => (default(), None),
        Some(value) => match EnvFilter::try_new(value) {
            Ok(filter) => (filter, None),
            Err(_) => (
                default(),
                Some(
                    "warning: RUST_LOG is not a valid log filter; \
                     using the default info filter instead",
                ),
            ),
        },
    }
}

fn init_tracing() {
    let raw = std::env::var("RUST_LOG").ok();
    let (filter, warning) = parse_log_filter(raw.as_deref());
    if let Some(warning) = warning {
        warn_line(warning);
    }
    // Logs to stderr, banner to stdout (wave 83 batch C:
    // the fmt subscriber defaulted to stdout, so `serve >
    // banner.txt` captured every log line and ARCHITECTURE's
    // "process logs go to stderr" was false). warn_line and
    // main's error line already use stderr; emit() is the
    // only stdout path. The stderr write itself is
    // non-blocking (wave 90 incident batch D, see
    // NonBlockingLogWriter); direct stderr is only the
    // writer-thread spawn-failure fallback.
    match non_blocking_stderr() {
        Some(writer) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_writer(writer)
                .try_init();
        }
        None => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_writer(std::io::stderr)
                .try_init();
        }
    }
}

/// The config loader takes `&str`; a non-UTF8 path must error here
/// rather than fall back to the default file and silently load a
/// different configuration than the operator named.
fn config_path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "config path {} is not valid UTF-8; rename it or pass a UTF-8 path",
            sanitize_terminal(&path.display().to_string())
        )
    })
}

fn load_config_or_default(path: &Path) -> Result<AppConfig> {
    load_config_or_default_with_overrides(path, None, None)
}

/// The no-config warning, naming the *effective* host/port:
/// serve `--host`/`--port` overrides apply after this load,
/// so citing the built-in defaults sent the operator to the
/// wrong address (wave 78 batch C).
fn no_config_warning(path: &Path, host: Option<&str>, port: Option<u16>) -> String {
    let defaults = vibe_router_config::ServerConfig::default();
    format!(
        "warning: config file {} not found; using minimal empty configuration \
         (effective: {}:{}, database {})",
        sanitize_terminal(&path.display().to_string()),
        sanitize_terminal(host.unwrap_or(&defaults.host)),
        port.unwrap_or(defaults.port),
        vibe_router_config::StorageConfig::default().sqlite_path
    )
}

fn load_config_or_default_with_overrides(
    path: &Path,
    host: Option<&str>,
    port: Option<u16>,
) -> Result<AppConfig> {
    // Presence is judged by symlink_metadata, not exists()
    // (wave 80 batch C): exists() follows the link, so a
    // broken symlink at the default config path read as
    // "no config" and silently started empty. A symlink
    // present at the path is an intended config; a broken
    // one is a loud error naming the path.
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() && !path.exists() {
                anyhow::bail!(
                    "config file {} is a broken symlink (its target does not exist); \
                     fix the link or remove it to start with the empty configuration",
                    sanitize_terminal(&path.display().to_string())
                );
            }
            AppConfig::load(config_path_str(path)?).with_context(|| {
                format!(
                    "Failed to load config from {}",
                    sanitize_terminal(&path.display().to_string())
                )
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if path != Path::new(DEFAULT_CONFIG) {
                anyhow::bail!(
                    "Config file not found: {}",
                    sanitize_terminal(&path.display().to_string())
                );
            }
            // warn_line, not tracing: non-serve commands never init
            // tracing, so a tracing::warn here was invisible and the
            // command fabricated an empty-config answer silently.
            warn_line(&no_config_warning(path, host, port));
            Ok(AppConfig::minimal())
        }
        Err(e) => anyhow::bail!(
            "cannot stat config file {}: {e}",
            sanitize_terminal(&path.display().to_string())
        ),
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
    /// Where the config was loaded from, and the file's stamp at
    /// load time: the long-lived MCP process compares stamps per
    /// tool call and reloads on change instead of serving the
    /// startup snapshot forever. Empty path in test fixtures
    /// disables reloading.
    config_path: PathBuf,
    config_stamp: Option<ConfigStamp>,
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
    // Stamp BEFORE the load (like serve): an edit landing during
    // the load then differs from the stamp and is picked up on
    // the next MCP tool call instead of being silently absorbed.
    let config_stamp = ConfigStamp::read(path);
    let config_existed = std::fs::symlink_metadata(path).is_ok();
    let mut cfg = load_config_or_default(path)?;
    let hardware = vibe_router_core::HardwareProfile::detect(None);
    cfg.storage.sqlite_path = expand_config_path(&hardware, path, &cfg.storage.sqlite_path);
    Ok(CliConfig {
        cfg,
        config_existed,
        hardware,
        config_path: path.to_path_buf(),
        config_stamp,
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
            "no config file and no database at {}: refusing to {what} against \
             invented defaults — pass -c <config> or run `serve` first",
            sanitize_terminal(path)
        );
    }
    if matches!(access, DbAccess::Read | DbAccess::WriteExisting) && !db_exists {
        anyhow::bail!(
            "database {} does not exist: refusing to create it for a read \
             (an empty database would fabricate zero totals) — run `serve` first",
            sanitize_terminal(path)
        );
    }
    if let Some(warning) = portable_write_warning(cli, access) {
        warn_line(&warning);
    }
    Ok(())
}

/// The portable RAM-first clobber warning for a direct write, if
/// it applies. Returned as a value so the MCP surface can append
/// it to the tool result — stderr alone is invisible to MCP
/// clients, which then believed the write was unconditionally
/// safe while a running server's next snapshot would refuse.
fn portable_write_warning(cli: &CliConfig, access: DbAccess) -> Option<String> {
    if matches!(access, DbAccess::Write | DbAccess::WriteExisting)
        && cli.hardware.memory_first_storage
    {
        Some(format!(
            "warning: portable RAM-first mode: a running server holds {} in RAM \
             and snapshots it periodically — this direct write will make its next \
             snapshot refuse (portable state then stops persisting until it \
             restarts and re-hydrates); prefer the server's admin API while it runs",
            sanitize_terminal(cli.cfg.storage.sqlite_path.trim())
        ))
    } else {
        None
    }
}

/// Client endpoint for cache/env commands: the explicit flag wins,
/// otherwise the config's host/port (previously hardcoded
/// 127.0.0.1:20128, so a server on any other port was unreachable
/// without the flag the help implied was optional). Wildcard binds
/// map to loopback; IPv6 literals are bracketed. An explicit
/// endpoint is returned verbatim (trailing slashes trimmed):
/// the one trailing `/v1` segment the banner spelling carries
/// is stripped exactly once, by the validator/renderer every
/// consumer applies ([`validate_cli_endpoint`] /
/// `render_connect_snippet`) — stripping here too ate a
/// reverse-proxy prefix that itself ends in `/v1`
/// (`/router/v1/v1` rooted at `/router`, wave 110 batch C).
fn resolve_endpoint(explicit: Option<String>, cfg: &AppConfig) -> String {
    if let Some(endpoint) = explicit {
        return endpoint.trim_end_matches('/').to_string();
    }
    // One rendering rule, shared with `GET /api/status`:
    // `endpoint_url` brackets IPv6 hosts and maps wildcards to
    // loopback; the client base drops its `/v1` suffix.
    cfg.endpoint_url()
        .strip_suffix("/v1")
        .unwrap_or_default()
        .to_string()
}

/// Apply the serve `--host`/`--port` flags over a loaded config.
/// Startup and hot reload both go through here: reload loads the
/// raw file, so without reapplying, the restart-only check
/// compared the file's host/port against the overridden built
/// bind and warned `server.host/port` on every reload (and a
/// bracketed `--host [::1]` never matched the normalized form).
fn apply_serve_overrides(cfg: &mut AppConfig, host: Option<&str>, port: Option<u16>) -> Result<()> {
    cfg.apply_host_port_overrides(host, port)
        .map_err(|e| anyhow::anyhow!(e))
}

/// Render the serve banner box sized to its widest line (the
/// Endpoint line used to overflow the fixed-width box whenever
/// the bound address was longer than the assumed one).
/// Serve banner title, versioned from the crate version so it
/// cannot drift from `--version` (it was a hardcoded `v0.1.0`).
fn banner_title() -> String {
    format!("VIBE ROUTER v{}", env!("CARGO_PKG_VERSION"))
}

/// The banner's storage value. A blank `sqlite_path`
/// (wave 76 batch B) used to render an empty Storage line
/// while the server actually ran on an in-memory store —
/// state the ephemeral truth instead.
fn storage_banner_value(sqlite_path: &str, memory_first: bool) -> String {
    let path = sqlite_path.trim();
    if path.is_empty() || path == ":memory:" {
        ":memory: (ephemeral, nothing persists)".to_string()
    } else if memory_first {
        format!("{path} (RAM-First, Zero-Wear)")
    } else {
        path.to_string()
    }
}

/// The banner's Auth line (wave 83 batch C): it stated
/// only inference auth, so a distinct admin key (dashboard
/// locked, inference open — or the reverse) was misstated
/// as simply open/keyed. Both surfaces are named, and the
/// fallback (admin accepts the inference keys) is stated
/// as such instead of implying a distinct dashboard key.
/// `(inference_keyed, admin_keyed)` is one auth-pair
/// snapshot (`AppState::auth_flags`).
fn auth_banner_lines((inference_keyed, admin_keyed): (bool, bool)) -> [String; 2] {
    let inference = if inference_keyed {
        "inference API key required"
    } else {
        "inference open (no API key required)"
    };
    let admin = match (inference_keyed, admin_keyed) {
        (_, true) => "dashboard admin key required",
        (true, false) => "dashboard admin accepts the inference keys",
        (false, false) => "dashboard admin open (no key required)",
    };
    [
        format!("Auth:      {inference}"),
        format!("           {admin}"),
    ]
}

/// Centre the banner title over the final box width
/// (wave 119 batch C): serve pre-padded the title to 58
/// cells, then measured the box width over lines
/// including that placeholder, so the pad centred the
/// title over 58 while the rendered box was the longest
/// real line (49) — the title sat five cells right of
/// centre, unlike the README example. The width is the
/// longest non-title line (or the title itself).
fn center_banner_title(lines: &mut [String], title: &str) {
    if lines.is_empty() {
        return;
    }
    let width = lines
        .iter()
        .skip(1)
        .map(|line| display_width(line))
        .max()
        .unwrap_or(0)
        .max(display_width(title));
    let pad = width.saturating_sub(display_width(title)) / 2;
    lines[0] = format!("{}{title}", " ".repeat(pad));
}

fn render_banner(lines: &[String]) -> String {
    // Lines embed config values (storage path, profile): make
    // them terminal-inert and measure in display cells so wide
    // characters do not push the right border out of line.
    let lines: Vec<String> = lines.iter().map(|l| sanitize_terminal(l)).collect();
    let width = lines.iter().map(|l| display_width(l)).max().unwrap_or(0);
    let mut out = String::new();
    out.push_str(&format!("┌{}┐\n", "─".repeat(width + 2)));
    for (i, line) in lines.iter().enumerate() {
        if i == 1 {
            out.push_str(&format!("├{}┤\n", "─".repeat(width + 2)));
        }
        out.push_str(&format!("│ {} │\n", pad_display(line, width)));
    }
    out.push_str(&format!("└{}┘", "─".repeat(width + 2)));
    out
}

/// Tokio worker count for `serve` (wave 97 batch B):
/// one per core, floored at 8 so a small/loaded host
/// always has a worker free to answer health/assignment
/// while inference ingress prep (synchronous CPU)
/// occupies the others. Unknown parallelism reads as
/// the floor. Extra workers park; they cost stack
/// reserve, not CPU.
fn worker_thread_count(parallelism: Option<usize>) -> usize {
    parallelism.unwrap_or(8).max(8)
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

/// One Vibe Local discovery pass: scan/reconcile, then purge
/// the prompt cache only when discovery actually changed routing
/// identity (node appeared/vanished/moved) — not on every 15s
/// rescan — and refresh declared rates (discovered declarations
/// may state prices; pricing must see them).
async fn discovery_pass(state: &AppState, tracked: &mut std::collections::HashSet<String>) {
    let before = state.registry.identity_fingerprint();
    vibe_router_providers::discovery::scan_and_reconcile(&state.registry, tracked).await;
    state.purge_cache_on_identity_change(&before);
    state.refresh_declared_rates();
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
                    "{} (valid: auto, vps, portable, workstation; aliases: low-ram, disk-first, ram-first, usb, desktop, server)",
                    sanitize_terminal(&e.to_string())
                )
            }),
    }
}

/// Identity of the config file at a moment: mtime, length,
/// a content hash, and (wave 87 batch C) mode, dev/ino,
/// and ctime. Mtime alone misses edits that preserve the
/// timestamp (touch -r, some editors, coarse filesystem
/// ticks, a same-tick rewrite), so the watcher compares
/// content; content alone missed a chmod 600 -> 644 (the
/// config became world-readable and nobody re-warned) and
/// a same-content replacement. Mode/identity/ctime are
/// Unix-only (`None` elsewhere, where content+mtime still
/// judge).
#[derive(Clone, PartialEq, Eq, Debug)]
struct ConfigStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    hash: u64,
    mode: Option<u32>,
    dev_ino: Option<(u64, u64)>,
    ctime: Option<(i64, i64)>,
}

impl ConfigStamp {
    fn from_metadata(metadata: &std::fs::Metadata, len: u64, hash: u64) -> Self {
        #[cfg(unix)]
        let (mode, dev_ino, ctime) = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            (
                Some(metadata.permissions().mode() & 0o7777),
                Some((metadata.dev(), metadata.ino())),
                Some((metadata.ctime(), metadata.ctime_nsec())),
            )
        };
        #[cfg(not(unix))]
        let (mode, dev_ino, ctime) = (None, None, None);
        Self {
            modified: metadata.modified().ok(),
            len,
            hash,
            mode,
            dev_ino,
            ctime,
        }
    }

    /// Stamp the file as it is now; `None` when it cannot be
    /// read (absent/unreadable is itself a state to compare).
    /// An over-cap file stamps from metadata alone (wave 39
    /// audit L3): length + mtime, hash 0, content never read
    /// — the watcher still attempts it and the load refuses
    /// it at the same cap.
    fn read(path: &Path) -> Option<Self> {
        // Open through the shared regular-file opener
        // (wave 87 batch C): metadata-check-then-open let a
        // path swapped for a FIFO block the watcher forever
        // in open. A FIFO/device stamps as absent; the
        // stamp then differs from the live one, the reload
        // attempt runs, and `AppConfig::load` refuses it
        // loudly naming the path. Metadata judged is the
        // opened handle's.
        let file = vibe_router_core::open_regular_file(path).ok()?;
        let metadata = file.metadata().ok()?;
        if metadata.len() > vibe_router_config::MAX_CONFIG_BYTES {
            return Some(Self::from_metadata(&metadata, metadata.len(), 0));
        }
        // Capped read (wave 40 audit A2): read at most
        // cap+1; a file growing past the cap after the
        // metadata gate stamps from the handle's fresh
        // metadata alone, exactly like the static over-cap
        // case.
        let bytes = {
            use std::io::Read;
            let mut bytes = Vec::new();
            (&file)
                .take(vibe_router_config::MAX_CONFIG_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            bytes
        };
        if bytes.len() as u64 > vibe_router_config::MAX_CONFIG_BYTES {
            // Fresh metadata from the same handle, not the
            // path (which may name a different file now).
            let metadata = file.metadata().ok()?;
            return Some(Self::from_metadata(&metadata, metadata.len(), 0));
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Some(Self::from_metadata(
            &metadata,
            bytes.len() as u64,
            hasher.finish(),
        ))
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
    /// Stamp whose load/swap failure was already logged. The
    /// outer `Option` is "has warned at all": a deleted file's
    /// stamp is `None`, and with a plain `Option<ConfigStamp>`
    /// a fresh watcher's first `record_failure(None)` compared
    /// equal to the initial `None` and never warned (wave 38
    /// audit) — deletion was the one failure nobody heard about.
    warned: Option<Option<ConfigStamp>>,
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
    /// should log it (first failure for this stamp only —
    /// including a fresh watcher's first `None`, a deletion).
    fn record_failure(&mut self, stamp: Option<ConfigStamp>) -> bool {
        if self.warned.as_ref() == Some(&stamp) {
            return false;
        }
        self.warned = Some(stamp);
        true
    }

    /// Whether the live config came from a file that existed:
    /// its later deletion is a failure to surface, never a
    /// silent fall back to defaults.
    fn loaded_existed(&self) -> bool {
        self.loaded.is_some()
    }
}

/// Loopback addresses for a `localhost` / `*.localhost`
/// bind name (one trailing root dot allowed), resolved
/// locally without DNS: the localhost TLD is reserved for
/// loopback (RFC 6761), and a wildcard resolver answering
/// `localhost.` with a public address must not turn a
/// loopback bind into a network bind (wave 80 batch C).
/// Both families are named; serve warns and continues if
/// one family cannot bind.
fn localhost_bind_addrs(host: &str, port: u16) -> Option<Vec<std::net::SocketAddr>> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        Some(vec![
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        ])
    } else {
        None
    }
}

/// Bound on bind-host DNS resolution at startup (wave
/// 92 batch B). Generous for a slow resolver, finite so
/// startup cannot hang on one.
const BIND_DNS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run a blocking job on a side thread, giving up after
/// `timeout` (wave 108 batch C): `config validate`
/// resolved the bind host synchronously with no bound,
/// so a wedged resolver hung validate forever while
/// serve bounded the same lookup at `BIND_DNS_TIMEOUT`.
/// The abandoned thread may finish later; its result is
/// discarded, exactly as serve discards a timed-out
/// `lookup_host`.
fn run_bounded<T: Send + 'static>(
    timeout: std::time::Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    // The job rides in a take-once slot so a spawn
    // failure can recover and run it inline instead of
    // reporting a timeout that never happened.
    let slot = Arc::new(std::sync::Mutex::new(Some(job)));
    let thread_slot = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("vibe-bind-lookup".to_string())
        .spawn(move || {
            if let Some(job) = thread_slot.lock().ok().and_then(|mut g| g.take()) {
                let _ = tx.send(job());
            }
        });
    match spawned {
        Ok(_) => rx.recv_timeout(timeout).ok(),
        Err(_) => slot.lock().ok().and_then(|mut g| g.take()).map(|job| job()),
    }
}

/// Bind every resolved address (wave 92 batch B).
/// `AddrInUse` on ANY address fails startup: another
/// process already serves that family/address, and
/// serving the remaining addresses would split-brain —
/// clients resolving to the taken address reach the
/// other instance (separate health/cache/registry over
/// possibly the same database) while the rest reach
/// this one, with only a warning in the log. Other
/// per-address errors (address not assigned here, family
/// unsupported) keep the warn-and-serve-the-rest
/// tolerance: nothing else is serving there, so no
/// split-brain, and a hostname naming an address this
/// host does not own must not brick startup. All
/// addresses failing is the bind error, as before.
/// Listeners already bound are dropped on failure, so a
/// refused start leaves no socket held.
async fn bind_all_resolved(
    addrs: &[std::net::SocketAddr],
    bind_addr: &str,
) -> Result<Vec<tokio::net::TcpListener>> {
    let mut listeners = Vec::new();
    let mut bind_errors = Vec::new();
    for addr in addrs {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => listeners.push(listener),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                anyhow::bail!(
                    "Server failed to bind to {bind_addr}: {addr}: {e}; another process already serves this address, and serving only the remaining resolved addresses would split traffic between two instances — stop the other process or change server.host/port"
                );
            }
            Err(e) => bind_errors.push(format!("{addr}: {e}")),
        }
    }
    if listeners.is_empty() {
        anyhow::bail!(
            "Server failed to bind to {bind_addr}: {}",
            bind_errors.join("; ")
        );
    }
    for error in &bind_errors {
        tracing::warn!("could not bind {error}; serving on the remaining resolved addresses");
    }
    Ok(listeners)
}

/// Resolve the configured bind host to every address it
/// names (wave 78 batch C): `localhost` is both `::1` and
/// `127.0.0.1`, and binding only the first resolution
/// silently refused the other family. IP literals resolve
/// to themselves without DNS.
async fn resolve_bind_addrs(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    if let Some(addrs) = localhost_bind_addrs(host, port) {
        return Ok(addrs);
    }
    let mut addrs: Vec<std::net::SocketAddr> = Vec::new();
    // Bounded DNS (wave 92 batch B): a wedged resolver
    // must not hang startup forever. The lookup itself
    // runs on tokio's blocking pool and may finish after
    // the timeout; its result is simply discarded.
    let resolved = tokio::time::timeout(BIND_DNS_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
            "cannot resolve bind host `{host}`: DNS lookup timed out after {BIND_DNS_TIMEOUT:?}"
        )
        })?
        .map_err(|e| anyhow::anyhow!("cannot resolve bind host `{host}`: {e}"))?;
    for addr in resolved {
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    if addrs.is_empty() {
        anyhow::bail!("bind host `{host}` resolved to no addresses");
    }
    Ok(addrs)
}

/// Usable base URL for a bound address in the banner:
/// wildcard binds map to loopback (same family), IPv6 is
/// bracketed — `http://0.0.0.0:port/v1` is not an endpoint
/// anyone can call (wave 78 batch C; mirrors
/// `AppConfig::endpoint_url` / the CLI endpoint resolver).
fn banner_base_url(bound: std::net::SocketAddr) -> String {
    use std::net::IpAddr;
    match bound.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            format!("http://127.0.0.1:{}", bound.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => format!("http://[::1]:{}", bound.port()),
        IpAddr::V6(v6) => format!("http://[{v6}]:{}", bound.port()),
        IpAddr::V4(v4) => format!("http://{v4}:{}", bound.port()),
    }
}

/// Outcome of the serve-time instance lock (wave 78 batch
/// C): two instances on one database split-brain silently
/// (separate in-memory health/cache/registry over shared
/// rows). A pid lockfile (`<db>.lock`) beside the
/// canonical database path: `File::try_lock` needs Rust
/// 1.89, above this workspace's 1.85 MSRV, so the
/// lockfile is the mechanism. A lockfile naming a dead
/// pid is stale and reclaimed; one naming a live pid
/// warns loudly but never refuses — an existing
/// two-instance setup must not break. (A recycled pid can
/// false-positive the warning; it is warn-only by design.)
///
/// Race hardening (wave 87 batch C): the pid is written
/// to a temp file and hard-linked into place, so the
/// lockfile never exists empty (a peer observing the old
/// create-then-write window judged it stale garbage,
/// deleted it, and both processes held the lock). Stale
/// reclaim renames to a unique trash name and verifies
/// the renamed file is the one observed before deleting
/// it (a plain remove could delete a peer's fresh lock).
/// Holder reads are bounded regular-file reads (a FIFO
/// lockfile hung startup). The lock anchors to the
/// canonical database path, so symlinked/relative
/// spellings of one database share one lock.
enum InstanceLock {
    /// Lock held; keep the guard alive for the whole serve.
    Held(InstanceLockGuard),
    /// Another live instance holds it (pid when readable).
    Contended { holder_pid: Option<String> },
    /// Lock could not be taken for a non-contention reason.
    Unavailable { reason: String },
    /// Ephemeral storage: nothing shared, nothing to lock.
    Ephemeral,
}

/// Removes the lockfile on drop, only if it still names
/// this process and is still the file that was linked in
/// (a reclaimer may have replaced it).
struct InstanceLockGuard {
    lock_path: String,
    pid: u32,
    identity: Option<(u64, u64)>,
}

impl Drop for InstanceLockGuard {
    fn drop(&mut self) {
        remove_lock_if_matches(&self.lock_path, self.pid, self.identity);
    }
}

fn pid_is_alive(pid: u32) -> bool {
    // Shared core probe via sysinfo (wave 80 batch C): the
    // old /proc/{pid} check does not exist on macOS, so a
    // live holder's lockfile read as stale there and was
    // deleted. No unsafe code, no new dependency.
    vibe_router_core::pid_is_alive(pid)
}

/// `(dev, ino)` of `path` on Unix; `None` elsewhere or
/// when it cannot be stat'ed.
fn lock_identity(path: &str) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// What a lockfile currently says: the holder pid when
/// the bounded regular-file read yields digits, the raw
/// trimmed content (for reclaim verification), and the
/// file identity. A FIFO/oversized/unreadable lockfile
/// reads as no pid and no raw content — never a hang.
struct ObservedLock {
    pid: Option<String>,
    raw: Option<String>,
    identity: Option<(u64, u64)>,
}

fn observe_lock(lock_path: &str) -> ObservedLock {
    use std::io::Read;
    let identity = lock_identity(lock_path);
    let raw = vibe_router_core::open_regular_file(Path::new(lock_path))
        .ok()
        .and_then(|file| {
            let mut text = String::new();
            file.take(65).read_to_string(&mut text).ok()?;
            (text.len() <= 64).then(|| text.trim().to_string())
        });
    let pid = raw
        .clone()
        .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()));
    ObservedLock { pid, raw, identity }
}

/// Unique sidecar name beside the lockfile (temp/trash):
/// pid plus a process counter, so concurrent reclaimers
/// and same-process contenders never share a name.
fn unique_lock_sidecar(lock_path: &str, kind: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{lock_path}.{kind}.{}.{n}", std::process::id())
}

/// Create the lockfile with the pid already in it:
/// write a temp file, then hard-link it into place
/// (atomic create-or-AlreadyExists with complete
/// content). Filesystems without hard links (FAT
/// portable media) fall back to create_new + write,
/// which reopens the empty-file window on those
/// filesystems only.
fn create_lock_atomically(lock_path: &str, pid: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut temp = None;
    for _ in 0..4 {
        let candidate = unique_lock_sidecar(lock_path, "tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(mut file) => {
                write!(file, "{pid}")?;
                drop(file);
                temp = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let Some(temp) = temp else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "lock temp name kept colliding",
        ));
    };
    match std::fs::hard_link(&temp, lock_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&temp);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&temp);
            Err(e)
        }
        Err(_) => {
            // No hard links here: fall back to the plain
            // create_new shape.
            let _ = std::fs::remove_file(&temp);
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(lock_path)?;
            write!(file, "{pid}")
        }
    }
}

/// Remove the lockfile only if it is still the observed
/// holder's file: rename to trash, verify, delete — or
/// restore by hard link when the renamed file turns out
/// to be a newer lock that landed in the race window.
fn remove_lock_if_matches(lock_path: &str, pid: u32, identity: Option<(u64, u64)>) {
    let observed = observe_lock(lock_path);
    if observed.pid.as_deref() != Some(pid.to_string().as_str()) {
        return;
    }
    if identity.is_some() && observed.identity != identity {
        return;
    }
    let trash = unique_lock_sidecar(lock_path, "trash");
    if std::fs::rename(lock_path, &trash).is_err() {
        return;
    }
    let trashed = observe_lock(&trash);
    let same = trashed.pid == observed.pid
        && trashed.raw == observed.raw
        && (identity.is_none() || trashed.identity == identity);
    if same || std::fs::hard_link(&trash, lock_path).is_ok() {
        let _ = std::fs::remove_file(&trash);
    } else {
        tracing::warn!(
            lock = %lock_path,
            trash = %trash,
            "instance lock changed during release and could not be restored; \
             leaving the renamed lockfile in place"
        );
    }
}

/// The lockfile path for a database path: beside the
/// canonical database file, so a symlinked database, a
/// symlinked parent directory, and `./` spellings all
/// share one lock. A not-yet-created database
/// canonicalizes through its parent directory.
fn canonical_lock_path(sqlite_path: &str) -> String {
    let db = Path::new(sqlite_path);
    let canonical_db = std::fs::canonicalize(db).ok().or_else(|| {
        let parent = db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let file_name = db.file_name()?;
        std::fs::canonicalize(parent)
            .ok()
            .map(|dir| dir.join(file_name))
    });
    match canonical_db {
        Some(db) => format!("{}.lock", db.display()),
        None => format!("{sqlite_path}.lock"),
    }
}

fn acquire_instance_lock(sqlite_path: &str) -> InstanceLock {
    let path = sqlite_path.trim();
    if path.is_empty() || path == ":memory:" {
        return InstanceLock::Ephemeral;
    }
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return InstanceLock::Unavailable {
                    reason: format!("cannot create {}: {e}", parent.display()),
                };
            }
            tracing::warn!(
                parent = %parent.display(),
                database = %path,
                "created missing database parent directories"
            );
        }
    }
    let lock_path = canonical_lock_path(path);
    let pid = std::process::id();
    // Bounded attempts: create, or observe + reclaim a
    // stale lock and retry. A peer winning any race turns
    // the next attempt into a live-holder contention.
    for attempt in 0..4 {
        match create_lock_atomically(&lock_path, pid) {
            Ok(()) => {
                return InstanceLock::Held(InstanceLockGuard {
                    identity: lock_identity(&lock_path),
                    lock_path,
                    pid,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let observed = observe_lock(&lock_path);
                let holder = observed.pid.clone();
                let holder_alive = holder
                    .as_deref()
                    .and_then(|t| t.parse::<u32>().ok())
                    .is_some_and(pid_is_alive);
                if holder_alive || attempt == 3 {
                    return InstanceLock::Contended { holder_pid: holder };
                }
                // Stale: holder is gone (or the file is
                // unreadable garbage). Rename to trash and
                // verify it is the file observed before
                // deleting: a peer may have reclaimed first
                // and linked its own fresh lock, which a
                // plain remove would delete under it.
                let trash = unique_lock_sidecar(&lock_path, "trash");
                match std::fs::rename(&lock_path, &trash) {
                    Ok(()) => {
                        let trashed = observe_lock(&trash);
                        if trashed.raw == observed.raw && trashed.identity == observed.identity {
                            tracing::warn!(
                                lock = %lock_path,
                                holder_pid = holder.as_deref().unwrap_or("unknown"),
                                "reclaiming stale instance lock (holder not running)"
                            );
                            let _ = std::fs::remove_file(&trash);
                        } else if std::fs::hard_link(&trash, &lock_path).is_ok() {
                            // Stole a newer lock: put it back
                            // and let the next attempt judge
                            // its (live) holder.
                            let _ = std::fs::remove_file(&trash);
                        } else {
                            tracing::warn!(
                                lock = %lock_path,
                                trash = %trash,
                                "instance lock changed during stale reclaim and \
                                 could not be restored; leaving the renamed \
                                 lockfile in place"
                            );
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // A peer reclaimed/removed it first;
                        // retry the create.
                    }
                    Err(e) => {
                        return InstanceLock::Unavailable {
                            reason: format!("cannot reclaim stale lock {lock_path}: {e}"),
                        };
                    }
                }
            }
            Err(e) => {
                return InstanceLock::Unavailable {
                    reason: format!("cannot create {lock_path}: {e}"),
                };
            }
        }
    }
    InstanceLock::Unavailable {
        reason: format!("cannot create {lock_path}"),
    }
}

fn cmd_serve(args: ServeArgs) -> Result<()> {
    init_tracing();
    // Stamp BEFORE the initial load: the watcher seeds from
    // this, so an edit landing between load and watcher spawn
    // is still seen (its stamp differs from the seed).
    let initial_config_stamp = ConfigStamp::read(&args.config);
    let mut cfg =
        load_config_or_default_with_overrides(&args.config, args.host.as_deref(), args.port)?;

    let profile_override = parse_profile_override(args.profile.as_deref())?;
    let hardware_profile = vibe_router_core::HardwareProfile::detect(profile_override);

    if hardware_profile.is_portable {
        vibe_router_core::setup_portable_temp(hardware_profile.portable_root.as_deref());
    }

    // Expand {{PORTABLE_ROOT}} in database and config paths
    cfg.storage.sqlite_path =
        expand_config_path(&hardware_profile, &args.config, &cfg.storage.sqlite_path);

    // Kept for the hot-reload watcher, which must reapply the
    // same overrides over each fresh file load.
    let serve_host = args.host.clone();
    let serve_port = args.port;
    apply_serve_overrides(&mut cfg, serve_host.as_deref(), serve_port)?;

    // Key hygiene at startup (wave 78 batch C): short /
    // duplicate / admin-identical keys warned only in
    // `config validate` and served silently otherwise.
    for warning in vibe_router_config::key_hygiene_warnings(&cfg, vibe_router_core::lookup_env_var)
    {
        tracing::warn!("{warning}");
    }
    // Dead-field warning (wave 83 batch C): an explicit
    // server.log_dir is ignored — say so at startup, like
    // `config validate` does, instead of letting the
    // operator believe log files land there.
    if let Some(warning) = vibe_router_config::log_dir_warning(&cfg) {
        tracing::warn!("{warning}");
    }
    // Secret-file permissions at startup (wave 84 batch
    // C, write bits wave 88 batch A): a group/world
    // readable-or-writable config (literal keys) or
    // `file:` secret served with no hint that other local
    // accounts could read or modify the keys. Warning
    // only, same
    // wording as `config validate`.
    emit_secret_permission_warnings(&secret_permission_warnings(
        &cfg,
        args.config.exists().then_some(args.config.as_path()),
    ));

    let bind_addr = cfg.bind_addr();
    let bind_host = cfg.server.host.clone();
    let bind_port = cfg.server.port;
    let config_path = if args.config.exists() {
        Some(args.config.display().to_string())
    } else {
        None
    };
    let args_config_display = sanitize_terminal(&args.config.display().to_string());

    // Explicit worker sizing (wave 90 incident batch D):
    // the plain multi-thread default is one worker per
    // core, which on a small/loaded host left too few
    // workers to answer health/models while inference and
    // storage waits occupied them (load 14.5, health
    // timed out). Floor of 8 workers (wave 97 batch B,
    // raised from 4: live 2026-12-24 05:25 Tehran
    // assignment timed out under load ~10 while the unit
    // stayed active; inference ingress prep is
    // synchronous CPU on the worker, so with every worker
    // inside a prep segment a probe task queues for the
    // whole segment — extra mostly-parked workers let
    // the OS schedule a probe thread instead), and a
    // bounded blocking pool (tokio's 512 default lets
    // spawn_blocking scans pile up threads behind the
    // SQLite mutex).
    let worker_threads =
        worker_thread_count(std::thread::available_parallelism().map(|n| n.get()).ok());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(64)
        .enable_all()
        .build()
        .context("Failed to build Tokio runtime")?;

    rt.block_on(async move {
        // Bind BEFORE building state (wave 76 batch B):
        // AppState::build opens and migrates the SQLite
        // database, so a start that failed to bind had
        // already created/mutated the DB file. A failed
        // bind now leaves no side effects; a failed build
        // drops the listener.
        // Bind every resolved address (hostname binds name
        // several): AddrInUse on any fails startup (no
        // split-brain partial serve), other per-address
        // failures warn and the rest serve; all failing is
        // the bind error (see `bind_all_resolved`).
        let addrs = resolve_bind_addrs(&bind_host, bind_port).await?;
        let listeners = bind_all_resolved(&addrs, &bind_addr).await?;
        // No public exposure without auth (wave 78 batch E):
        // refuse open serving on a non-loopback listener here,
        // before the instance lock and before AppState::build
        // opens/migrates the database, so the refused start
        // leaves no side effects. `serve_many` re-checks
        // authoritatively. Only the no-key-sources-at-all case
        // is judged here: a configured `api_key_env` name is
        // resolved (or loudly errored) by the auth build, and
        // admin keys alone do not count as inference auth.
        if !cfg.server.allow_open_non_loopback
            && !cfg.server.api_keys.iter().any(|k| !k.trim().is_empty())
            && cfg.server.api_key_env.is_empty()
        {
            if let Some(addr) = listeners
                .iter()
                .filter_map(|l| l.local_addr().ok())
                .find(|addr| !addr.ip().is_loopback())
            {
                anyhow::bail!(
                    "refusing to serve open (no inference API keys configured) \
                     on non-loopback address {addr}: anyone on the network \
                     could use it. Set server.api_keys (or server.api_key_env) \
                     to require auth, bind to loopback, or opt in explicitly \
                     with server.allow_open_non_loopback = true if something \
                     else bounds who can reach the port"
                );
            }
        }
        // Instance lock after the bind (a failed bind leaves
        // no side effects), before the DB opens.
        let _instance_lock = match acquire_instance_lock(&cfg.storage.sqlite_path) {
            InstanceLock::Held(file) => Some(file),
            InstanceLock::Ephemeral => None,
            InstanceLock::Contended { holder_pid } => {
                tracing::warn!(
                    database = %cfg.storage.sqlite_path,
                    holder_pid = holder_pid.as_deref().unwrap_or("unknown"),
                    "another vibe-router instance is already serving database {}; \
                     two instances on one database split health/cache/registry \
                     state — stop one of them (continuing to serve)",
                    cfg.storage.sqlite_path
                );
                warn_line(&format!(
                    "warning: another vibe-router instance{} is already serving \
                     database {}; two instances on one database split \
                     health/cache/registry state — stop one of them",
                    holder_pid
                        .as_deref()
                        .map(|pid| format!(" (pid {pid})"))
                        .unwrap_or_default(),
                    sanitize_terminal(&cfg.storage.sqlite_path)
                ));
                None
            }
            InstanceLock::Unavailable { reason } => {
                tracing::warn!(
                    database = %cfg.storage.sqlite_path,
                    "instance lock unavailable ({reason}); cannot detect a second \
                     instance on this database"
                );
                None
            }
        };
        let state = Arc::new(
            AppState::build(&cfg, profile_override)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .with_config_path(config_path.clone()),
        );

        // Every background producer (catalog, portable
        // snapshot, config reload, health, measured-stats,
        // discovery) is retained here, never detached:
        // shutdown aborts them at its start and joins them
        // before the deferred-record drain / snapshot sync /
        // writer flush barriers, so none can write after a
        // barrier has passed (a catalog snapshot saved after
        // the final sync, a reload swapping mid-drain) and
        // lose the write silently. Declared before
        // `serve_many` so the catalog loop spawns first
        // (wave 94 batch B, see its comment).
        let mut background_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        // Remote model catalog (Vibe_Radar): an initial non-fatal sync on
        // startup, then a periodic refresh that merges advertised models,
        // registers new public providers, and rebuilds the `daily-free` combo.
        // The snapshot replay stays in this background loop
        // rather than synchronously before serving (wave 87
        // batch C): replay runs the catalog SSRF
        // prevalidation, which resolves provider hostnames
        // over DNS, so replaying inline could stall startup
        // on a slow resolver. The loop is spawned before
        // `serve_many` (wave 94 batch B) so the replay
        // claims the storage connection before the evidence
        // warm inside `serve_many` queues its aggregates /
        // proven scans on the same mutex — replay used to
        // start after the banner and every other producer,
        // behind both scans. Readiness can still go green
        // before catalog providers register; gating
        // readiness on that is an owner decision, and the
        // probe docs say green is not inference-ready.
        if let Some(url) = cfg.server.remote_catalog_url.clone() {
            // Label assignment payloads catalog-pending
            // until the first replay attempt completes
            // (wave 97 batch B): tier/quality nulls in
            // that window are not stated-unknown.
            state.set_catalog_replay_pending(true);
            let cat_state = state.clone();
            let interval = cfg.server.remote_catalog_interval_secs.max(30);
            background_tasks.push(tokio::spawn(async move {
                let mut client: Option<reqwest::Client> = None;
                let mut tracked = vibe_router_providers::CatalogTracked::default();
                let mut consecutive_failures: u32 = 0;
                let mut saved_payload_hash: Option<u64> = None;
                let mut replayed = false;
                loop {
                    // Panic containment (handle joined only at shutdown) over the
                    // WHOLE iteration — client construction, the
                    // one-time snapshot replay, the sync, and the
                    // Ok-arm purge/rates/save. The sync/replay
                    // futures contain their own panics, but the
                    // code around them did not: a panic there
                    // unwound this task and catalog sync silently
                    // stopped. contain_panic logs it; counting it
                    // as a failed attempt below gives the same
                    // backoff as a sync error, and a panicked
                    // replay (replayed still false) retries next
                    // iteration instead of being skipped forever.
                    let contained = vibe_router_providers::contain_panic(
                        "remote catalog loop",
                        async {
                            if !replayed {
                                // Replay the persisted snapshot
                                // before the first fetch, so a
                                // restart serves the catalog it
                                // already had instead of starting
                                // nearly empty while the feed mirror
                                // is down. Only a snapshot saved
                                // from this exact feed URL replays:
                                // repointing the feed must not
                                // resurrect the old feed's
                                // providers, and its watermark must
                                // not reject the new feed.
                                saved_payload_hash =
                                    replay_catalog_snapshot(&cat_state, &url, &mut tracked)
                                        .await;
                                replayed = true;
                                cat_state.set_catalog_replay_pending(false);
                            }
                            // No redirects: a 3xx from the feed
                            // host must not bounce the sync to an
                            // unvetted URL (sync error + backoff
                            // instead). Built lazily inside the
                            // containment so its expect cannot kill
                            // the task before the first iteration.
                            let client = client
                                .get_or_insert_with(vibe_router_providers::default_client);
                            // Purge the prompt cache only when the
                            // sync changed routing identity — not
                            // on every tick.
                            let before = cat_state.registry.identity_fingerprint();
                            match vibe_router_providers::catalog::sync_remote_catalog(
                                client,
                                &cat_state.registry,
                                &url,
                                &mut tracked,
                            )
                            .await
                            {
                                Ok(n) => {
                                    cat_state.purge_cache_on_identity_change(&before);
                                    // Catalog declarations may state
                                    // prices; pricing must see them.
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
                                        tracing::debug!(
                                            "remote catalog synced: {n} providers"
                                        );
                                    }
                                    consecutive_failures = 0;
                                }
                                Err(e) => {
                                    consecutive_failures += 1;
                                    // Retry soon (30s backoff)
                                    // instead of waiting the full
                                    // interval: a mirror that was
                                    // not up at startup used to leave
                                    // the registry nearly empty for
                                    // 900s (live incident).
                                    tracing::warn!(
                                        "remote catalog sync failed (attempt {consecutive_failures}, retrying in {:?}): {e}",
                                        catalog_sync_delay(interval, consecutive_failures)
                                    );
                                }
                            }
                        },
                    )
                    .await;
                    if contained.is_err() {
                        consecutive_failures += 1;
                    }
                    tokio::time::sleep(catalog_sync_delay(interval, consecutive_failures)).await;
                }
            }));
        }

        let (bound_addrs, server_handle) =
            match vibe_router_server::serve_many(state.clone(), listeners).await {
                Ok(serving) => serving,
                Err(e) => {
                    // The catalog loop already spawned; a
                    // refused start must not leave it running
                    // against a state nobody serves.
                    for task in &background_tasks {
                        task.abort();
                    }
                    return Err(anyhow::anyhow!(
                        "Server failed to start on {bind_addr}: {e}"
                    ));
                }
            };
        let bound = bound_addrs[0];
        let base_url = banner_base_url(bound);

        {
            let title = banner_title();
            let mut lines = vec![
                title.clone(),
                format!("Endpoint:  {base_url}/v1"),
                format!("Claude:    {base_url}/v1/messages"),
                format!("Dashboard: {base_url}/"),
                format!(
                    "Profile:   {} (RAM: {}MB, Cores: {})",
                    state.hardware_profile.profile,
                    state.hardware_profile.total_ram_mb,
                    state.hardware_profile.cpu_cores
                ),
                format!(
                    "Providers: {}",
                    providers_banner_value(state.registry.provider_ids().len(), &cfg)
                ),
                format!(
                    "Storage:   {}",
                    storage_banner_value(
                        &cfg.storage.sqlite_path,
                        state.hardware_profile.memory_first_storage,
                    )
                ),
            ];
            lines.splice(4..4, auth_banner_lines(state.auth_flags()));
            if bound_addrs.len() > 1 {
                // Hostname bind resolved to several addresses:
                // name them all, the endpoint above is only
                // the first.
                lines.insert(
                    4,
                    format!(
                        "Listening: {}",
                        bound_addrs
                            .iter()
                            .map(|a| a.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            // Center the title over the final box width.
            center_banner_title(&mut lines, &title);
            // Broken pipe on the banner must not kill the server
            // (emit treats EPIPE as clean; other errors surface).
            emit(&format!("{}\n", render_banner(&lines)))?;
        }
        // Discovery trust boundary (wave 84 batch C): the
        // banner warned about discovery only in the
        // zero-providers notice, so a fully configured
        // server silently accepted unauthenticated LAN
        // nodes whose claimed metadata can win `auto`
        // routing. Warn whenever discovery is on; the
        // default itself is unchanged (owner decision).
        if let Some(warning) = discovery_banner_warning(&cfg) {
            warn_line(&format!("warning: {warning}"));
        }
        if state.registry.provider_ids().is_empty() {
            // Zero configured providers: say so up front and
            // point at the zero-key demo and the commented
            // reference config. With discovery on the notice
            // names it and its opt-outs instead of claiming
            // every request will fail (wave 79 batch C:
            // discovered nodes register as providers).
            warn_line(&format!(
                "warning: {}.\n\
                 Try the zero-key demo: examples/demo/demo.sh (mock upstreams, no API keys),\n\
                 or copy vibe-router.toml.example to vibe-router.toml and add a provider.",
                no_providers_message(&cfg)
            ));
        }
        // Wave 75 batch A: a provider secret that cannot
        // resolve (unset/empty `env:` variable, unreadable
        // `file:`) used to serve silently — dashboard
        // healthy, every attempt NoCredential. Name each
        // provider + variable/path at startup (never a
        // value); serving continues for the other providers.
        for warning in
            unresolvable_provider_secret_warnings(&cfg, vibe_router_core::lookup_env_var)
        {
            warn_line(&warning);
        }
        emit("Press Ctrl+C to stop.\n")?;


        // RAM-first portable mode: periodically snapshot dirty in-memory state
        // back to disk so a crash loses at most one interval of writes, while
        // normal traffic never touches the flash.
        let portable = state.hardware_profile.memory_first_storage
            && !cfg.storage.sqlite_path.trim().is_empty()
            && cfg.storage.sqlite_path.trim() != ":memory:";
        if portable {
            let snap_state = state.clone();
            let snap_path = cfg.storage.sqlite_path.clone();
            background_tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    // Panic containment: this task's handle is
                    // joined only at shutdown, so an unwinding
                    // panic would stop snapshots silently for
                    // the process lifetime.
                    // contain_panic logs the panic; the next tick
                    // retries (the dirty flag still stands).
                    let _ = vibe_router_providers::contain_panic(
                        "portable snapshot",
                        async {
                            if snap_state.sqlite.is_dirty() {
                                // Bounded inside the 60s tick
                                // (wave 107 batch B): the
                                // flush is layer-bounded now,
                                // but the snapshot backup IO
                                // itself could park this task
                                // forever on a wedged disk, so
                                // no later tick ever retried.
                                // A timed-out snapshot may
                                // still land detached (the
                                // periodic caller already
                                // tolerates that); the dirty
                                // flag decides the next tick.
                                match tokio::time::timeout(
                                    std::time::Duration::from_secs(50),
                                    snap_state.backend.sync_to_disk(&snap_path),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(e)) => {
                                        tracing::warn!(
                                            "periodic portable snapshot failed: {e}"
                                        );
                                    }
                                    Err(_) => {
                                        tracing::warn!(
                                            "periodic portable snapshot timed out after 50s; retrying next tick"
                                        );
                                    }
                                }
                            }
                        },
                    )
                    .await;
                }
            }));
        }

        if config_path.is_none() {
            // First run with no config file: there is nothing to
            // watch, so creating the file later will NOT be
            // picked up — say so now instead of letting the
            // operator edit a file the server never re-reads.
            warn_line(&format!(
                "warning: config file {} not found at startup; hot reload is off — \
                 if you create it, restart the server to apply it",
                args_config_display
            ));
        }
        // Hot reload: watch the config file's stamp (mtime +
        // content hash) and swap the router/auth/
        // registry on change. In-flight requests finish on their old snapshot;
        // health and storage are preserved. A parse/validation failure keeps
        // the previous config rather than breaking the running server.
        if let Some(path) = config_path.clone() {
            let reload_state = state.clone();
            let reload_host = serve_host.clone();
            let reload_port = serve_port;
            // Secret-mode poll state (wave 87 batch C): a
            // chmod loosening a `file:` secret (or its
            // parent directory) between config edits warned
            // about nothing until the next reload/restart.
            // The watcher polls the modes each tick and
            // warns once per new warning; seeded with the
            // startup warnings so they do not repeat.
            let mut secret_refs = file_secret_refs(&cfg);
            let mut warned_secret_warnings =
                secret_permission_warnings(&cfg, Some(Path::new(&path)));
            background_tasks.push(tokio::spawn(async move {
                let mut watcher = ReloadWatcher::new(initial_config_stamp);
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    // Panic containment (handle joined only at shutdown): a panic
                    // in load/swap must not silently stop hot
                    // reload; contain_panic logs it, the stamp is
                    // unrecorded, and the next tick retries.
                    let _ = vibe_router_providers::contain_panic(
                        "config hot-reload",
                        async {
                            // Stamp before loading: if the file changes
                            // again during the load, the next tick's stamp
                            // differs from the recorded one and reloads.
                            let stamp = ConfigStamp::read(Path::new(&path));
                            if watcher.should_attempt(&stamp) {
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
                                        // Same --host/--port overrides the
                                        // startup load got, so the swap
                                        // compares (and keeps) the bind
                                        // the server was built with
                                        // instead of warning
                                        // server.host/port every reload.
                                        // Validated at startup; the
                                        // same flags cannot fail here.
                                        let _ = apply_serve_overrides(
                                            &mut fresh,
                                            reload_host.as_deref(),
                                            reload_port,
                                        );
                                        // Serialized against admin mutations: a
                                        // swap must not land between an admin
                                        // create's validation and its persist.
                                        match reload_state
                                            .swap_config_serialized(&fresh)
                                            .await
                                        {
                                            Ok(_) => {
                                                watcher.record_success(stamp);
                                                tracing::info!(
                                                    "config hot-reloaded from {}",
                                                    sanitize_terminal(&path)
                                                );
                                                // Wave 79 batch C: a reload
                                                // introducing an unresolvable
                                                // provider secret served
                                                // silently, unlike startup.
                                                // Same warnings, same wording.
                                                for warning in
                                                    unresolvable_provider_secret_warnings(
                                                        &fresh,
                                                        vibe_router_core::lookup_env_var,
                                                    )
                                                {
                                                    warn_line(&warning);
                                                }
                                                // Wave 86 batch C: a reload
                                                // introducing an ignored
                                                // server.log_dir or a
                                                // exposed (readable or
                                                // writable) config /
                                                // `file:` secret
                                                // served silently, unlike
                                                // startup. Same helpers,
                                                // same wording, after the
                                                // successful swap.
                                                if let Some(warning) =
                                                    vibe_router_config::log_dir_warning(&fresh)
                                                {
                                                    tracing::warn!("{warning}");
                                                }
                                                let warnings = secret_permission_warnings(
                                                    &fresh,
                                                    Some(Path::new(&path)),
                                                );
                                                emit_secret_permission_warnings(&warnings);
                                                // The secret-mode poll
                                                // below judges the new
                                                // config's references
                                                // and does not re-warn
                                                // what this reload just
                                                // named.
                                                secret_refs = file_secret_refs(&fresh);
                                                warned_secret_warnings = warnings;
                                            }
                                            Err(e) => {
                                                if watcher.record_failure(stamp.clone()) {
                                                    // Sanitized (wave 86
                                                    // batch C): the error
                                                    // carries config-supplied
                                                    // text whose escapes
                                                    // reached the log raw.
                                                    tracing::warn!(
                                                        "config reload rejected: {}",
                                                        sanitize_terminal_multiline(
                                                            &e.to_string()
                                                        )
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        if watcher.record_failure(stamp.clone()) {
                                            tracing::warn!(
                                                "config reload parse failed: {}",
                                                sanitize_terminal_multiline(&e.to_string())
                                            );
                                        }
                                    }
                                }
                            }
                            // Secret-mode poll (wave 87 batch
                            // C): every tick, whether or not
                            // the config changed, judge the
                            // config/secret file modes and
                            // warn once per new exposure.
                            let current = secret_permission_warnings_for_refs(
                                &secret_refs,
                                Some(Path::new(&path)),
                            );
                            emit_secret_permission_warnings(&new_secret_warnings(
                                &mut warned_secret_warnings,
                                current,
                            ));
                        },
                    )
                    .await;
                }
            }));
        }

        // Proactive health maintenance: advance circuit-breaker state machines
        // (OPEN -> HALF_OPEN) on a timer so recovery does not depend on the next
        // request arriving, and surface circuit state in the logs.
        {
            let health_state = state.clone();
            background_tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    // Panic containment (handle joined only at shutdown): a panic
                    // here must not silently stop circuit
                    // maintenance; contain_panic logs it and the
                    // next tick retries.
                    let _ = vibe_router_providers::contain_panic(
                        "health maintenance",
                        async {
                            health_state.health.advance_circuits();
                            // Reap stale health entries/circuits (client-
                            // minted passthrough names) on the timer, so
                            // reaping does not depend on request traffic
                            // triggering the amortized sweep. Full scan of
                            // both maps every 15s; entries are small and
                            // the maps are config-plus-recent-names sized
                            // once pruning runs.
                            health_state.health.prune();
                        },
                    )
                    .await;
                }
            }));
        }

        // Measured-stats feed: refresh trailing-window aggregates
        // into the registry every 60s so combo latency ordering,
        // auto-combo member ordering, and the per-request
        // measured-throughput surfaces work without anyone
        // listing /v1/models or reading /v1/assignment (the reads
        // also feed, opportunistically). Always on since wave 63
        // batch B; a storage error is non-fatal (previous stats
        // stand until they expire at 2h). First tick is
        // immediate: ordering should not wait a minute after
        // startup for its feed.
        {
            let stats_state = state.clone();
            background_tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    // Panic containment (handle joined only at shutdown): a panic
                    // must not silently stop the stats feed;
                    // contain_panic logs it, next tick retries.
                    let _ = vibe_router_providers::contain_panic(
                        "measured-stats refresh",
                        stats_state.refresh_measured_stats(),
                    )
                    .await;
                }
            }));
        }

        // Vibe Local node discovery: an initial pass on startup, then a periodic
        // rescan alongside the health loop so LAN pocket workers that come online
        // (or thermal-pause and drop off) are reflected in the registry.
        if cfg.server.auto_discover_local {
            let disc_state = state.clone();
            background_tasks.push(tokio::spawn(async move {
                let mut tracked = std::collections::HashSet::new();
                // Panic containment (handle joined only at shutdown): a panic in
                // the initial pass or any rescan must not
                // silently stop discovery; contain_panic logs it
                // and the next pass reconciles from `tracked`.
                let _ = vibe_router_providers::contain_panic(
                    "local discovery",
                    discovery_pass(&disc_state, &mut tracked),
                )
                .await;
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    let _ = vibe_router_providers::contain_panic(
                        "local discovery",
                        discovery_pass(&disc_state, &mut tracked),
                    )
                    .await;
                }
            }));
        }

        // Wait for SIGINT (Ctrl-C) or SIGTERM, then drain and flush. The
        // server task is awaited with a bounded drain instead of the old
        // detached spawn + fixed 500 ms sleep: the sleep neither waited
        // for in-flight requests nor flushed anything, so a shutdown
        // could lose queued usage rows. If the server task ends on its
        // own (panic/error) that is a failure too — the process used to
        // sit forever serving nothing, waiting for a signal.
        // Every shutdown failure (server task error, drain timeout,
        // background-task stop, deferred-record drain, snapshot/flush
        // failure or timeout) is collected and turns into a nonzero
        // exit after cleanup: exiting 0 told supervisors and scripts
        // the drain/flush had succeeded when rows were lost.
        //
        // Producer discipline: the barriers below (deferred-record
        // drain, snapshot sync, writer flush) only cover writes
        // that have already been spawned/queued, so every
        // producer must be stopped first — background tasks
        // aborted at shutdown start and joined before the
        // barriers, and on drain timeout the server task aborted
        // (which aborts its connection tasks; see serve_listener)
        // instead of detached, with the request gates then
        // awaited idle so handler/stream-task bookings have
        // actually landed before the barriers run.
        let mut server_handle = server_handle;
        let mut failures: Vec<String> = Vec::new();
        enum ServerPhase {
            Signal,
            Ended(Result<(), tokio::task::JoinError>),
        }
        let phase = tokio::select! {
            _ = shutdown_signal() => ServerPhase::Signal,
            joined = &mut server_handle => ServerPhase::Ended(joined),
        };
        // After the first signal, further signals are log-only:
        // an impatient second Ctrl-C / SIGTERM during the drain
        // must be acknowledged, never silently swallowed (and
        // never force-exit — that semantics is not implemented).
        // The server's own signal handler may have won the
        // race and already drained (phase Ended with the
        // drain flag set): that is the same first signal.
        if matches!(phase, ServerPhase::Signal) || state.is_draining() {
            tokio::spawn(watch_second_signals(shutdown_signal, || {
                tracing::warn!(
                    "shutdown in progress; second signal ignored (force-exit not implemented)"
                );
            }));
        }
        // Shutdown start: stop the background producers now.
        // They are joined below, before the barriers; aborting
        // first means a catalog sync / reload / snapshot cannot
        // start a new write while the server drains.
        for task in &background_tasks {
            task.abort();
        }
        match phase {
            ServerPhase::Signal => {
                tracing::info!("Shutdown signal received, draining in-flight requests...");
                match tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    &mut server_handle,
                )
                .await
                {
                    Ok(Ok(())) => tracing::info!("server drained cleanly"),
                    Ok(Err(e)) => {
                        failures.push(format!("server task ended with error: {e}"));
                    }
                    Err(_) => {
                        // Do not detach: abort the server task so
                        // its connection tasks are cut with it,
                        // then await its actual end before the
                        // barriers. Dropping the handle here used
                        // to leave handlers recording usage after
                        // the drain/flush barriers had passed.
                        server_handle.abort();
                        let _ = (&mut server_handle).await;
                        failures.push(
                            "server drain timed out after 10s; in-flight requests were cut off"
                                .to_string(),
                        );
                    }
                }
            }
            ServerPhase::Ended(joined) => match joined {
                Ok(()) => match ended_server_failure(state.is_draining()) {
                    Some(failure) => failures.push(failure),
                    None => tracing::info!("server drained cleanly"),
                },
                Err(e) => {
                    failures.push(format!("server task ended with error: {e}"));
                }
            },
        }

        // Join the aborted background producers before any
        // barrier: an aborted task may still be finishing a
        // synchronous section (a snapshot backup, a config
        // swap) and its write must land before the final
        // sync/flush, not after it.
        if let Err(e) =
            join_background_tasks(background_tasks, std::time::Duration::from_secs(5)).await
        {
            failures.push(e);
        }
        // Likewise the request producers: after a clean drain
        // both gates are already idle and this returns at
        // once; after an abort, connection/stream tasks cancel
        // asynchronously, and their terminal bookings (499
        // deferred rows, stream rows) must have landed before
        // the barriers. A gate still busy at the bound is a
        // shutdown failure, not a silent loss.
        if let Err(e) =
            wait_for_request_gates_idle(&state, std::time::Duration::from_secs(5)).await
        {
            failures.push(e);
        }

        // Deferred usage records (cache-hit/error/disconnect
        // rows) spawn off the response path, so the connection
        // drain above does not cover rows already spawned but
        // not yet landed. Barrier them before the snapshot
        // sync / writer flush, or shutdown can lose exactly
        // those rows; a timeout is a shutdown failure like any
        // other drain/flush failure.
        if let Err(e) = state
            .drain_deferred_records(std::time::Duration::from_secs(5))
            .await
        {
            failures.push(e);
        }

        if portable {
            tracing::info!("Syncing in-memory SQLite state to disk...");
            // Final variant, not the periodic one: the snapshot
            // must land before exit, never run detached behind
            // the timeout (see `sync_to_disk_final`).
            if let Err(e) = shutdown_phase(
                std::time::Duration::from_secs(10),
                "final snapshot sync to disk",
                state.backend.sync_to_disk_final(&cfg.storage.sqlite_path),
            )
            .await
            {
                failures.push(e);
            }
        }
        // Flush queued usage rows unconditionally, not only in portable
        // mode: the writer queue can hold rows on a disk-backed store too.
        // A flush error means accepted rows were dropped: say so
        // loudly at shutdown instead of exiting as if all landed.
        if let Err(e) = shutdown_phase(
            std::time::Duration::from_secs(10),
            "queued usage row flush",
            state.sqlite.flush(),
        )
        .await
        {
            failures.push(e);
        }
        if let Some(message) = shutdown_failure_message(&failures) {
            anyhow::bail!("{message}");
        }

        Ok::<(), anyhow::Error>(())
    })
}

/// The verdict for a server task that ended before this
/// process's own shutdown signal resolved. The server
/// installs its own Ctrl-C/SIGTERM handler and sets the
/// drain flag the moment it fires, before draining; a fast
/// clean drain can therefore finish (and win the select
/// above) before the CLI's signal future resolves. That
/// intermittently exited 1 with "server exited
/// unexpectedly without a shutdown signal" on a clean
/// SIGTERM shutdown (wave 75 batch A). Signal-initiated
/// (drain flag set) is clean; ended with no signal is the
/// failure it always was.
fn ended_server_failure(signal_draining: bool) -> Option<String> {
    (!signal_draining).then(|| "server exited unexpectedly without a shutdown signal".to_string())
}

/// The nonzero-exit decision for serve shutdown: any collected
/// failure (server task error, drain timeout, deferred-record
/// drain, snapshot/flush failure) becomes one error message; none means clean exit.
fn shutdown_failure_message(failures: &[String]) -> Option<String> {
    if failures.is_empty() {
        None
    } else {
        Some(format!("shutdown incomplete: {}", failures.join("; ")))
    }
}

/// Join background producer tasks that shutdown has already
/// aborted, bounded: abort only takes effect at the task's
/// next await, so a task finishing a synchronous section (a
/// snapshot backup, a config swap) must be awaited before the
/// shutdown barriers, or its write can land after them. A
/// task that does not end within `timeout` is reported as a
/// shutdown failure — its late writes may be lost — instead
/// of hanging shutdown forever. Cancelled/panicked joins are
/// expected here (abort is the stop mechanism; per-iteration
/// panics are contained inside the tasks) and are not
/// failures.
async fn join_background_tasks(
    tasks: Vec<tokio::task::JoinHandle<()>>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let count = tasks.len();
    let joined = tokio::time::timeout(timeout, async move {
        for task in tasks {
            let _ = task.await;
        }
    })
    .await;
    match joined {
        Ok(()) => Ok(()),
        Err(_) => Err(format!(
            "background tasks ({count}) did not stop within {timeout:?}; \
             their late writes may be lost"
        )),
    }
}

/// Wait until no connection or inference request is in flight,
/// bounded. After a graceful drain this is already true; after
/// the server task is aborted (drain timeout / unexpected
/// exit), connection and stream tasks cancel asynchronously
/// and their terminal usage bookings land as they unwind —
/// the connection permit is released only after the handler
/// future (and its disconnect guard) has dropped, and the
/// inference permit only after a stream task's terminal
/// record, so both gates idle means every booking has been
/// spawned/queued and the barriers behind this wait cover
/// them. Polls the gates' snapshots; there is no notify to
/// await on the gate.
async fn wait_for_request_gates_idle(
    state: &AppState,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let connections = state.connections.snapshot().1;
        let requests = state.concurrency.snapshot().1;
        if connections == 0 && requests == 0 {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "request tasks did not stop within {timeout:?} \
                 ({connections} connection(s), {requests} request(s) still in flight); \
                 their usage rows may be lost"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// One bounded final shutdown phase (snapshot sync, writer
/// flush): an error or a timeout is a shutdown failure in the
/// caller's list, never a hang and never a silent success.
/// The timeout bounds the awaited queueing; a synchronous
/// section already running inside the phase (the snapshot
/// backup) runs to completion regardless — dropping the
/// future cannot interrupt it, and the snapshot's
/// temp-file-plus-rename keeps either the old or the new
/// snapshot intact either way.
async fn shutdown_phase<F, E>(
    timeout: std::time::Duration,
    what: &str,
    phase: F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, phase).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("failed to complete {what} at shutdown: {e}")),
        Err(_) => Err(format!(
            "{what} did not complete within {timeout:?} at shutdown; \
             queued rows may be lost"
        )),
    }
}

/// Log-only watcher for signals after the first: each further
/// signal invokes `on_signal` and re-arms. Zero behaviour
/// change otherwise — the drain/flush sequence runs to its
/// bounded end regardless.
async fn watch_second_signals<F, Fut, G>(mut next_signal: F, mut on_signal: G)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
    G: FnMut(),
{
    loop {
        next_signal().await;
        on_signal();
    }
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

/// Where a secret reference sits, which decides what a
/// resolved value must look like (wave 81 batch C) and how
/// `config validate` judges an unresolvable one (wave 82):
/// auth/server keys are presented in a header and must be
/// presentable (visible ASCII, no spaces/controls), header
/// values must be valid header values (internal spaces
/// stay legal), and the webhook secret is HMAC material
/// where any non-empty bytes work. Serve hard-fails only
/// server/admin references; provider auth/header and
/// webhook references warn and serving continues, so
/// validate mirrors that by default and `--strict`
/// restores the all-hard behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretPosition {
    Auth,
    Header,
    Server,
    Webhook,
}

impl SecretPosition {
    /// The problem with a resolved non-empty `value` in
    /// this position, naming `where_`/`named` (variable or
    /// path), never the value. `None` when usable.
    fn problem(self, where_: &str, named: &str, value: &str) -> Option<String> {
        match self {
            SecretPosition::Auth | SecretPosition::Server
                if !vibe_router_config::presentable_server_key(value) =>
            {
                Some(format!(
                    "{where_} names `{named}`, whose value cannot be \
                     presented in an HTTP header (visible ASCII only, no \
                     spaces or control characters)"
                ))
            }
            SecretPosition::Header if !vibe_router_config::valid_header_value(value.trim()) => {
                Some(format!(
                    "{where_} names `{named}`, whose value is not a valid \
                     HTTP header value (check for stray newlines or \
                     control characters)"
                ))
            }
            _ => None,
        }
    }
}

/// Which reference spelling a secret uses; resolved counts
/// are reported per spelling (`resolved/total`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretSource {
    Env,
    File,
}

/// One secret reference found in the config. `provider` is
/// the index into `cfg.providers` for provider auth/header
/// references (pool state decides the warning wording),
/// `None` for server/webhook references.
#[derive(Clone)]
struct SecretReference {
    where_: String,
    named: String,
    position: SecretPosition,
    provider: Option<usize>,
}

/// One unresolvable secret reference, named by field and
/// variable/path, never by value.
struct SecretProblem {
    message: String,
    position: SecretPosition,
    provider: Option<usize>,
    source: SecretSource,
}

/// Outcome of a `config validate` secret scan that did not
/// hard-fail: honest resolved/total counts per spelling
/// plus the serve-worded warnings for every reference
/// that did not resolve.
#[derive(Debug, PartialEq, Eq)]
struct SecretValidation {
    env_resolved: usize,
    env_total: usize,
    file_resolved: usize,
    file_total: usize,
    warnings: Vec<String>,
}

/// Every environment-secret reference in the config:
/// `server.api_key_env` / `admin_key_env` name lists,
/// `alerts.webhook_secret` (wave 58 audit: it was missing
/// from both scans, so `config validate` passed a webhook
/// secret that could never resolve), and `env:NAME`
/// values in provider secrets and header values. Values
/// are never read into output — only presence and
/// position-usability are checked (wave 81 batch C:
/// presence alone passed an auth value with a newline
/// that then failed every request on an invalid header).
fn env_secret_refs(cfg: &AppConfig) -> Vec<SecretReference> {
    let mut refs = Vec::new();
    for name in &cfg.server.api_key_env {
        refs.push(SecretReference {
            where_: "server.api_key_env".to_string(),
            named: name.clone(),
            position: SecretPosition::Server,
            provider: None,
        });
    }
    for name in &cfg.server.admin_key_env {
        refs.push(SecretReference {
            where_: "server.admin_key_env".to_string(),
            named: name.clone(),
            position: SecretPosition::Server,
            provider: None,
        });
    }
    let mut push_ref =
        |where_: String, value: &str, position: SecretPosition, provider: Option<usize>| {
            // The shared parser: `ENV:KEY`/` env:KEY ` are references
            // everywhere else, so the scan must see them too (it used
            // to miss the uppercase spelling validation would accept
            // and transport would resolve).
            if let Some(vibe_router_core::SecretRef::Env(name)) =
                vibe_router_core::parse_secret_reference(value)
            {
                refs.push(SecretReference {
                    where_,
                    named: name,
                    position,
                    provider,
                });
            }
        };
    if let Some(secret) = &cfg.alerts.webhook_secret {
        push_ref(
            "alerts.webhook_secret".to_string(),
            secret,
            SecretPosition::Webhook,
            None,
        );
    }
    for (index, p) in cfg.providers.iter().enumerate() {
        push_ref(
            format!("provider `{}` auth.secret", p.id),
            &p.auth.secret,
            SecretPosition::Auth,
            Some(index),
        );
        for v in &p.auth.secrets {
            push_ref(
                format!("provider `{}` auth.secrets", p.id),
                v,
                SecretPosition::Auth,
                Some(index),
            );
        }
        for v in &p.auth.api_keys {
            push_ref(
                format!("provider `{}` auth.api_keys", p.id),
                v,
                SecretPosition::Auth,
                Some(index),
            );
        }
        for v in &p.api_keys {
            push_ref(
                format!("provider `{}` api_keys", p.id),
                v,
                SecretPosition::Auth,
                Some(index),
            );
        }
        for (name, value) in &p.headers {
            push_ref(
                format!("provider `{}` header `{name}`", p.id),
                value,
                SecretPosition::Header,
                Some(index),
            );
        }
    }
    refs
}

/// Resolve every env-secret reference against `env_lookup`.
fn env_secret_problems(
    cfg: &AppConfig,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Vec<SecretProblem> {
    let mut problems = Vec::new();
    for reference in env_secret_refs(cfg) {
        // where_/named embed config-supplied provider ids, header
        // names, and variable names: sanitize before they reach
        // the terminal in the error/warning below.
        let where_ = sanitize_terminal(&reference.where_);
        let name_shown = sanitize_terminal(&reference.named);
        let message = if !is_valid_env_name(&reference.named) {
            Some(format!(
                "{where_} names invalid environment variable `{name_shown}`"
            ))
        } else {
            match env_lookup(&reference.named) {
                // A resolved value unusable in its position
                // (unpresentable auth/server key, invalid
                // header value) is a problem exactly like an
                // unset one, naming the field/variable,
                // never the value.
                Some(v) if !v.trim().is_empty() => {
                    reference.position.problem(&where_, &name_shown, &v)
                }
                Some(_) => Some(format!(
                    "{where_} names `{name_shown}`, which is set but empty"
                )),
                None => Some(format!(
                    "{where_} names `{name_shown}`, which is not set in the environment"
                )),
            }
        };
        if let Some(message) = message {
            problems.push(SecretProblem {
                message,
                position: reference.position,
                provider: reference.provider,
                source: SecretSource::Env,
            });
        }
    }
    problems
}

/// Every `file:` secret reference in the config. Paths
/// were resolved against the config directory at load, so
/// they are checked as written here.
fn file_secret_refs(cfg: &AppConfig) -> Vec<SecretReference> {
    let mut refs = Vec::new();
    let mut push_ref =
        |where_: String, value: &str, position: SecretPosition, provider: Option<usize>| {
            if let Some(vibe_router_core::SecretRef::File(path)) =
                vibe_router_core::parse_secret_reference(value)
            {
                refs.push(SecretReference {
                    where_,
                    named: path,
                    position,
                    provider,
                });
            }
        };
    if let Some(secret) = &cfg.alerts.webhook_secret {
        push_ref(
            "alerts.webhook_secret".to_string(),
            secret,
            SecretPosition::Webhook,
            None,
        );
    }
    for (index, p) in cfg.providers.iter().enumerate() {
        push_ref(
            format!("provider `{}` auth.secret", p.id),
            &p.auth.secret,
            SecretPosition::Auth,
            Some(index),
        );
        for v in &p.auth.secrets {
            push_ref(
                format!("provider `{}` auth.secrets", p.id),
                v,
                SecretPosition::Auth,
                Some(index),
            );
        }
        for v in &p.auth.api_keys {
            push_ref(
                format!("provider `{}` auth.api_keys", p.id),
                v,
                SecretPosition::Auth,
                Some(index),
            );
        }
        for v in &p.api_keys {
            push_ref(
                format!("provider `{}` api_keys", p.id),
                v,
                SecretPosition::Auth,
                Some(index),
            );
        }
        for (name, value) in &p.headers {
            push_ref(
                format!("provider `{}` header `{name}`", p.id),
                value,
                SecretPosition::Header,
                Some(index),
            );
        }
    }
    refs
}

/// Check every `file:` secret reference is readable,
/// non-empty after trim, usable in its position, and
/// within the runtime read cap, without printing
/// contents. `config validate` used to pass a missing
/// key file and every request then failed locally at
/// resolve time; wave 59 audit: it also passed an
/// over-cap webhook secret file the runtime drops on
/// every alert. Wave 80 batch C: the shared core reader
/// refuses a FIFO/device before open, so the scan names
/// the path instead of hanging forever.
fn file_secret_problems(cfg: &AppConfig) -> Vec<SecretProblem> {
    let mut problems = Vec::new();
    for reference in file_secret_refs(cfg) {
        let where_ = sanitize_terminal(&reference.where_);
        let message = match vibe_router_core::read_secret_file(&reference.named) {
            Ok(contents) if !contents.trim().is_empty() => {
                reference
                    .position
                    .problem(&where_, &sanitize_terminal(&reference.named), &contents)
            }
            Ok(_) => Some(format!(
                "{where_} names `{}`, which is empty",
                sanitize_terminal(&reference.named)
            )),
            Err(e) => Some(format!("{where_}: {}", sanitize_terminal(&e.to_string()))),
        };
        if let Some(message) = message {
            problems.push(SecretProblem {
                message,
                position: reference.position,
                provider: reference.provider,
                source: SecretSource::File,
            });
        }
    }
    problems
}

/// A provider's configured auth credentials in pool order,
/// deduplicated exactly as `AuthConfig::resolve_with_extras`
/// deduplicates them (trimmed, empties dropped): the pool
/// the transport actually rotates over.
fn provider_credentials(p: &vibe_router_config::ProviderConfig) -> Vec<String> {
    let mut credentials: Vec<String> = Vec::new();
    let mut push = |value: &str| {
        let trimmed = value.trim();
        if !trimmed.is_empty() && !credentials.iter().any(|c| c == trimmed) {
            credentials.push(trimmed.to_string());
        }
    };
    push(&p.auth.secret);
    for value in &p.auth.secrets {
        push(value);
    }
    for value in &p.auth.api_keys {
        push(value);
    }
    for value in &p.api_keys {
        push(value);
    }
    credentials
}

/// Whether one configured auth credential would resolve
/// right now to a presentable key, mirroring the pool's
/// health probe, without returning or logging the value.
fn credential_resolvable(raw: &str, env_lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    match vibe_router_core::SecretRef::parse(raw) {
        vibe_router_core::SecretRef::Env(name) => {
            is_valid_env_name(&name)
                && env_lookup(&name).is_some_and(|v| vibe_router_config::presentable_server_key(&v))
        }
        vibe_router_core::SecretRef::File(path) => vibe_router_core::read_secret_file(&path)
            .is_ok_and(|contents| vibe_router_config::presentable_server_key(&contents)),
        vibe_router_core::SecretRef::Literal(value) => {
            vibe_router_config::presentable_server_key(&value)
        }
        vibe_router_core::SecretRef::Empty => false,
    }
}

/// The serve-worded warning for one non-hard secret
/// problem (wave 82): wording follows position and pool
/// state. A pooled auth key with a resolvable sibling is
/// skipped and the provider is degraded — claiming every
/// request will fail was false. An auth problem with no
/// resolvable credential, and any header problem (the
/// header rides every request), does fail requests. A
/// webhook problem drops alert deliveries (never sends
/// them unsigned) until the secret resolves.
fn secret_problem_warning(
    cfg: &AppConfig,
    env_lookup: &dyn Fn(&str) -> Option<String>,
    problem: &SecretProblem,
) -> String {
    match problem.position {
        SecretPosition::Webhook => format!(
            "warning: {}; webhook alerts will be dropped \
             until the secret resolves",
            problem.message
        ),
        SecretPosition::Auth
            if problem.provider.is_some_and(|index| {
                cfg.providers.get(index).is_some_and(|p| {
                    provider_credentials(p)
                        .iter()
                        .any(|raw| credential_resolvable(raw, env_lookup))
                })
            }) =>
        {
            format!(
                "warning: {}; this key will be skipped and the \
                 provider is degraded (other keys still serve) \
                 until the secret resolves",
                problem.message
            )
        }
        _ => format!(
            "warning: {}; requests to this provider will fail \
             until the secret resolves",
            problem.message
        ),
    }
}

/// `config validate` secret scan (wave 82): mirrors serve
/// by default — server/admin problems are errors (serve
/// refuses to start), provider auth/header and webhook
/// problems are warnings with serve wording and validate
/// still exits 0. `strict` restores the pre-wave-82
/// all-hard behaviour for CI gates that want every
/// reference resolvable. Resolved counts are honest
/// resolved/total per spelling either way.
fn validate_secrets(
    cfg: &AppConfig,
    env_lookup: &dyn Fn(&str) -> Option<String>,
    strict: bool,
) -> Result<SecretValidation> {
    let env_total = env_secret_refs(cfg).len();
    let file_total = file_secret_refs(cfg).len();
    let problems: Vec<SecretProblem> = env_secret_problems(cfg, env_lookup)
        .into_iter()
        .chain(file_secret_problems(cfg))
        .collect();
    let unresolved = |source: SecretSource| problems.iter().filter(|p| p.source == source).count();
    let is_hard = |p: &SecretProblem| strict || p.position == SecretPosition::Server;
    let hard: Vec<&SecretProblem> = problems.iter().filter(|p| is_hard(p)).collect();
    if !hard.is_empty() {
        let mut sections: Vec<String> = Vec::new();
        for (source, heading) in [
            (SecretSource::Env, "unresolved environment secrets"),
            (SecretSource::File, "unresolved file secrets"),
        ] {
            let messages: Vec<&str> = hard
                .iter()
                .filter(|p| p.source == source)
                .map(|p| p.message.as_str())
                .collect();
            if !messages.is_empty() {
                sections.push(format!("{heading}:\n  - {}", messages.join("\n  - ")));
            }
        }
        anyhow::bail!("{}", sections.join("\n"));
    }
    let mut warnings: Vec<String> = Vec::new();
    for problem in &problems {
        let warning = secret_problem_warning(cfg, env_lookup, problem);
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    Ok(SecretValidation {
        env_resolved: env_total - unresolved(SecretSource::Env),
        env_total,
        file_resolved: file_total - unresolved(SecretSource::File),
        file_total,
        warnings,
    })
}

/// Startup warnings for provider secrets that cannot
/// resolve (wave 75 batch A): one per unresolvable
/// provider `env:`/`file:` reference, naming the provider
/// and the variable/path, never a value, worded by
/// position/pool state (wave 82). Server/alert references
/// stay out (a missing server key already changes the
/// banner's auth line; webhook drops are validate's and
/// the alert counters' concern). Exact duplicates
/// collapse.
fn unresolvable_provider_secret_warnings(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let lookup: &dyn Fn(&str) -> Option<String> = &env_lookup;
    let mut warnings: Vec<String> = Vec::new();
    for problem in env_secret_problems(cfg, lookup)
        .into_iter()
        .chain(file_secret_problems(cfg))
    {
        if problem.provider.is_none() {
            continue;
        }
        let warning = secret_problem_warning(cfg, lookup, &problem);
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    warnings
}

/// Unix mode of `path` when group or world can read or
/// write it (bits `mode & 0o066 != 0`), else `None`. Wave
/// 86 batch C: the check used `0o077`, so an execute-only
/// file (0701) was called "group/world-readable" when no
/// local account could read a byte of it — execute bits
/// still stay silent. Wave 88 batch A: write bits count
/// too — a group/world-writable config or secret
/// (0620/0602) can be modified by others, which warned
/// about nothing. Non-unix platforms have no mode bits to
/// judge (ACLs are out of scope), and a missing/unreadable
/// path is some other check's error, so both stay silent
/// here.
#[cfg(unix)]
fn exposed_secret_file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
    (mode & 0o066 != 0).then_some(mode)
}

#[cfg(not(unix))]
fn exposed_secret_file_mode(_path: &Path) -> Option<u32> {
    None
}

/// Exposed secret-file warnings (wave 84 batch C, write
/// bits wave 88 batch A): the config file itself (it may
/// hold literal server/provider keys) and every resolved
/// `file:` secret were accepted group/world-readable or
/// -writable with no hint that other local accounts could
/// read or modify the keys. Warning only — serving and
/// validate still succeed; the fix (`chmod 600`) is the
/// operator's. Shared by `config validate`, serve
/// startup, hot reload, and the watcher's secret-mode
/// poll so all name it identically. Paths are
/// config-supplied: sanitized before the terminal.
///
/// Wording is exact about who can read/write (wave 87
/// batch C): a group-only-readable file (0640) was called
/// "group/world-readable ... every local account can
/// read", which is false. A group- or world-writable
/// non-sticky parent directory also warns: group members
/// (or any local account) can rename/replace the secret
/// file itself there, however tight the file's own mode
/// is (a sticky parent, like /tmp, bars renaming others'
/// files and stays silent).
fn secret_permission_warnings(cfg: &AppConfig, config_path: Option<&Path>) -> Vec<String> {
    secret_permission_warnings_for_refs(&file_secret_refs(cfg), config_path)
}

/// Emit secret-permission warnings on the operator-facing
/// stderr channel, in the same `warning: ...` wording
/// `config validate` prints. One channel only: the
/// tracing subscriber also writes stderr, so emitting on
/// both printed every warning twice on a default first
/// run (wave 98 batch C). `warn_line` also cannot be
/// silenced by a `RUST_LOG` filter, which a security
/// warning must not be.
fn emit_secret_permission_warnings(warnings: &[String]) {
    for warning in warnings {
        warn_line(&format!("warning: {warning}"));
    }
}

/// [`secret_permission_warnings`] over pre-collected
/// references, so the hot-reload watcher can poll secret
/// file modes between config edits without retaining the
/// whole config.
fn secret_permission_warnings_for_refs(
    refs: &[SecretReference],
    config_path: Option<&Path>,
) -> Vec<String> {
    // (subject, path) pairs: the config file, then each
    // deduped secret file.
    let mut targets: Vec<(String, String, &'static str)> = Vec::new();
    if let Some(path) = config_path {
        let shown = path.display().to_string();
        targets.push((
            format!("config file `{}`", sanitize_terminal(&shown)),
            shown,
            "literal keys it may contain",
        ));
    }
    let mut seen: Vec<String> = Vec::new();
    for reference in refs {
        if seen.contains(&reference.named) {
            continue;
        }
        seen.push(reference.named.clone());
        // Judge (and name) the file the reader will open:
        // a `file:~/key` reference expands against home.
        let named = vibe_router_core::expand_tilde_home(
            &reference.named,
            vibe_router_core::home_dir().as_deref(),
        )
        .unwrap_or_else(|_| reference.named.clone());
        targets.push((
            format!(
                "secret file `{}` ({})",
                sanitize_terminal(&named),
                sanitize_terminal(&reference.where_)
            ),
            named,
            "the key",
        ));
    }
    let mut warnings = Vec::new();
    let mut warned_parents: Vec<String> = Vec::new();
    for (subject, path, what) in &targets {
        if let Some(mode) = exposed_secret_file_mode(Path::new(path)) {
            let shown = sanitize_terminal(path);
            // One warning per exposure kind, exact about
            // who: world supersets group for that kind.
            for (kind, group_bit, world_bit, action) in [
                ("readable", 0o040, 0o004, "read"),
                ("writable", 0o020, 0o002, "modify"),
            ] {
                if mode & world_bit != 0 {
                    warnings.push(format!(
                        "{subject} is world-{kind} (mode {mode:04o}); \
                         every local account can {action} {what} — restrict it with \
                         `chmod 600 {shown}`"
                    ));
                } else if mode & group_bit != 0 {
                    warnings.push(format!(
                        "{subject} is group-{kind} (mode {mode:04o}); \
                         members of its group can {action} {what} — restrict it with \
                         `chmod 600 {shown}`"
                    ));
                }
            }
        }
        if let Some((parent, warning)) = parent_dir_writable_warning(Path::new(path)) {
            if !warned_parents.contains(&parent) {
                warned_parents.push(parent);
                warnings.push(warning);
            }
        }
    }
    warnings
}

/// The writable-parent warning for `path`, with the
/// parent spelling for dedupe. `None` on non-Unix (no mode
/// bits to judge), a missing parent, a non-directory, or a
/// sticky parent. Group-writable counts beside
/// world-writable (wave 88 batch A): group members can
/// rename/replace the file in a 0770 parent.
#[cfg(unix)]
fn parent_dir_writable_warning(path: &Path) -> Option<(String, String)> {
    use std::os::unix::fs::PermissionsExt;
    let parent = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.to_path_buf(),
        None => PathBuf::from("."),
    };
    let metadata = std::fs::metadata(&parent).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let mode = metadata.permissions().mode() & 0o7777;
    if mode & 0o022 == 0 || mode & 0o1000 != 0 {
        return None;
    }
    let shown_parent = sanitize_terminal(&parent.display().to_string());
    let shown_file = sanitize_terminal(&path.display().to_string());
    // World supersets group in the wording; the remedy
    // removes exactly the write bits that are set.
    let (scope, who, remedy) = if mode & 0o002 != 0 {
        (
            "world",
            "any local account",
            if mode & 0o020 != 0 { "go-w" } else { "o-w" },
        )
    } else {
        ("group", "members of its group", "g-w")
    };
    Some((
        parent.display().to_string(),
        format!(
            "parent directory `{shown_parent}` is {scope}-writable (mode {mode:04o}) \
             without the sticky bit; {who} can rename or replace \
             `{shown_file}` — restrict it with `chmod {remedy} {shown_parent}`"
        ),
    ))
}

#[cfg(not(unix))]
fn parent_dir_writable_warning(_path: &Path) -> Option<(String, String)> {
    None
}

/// Warnings in `current` that were not already warned
/// about; replaces `warned` with `current` so a warning
/// that clears (chmod back to 600) and later returns
/// warns again. The watcher's secret-mode poll dedupe
/// (wave 87 batch C).
fn new_secret_warnings(warned: &mut Vec<String>, current: Vec<String>) -> Vec<String> {
    let fresh: Vec<String> = current
        .iter()
        .filter(|w| !warned.contains(w))
        .cloned()
        .collect();
    *warned = current;
    fresh
}

/// True when a bind host is loopback-only for the open-auth
/// warning: `localhost` (and `*.localhost`, trailing dot
/// allowed), a loopback IP, or its IPv4-mapped form. The
/// unspecified addresses (`0.0.0.0`, `::`) bind every
/// interface, so they are network-exposed here even though
/// connecting to them reaches the local stack.
fn bind_host_is_loopback(host: &str) -> bool {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .or_else(|| v6.to_ipv4())
                    .is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// The zero-configured-providers message shared by the
/// serve banner and `config validate` (wave 79 batch C):
/// with local discovery on (the default) discovered Vibe
/// Local nodes register as providers, so claiming every
/// request will fail is false; the notice names discovery
/// and both opt-out config names instead. A remote catalog
/// can likewise register providers. With neither, the old
/// loud warning stands. The discovery defaults themselves
/// are unchanged (owner decision).
fn no_providers_message(cfg: &AppConfig) -> String {
    if cfg.server.auto_discover_local {
        let mut message = "no providers configured yet — local discovery is on \
            (server.auto_discover_local = true, the default): Vibe Local nodes \
            found on this machine or LAN will register as providers; set \
            server.auto_discover_local = false to disable discovery, or add a \
            provider to the config"
            .to_string();
        if cfg.server.auto_discover_proxies {
            message.push_str(
                "; host proxy auto-discovery is also on \
                 (server.auto_discover_proxies = true, the default; set it to \
                 false to disable)",
            );
        }
        message
    } else if cfg.server.remote_catalog_url.is_some() {
        "no providers configured yet — a remote catalog is configured \
         (server.remote_catalog_url): catalog providers will register on sync; \
         add a provider to the config to serve before then"
            .to_string()
    } else {
        "no providers configured — every model request will fail".to_string()
    }
}

/// Banner `Providers:` value: a bare `0` beside discovery
/// read as "nothing can serve" (wave 79 batch C).
fn providers_banner_value(count: usize, cfg: &AppConfig) -> String {
    if count == 0 && cfg.server.auto_discover_local {
        "0 configured (local discovery on)".to_string()
    } else {
        count.to_string()
    }
}

/// Startup-banner discovery warning (wave 84 batch C):
/// whenever local discovery is on — not only in the
/// zero-providers notice — name its trust boundary.
/// Discovered LAN nodes are unauthenticated and their
/// claimed model metadata can win `auto` routing, so
/// discovery belongs on a trusted LAN only. The default
/// (on) is an owner decision and unchanged; this is the
/// clearly-correct part: saying so at every startup.
fn discovery_banner_warning(cfg: &AppConfig) -> Option<String> {
    cfg.server.auto_discover_local.then(|| {
        "local discovery is on (server.auto_discover_local = true, the \
         default): unauthenticated Vibe Local nodes on this machine or LAN \
         can register as providers, and their claimed model metadata can \
         win `auto` routing — only run discovery on a trusted LAN, or set \
         server.auto_discover_local = false to disable it"
            .to_string()
    })
}

/// Whether the current process could write an existing
/// file, judged from mode/owner metadata only — never by
/// opening it (wave 84 batch C: validate must not open or
/// migrate the database it inspects). Unix: the owner write
/// bit when we own the file, group/other write otherwise
/// (group membership is not consulted, so a group-writable
/// file passes even if this user is outside the group —
/// the check catches the read-only-file case it exists
/// for, it is not an ACL oracle). The effective uid comes
/// from `/proc/self/status` where available; without it
/// any write bit passes. Non-unix: the readonly flag.
#[cfg(unix)]
fn metadata_writable(meta: &std::fs::Metadata) -> bool {
    metadata_mode_allows(meta, 0o200, 0o020, 0o002)
}

/// Whether a directory's mode/owner lets this process
/// create entries in it: write AND execute (search) for
/// the applicable class. A write-only directory cannot
/// be traversed, so serve still cannot create the
/// database under it.
#[cfg(unix)]
fn metadata_dir_creatable(meta: &std::fs::Metadata) -> bool {
    metadata_mode_allows(meta, 0o300, 0o030, 0o003)
}

#[cfg(unix)]
fn metadata_mode_allows(
    meta: &std::fs::Metadata,
    owner_bits: u32,
    group_bits: u32,
    other_bits: u32,
) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    mode_allows(
        meta.permissions().mode(),
        meta.uid(),
        current_euid(),
        owner_bits,
        group_bits,
        other_bits,
    )
}

/// Effective uid from `/proc/self/status` where available.
#[cfg(unix)]
fn current_euid() -> Option<u32> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                // `Uid:\t<real>\t<effective>\t<saved>\t<fs>`
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().nth(1)?.parse::<u32>().ok()
            })
        })
}

/// Pure mode/owner/euid judgement behind
/// `metadata_mode_allows` (split out wave 86 batch C so the
/// root case is unit-testable with an injected euid):
/// euid 0 bypasses write-permission bits, so a chmod-444
/// database serve opens fine as root must not fail validate
/// — validate judged the owner bits and refused what serve
/// accepts. Still metadata only: nothing is opened or
/// migrated here.
#[cfg(unix)]
fn mode_allows(
    mode: u32,
    owner_uid: u32,
    euid: Option<u32>,
    owner_bits: u32,
    group_bits: u32,
    other_bits: u32,
) -> bool {
    // Group membership is not consulted (see above): for a
    // non-owner, either the group or the other class
    // carrying every bit passes.
    match euid {
        Some(0) => true,
        Some(uid) if uid == owner_uid => mode & owner_bits == owner_bits,
        Some(_) => mode & group_bits == group_bits || mode & other_bits == other_bits,
        None => {
            mode & owner_bits == owner_bits
                || mode & group_bits == group_bits
                || mode & other_bits == other_bits
        }
    }
}

#[cfg(not(unix))]
fn metadata_writable(meta: &std::fs::Metadata) -> bool {
    !meta.permissions().readonly()
}

#[cfg(not(unix))]
fn metadata_dir_creatable(meta: &std::fs::Metadata) -> bool {
    !meta.permissions().readonly()
}

/// `config validate`'s sqlite_path shape check (wave 79
/// batch C, hardened waves 84-85): an existing directory,
/// an ancestor that is a file, or a missing database in a
/// non-writable parent can never open as SQLite —
/// validate used to pass it and serve failed later. Wave
/// 84: a FIFO/device, a non-SQLite text file, and a
/// read-only database also passed. An existing path must
/// now be a regular file, writable by mode/owner, and —
/// when non-empty — carry the SQLite header (first 16
/// bytes read, nothing opened through SQLite, nothing
/// migrated, nothing created). Empty / `:memory:` are the
/// ephemeral forms; a zero-length file is SQLite's own
/// fresh-database spelling and passes.
fn validate_sqlite_path(sqlite_path: &str) -> Result<()> {
    let path = sqlite_path.trim();
    if path.is_empty() || path == ":memory:" {
        return Ok(());
    }
    let shown = sanitize_terminal(path);
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.is_dir() {
            anyhow::bail!(
                "storage.sqlite_path `{shown}` is an existing directory, not a \
                 SQLite file; point it at a file path"
            );
        }
        if !meta.is_file() {
            anyhow::bail!(
                "storage.sqlite_path `{shown}` is not a regular file; a regular \
                 file is required (a FIFO, device, or socket cannot be opened \
                 as SQLite and would block or fail serve at startup)"
            );
        }
        if !metadata_writable(&meta) {
            anyhow::bail!(
                "storage.sqlite_path `{shown}` is not writable (read-only file \
                 or owned by another user without write permission); serve \
                 cannot open it read-write — fix its permissions or point \
                 sqlite_path elsewhere"
            );
        }
        if meta.len() > 0 {
            use std::io::Read;
            let mut header = [0u8; 16];
            // Shared regular-file opener (wave 87 batch C):
            // the metadata check above is a TOCTOU — a path
            // swapped for a FIFO before this open blocked
            // validate forever.
            let read = vibe_router_core::open_regular_file(Path::new(path))
                .and_then(|mut file| file.read_exact(&mut header));
            match read {
                Ok(()) if &header == b"SQLite format 3\0" => {}
                Ok(()) => anyhow::bail!(
                    "storage.sqlite_path `{shown}` exists but is not a SQLite \
                     database (missing the SQLite file header); serve would \
                     fail to open it — point sqlite_path at a real database \
                     or remove the file to start fresh"
                ),
                Err(_) => anyhow::bail!(
                    "storage.sqlite_path `{shown}` exists ({} bytes) but is \
                     not a complete SQLite database (its 16-byte header \
                     cannot be read); serve would fail to open it — point \
                     sqlite_path at a real database or remove the file to \
                     start fresh",
                    meta.len()
                ),
            }
        }
        return Ok(());
    }
    // Missing database (wave 85 batch B): only the
    // immediate parent was checked, so an ancestor that is
    // a regular file (`/data/file/sub/router.db`) and a
    // non-writable parent both validated clean and serve
    // failed creating the database. Walk to the nearest
    // existing ancestor: it must be a directory serve can
    // create the missing pieces in (mode/owner judged like
    // the existing-file check; nothing is created here).
    let parent = Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty());
    let mut ancestor: &Path = parent.unwrap_or_else(|| Path::new("."));
    loop {
        match std::fs::metadata(ancestor) {
            Ok(meta) => {
                if !meta.is_dir() {
                    anyhow::bail!(
                        "storage.sqlite_path `{shown}` cannot be created: its \
                         ancestor `{}` is a file, not a directory",
                        sanitize_terminal(&ancestor.display().to_string())
                    );
                }
                if !metadata_dir_creatable(&meta) {
                    anyhow::bail!(
                        "storage.sqlite_path `{shown}` cannot be created: its \
                         parent directory `{}` is not writable (read-only \
                         directory or owned by another user without write \
                         permission); serve cannot create the database there \
                         — fix its permissions or point sqlite_path elsewhere",
                        sanitize_terminal(&ancestor.display().to_string())
                    );
                }
                break;
            }
            Err(_) if std::fs::symlink_metadata(ancestor).is_ok() => {
                // The ancestor exists as a broken symlink:
                // serve cannot create through it either.
                anyhow::bail!(
                    "storage.sqlite_path `{shown}` cannot be created: its \
                     ancestor `{}` is a broken symlink, not a directory",
                    sanitize_terminal(&ancestor.display().to_string())
                );
            }
            Err(_) => match ancestor.parent().filter(|p| !p.as_os_str().is_empty()) {
                Some(next) => ancestor = next,
                // No existing ancestor at all (a relative path
                // whose chain never lands): the CWD judgement
                // above is the last word; do not invent one.
                None => break,
            },
        }
    }
    Ok(())
}

/// True when no inference key is configured or resolvable
/// from the environment (admin keys alone do not count).
fn inference_open(cfg: &AppConfig, env_lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    !cfg.server.api_keys.iter().any(|k| !k.trim().is_empty())
        && !cfg
            .server
            .api_key_env
            .iter()
            // Invalid names are never looked up (wave 88 batch A).
            .any(|name| {
                is_valid_env_name(name) && env_lookup(name).is_some_and(|v| !v.trim().is_empty())
            })
}

/// The resolved addresses serve could actually bind,
/// judged by `probe` (wave 85 batch B): serve binds every
/// resolved address, warns on failures, and serves on the
/// rest, so both validate's startability and its
/// open-auth judgement run over this subset only.
fn bindable_addrs(
    addrs: &[std::net::SocketAddr],
    mut probe: impl FnMut(std::net::IpAddr) -> bool,
) -> Vec<std::net::SocketAddr> {
    addrs
        .iter()
        .copied()
        .filter(|addr| probe(addr.ip()))
        .collect()
}

/// First non-loopback address in `addrs`, if any: the
/// open-auth refusal target over bindable listeners.
fn first_non_loopback(addrs: &[std::net::SocketAddr]) -> Option<std::net::SocketAddr> {
    addrs.iter().copied().find(|addr| !addr.ip().is_loopback())
}

/// `config validate` startability gate (wave 80 batch C):
/// validate exited 0 for configs serve cannot start — an
/// open non-loopback bind serve refuses, and a bind host
/// serve cannot resolve. Both now fail validate with the
/// named reason, judged exactly as serve judges them: the
/// host is resolved to every address it names (a hostname
/// resolving only to loopback is loopback, whatever its
/// spelling), and open serving is refused only when a
/// resolved address is non-loopback without the explicit
/// opt-in. Degraded provider secrets keep their existing
/// validate behaviour; this gate is only about starting.
fn validate_serve_startable(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    use std::net::ToSocketAddrs;
    let host = cfg
        .server
        .host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    // `.invalid` is a reserved TLD (RFC 2606) that can
    // never name a bind address; a wildcard resolver that
    // answers for it anyway must not make validate pass a
    // host serve cannot bind.
    let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lc == "invalid" || host_lc.ends_with(".invalid") {
        anyhow::bail!(
            "cannot resolve bind host `{}`: `.invalid` is a reserved TLD that never resolves; serve would fail to start — fix server.host",
            sanitize_terminal(host)
        );
    }
    let addrs: Vec<std::net::SocketAddr> = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        vec![std::net::SocketAddr::new(ip, cfg.server.port)]
    } else if let Some(addrs) = localhost_bind_addrs(host, cfg.server.port) {
        addrs
    } else {
        // Bounded like serve (wave 108 batch C): the
        // synchronous lookup had no bound, so a wedged
        // resolver hung validate forever while serve
        // gave up at BIND_DNS_TIMEOUT.
        let owned_host = host.to_string();
        let port = cfg.server.port;
        let resolved = run_bounded(BIND_DNS_TIMEOUT, move || {
            (owned_host.as_str(), port)
                .to_socket_addrs()
                .map(|addrs| addrs.collect::<Vec<_>>())
        });
        match resolved {
            Some(Ok(addrs)) => addrs,
            Some(Err(e)) => {
                anyhow::bail!(
                    "cannot resolve bind host `{}`: {e}; serve would fail to start — \
                     fix server.host",
                    sanitize_terminal(host)
                )
            }
            None => {
                anyhow::bail!(
                    "cannot resolve bind host `{}`: DNS lookup timed out after \
                     {BIND_DNS_TIMEOUT:?}; serve would fail to start — fix server.host",
                    sanitize_terminal(host)
                )
            }
        }
    };
    if addrs.is_empty() {
        anyhow::bail!(
            "bind host `{}` resolved to no addresses; serve would fail to start",
            sanitize_terminal(host)
        );
    }
    // Local bindability (wave 84 batch C): a host literal
    // naming an address assigned to no local interface
    // (203.0.113.7, another machine's LAN IP) resolved fine
    // and validated clean, then serve died at bind. No
    // interface-enumeration API exists in std without a new
    // dependency, so probe the way serve itself judges: it
    // binds every resolved address and serves on the ones
    // that succeed, failing only when all fail. The probe
    // binds an ephemeral port (never the configured one —
    // port-in-use stays out of validate's scope) and closes
    // immediately; wildcard and loopback always bind.
    // Probe EVERY resolved address, not just until the
    // first success (wave 85 batch B): serve binds each,
    // warns on the failures, and serves on the rest, and
    // its open-auth refusal judges only the listeners it
    // actually bound. Validate used to stop at the first
    // bindable address yet judge open-auth over ALL
    // resolved addresses, so a hostname resolving to a
    // bindable loopback plus a non-bindable public address
    // failed validate while serve started loopback-only.
    let mut bind_error: Option<String> = None;
    let bindable = bindable_addrs(&addrs, |ip| {
        match std::net::TcpListener::bind(std::net::SocketAddr::new(ip, 0)) {
            Ok(listener) => {
                drop(listener);
                true
            }
            Err(e) => {
                bind_error = Some(format!("{ip}: {e}"));
                false
            }
        }
    });
    if bindable.is_empty() {
        anyhow::bail!(
            "bind host `{}` is not assigned to a local interface ({}); serve \
             would fail to start — fix server.host (use 127.0.0.1, 0.0.0.0, \
             or an address assigned to this machine)",
            sanitize_terminal(host),
            bind_error.unwrap_or_else(|| "no address could be bound".to_string())
        );
    }
    if inference_open(cfg, &env_lookup) && !cfg.server.allow_open_non_loopback {
        if let Some(addr) = first_non_loopback(&bindable) {
            anyhow::bail!(
                "server is open (no server.api_keys) on non-loopback address {addr} \
                 (server.host `{}`): serve will refuse to start — set server.api_keys \
                 (or server.api_key_env), bind to loopback, or opt in explicitly with \
                 server.allow_open_non_loopback = true",
                sanitize_terminal(&cfg.server.host)
            );
        }
    }
    Ok(())
}

/// `config validate` warnings mirroring serve (wave 77
/// batch C): the `allow_open_non_loopback` opt-in itself,
/// zero providers, plus key hygiene serve accepts silently
/// (duplicate inference keys, an admin key identical to an
/// inference key, a very short key) used to validate clean
/// with no hint. Warning only: the caller prints them and
/// still exits 0. (Open non-loopback WITHOUT the opt-in is
/// no longer a warning: `validate_serve_startable` fails
/// validate for it, wave 80 batch C.) Key values are never
/// printed.
fn config_validate_warnings(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if inference_open(cfg, &env_lookup)
        && !bind_host_is_loopback(&cfg.server.host)
        && cfg.server.allow_open_non_loopback
    {
        warnings.push(format!(
            "server.allow_open_non_loopback = true and the server is open \
             (no server.api_keys) on non-loopback host `{}`: anyone who \
             can reach the port can use it — set server.api_keys to \
             require auth",
            sanitize_terminal(&cfg.server.host)
        ));
    } else if cfg.server.allow_open_non_loopback {
        // The opt-in is inert while keyed or loopback-bound,
        // but it is a standing decision to serve open if the
        // keys or bind change: name it whenever it is set.
        warnings.push(
            "server.allow_open_non_loopback = true: if inference keys are \
             removed on a non-loopback bind the server will serve open to \
             anyone who can reach the port"
                .to_string(),
        );
    }
    if cfg.providers.is_empty() {
        warnings.push(no_providers_message(cfg));
    }
    // Shared with serve startup and hot reload (wave 78
    // batch C): one wording, every surface.
    warnings.extend(vibe_router_config::key_hygiene_warnings(cfg, env_lookup));
    // Explicit-but-ignored server.log_dir (wave 83 batch C).
    if let Some(warning) = vibe_router_config::log_dir_warning(cfg) {
        warnings.push(warning);
    }
    warnings
}

/// `config validate` with no file at the default path
/// (wave 86 batch C): serve starts there with the minimal
/// empty configuration, but validate hard-failed — the two
/// contradicted each other in an empty directory. Validate
/// now judges that same minimal configuration (sqlite path
/// and startability included, so an unwritable default
/// database still fails) and reports it with warnings,
/// exit 0. An explicitly named missing file (`-c other.toml`)
/// stays a hard error in the caller, like serve.
fn validate_missing_default_config(path: &Path) -> Result<String> {
    let mut cfg = AppConfig::minimal();
    let hardware = vibe_router_core::HardwareProfile::detect(None);
    cfg.storage.sqlite_path = expand_config_path(&hardware, path, &cfg.storage.sqlite_path);
    let context = || {
        format!(
            "no config file at {}; the minimal empty configuration \
             serve would start with is not startable",
            sanitize_terminal(&path.display().to_string())
        )
    };
    validate_sqlite_path(&cfg.storage.sqlite_path).with_context(context)?;
    validate_serve_startable(&cfg, vibe_router_core::lookup_env_var).with_context(context)?;
    let mut out = String::new();
    out.push_str(&format!("{}\n", no_config_warning(path, None, None)));
    out.push_str(&format!(
        "✓ Minimal empty configuration is valid (no config file at {})\n",
        sanitize_terminal(&path.display().to_string())
    ));
    out.push_str(&format!(
        "  Effective bind:       {}:{}\n",
        sanitize_terminal(&cfg.server.host),
        cfg.server.port
    ));
    out.push_str("  Providers configured: 0\n");
    out.push_str("  Combos configured:    0\n");
    out.push_str(&format!(
        "  Storage SQLite:       {}\n",
        sanitize_terminal(&cfg.storage.sqlite_path)
    ));
    for warning in config_validate_warnings(&cfg, vibe_router_core::lookup_env_var) {
        out.push_str(&format!("warning: {warning}\n"));
    }
    Ok(out)
}

fn cmd_config_validate(args: ValidateArgs) -> Result<()> {
    reject_json(&args.args, "config validate")?;
    let strict = args.strict;
    let args = args.args;
    // Missing file: default path mirrors serve's minimal
    // start (wave 86 batch C); an explicitly named missing
    // file is a hard error. Presence is judged by
    // symlink_metadata so a broken symlink still errors in
    // the load below instead of reading as "no config".
    if matches!(
        std::fs::symlink_metadata(&args.config),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        if args.config != Path::new(DEFAULT_CONFIG) {
            anyhow::bail!(
                "Config file not found: {}",
                sanitize_terminal(&args.config.display().to_string())
            );
        }
        return emit(&validate_missing_default_config(&args.config)?);
    }
    let mut cfg = AppConfig::load(config_path_str(&args.config)?).with_context(|| {
        format!(
            "Configuration invalid in {}",
            sanitize_terminal(&args.config.display().to_string())
        )
    })?;
    // Same {{PORTABLE_ROOT}} expansion serve applies, so the
    // reported storage path is the one that will be opened.
    let hardware = vibe_router_core::HardwareProfile::detect(None);
    cfg.storage.sqlite_path = expand_config_path(&hardware, &args.config, &cfg.storage.sqlite_path);
    validate_sqlite_path(&cfg.storage.sqlite_path).with_context(|| {
        format!(
            "Configuration invalid in {}",
            sanitize_terminal(&args.config.display().to_string())
        )
    })?;
    validate_serve_startable(&cfg, vibe_router_core::lookup_env_var).with_context(|| {
        format!(
            "Configuration invalid in {}",
            sanitize_terminal(&args.config.display().to_string())
        )
    })?;
    let secrets =
        validate_secrets(&cfg, &vibe_router_core::lookup_env_var, strict).with_context(|| {
            format!(
                "Configuration invalid in {}",
                sanitize_terminal(&args.config.display().to_string())
            )
        })?;

    // Names/paths are config-supplied: sanitize before they hit
    // the terminal, and build one string so a closed pipe is a
    // clean exit via emit, not a println panic part-way through.
    let mut out = String::new();
    out.push_str(&format!(
        "✓ Configuration is valid ({})\n",
        sanitize_terminal(&args.config.display().to_string())
    ));
    out.push_str(&format!(
        "  Providers configured: {}\n",
        cfg.providers.len()
    ));
    for p in &cfg.providers {
        out.push_str(&format!(
            "    - {:<16} ({} declared model{})\n",
            sanitize_terminal(&p.id),
            p.models.len(),
            if p.models.len() == 1 { "" } else { "s" }
        ));
    }
    out.push_str(&format!("  Combos configured:    {}\n", cfg.combos.len()));
    for c in &cfg.combos {
        let chain = c
            .models
            .iter()
            .map(|m| sanitize_terminal(m))
            .collect::<Vec<_>>()
            .join(" -> ");
        out.push_str(&format!(
            "    - {:<16} [{}]\n",
            sanitize_terminal(&c.name),
            chain
        ));
    }
    out.push_str(&format!(
        "  Error rules:          {}\n",
        cfg.router.error_rules.len()
    ));
    out.push_str(&format!(
        "  Storage SQLite:       {}\n",
        sanitize_terminal(&cfg.storage.sqlite_path)
    ));
    // Env and file secrets counted separately, resolved
    // against total: a warning-only reference must not
    // read as resolved (wave 82).
    out.push_str(&format!(
        "  Env secrets resolved: {}/{}\n",
        secrets.env_resolved, secrets.env_total
    ));
    out.push_str(&format!(
        "  File secrets resolved: {}/{}\n",
        secrets.file_resolved, secrets.file_total
    ));
    for warning in &secrets.warnings {
        out.push_str(&format!("{warning}\n"));
    }
    for warning in config_validate_warnings(&cfg, vibe_router_core::lookup_env_var) {
        out.push_str(&format!("warning: {warning}\n"));
    }
    // Exposed (group/world readable or writable) config /
    // `file:` secrets (wave 84 batch C, write bits wave 88
    // batch A): warning only, validate still exits 0.
    for warning in secret_permission_warnings(&cfg, Some(args.config.as_path())) {
        out.push_str(&format!("warning: {warning}\n"));
    }
    emit(&out)
}

/// `providers list --json` payload. Query/fragment stripped
/// from `base_url` too: `https://host/v1?api_key=…` must not
/// echo the secret into list output (text or JSON).
fn providers_list_json(cfg: &AppConfig) -> serde_json::Value {
    serde_json::Value::Array(
        cfg.providers
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "display_name": p.display_name,
                    "base_url": redact_url_display(&p.base_url),
                    "passthrough": p.passthrough,
                    "models": p.models.iter().map(|m| &m.id).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

/// The empty `providers list` line. With no config file
/// (wave 76 batch B) it named the missing file as if it
/// had been read ("No providers configured in
/// vibe-router.toml" for a file that does not exist).
fn providers_empty_message(config_path: &Path, config_existed: bool) -> String {
    let shown = sanitize_terminal(&config_path.display().to_string());
    if config_existed {
        format!("No providers configured in {shown}\n")
    } else {
        format!(
            "No providers configured (no config file at {shown}; \
             using minimal empty configuration)\n"
        )
    }
}

/// The `providers list` MODELS cell for one provider.
/// Passthrough is marked beside declared models too
/// (wave 82 batch C): it used to show only when no models
/// were declared, hiding that undeclared models also
/// forward to this provider.
fn providers_list_models_str(p: &vibe_router_config::ProviderConfig) -> String {
    if p.models.is_empty() {
        if p.passthrough {
            "(all / passthrough)".to_string()
        } else {
            "(none declared)".to_string()
        }
    } else {
        let declared = p
            .models
            .iter()
            .map(|m| sanitize_terminal(&m.id))
            .collect::<Vec<_>>()
            .join(", ");
        if p.passthrough {
            format!("{declared}, (+ passthrough)")
        } else {
            declared
        }
    }
}

/// The `providers list` AUTH cell for one provider. A
/// provider stating no credential at all (empty or
/// whitespace-only `secret`/`secrets`/`api_keys`, the exact
/// set `AuthConfig::resolve_with_extras` folds into
/// `Auth::None`) reads `none`, never the default scheme:
/// the scheme label alone claimed a configured key where
/// the transport sends none (wave 98 batch C).
fn providers_list_auth_str(p: &vibe_router_config::ProviderConfig) -> String {
    let has_credential = !p.auth.secret.trim().is_empty()
        || p.auth.secrets.iter().any(|s| !s.trim().is_empty())
        || p.auth.api_keys.iter().any(|s| !s.trim().is_empty());
    if !has_credential {
        return "none".to_string();
    }
    match &p.auth.scheme {
        vibe_router_config::AuthScheme::Bearer => "bearer".to_string(),
        vibe_router_config::AuthScheme::Custom { header_name } => sanitize_terminal(header_name),
    }
}

fn cmd_providers_list(args: CommonArgs) -> Result<()> {
    let loaded = load_cli_config(&args.config)?;
    let config_existed = loaded.config_existed;
    let cfg = loaded.cfg;
    if args.json {
        return emit(&format!(
            "{}\n",
            serde_json::to_string_pretty(&providers_list_json(&cfg))?
        ));
    }

    if cfg.providers.is_empty() {
        return emit(&providers_empty_message(&args.config, config_existed));
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:<18} {:<10} {:<36} MODELS\n",
        "PROVIDER", "AUTH", "BASE URL"
    ));
    out.push_str(&format!("{}\n", "-".repeat(78)));
    for p in &cfg.providers {
        let auth_str = providers_list_auth_str(p);
        let models_str = providers_list_models_str(p);
        let redacted = redact_url_display(&p.base_url);
        let base = truncate_chars(&redacted, 34);
        out.push_str(&format!(
            "{} {} {} {}\n",
            pad_display(&truncate_chars(&sanitize_terminal(&p.id), 18), 18),
            pad_display(&truncate_chars(&auth_str, 10), 10),
            pad_display(&base, 36),
            models_str
        ));
    }
    emit(&out)
}

/// Make operator-/server-supplied text inert on a terminal:
/// control characters (ESC above all, plus newlines, tabs, DEL
/// and the C1 range) and bidi/zero-width format characters are
/// replaced with `?`. Alias/provider/model names come from the
/// config file, the database, or a live server's JSON — any of
/// them could otherwise smuggle ANSI escapes (clear screen,
/// fake prompt lines, OSC hyperlinks/clipboard) into every
/// list/TUI/confirmation that prints them. JSON output does not
/// need this (serde escapes control characters), so JSON keeps
/// the raw values as data.
fn sanitize_terminal(text: &str) -> String {
    sanitize_terminal_inner(text, false)
}

/// Multi-line variant for whole error messages (wave 86
/// batch C): config-supplied escapes reached stderr raw
/// through the top-level error print and the hot-reload
/// rejection warnings, even though every name printed
/// elsewhere was sanitized. Newlines and tabs survive (the
/// message structure is ours); every other control and
/// bidi/zero-width format character is replaced, exactly
/// like [`sanitize_terminal`]. Public for the binary's
/// error boundary in `main`.
pub fn sanitize_terminal_multiline(text: &str) -> String {
    sanitize_terminal_inner(text, true)
}

fn sanitize_terminal_inner(text: &str, keep_newlines_tabs: bool) -> String {
    text.chars()
        .map(|c| {
            if keep_newlines_tabs && (c == '\n' || c == '\t') {
                c
            } else if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// Redact a URL for display: userinfo *and* the whole query
/// string/fragment are stripped (either can carry a credential:
/// `https://user:pass@host/?api_key=…`), then the result is
/// made terminal-inert. Every URL the CLI prints — provider and
/// proxy lists (text and JSON), admin endpoints in headers,
/// errors and confirmations — goes through here; the stored /
/// requested URL itself is never altered.
fn redact_url_display(url: &str) -> String {
    sanitize_terminal(&vibe_router_providers::redact_url_for_log(url))
}

/// Recursively redact URL-shaped string values in a JSON body
/// about to be printed (live `models`/`combos`/`rates`/cache
/// payloads are server-supplied and may embed credentialed
/// `base_url`/`endpoint` fields). Keys naming a URL are
/// redacted; everything else is data and passes through.
fn redact_json_urls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                let lower = key.to_ascii_lowercase();
                if lower.contains("url") || lower == "endpoint" {
                    if let serde_json::Value::String(text) = v {
                        *text = vibe_router_providers::redact_url_for_log(text);
                    }
                }
                redact_json_urls(v);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_urls(item);
            }
        }
        _ => {}
    }
}

/// Write to stdout, treating a closed pipe (`| head`) as a clean
/// exit instead of the `println!` panic on EPIPE (which exited
/// 101 with a panic message). Chosen exit behaviour: EPIPE is
/// success (exit 0) — the downstream consumer asked for no more
/// output, which is not a failure of this command. All stdout
/// output routes through here (or [`emit_closed`]).
fn emit(text: &str) -> Result<()> {
    emit_closed(text).map(|_| ())
}

/// Like [`emit`], but reports whether stdout is a closed pipe
/// so looping callers (TUI refresh) exit instead of spinning
/// forever writing into the void.
fn emit_closed(text: &str) -> Result<bool> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    emit_to(&mut lock, text)
}

/// [`emit_closed`] against an arbitrary writer (unit-testable
/// broken-pipe behaviour without a subprocess).
fn emit_to(writer: &mut impl std::io::Write, text: &str) -> Result<bool> {
    match writer
        .write_all(text.as_bytes())
        .and_then(|()| writer.flush())
    {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// One warning line to stderr, ignoring write errors: a closed
/// stderr pipe must not panic (`eprintln!` does) or fail a
/// command whose stdout answer was fine.
fn warn_line(text: &str) {
    use std::io::Write;
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = writeln!(lock, "{text}");
}

/// Display width of one character in terminal cells, without a
/// unicode-width dependency: combining marks and zero-width
/// format characters are 0, East-Asian wide/fullwidth and the
/// common emoji blocks are 2, everything else is 1. Approximate
/// by design — it keeps box borders aligned for CJK/emoji names
/// where a char count visibly overflows.
fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    if c.is_control()
        || matches!(cp, 0x0300..=0x036f | 0x0483..=0x0489 | 0x0591..=0x05bd
            | 0x0610..=0x061a | 0x064b..=0x065f | 0x0670 | 0x06d6..=0x06dc
            | 0x0e31 | 0x0e34..=0x0e3a | 0x0e47..=0x0e4e | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff | 0x200b..=0x200f | 0x202a..=0x202e
            | 0x2060..=0x2064 | 0x20d0..=0x20ff | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f | 0xfeff)
    {
        return 0;
    }
    if matches!(cp, 0x1100..=0x115f | 0x2329..=0x232a | 0x2e80..=0xa4cf
        | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe10..=0xfe19
        | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f | 0x1f900..=0x1f9ff | 0x1f680..=0x1f6ff
        | 0x20000..=0x3fffd)
    {
        return 2;
    }
    1
}

/// Terminal-cell width of a string (see [`char_display_width`]).
fn display_width(text: &str) -> usize {
    text.chars().map(char_display_width).sum()
}

/// Pad with spaces to a display width (format's `{:<width$}`
/// pads by char count, misaligning wide characters).
fn pad_display(text: &str, width: usize) -> String {
    let mut out = text.to_string();
    for _ in display_width(text)..width {
        out.push(' ');
    }
    out
}

/// Truncate to `width` terminal cells with an ellipsis marker.
fn truncate_chars(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = char_display_width(c);
        if used + w > width - 1 {
            break;
        }
        out.push(c);
        used += w;
    }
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

/// Largest CLI HTTP response body read into memory (wave 39
/// audit L2): admin/live/update answers are small JSON; an
/// endpoint streaming unbounded bytes must not be slurped
/// whole by `resp.json()`/`resp.text()`.
const MAX_CLI_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Read a response body chunk by chunk under
/// [`MAX_CLI_RESPONSE_BYTES`]; over the cap is an error
/// naming it, and the rest of the body is never read.
async fn read_response_capped(mut resp: reqwest::Response) -> std::result::Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if body.len() + chunk.len() > MAX_CLI_RESPONSE_BYTES {
            return Err("response body exceeds the 8 MiB cap".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn read_response_json_capped(
    resp: reqwest::Response,
) -> std::result::Result<serde_json::Value, String> {
    let body = read_response_capped(resp).await?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

async fn read_response_text_capped(resp: reqwest::Response) -> std::result::Result<String, String> {
    let body = read_response_capped(resp).await?;
    String::from_utf8(body).map_err(|e| e.to_string())
}

/// Detail from an admin error envelope, for CLI error messages.
fn admin_error_detail(body: &serde_json::Value) -> String {
    body.get("error")
        .and_then(|e| e.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(|d| format!(": {}", sanitize_terminal(d)))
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
/// caller); every other failure — a transport error (something
/// non-HTTP holding the configured port, a reset, a TLS failure),
/// a non-2xx, or an unparseable answer — falls back only when
/// the endpoint was implicit. An explicit `--endpoint` that
/// answers 401/500 or speaks garbage is an error, not a silent
/// config view (wave 83 batch C: the implicit case used to
/// hard-error on the non-HTTP port holder, the one situation
/// the labelled config fallback exists for).
async fn fetch_live(
    endpoint: &str,
    admin_key: &Option<String>,
    path: &str,
    explicit: bool,
) -> Result<LiveFetch> {
    // Display form only: the endpoint may carry credentials in
    // userinfo/query (refused by admin_command_target, but this
    // function must never echo them regardless of caller).
    let shown = redact_url_display(endpoint);
    let url = format!("{endpoint}{path}");
    let resp = match admin_req(&admin_client(2), reqwest::Method::GET, &url, admin_key)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) if e.is_timeout() || is_connection_refused(&e) => {
            return Ok(LiveFetch::Fallback(format!(
                "cannot reach {shown} ({})",
                if e.is_timeout() {
                    "timed out after 2s"
                } else {
                    "connection refused"
                }
            )));
        }
        Err(e) if !explicit => {
            return Ok(LiveFetch::Fallback(format!(
                "cannot reach {shown} ({})",
                e.without_url()
            )));
        }
        Err(e) => {
            return Err(anyhow::Error::new(e.without_url())
                .context(format!("cannot reach Vibe Router at {shown}")));
        }
    };
    let status = resp.status();
    let body: serde_json::Value = match read_response_json_capped(resp).await {
        Ok(body) => body,
        Err(e) => {
            if explicit {
                return Err(anyhow::anyhow!(
                    "server at {shown} returned {status} with an unparseable body: {e}"
                ));
            }
            return Ok(LiveFetch::Fallback(format!(
                "server at {shown} returned {status} with an unparseable body"
            )));
        }
    };
    if !status.is_success() {
        let detail = admin_error_detail(&body);
        if explicit {
            anyhow::bail!("server at {shown} returned {status}{detail}");
        }
        return Ok(LiveFetch::Fallback(format!(
            "server at {shown} returned {status}{detail}"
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
                "capabilities": m.capabilities.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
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
                // Additive stated offer, mirroring
                // GET /v1/models (wave 95 batch C): the
                // same {type, grant_tokens_total, note}
                // object, or null when nothing stated one.
                "offer": m.stated_offer.as_ref().map(|offer| serde_json::json!({
                    "type": offer.kind.as_str(),
                    "grant_tokens_total": offer.grant_tokens_total,
                    "note": offer.note,
                })),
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
        .filter_map(|m| registry.combo(&m.id).map(|c| (m, c)))
        .map(|(m, c)| {
            let is_auto = auto.contains(&c.name) && !registry.is_file_combo(&c.name);
            let mut value = serde_json::json!({
                "name": c.name,
                "description": c.description,
                "models": c.models,
                "from_file": !is_auto,
                "auto": is_auto,
                "origin": if is_auto { "auto" } else { "file" },
                "shadowed_file": false,
                // Stated offer worst-case over members
                // (wave 100 batch C), mirroring
                // GET /api/combos; null when none stated.
                "offer": match &m.stated_offer {
                    Some(offer) => serde_json::json!({
                        "type": offer.kind.as_str(),
                        "grant_tokens_total": offer.grant_tokens_total,
                        "note": offer.note,
                    }),
                    None => serde_json::Value::Null,
                },
            });
            // Additive, mirroring GET /api/combos: present
            // only for a round-robin combo.
            if let Some(limit) = c.strategy.sticky_limit() {
                value["strategy"] = serde_json::json!(c.strategy.as_str());
                value["sticky_limit"] = serde_json::json!(limit);
            }
            value
        })
        .collect()
}

/// Stated-offer label shared by the models and combos
/// tables (wave 100 batch C): one-time credit labelled
/// as such, size only where stated, never recurring
/// free; absent/null offer is the dash.
fn offer_label(offer: &serde_json::Value) -> String {
    match offer["type"].as_str() {
        Some("one_time_credit") => match offer["grant_tokens_total"].as_u64() {
            Some(grant) => format!("one-time credit ({grant} tokens)"),
            None => "one-time credit (grant size not stated)".to_string(),
        },
        Some("free_tier") => "free tier".to_string(),
        Some("card_or_deposit") => "card/deposit".to_string(),
        Some("unknown") => "offer unknown".to_string(),
        Some(other) => sanitize_terminal(other),
        None => "—".to_string(),
    }
}

fn render_models_table(entries: &[serde_json::Value]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<38} {:<14} {:<22} {:<6} {:<12} {:<10} {}\n",
        "MODEL ID", "OWNER", "PRICE µ$/1M p/c", "FREE", "RPM used/lim", "TIER", "OFFER"
    ));
    out.push_str(&format!("{}\n", "-".repeat(104)));
    if entries.is_empty() {
        out.push_str("(none)\n");
        return out;
    }
    for m in entries {
        let id = sanitize_terminal(m["id"].as_str().unwrap_or("?"));
        let owner = sanitize_terminal(m["owned_by"].as_str().unwrap_or("?"));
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
        let tier = sanitize_terminal(m["tier"].as_str().unwrap_or("—"));
        // Stated offer (wave 95 batch C): a one-time
        // credit grant is labelled as such, size only
        // where stated, never as recurring free.
        let offer = offer_label(&m["offer"]);
        out.push_str(&format!(
            "{:<38} {:<14} {:<22} {:<6} {:<12} {:<10} {}\n",
            truncate_chars(&id, 38),
            truncate_chars(&owner, 14),
            price,
            free,
            rpm,
            truncate_chars(&tier, 10),
            offer
        ));
    }
    out
}

fn render_combos_table(entries: &[serde_json::Value]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<24} {:<9} {:<6} {:<10} {:<16} {:<42} {}\n",
        "COMBO", "ORIGIN", "AUTO", "SHADOWED", "STRATEGY", "OFFER", "CHAIN"
    ));
    out.push_str(&format!("{}\n", "-".repeat(147)));
    if entries.is_empty() {
        out.push_str("(none)\n");
        return out;
    }
    for c in entries {
        let name = sanitize_terminal(c["name"].as_str().unwrap_or("?"));
        let origin = sanitize_terminal(c["origin"].as_str().unwrap_or("?"));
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
                    .map(sanitize_terminal)
                    .collect::<Vec<_>>()
                    .join(" -> ")
            })
            .unwrap_or_default();
        // Strategy column (wave 52): round-robin states its
        // sticky batch; absent strategy is the fallback
        // ladder (generated auto chains included).
        let strategy = match c["strategy"].as_str() {
            Some("round_robin") => match c["sticky_limit"].as_u64() {
                Some(limit) => format!("round_robin x{limit}"),
                None => "round_robin".to_string(),
            },
            Some(other) => sanitize_terminal(other),
            None => "fallback".to_string(),
        };
        let desc = c["description"]
            .as_str()
            .map(|d| format!(" ({})", sanitize_terminal(d)))
            .unwrap_or_default();
        out.push_str(&format!(
            "{:<24} {:<9} {:<6} {:<10} {:<16} {:<42} {}{}\n",
            truncate_chars(&name, 24),
            origin,
            auto,
            shadowed,
            truncate_chars(&strategy, 16),
            truncate_chars(&offer_label(&c["offer"]), 42),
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
    let (endpoint, admin_key, explicit) = admin_command_target(endpoint_flag, &cfg)?;
    let shown_endpoint = redact_url_display(&endpoint);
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
                    "server at {shown_endpoint} returned an unexpected {path} shape; \
                     is it a Vibe Router server?"
                );
            }
            None => {
                warn_line(&format!(
                    "warning: server at {shown_endpoint} returned an unexpected {path} shape; \
                     showing config-only {noun} (runtime/catalog entries and aliases \
                     are not included)"
                ));
                ("config", config_entries(&cfg))
            }
        },
        LiveFetch::Fallback(reason) => {
            warn_line(&format!(
                "warning: {}; showing config-only {noun} \
                 (runtime/catalog entries and aliases are not included)",
                sanitize_terminal(&reason)
            ));
            ("config", config_entries(&cfg))
        }
    };
    if args.json {
        let mut entries = entries;
        for entry in &mut entries {
            redact_json_urls(entry);
        }
        let wrapped = serde_json::json!({
            "source": source,
            "endpoint": shown_endpoint,
            noun: entries,
        });
        return Ok(format!("{}\n", serde_json::to_string_pretty(&wrapped)?));
    }
    let header = if source == "live" {
        format!("{} (live from {shown_endpoint}):\n", capitalize(noun))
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

/// Live `/v1/models` shape gate (wave 86 batch C): the
/// extractor accepted any array, so `{"data":[1,2,"x"]}`
/// from a non-Router server rendered `?` rows as live with
/// exit 0. Every entry must be an object with a string
/// `id`; anything else is the wrong shape (`None`: explicit
/// endpoint errors, implicit falls back labelled).
fn extract_live_models(body: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let entries = body["data"].as_array()?;
    entries
        .iter()
        .all(|e| e.is_object() && e["id"].is_string())
        .then(|| entries.clone())
}

/// Live `/api/combos` shape gate (wave 86 batch C): every
/// entry must be an object with a string `name` and an
/// array `models`, same wrong-shape handling as models.
fn extract_live_combos(body: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let entries = body.as_array()?;
    entries
        .iter()
        .all(|e| e.is_object() && e["name"].is_string() && e["models"].is_array())
        .then(|| entries.clone())
}

fn cmd_models(endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    emit(&cmd_live_or_config(
        endpoint,
        &args,
        "/v1/models",
        "models",
        extract_live_models,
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
        extract_live_combos,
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
    let (endpoint, admin_key, _explicit) = admin_command_target(endpoint_flag, &cfg)?;
    let shown = redact_url_display(&endpoint);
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
        let resp = req.send().await.map_err(|e| {
            anyhow::Error::new(e.without_url())
                .context(format!("cannot reach Vibe Router at {shown}"))
        })?;
        let status = resp.status();
        let text = read_response_text_capped(resp).await.map_err(|e| {
            anyhow::anyhow!("server at {shown} returned {status} with an unreadable body: {e}")
        })?;
        let parsed: serde_json::Value =
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            anyhow::bail!(
                "server at {shown} returned {status}{}",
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
        let id = sanitize_terminal(r["id"].as_str().unwrap_or("?"));
        // Frontier figures are estimates that gate the daily
        // budget, not stated prices: flag them every time.
        let source = match r["source"].as_str().unwrap_or("?") {
            "frontier" => "~frontier-estimate".to_string(),
            other => sanitize_terminal(other),
        };
        let effective = match (
            r["effective"]["prompt_micros"].as_u64(),
            r["effective"]["completion_micros"].as_u64(),
        ) {
            (Some(p), Some(c)) => {
                // Stated cache rates only; unstated prices cache
                // tokens at the 0.1x / 1.25x multipliers and is
                // not shown as a stated figure.
                let read = r["effective"]["cache_read_micros"].as_u64();
                let creation = r["effective"]["cache_creation_micros"].as_u64();
                let base = match (read, creation) {
                    (Some(read), Some(creation)) => {
                        format!("{p}/{c} (cache {read}/{creation})")
                    }
                    (Some(read), None) => format!("{p}/{c} (cache read {read})"),
                    (None, Some(creation)) => {
                        format!("{p}/{c} (cache creation {creation})")
                    }
                    (None, None) => format!("{p}/{c}"),
                };
                // Stated unit rates only (wave 58 batch B):
                // per image / per 1M speech chars / per
                // transcription second / per search unit.
                let mut unit_parts = Vec::new();
                for (label, field) in [
                    ("image", "image_micros"),
                    ("speech-char/1M", "speech_char_micros"),
                    ("transcription-sec", "transcription_second_micros"),
                    ("search-unit", "search_unit_micros"),
                ] {
                    if let Some(v) = r["effective"][field].as_u64() {
                        unit_parts.push(format!("{label} {v}"));
                    }
                }
                if unit_parts.is_empty() {
                    base
                } else {
                    format!("{base} (unit µ$: {})", unit_parts.join(", "))
                }
            }
            _ => "— (unpriced)".to_string(),
        };
        out.push_str(&format!(
            "{:<38} {:<20} {}\n",
            truncate_chars(&id, 38),
            source,
            effective
        ));
    }
    out
}

/// Shape gate for `GET /api/rates` (wave 84 batch C): a
/// wrong-shaped 200 (`{}`, an error envelope, another
/// service entirely) used to render as an empty rates
/// table and exit 0 — fabricated "no models priced". Like
/// `models`/`combos`, the entry array and each entry's
/// load-bearing fields must be present and typed.
fn rates_entries(body: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let entries = body.get("rates")?.as_array()?;
    for entry in entries {
        entry.get("id")?.as_str()?;
        entry.get("source")?.as_str()?;
        match entry.get("effective")? {
            serde_json::Value::Null => {}
            effective => {
                effective.get("prompt_micros")?.as_u64()?;
                effective.get("completion_micros")?.as_u64()?;
            }
        }
    }
    Some(entries.clone())
}

fn cmd_rates_list(endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    let (endpoint, _status, mut body) =
        rates_admin_call(endpoint, &args, reqwest::Method::GET, "/api/rates", None)?;
    let entries = rates_entries(&body).ok_or_else(|| {
        anyhow::anyhow!(
            "server at {} returned an unexpected /api/rates shape; \
             is it a Vibe Router server?",
            redact_url_display(&endpoint)
        )
    })?;
    if args.json {
        redact_json_urls(&mut body);
        return emit(&format!("{}\n", serde_json::to_string_pretty(&body)?));
    }
    emit(&format!(
        "Rates (live from {}; ~frontier-estimate = embedded estimate, not a stated price):\n{}",
        redact_url_display(&endpoint),
        render_rates_table(&entries)
    ))
}

fn cmd_rates_set(
    model: String,
    rates: vibe_router_storage::Rates,
    endpoint: Option<String>,
    args: CommonArgs,
) -> Result<()> {
    let vibe_router_storage::Rates {
        prompt_micros,
        completion_micros,
        cache_read_micros,
        cache_creation_micros,
        image_micros,
        speech_char_micros,
        transcription_second_micros,
        search_unit_micros,
    } = rates;
    // Client-side ceiling, before any network call: the same
    // bound the API and storage enforce, so an absurd rate fails
    // here with the reason instead of pricing usage at a cost
    // that wraps the budget gate off.
    rates.validate().map_err(|e| anyhow::anyhow!(e))?;
    // Cache rates ride only when stated, so the request shape for
    // a plain rate is unchanged (and an older server, which
    // rejects unknown fields, still accepts it).
    let mut payload = serde_json::json!({
        "model": model,
        "prompt_micros": prompt_micros,
        "completion_micros": completion_micros,
    });
    if let Some(cache_read) = cache_read_micros {
        payload["cache_read_micros"] = serde_json::json!(cache_read);
    }
    if let Some(cache_creation) = cache_creation_micros {
        payload["cache_creation_micros"] = serde_json::json!(cache_creation);
    }
    // Unit rates ride only when stated, same rule.
    for (field, value) in [
        ("image_micros", image_micros),
        ("speech_char_micros", speech_char_micros),
        ("transcription_second_micros", transcription_second_micros),
        ("search_unit_micros", search_unit_micros),
    ] {
        if let Some(value) = value {
            payload[field] = serde_json::json!(value);
        }
    }
    let (_endpoint, _status, mut body) = rates_admin_call(
        endpoint,
        &args,
        reqwest::Method::POST,
        "/api/rates",
        Some(payload),
    )?;
    if args.json {
        redact_json_urls(&mut body);
        return emit(&format!("{}\n", serde_json::to_string_pretty(&body)?));
    }
    let mut unit_parts = Vec::new();
    for (label, value) in [
        ("image", image_micros),
        ("speech-char/1M", speech_char_micros),
        ("transcription-sec", transcription_second_micros),
        ("search-unit", search_unit_micros),
    ] {
        if let Some(value) = value {
            unit_parts.push(format!("{label} {value}"));
        }
    }
    let unit_note = if unit_parts.is_empty() {
        String::new()
    } else {
        format!(", unit µ$: {}", unit_parts.join(", "))
    };
    let cache_note = match (cache_read_micros, cache_creation_micros) {
        (Some(read), Some(creation)) => {
            format!(", cache read/creation {read}/{creation} µ$/1M")
        }
        (Some(read), None) => format!(", cache read {read} µ$/1M"),
        (None, Some(creation)) => format!(", cache creation {creation} µ$/1M"),
        (None, None) => String::new(),
    };
    emit(&format!(
        "✓ Persisted rate for `{}`: {prompt_micros}/{completion_micros} µ$/1M prompt/completion{}{}{}\n",
        sanitize_terminal(&model),
        cache_note,
        unit_note,
        // A unit-only rate meter-bills: not free.
        if !rates.is_nonzero() {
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
        "✓ Removed persisted rate for `{}` (falls back to declared, then ~frontier-estimate)\n",
        sanitize_terminal(&model)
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
        let json_status = status_json(&cfg.storage.sqlite_path, &totals);
        return emit(&format!(
            "{}\n",
            serde_json::to_string_pretty(&json_status)?
        ));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "Database:          {}\n",
        sanitize_terminal(&cfg.storage.sqlite_path)
    ));
    out.push_str(&format!("Requests total:    {}\n", totals.requests));
    out.push_str(&format!("  Succeeded (2xx): {}\n", totals.succeeded));
    out.push_str(&format!("  Failed (4xx/5xx):{}\n", totals.failed));
    out.push_str(&format!(
        "Tokens:            {} prompt / {} completion\n",
        totals.prompt_tokens, totals.completion_tokens
    ));
    if totals.cache_read_input_tokens > 0 || totals.cache_creation_input_tokens > 0 {
        out.push_str(&format!(
            "  Prompt cache (of prompt): read {} / created {}\n",
            totals.cache_read_input_tokens, totals.cache_creation_input_tokens
        ));
    }
    if totals.estimated_usage_rows > 0 {
        out.push_str(&format!(
            "  (estimated rows: {})\n",
            totals.estimated_usage_rows
        ));
    }
    emit(&out)
}

/// `status --json` payload. Cache subsets carry the same names as
/// `/api/usage/totals` and `/api/status` so scripts see one shape.
fn status_json(database: &str, totals: &vibe_router_storage::Totals) -> serde_json::Value {
    serde_json::json!({
        "database": database,
        "requests": totals.requests,
        "succeeded": totals.succeeded,
        "failed": totals.failed,
        "prompt_tokens": totals.prompt_tokens,
        "completion_tokens": totals.completion_tokens,
        "cache_read_input_tokens": totals.cache_read_input_tokens,
        "cache_creation_input_tokens": totals.cache_creation_input_tokens,
        "estimated_usage_rows": totals.estimated_usage_rows,
    })
}

/// Mask a key for display. Short keys reveal nothing (a fixed
/// eight stars, so not even the length leaks — the old mask
/// showed 4+4 characters of a 9-character key, i.e. nearly all
/// of it, and the exact length of shorter ones). Medium keys
/// show 2+2, long keys 4+4. `env:`/`file:` references are shown
/// as references (never resolved), terminal-sanitized.
fn mask_key(key: &str) -> String {
    match vibe_router_core::parse_secret_reference(key) {
        Some(vibe_router_core::SecretRef::Env(name)) => {
            return format!("env:{}", sanitize_terminal(&name));
        }
        Some(vibe_router_core::SecretRef::File(path)) => {
            return format!("file:{}", sanitize_terminal(&path));
        }
        _ => {}
    }
    let chars: Vec<char> = key.chars().collect();
    let reveal = match chars.len() {
        0 => return String::new(),
        1..=12 => return "********".to_string(),
        13..=24 => 2,
        _ => 4,
    };
    let head: String = chars[..reveal].iter().collect();
    let tail: String = chars[chars.len() - reveal..].iter().collect();
    format!("{}…{}", sanitize_terminal(&head), sanitize_terminal(&tail))
}

/// Pool semantics shared by every key list the CLI prints
/// or persists (wave 84 batch C): trimmed, empties and
/// empty `env:`/`file:` references dropped, duplicates
/// collapsed — exactly `AuthConfig::resolve_with_extras`,
/// the pool the transport actually rotates over. The list
/// used to count raw entries, so blank and duplicate keys
/// read as serving keys that never serve.
fn pool_keys<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty()
            || vibe_router_core::parse_secret_reference(trimmed)
                == Some(vibe_router_core::SecretRef::Empty)
            || keys.iter().any(|k| k == trimmed)
        {
            continue;
        }
        keys.push(trimmed.to_string());
    }
    keys
}

/// The key pool that actually serves for a provider id, under
/// registry precedence: a file-declared provider wins over a runtime
/// registration of the same id. Returns the keys, their source, and
/// whether a shadowed runtime registration also exists.
/// Order is the serving pool's order: file providers resolve
/// secret, secrets, auth.api_keys, then api_keys extras;
/// runtime providers resolve auth_secret, then api_keys
/// (see `provider_from_runtime`).
fn serving_keys(
    file: Option<&vibe_router_config::ProviderConfig>,
    runtime: Option<&vibe_router_storage::RuntimeProvider>,
) -> Option<(Vec<String>, &'static str, bool)> {
    if let Some(fp) = file {
        let credentials = provider_credentials(fp);
        let keys = pool_keys(credentials.iter().map(String::as_str));
        return Some((keys, "config file", runtime.is_some()));
    }
    let rp = runtime?;
    let keys = pool_keys(
        rp.auth_secret
            .iter()
            .map(String::as_str)
            .chain(rp.api_keys.iter().map(String::as_str)),
    );
    Some((keys, "runtime store", false))
}

/// Outcome of merging a key into a runtime provider's pool, so
/// the confirmation can say honestly whether anything changed
/// (a duplicate add used to print "✓ Added" for a no-op).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAddOutcome {
    Added,
    AlreadyExists,
}

/// Merge `api_key` into `rp`'s pool, folding a lone
/// `auth_secret` into the pool so nothing is silently dropped
/// when the pool takes over. The stored pool is normalized
/// to pool semantics (trimmed, empties dropped, deduped)
/// and the duplicate check runs on the trimmed value
/// (wave 84 batch C: ` sk-x ` beside `sk-x` used to persist
/// as a second, identical serving key, and the reported
/// total counted blanks and duplicates).
fn merge_provider_key(
    rp: &mut vibe_router_storage::RuntimeProvider,
    api_key: &str,
) -> KeyAddOutcome {
    let api_key = api_key.trim();
    let mut keys = pool_keys(
        rp.api_keys
            .iter()
            .map(String::as_str)
            .chain(rp.auth_secret.iter().map(String::as_str)),
    );
    rp.auth_secret = None;
    let already = keys.iter().any(|k| k == api_key);
    if !already {
        keys.push(api_key.to_string());
    }
    rp.api_keys = keys;
    if already {
        KeyAddOutcome::AlreadyExists
    } else {
        KeyAddOutcome::Added
    }
}

/// Validate a `providers keys add` key the way config
/// validation judges a provider auth value (wave 84 batch
/// C): a literal that cannot be presented in a header
/// (inner space, control, non-ASCII) was persisted happily
/// and then failed every request; an empty `env:`/`file:`
/// reference names nothing, and an `env:` reference naming
/// a variable that cannot exist (`env:A=B`) never resolves
/// (wave 88 batch A, as in config load). References with a
/// valid name/path stay valid, as in config. Returns the
/// trimmed key to store; the value never echoes in errors.
fn validate_provider_key_add(api_key: &str) -> Result<String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        anyhow::bail!("api_key cannot be empty");
    }
    match vibe_router_core::parse_secret_reference(api_key) {
        Some(vibe_router_core::SecretRef::Env(name)) if !is_valid_env_name(&name) => {
            anyhow::bail!(
                "api_key names a variable that is not a valid environment \
                 variable name (a letter or `_`, then letters, digits, and \
                 `_`); it would never resolve"
            );
        }
        Some(vibe_router_core::SecretRef::Empty) => {
            anyhow::bail!(
                "api_key is an empty `env:`/`file:` reference (nothing after \
                 the prefix); name a variable or path, or pass a literal key"
            );
        }
        Some(_) => {}
        None if !vibe_router_config::presentable_server_key(api_key) => {
            anyhow::bail!(
                "api_key cannot be presented in an HTTP header (visible ASCII \
                 only, no spaces or control characters); it would fail every \
                 request — check for stray whitespace or a copied newline"
            );
        }
        None => {}
    }
    Ok(api_key.to_string())
}

fn cmd_provider_keys_add(provider_id: String, api_key: String, args: CommonArgs) -> Result<()> {
    reject_json(&args, "providers keys add")?;
    // Before any config/DB access: a refused key must not
    // create or migrate anything.
    let api_key = validate_provider_key_add(&api_key)?;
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
            "provider `{}` is declared in the config file and cannot be \
             overridden at runtime; add the key to its `api_keys` in {} \
             (a runtime copy would be shadowed by the file provider and never serve)",
            sanitize_terminal(&provider_id),
            sanitize_terminal(&args.config.display().to_string())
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
                    "no provider `{}` in the runtime store; \
                     add it first via `POST /api/providers`, or declare it in {}",
                    sanitize_terminal(&provider_id),
                    sanitize_terminal(&args.config.display().to_string())
                )
            })?;
        let outcome = merge_provider_key(&mut rp, &api_key);
        store.upsert_provider(&rp)?;

        let shown_id = sanitize_terminal(&provider_id);
        let headline = match outcome {
            KeyAddOutcome::Added => format!(
                "✓ Added key {} to provider `{shown_id}` ({} keys total)",
                mask_key(&api_key),
                rp.api_keys.len()
            ),
            KeyAddOutcome::AlreadyExists => format!(
                "Key {} already exists for provider `{shown_id}` — no change \
                 ({} keys total)",
                mask_key(&api_key),
                rp.api_keys.len()
            ),
        };
        emit(&format!(
            "{headline}\n  Persisted to {}. Restart the server to apply.\n",
            sanitize_terminal(&cfg.storage.sqlite_path)
        ))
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
        warn_line(&format!(
            "warning: database {} not readable; showing config-file keys only",
            sanitize_terminal(&cli.cfg.storage.sqlite_path)
        ));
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
                warn_line(&format!(
                    "warning: database {} not readable ({}); showing config-file keys only",
                    sanitize_terminal(&cfg.storage.sqlite_path),
                    sanitize_terminal(&e.to_string())
                ));
                None
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        None
    };
    let Some((keys, source, shadowed_runtime)) = serving_keys(file, runtime.as_ref()) else {
        anyhow::bail!("no provider `{}` found", sanitize_terminal(&provider_id));
    };

    if args.json {
        let masked: Vec<String> = keys.iter().map(|k| mask_key(k)).collect();
        return emit(&format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::json!({
                "provider": provider_id,
                "count": keys.len(),
                "keys": masked,
                "source": source,
                "shadowed_runtime": shadowed_runtime,
            }))?
        ));
    }

    let shown_id = sanitize_terminal(&provider_id);
    let mut out = String::new();
    if keys.is_empty() {
        out.push_str(&format!(
            "Provider `{shown_id}` has no keys configured ({source}).\n"
        ));
    } else {
        out.push_str(&format!(
            "Provider `{shown_id}` — {} key(s) serving from {source}:\n",
            keys.len()
        ));
        for k in &keys {
            out.push_str(&format!("  - {}\n", mask_key(k)));
        }
    }
    if shadowed_runtime {
        out.push_str(&format!(
            "  note: a runtime registration of `{shown_id}` also exists but is \
             shadowed by the config file and does not serve; delete it via \
             DELETE /api/providers/{shown_id} or remove the file provider.\n"
        ));
    }
    emit(&out)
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
///
/// Every named env is judged first, mirroring the server
/// auth build (wave 88 batch A): a missing, empty,
/// unpresentable, or invalid named env refuses naming the
/// field/variable instead of silently falling back to a
/// key the server would refuse (an inference key sent to
/// an admin surface keyed by a distinct admin env, above
/// all). Precedence applies only when every named env
/// resolves. Key values never print.
fn admin_key_from_config(
    cfg: &AppConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    // Inference first, then admin: the order the server
    // auth build judges them in.
    let mut resolved_env: Vec<Vec<String>> = Vec::new();
    for (field, names) in [
        ("server.api_key_env", &cfg.server.api_key_env),
        ("server.admin_key_env", &cfg.server.admin_key_env),
    ] {
        let mut values = Vec::new();
        for name in names {
            if !is_valid_env_name(name) {
                anyhow::bail!(
                    "{field} contains a name that is not a valid environment \
                     variable name (a letter or `_`, then letters, digits, and \
                     `_`); refusing to send a fallback key the server would refuse"
                );
            }
            match env_lookup(name) {
                Some(v)
                    if !v.trim().is_empty() && !vibe_router_config::presentable_server_key(&v) =>
                {
                    anyhow::bail!(
                        "{field} names `{name}`, whose value cannot be presented \
                         in an HTTP header (visible ASCII only, no spaces or \
                         control characters); refusing to send a fallback key \
                         the server would refuse"
                    );
                }
                Some(v) if !v.trim().is_empty() => values.push(v.trim().to_string()),
                Some(_) => {
                    anyhow::bail!(
                        "{field} names `{name}`, which is set but empty; refusing \
                         to send a fallback key the server would refuse — set \
                         {name} in this shell or remove it from {field}"
                    );
                }
                None => {
                    anyhow::bail!(
                        "{field} names `{name}`, which is not set in this shell; \
                         refusing to send a fallback key the server would \
                         refuse — set {name} in this shell or remove it from \
                         {field}"
                    );
                }
            }
        }
        resolved_env.push(values);
    }
    let (api_env_values, admin_env_values) = (&resolved_env[0], &resolved_env[1]);
    // Literal keys get the server build's presentability
    // judgement too: an unpresentable literal would be
    // sent as-is and refused (config load rejects it; this
    // covers code-built configs).
    for (field, keys) in [
        ("server.api_keys", &cfg.server.api_keys),
        ("server.admin_keys", &cfg.server.admin_keys),
    ] {
        if keys
            .iter()
            .any(|k| !k.trim().is_empty() && !vibe_router_config::presentable_server_key(k))
        {
            anyhow::bail!(
                "{field} contains a key that cannot be presented in an HTTP \
                 header (visible ASCII only, no spaces or control characters); \
                 refusing to send it"
            );
        }
    }
    let literal = |keys: &[String]| {
        keys.iter()
            .find(|k| !k.trim().is_empty())
            .map(|k| k.trim().to_string())
    };
    Ok(literal(&cfg.server.admin_keys)
        .or_else(|| admin_env_values.first().cloned())
        .or_else(|| literal(&cfg.server.api_keys))
        .or_else(|| api_env_values.first().cloned()))
}

fn configured_admin_key(cfg: &AppConfig) -> Result<Option<String>> {
    admin_key_from_config(cfg, vibe_router_core::lookup_env_var)
}

/// True for hosts that never leave this machine: `localhost`
/// (and `*.localhost`), loopback IPs, and the unspecified
/// addresses (connecting to them reaches the local stack).
/// Hostnames that merely *resolve* to loopback are not trusted —
/// the CLI cannot know that without a DNS lookup an attacker
/// could influence, so they count as remote (fail closed).
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    // One trailing root dot is the same name (wave 85
    // batch B): `localhost.` / `app.localhost.` are
    // loopback, while `localhost.evil.example.` still is
    // not — only the final dot comes off.
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => false,
    }
}

/// Normalized origin `(scheme, host, effective port)` of an
/// endpoint URL, for config-origin comparison.
fn endpoint_origin(url: &reqwest::Url) -> (String, String, u16) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or(0),
    )
}

/// Admin-endpoint policy. The configured admin key is a bearer
/// secret for the whole `/api` surface; an explicit `--endpoint`
/// used to receive it over plain HTTP at any host the operator
/// (or a copied command line) named, and the endpoint was echoed
/// back with any embedded credentials. Chosen policy:
///
/// * the endpoint must be an `http(s)` URL with no userinfo,
///   query, or fragment (credentials do not belong in it, and
///   a query would corrupt the appended API path);
/// * HTTPS anywhere, and plain HTTP to loopback, may carry the
///   key;
/// * plain HTTP to a non-loopback host may carry the key only
///   when the endpoint's origin matches the config's own
///   origin (the operator configured that server there), and
///   then with a plaintext warning;
/// * otherwise — explicit remote plain-HTTP endpoint that does
///   not match the config — refuse to send the key at all
///   (error, nothing is sent). With no key configured the call
///   proceeds with a plaintext warning.
///
/// Returns the normalized endpoint plus an optional warning
/// line for the caller to print. All endpoint mentions are
/// redacted (userinfo/query stripped).
fn check_admin_endpoint(
    endpoint: &str,
    cfg: &AppConfig,
    has_admin_key: bool,
    explicit: bool,
) -> Result<(String, Option<String>)> {
    let endpoint = validate_cli_endpoint(endpoint, explicit)?;
    let shown = redact_url_display(&endpoint);
    // Validated above, so this parse cannot fail; map it
    // anyway rather than unwrap on a config-derived value.
    let url = reqwest::Url::parse(&endpoint).map_err(|_| {
        anyhow::anyhow!(
            "endpoint `{shown}` is not a valid URL; expected e.g. http://127.0.0.1:20128"
        )
    })?;
    if url.scheme() == "https" {
        return Ok((endpoint, None));
    }
    let host = url.host_str().unwrap_or_default();
    if is_loopback_host(host) {
        return Ok((endpoint, None));
    }
    let config_endpoint = resolve_endpoint(None, cfg);
    let config_origin = reqwest::Url::parse(&config_endpoint)
        .map(|u| endpoint_origin(&u))
        .ok();
    if config_origin.as_ref() == Some(&endpoint_origin(&url)) {
        return Ok((
            endpoint,
            Some(format!(
                "warning: sending the admin key over plain HTTP to {shown} \
             (matches the configured server origin; anyone on the path can read it — \
             prefer https or loopback)"
            )),
        ));
    }
    if has_admin_key {
        anyhow::bail!(
            "refusing to send the configured admin key over plain HTTP to \
             non-loopback endpoint {shown}: it does not match the configured \
             server origin {}. Use an https:// endpoint, a loopback endpoint, \
             or point the config at that server first",
            redact_url_display(&config_endpoint)
        );
    }
    Ok((
        endpoint,
        Some(format!(
            "warning: plain HTTP to non-loopback endpoint {shown} \
         (no admin key configured, but traffic is unencrypted)"
        )),
    ))
}

/// The one endpoint-shape validator every `--endpoint`
/// consumer shares (wave 83 batch C): admin/live commands
/// via [`check_admin_endpoint`], `env` snippets directly.
/// Delegates to
/// `vibe_router_config::connect::validate_endpoint_root`
/// (http(s) URL, host required, no userinfo/query/fragment,
/// path prefix kept, one trailing `/v1` stripped) and names
/// the surface the value came from; the value is shown
/// redacted so an embedded credential never echoes.
fn validate_cli_endpoint(endpoint: &str, explicit: bool) -> Result<String> {
    vibe_router_config::connect::validate_endpoint_root(endpoint).map_err(|e| {
        let reason = e.0.strip_prefix("endpoint ").unwrap_or(&e.0);
        let shown = redact_url_display(endpoint);
        if explicit {
            anyhow::anyhow!("--endpoint `{shown}` {reason}")
        } else {
            anyhow::anyhow!(
                "configured endpoint `{shown}` {reason} \
                 (check server.host/server.port, or pass --endpoint)"
            )
        }
    })
}

/// Resolve an admin/live command's target from the loaded
/// config: explicit `--endpoint` wins, else the config's
/// host/port. Returns `(endpoint, admin_key, explicit)` — the
/// explicit flag drives the models/combos fallback policy (an
/// explicitly named server that answers 401/500 is an error).
/// The endpoint is checked against [`check_admin_endpoint`]
/// before any key is attached to it.
fn admin_command_target(
    endpoint: Option<String>,
    cfg: &AppConfig,
) -> Result<(String, Option<String>, bool)> {
    let explicit = endpoint.is_some();
    let endpoint = resolve_endpoint(endpoint, cfg);
    let admin_key = configured_admin_key(cfg)?;
    let (endpoint, warning) = check_admin_endpoint(&endpoint, cfg, admin_key.is_some(), explicit)?;
    if let Some(warning) = warning {
        warn_line(&warning);
    }
    Ok((endpoint, admin_key, explicit))
}

/// Shape gate for `POST /api/cache/purge` (wave 84 batch
/// C): any 2xx used to print "purged" without reading the
/// body, so a wrong-shaped 200 from another service (or a
/// proxy's canned page) fabricated success. The server
/// answers `{"status": "purged"}`; anything else is an
/// error, not a purge.
fn cache_purge_ok(body: &serde_json::Value) -> bool {
    body.get("status").and_then(serde_json::Value::as_str) == Some("purged")
}

/// Shape gate for `GET /api/cache/stats` (wave 84 batch
/// C): a wrong-shaped 200 rendered as all-zero statistics
/// and exited 0. Every counter the table prints must be
/// present and numeric; `None` is a wrong shape, never
/// zeros.
fn cache_stats_fields(body: &serde_json::Value) -> Option<(u64, u64, f64, u64, u64, u64, u64)> {
    Some((
        body.get("hits")?.as_u64()?,
        body.get("misses")?.as_u64()?,
        body.get("hit_rate")?.as_f64()?,
        body.get("evictions")?.as_u64()?,
        body.get("cached_prompts")?.as_u64()?,
        body.get("memory_bytes")?.as_u64()?,
        body.get("max_memory_bytes")?.as_u64()?,
    ))
}

fn cmd_cache_purge(endpoint: Option<String>, config: PathBuf) -> Result<()> {
    let cfg = load_cli_config(&config)?.cfg;
    let (endpoint, admin_key, _explicit) = admin_command_target(endpoint, &cfg)?;
    let shown = redact_url_display(&endpoint);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{endpoint}/api/cache/purge");
        let req = admin_req(&admin_client(5), reqwest::Method::POST, &url, &admin_key);
        let resp = req.send().await.map_err(|e| {
            anyhow::Error::new(e.without_url())
                .context(format!("cannot reach Vibe Router at {shown}"))
        })?;
        let status = resp.status();
        let body: serde_json::Value = read_response_json_capped(resp)
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .with_context(|| format!("server at {shown} returned {status}"))?;
        if !status.is_success() {
            anyhow::bail!(
                "server returned {status} at {shown}{}",
                admin_error_detail(&body)
            );
        }
        if !cache_purge_ok(&body) {
            anyhow::bail!(
                "server at {shown} returned an unexpected /api/cache/purge \
                 shape; is it a Vibe Router server? (cache not confirmed purged)"
            );
        }
        emit(&format!("✓ Prompt cache purged ({shown})\n"))
    })
}

fn cmd_cache_stats(endpoint: Option<String>, config: PathBuf, json: bool) -> Result<()> {
    let cfg = load_cli_config(&config)?.cfg;
    let (endpoint, admin_key, _explicit) = admin_command_target(endpoint, &cfg)?;
    let shown = redact_url_display(&endpoint);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Failed to start runtime")?;
    rt.block_on(async {
        let url = format!("{endpoint}/api/cache/stats");
        let req = admin_req(&admin_client(5), reqwest::Method::GET, &url, &admin_key);
        let resp = req.send().await.map_err(|e| {
            anyhow::Error::new(e.without_url())
                .context(format!("cannot reach Vibe Router at {shown}"))
        })?;
        let status = resp.status();
        let mut body: serde_json::Value = read_response_json_capped(resp)
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .with_context(|| format!("server at {shown} returned {status}"))?;
        // A 401/500 error envelope parses as JSON just fine; the
        // old code then printed it (or zeros derived from it) and
        // exited 0. Non-2xx is a failure, full stop.
        if !status.is_success() {
            anyhow::bail!(
                "server returned {status} at {shown}{}",
                admin_error_detail(&body)
            );
        }

        // Wrong-shaped 200 (wave 84 batch C): fabricated
        // zeros are not statistics, in JSON form either.
        let Some((hits, misses, hit_rate, evictions, cached, memory, max_memory)) =
            cache_stats_fields(&body)
        else {
            anyhow::bail!(
                "server at {shown} returned an unexpected /api/cache/stats \
                 shape; is it a Vibe Router server?"
            );
        };

        if json {
            redact_json_urls(&mut body);
            return emit(&format!("{}\n", serde_json::to_string_pretty(&body)?));
        }

        let rate = fmt_cache_hit_rate(hits, misses, hit_rate);
        emit(&format!(
            "Cache statistics ({shown})\n  Hits:          {hits}\n  Misses:        {misses}\n  \
             Hit rate:      {rate}\n  Evictions:     {evictions}\n  Cached prompts:{cached}\n  \
             Memory:        {:.2} MB / {:.2} MB\n",
            memory as f64 / 1_048_576.0,
            max_memory as f64 / 1_048_576.0
        ))
    })
}

/// Spend display with unpriced rows: a floor, never a total.
/// Zero priced micros + unpriced rows is "unknown (unpriced)",
/// not $0.0000 (which reads as free).
fn fmt_cost_floor(micros: u64, unpriced_rows: u64) -> String {
    if unpriced_rows > 0 && micros == 0 {
        "unknown (unpriced)".to_string()
    } else if unpriced_rows > 0 {
        format!("\u{2265} ${:.4}", micros as f64 / 1_000_000.0)
    } else {
        format!("${:.4}", micros as f64 / 1_000_000.0)
    }
}

/// Cache hit-rate display: zero lookups is no evidence, not a
/// measured 0.0% (the dashboard stays neutral there too).
fn fmt_cache_hit_rate(hits: u64, misses: u64, hit_rate: f64) -> String {
    if hits + misses == 0 {
        "n/a (no cache traffic yet)".to_string()
    } else {
        format!("{:.1}%", hit_rate * 100.0)
    }
}

/// `costs` latency line: zero recorded requests means the
/// stored avg/percentiles are 0 by construction, not measured
/// 0ms latencies (the TUI, MCP costs tool, and dashboard all
/// say n/a for this state; wave 65 audit found `costs` was
/// the outlier printing 0ms).
fn fmt_costs_latency_line(metrics: &vibe_router_storage::UsageMetricsSummary) -> String {
    if metrics.requests == 0 {
        "n/a (no requests yet)".to_string()
    } else {
        format!(
            "avg {}ms | p50: {}ms | p95: {}ms | p99: {}ms",
            metrics.avg_latency_ms,
            metrics.p50_latency_ms,
            metrics.p95_latency_ms,
            metrics.p99_latency_ms
        )
    }
}

/// `costs` TTFT/decode line, always present with sample
/// counts (mirroring the dashboard cards): an unmeasured half
/// reads n/a instead of vanishing, never zero.
fn fmt_costs_ttft_line(metrics: &vibe_router_storage::UsageMetricsSummary) -> String {
    let ttft = match metrics.avg_ttft_ms {
        Some(ms) => format!("avg {ms}ms ({} samples)", metrics.ttft_samples),
        None => format!("avg n/a ({} samples)", metrics.ttft_samples),
    };
    let decode = match metrics.avg_throughput_tps_milli {
        Some(milli) => format!(
            "decode avg {}.{:03} tok/s ({} samples)",
            milli / 1000,
            milli % 1000,
            metrics.throughput_samples
        ),
        None => format!("decode avg n/a ({} samples)", metrics.throughput_samples),
    };
    format!("{ttft} | {decode}")
}

/// The `costs --json` metrics object. Latency figures are
/// null while no request is recorded (unknown, never 0ms),
/// matching the TUI JSON; TTFT/decode averages are already
/// null without a qualifying sample.
fn costs_metrics_json(metrics: &vibe_router_storage::UsageMetricsSummary) -> serde_json::Value {
    let latency = |value: u64| {
        if metrics.requests == 0 {
            serde_json::Value::Null
        } else {
            serde_json::json!(value)
        }
    };
    serde_json::json!({
        "requests": metrics.requests,
        "succeeded": metrics.succeeded,
        "failed": metrics.failed,
        "prompt_tokens": metrics.prompt_tokens,
        "completion_tokens": metrics.completion_tokens,
        "total_tokens": metrics.total_tokens(),
        "avg_latency_ms": latency(metrics.avg_latency_ms),
        "p50_latency_ms": latency(metrics.p50_latency_ms),
        "p95_latency_ms": latency(metrics.p95_latency_ms),
        "p99_latency_ms": latency(metrics.p99_latency_ms),
        // Measured TTFT/decode throughput (wave 63
        // batch B): null means no qualifying sample.
        "ttft_samples": metrics.ttft_samples,
        "avg_ttft_ms": metrics.avg_ttft_ms,
        "throughput_samples": metrics.throughput_samples,
        "avg_throughput_tps_milli": metrics.avg_throughput_tps_milli,
        "estimated_rows": metrics.estimated_rows,
    })
}

/// By-provider section of the costs report. The
/// breakdown's `requests` counts only 2xx rows, so the
/// column is SUCCEEDED — the dashboard's "Successful
/// requests" label — never REQUESTS beside a total
/// line that counts every request; and rows booked
/// before a provider served (validation/auth failures)
/// carry an empty provider, labelled "(unattributed)",
/// never a blank row (wave 97 batch C).
fn fmt_costs_by_provider(breakdown: &vibe_router_storage::CostBreakdown) -> String {
    if breakdown.by_provider.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "\n{:<20} {:<10} {:<14} {:<12}\n",
        "PROVIDER", "SUCCEEDED", "TOKENS", "COST (USD)"
    ));
    out.push_str(&format!("{}\n", "-".repeat(60)));
    for (provider, line) in &breakdown.by_provider {
        let label = if provider.is_empty() {
            "(unattributed)".to_string()
        } else {
            sanitize_terminal(provider)
        };
        out.push_str(&format!(
            "{} {:<10} {:<14} {}\n",
            pad_display(&truncate_chars(&label, 20), 20),
            line.requests,
            line.prompt_tokens + line.completion_tokens,
            fmt_cost_floor(line.cost_micros, line.unpriced_rows)
        ));
    }
    out
}

/// By-tag section of the costs report (wave 74 batch B):
/// client-stated labels over retained raw rows. Empty
/// when no tag exists; otherwise the untagged bucket and
/// the overlap / floor / retention caveats always ride
/// with the figures so they cannot read as a partition
/// of the total.
fn fmt_costs_by_tag(by_tag: &vibe_router_storage::TagCostBreakdown) -> String {
    if by_tag.tags.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "\n{:<28} {:<10} {:<14} {:<12}\n",
        "TAG", "REQUESTS", "TOKENS", "COST (USD)"
    ));
    out.push_str(&format!("{}\n", "-".repeat(68)));
    for (tag, line) in &by_tag.tags {
        out.push_str(&format!(
            "{} {:<10} {:<14} {}\n",
            pad_display(&truncate_chars(&sanitize_terminal(tag), 28), 28),
            line.requests,
            line.total_tokens,
            fmt_cost_floor(line.cost_micros, line.unpriced_rows)
        ));
    }
    let untagged = &by_tag.untagged;
    out.push_str(&format!(
        "{} {:<10} {:<14} {}\n",
        pad_display("(untagged)", 28),
        untagged.requests,
        untagged.total_tokens,
        fmt_cost_floor(untagged.cost_micros, untagged.unpriced_rows)
    ));
    out.push_str(
        "Tags are client-stated labels, not identities. A multi-tag request \
         counts its full cost under each tag, so tag lines overlap and sum \
         past the total: not a partition.\n",
    );
    if by_tag.retention_truncated {
        out.push_str(
            "Retention-folded history exists: tag figures cover retained raw \
             rows only and understate all-history attribution.\n",
        );
    }
    out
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
            "metrics": costs_metrics_json(&metrics),
            "by_provider": breakdown.by_provider,
            "by_model": breakdown.by_model,
            // Per-tag attribution over retained raw rows
            // (wave 74 batch B): not a partition, explicit
            // untagged bucket, retention flag inside.
            "by_tag": breakdown.by_tag,
            "unpriced_rows": breakdown.unpriced_rows,
        });
        return emit(&format!("{}\n", serde_json::to_string_pretty(&json_costs)?));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "Database:   {}\n",
        sanitize_terminal(&cfg.storage.sqlite_path)
    ));
    out.push_str(&format!(
        "Total Cost: {} ({} µ$ priced)\n",
        fmt_cost_floor(breakdown.total_micros, breakdown.unpriced_rows),
        breakdown.total_micros
    ));
    out.push_str(&format!(
        "Requests:   {} ({} succeeded, {} failed)\n",
        metrics.requests, metrics.succeeded, metrics.failed
    ));
    out.push_str(&format!(
        "Tokens:     {} total ({} prompt, {} completion)\n",
        metrics.total_tokens(),
        metrics.prompt_tokens,
        metrics.completion_tokens
    ));
    out.push_str(&format!(
        "Latency:    {}\n",
        fmt_costs_latency_line(&metrics)
    ));
    out.push_str(&format!("TTFT:       {}\n", fmt_costs_ttft_line(&metrics)));
    if breakdown.unpriced_rows > 0 {
        out.push_str(&format!(
            "Unpriced:   {} requests served without declared pricing rate\n",
            breakdown.unpriced_rows
        ));
    }

    out.push_str(&fmt_costs_by_tag(&breakdown.by_tag));
    out.push_str(&fmt_costs_by_provider(&breakdown));
    emit(&out)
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
    // Control characters (ESC, newline, …) in a stored alias
    // would inject terminal escapes into every later list/TUI
    // render. Reject at write time (renderers sanitize too, for
    // rows stored before this check or via other surfaces).
    // The offending value is not echoed back.
    if alias.chars().any(char::is_control) || target.chars().any(char::is_control) {
        return Err(
            "alias and target must not contain control characters (ESC, newline, …)".into(),
        );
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
            "alias target `{}` does not resolve to a known model or combo \
             in the config file (config-only check: catalog/runtime/daily-free \
             models known only to a running server cannot be targeted here — \
             use POST /api/aliases against the server for those)",
            sanitize_terminal(&target)
        ));
    }
    Ok((alias, target))
}

/// A validated alias write: `(alias, target, previous)`.
type ValidatedAlias = (String, String, Option<String>);

/// Validate an alias write before opening the writable
/// database (wave 84 batch C CLI, batch D MCP): the
/// async open creates and migrates the file, so an
/// invalid alias used to leave a created/migrated
/// database behind its error. Stored aliases — needed
/// for the cycle/shadow checks and for chaining
/// through a stored alias — are read through the truly
/// read-only store when the file exists, and are empty
/// by definition when it does not. `None` means that
/// read itself failed (an old schema that needs the
/// migration the open performs): the caller falls back
/// to validating after the open, as before.
fn prevalidate_alias(
    cfg: &AppConfig,
    alias: &str,
    target: &str,
) -> Option<std::result::Result<ValidatedAlias, String>> {
    let db_path = cfg.storage.sqlite_path.trim();
    let stored_readonly: std::result::Result<std::collections::HashMap<String, String>, String> =
        if Path::new(db_path).exists() {
            vibe_router_storage::open_readonly(db_path)
                .and_then(|store| store.aliases())
                .map_err(|e| e.to_string())
        } else {
            Ok(std::collections::HashMap::new())
        };
    match stored_readonly {
        Ok(stored) => {
            let previous = stored.get(alias.trim()).cloned();
            Some(
                validate_alias_input(cfg, Ok(stored), alias, target)
                    .map(|(alias, target)| (alias, target, previous)),
            )
        }
        Err(_) => None,
    }
}

/// Honest outcome wording for an alias write against the
/// previously stored target, if any.
fn alias_write_outcome(previous: Option<&str>, target: &str) -> &'static str {
    match previous {
        None => "Saved",
        Some(prev) if prev == target => "Alias already set (unchanged):",
        Some(_) => "Updated",
    }
}

/// Derive a proxy id from a URL's host, port, and path only —
/// never userinfo or query/fragment. The old derivation ran
/// over the raw URL, so `proxy add https://user:PASS@host/p`
/// minted (and then printed, listed, and persisted) an id
/// containing the password, and `?token=…` likewise. Non-
/// alphanumeric runs collapse to single dashes.
fn derive_proxy_id(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    // Host/port only: drop any userinfo before the last '@'.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let path = if authority_end < rest.len() && rest.as_bytes()[authority_end] == b'/' {
        let path_end = rest[authority_end..]
            .find(['?', '#'])
            .map(|i| authority_end + i)
            .unwrap_or(rest.len());
        &rest[authority_end..path_end]
    } else {
        ""
    };
    let mut id = String::new();
    for c in host_port.chars().chain(path.chars()) {
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let id = id.trim_end_matches('-').to_string();
    if id.is_empty() {
        "proxy".to_string()
    } else {
        id
    }
}

/// Honest outcome wording for a proxy write against the
/// previously stored record with the same id, if any. Compares
/// the FULL record: the old url+tag comparison claimed
/// "unchanged" while the write silently re-enabled a disabled
/// proxy and reset its weight to 1.
fn proxy_write_outcome(
    previous: Option<&vibe_router_storage::ProxyRecord>,
    record: &vibe_router_storage::ProxyRecord,
) -> &'static str {
    match previous {
        None => "Added",
        Some(prev) if prev == record => "Proxy already exists (unchanged):",
        Some(prev)
            if !prev.enabled
                && record.enabled
                && prev.url == record.url
                && prev.tag == record.tag
                && prev.weight == record.weight =>
        {
            "Re-enabled"
        }
        Some(_) => "Updated",
    }
}

/// Build the record an add-proxy write persists: re-adding an
/// existing id preserves its enabled flag, weight, and (when no
/// tag was explicitly given) tag, instead of silently
/// re-enabling a disabled proxy and resetting its weight. A new
/// proxy defaults to enabled, weight 1, tag `cf-worker`.
fn proxy_record_preserving(
    previous: Option<&vibe_router_storage::ProxyRecord>,
    id: String,
    url: String,
    explicit_tag: Option<String>,
) -> vibe_router_storage::ProxyRecord {
    vibe_router_storage::ProxyRecord {
        id,
        url,
        tag: explicit_tag
            .or_else(|| previous.map(|p| p.tag.clone()))
            .unwrap_or_else(|| "cf-worker".to_string()),
        enabled: previous.map(|p| p.enabled).unwrap_or(true),
        weight: previous.map(|p| p.weight).unwrap_or(1),
    }
}

/// State the caller must not have to guess after an add: a
/// preserved disabled proxy is still disabled.
fn proxy_state_note(record: &vibe_router_storage::ProxyRecord) -> String {
    if record.enabled {
        String::new()
    } else {
        format!(
            " — note: proxy remains disabled (weight {}); enable it via the server admin API",
            record.weight
        )
    }
}

/// Shared proxy validation for the CLI and MCP surfaces, mirroring
/// `POST /api/proxies`: tag parses, id/url trimmed and non-empty,
/// and the URL passes the SSRF policy for this config
/// (`server.allow_local_upstreams`). A generated id derives from
/// host/port/path only (see [`derive_proxy_id`]); an explicit id
/// must not carry control characters.
async fn validate_proxy_input(
    cfg: &AppConfig,
    url: &str,
    tag: &str,
    id: Option<&str>,
) -> std::result::Result<(String, String, vibe_router_providers::ProxyTag), String> {
    let tag: vibe_router_providers::ProxyTag =
        tag.parse().map_err(|e: String| sanitize_terminal(&e))?;
    let url = url.trim().to_string();
    let id = match id {
        Some(id) => {
            let id = id.trim().to_string();
            if id.chars().any(char::is_control) {
                return Err(
                    "proxy id must not contain control characters (ESC, newline, …)".into(),
                );
            }
            id
        }
        None => derive_proxy_id(&url),
    };
    if id.is_empty() {
        return Err("proxy id is required".into());
    }
    if url.is_empty() {
        return Err("proxy url is required".into());
    }
    vibe_router_server::guard::validate_upstream_url(&url, cfg.server.allow_local_upstreams)
        .await?;
    Ok((id, url, tag))
}

/// `alias set` success line, with the restart note
/// (wave 84 batch C): sibling writes (keys add, proxy
/// add) name it; alias set omitted it, so the alias read
/// as live while the running server kept serving
/// without it.
fn alias_set_message(
    previous: Option<&str>,
    alias: &str,
    target: &str,
    sqlite_path: &str,
) -> String {
    format!(
        "{} alias `{}` -> `{}`\n  Persisted to {}. Restart the server to apply.\n",
        alias_write_outcome(previous, target),
        sanitize_terminal(alias),
        sanitize_terminal(target),
        sanitize_terminal(sqlite_path)
    )
}

fn cmd_alias_set(alias: String, target: String, args: CommonArgs) -> Result<()> {
    reject_json(&args, "alias set")?;
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Write, "save an alias")?;
    let cfg = cli.cfg;
    // Validate before opening the database (see
    // `prevalidate_alias`); same validation as
    // POST /api/aliases and the MCP tool.
    let prevalidated = match prevalidate_alias(&cfg, &alias, &target) {
        Some(validated) => Some(validated.map_err(|e| anyhow::anyhow!(e))?),
        None => None,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        let (alias, target, previous) = match prevalidated {
            Some(validated) => validated,
            None => {
                let stored = backend.get_aliases().await.map_err(|e| e.to_string());
                let previous = stored
                    .as_ref()
                    .ok()
                    .and_then(|m| m.get(alias.trim()).cloned());
                let (alias, target) = validate_alias_input(&cfg, stored, &alias, &target)
                    .map_err(|e| anyhow::anyhow!(e))?;
                (alias, target, previous)
            }
        };
        backend.save_alias(&alias, &target).await?;
        emit(&alias_set_message(
            previous.as_deref(),
            &alias,
            &target,
            &cfg.storage.sqlite_path,
        ))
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
        // JSON is data: serde escapes control characters, so a
        // stored ESC stays inert in the terminal and exact for
        // parsers. Text rendering below sanitizes.
        return emit(&format!("{}\n", serde_json::to_string_pretty(&aliases)?));
    }
    if aliases.is_empty() {
        return emit(&format!(
            "No model aliases configured in {}\n",
            sanitize_terminal(&cfg.storage.sqlite_path)
        ));
    }
    let mut out = String::new();
    out.push_str(&format!("{:<24} TARGET\n", "ALIAS"));
    out.push_str(&format!("{}\n", "-".repeat(60)));
    for (a, target) in &aliases {
        out.push_str(&format!(
            "{} {}\n",
            pad_display(&truncate_chars(&sanitize_terminal(a), 24), 24),
            sanitize_terminal(target)
        ));
    }
    emit(&out)
}

fn cmd_proxy_add(
    url: String,
    tag_str: Option<String>,
    id: Option<String>,
    args: CommonArgs,
) -> Result<()> {
    reject_json(&args, "proxy add")?;
    let cli = load_cli_config(&args.config)?;
    ensure_direct_db(&cli, DbAccess::Write, "add a proxy")?;
    let cfg = cli.cfg;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        // Same validation as POST /api/proxies and the MCP tool
        // (tag, trimmed id/url, SSRF policy).
        let (proxy_id, url, tag) = validate_proxy_input(
            &cfg,
            &url,
            tag_str.as_deref().unwrap_or("cf-worker"),
            id.as_deref(),
        )
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
        let backend =
            vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await?;
        let previous = backend
            .get_proxies()
            .await?
            .into_iter()
            .find(|p| p.id == proxy_id);
        // Preserve enabled/weight (and tag when --tag was not
        // given): re-adding must not silently re-enable a
        // disabled proxy or reset its weight.
        let record = proxy_record_preserving(
            previous.as_ref(),
            proxy_id.clone(),
            url.clone(),
            tag_str.as_ref().map(|_| tag.to_string()),
        );
        let outcome = proxy_write_outcome(previous.as_ref(), &record);
        backend.save_proxy(&record).await?;
        emit(&format!(
            "✓ {outcome} proxy `{}` [{}] -> `{}`{}\n  Persisted to {}. Restart the server to load it.\n",
            sanitize_terminal(&proxy_id),
            sanitize_terminal(&record.tag),
            redact_url_display(&url),
            proxy_state_note(&record),
            sanitize_terminal(&cfg.storage.sqlite_path)
        ))
    })
}

/// `proxy list --json` payload: proxy URLs embed credentials
/// (userinfo and/or query), so the JSON surface redacts exactly
/// like the text table does. Stored records are untouched.
fn proxies_list_json(proxies: &[vibe_router_storage::ProxyRecord]) -> serde_json::Value {
    let redacted: Vec<_> = proxies
        .iter()
        .map(|p| {
            let mut p = p.clone();
            p.url = redact_url_display(&p.url);
            p
        })
        .collect();
    serde_json::to_value(redacted).unwrap_or(serde_json::Value::Null)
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
        return emit(&format!(
            "{}\n",
            serde_json::to_string_pretty(&proxies_list_json(&proxies))?
        ));
    }
    if proxies.is_empty() {
        return emit(&format!(
            "No proxies registered in {}\n(Add proxies via `vibe-router proxy add <URL> --tag <TAG>`)\n",
            sanitize_terminal(&cfg.storage.sqlite_path)
        ));
    }
    let mut out = String::new();
    out.push_str(&format!("{:<20} {:<14} URL\n", "ID", "TAG"));
    out.push_str(&format!("{}\n", "-".repeat(60)));
    for p in proxies {
        out.push_str(&format!(
            "{} {} {}\n",
            pad_display(&truncate_chars(&sanitize_terminal(&p.id), 20), 20),
            pad_display(&truncate_chars(&sanitize_terminal(&p.tag), 14), 14),
            redact_url_display(&p.url)
        ));
    }
    emit(&out)
}

fn cmd_proxy_remove(id: String, args: CommonArgs) -> Result<()> {
    reject_json(&args, "proxy remove")?;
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
            emit(&format!("✓ Removed proxy `{}`\n", sanitize_terminal(&id)))
        } else {
            anyhow::bail!(
                "no proxy `{}` found in {}",
                sanitize_terminal(&id),
                sanitize_terminal(&cfg.storage.sqlite_path)
            )
        }
    })
}

fn cmd_relay_worker_script() -> Result<()> {
    emit(&format!(
        "{}\n",
        vibe_router_providers::CLOUDFLARE_WORKER_SCRIPT
    ))
}

/// Parse `v1.2.3` / `1.2.3` into a comparable triple. Anything else
/// (pre-release suffixes included) is `None` — the update check
/// reports it as unparseable rather than guessing an ordering.
fn parse_version_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    let mut parts = raw.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// The `tag_name` of a latest-release response body. A
/// 200 response without a usable tag (wave 76 batch B)
/// used to read as "no published release found yet" —
/// the same answer as a real 404. It is an error naming
/// the malformed response instead; only the 404 path
/// means no release.
fn latest_tag_from_body(body: &serde_json::Value) -> Result<String> {
    body.get("tag_name")
        .and_then(|v| v.as_str())
        .filter(|tag| !tag.trim().is_empty())
        .map(|tag| tag.to_string())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "latest-release response carried no usable `tag_name`; \
                 cannot tell whether an update exists"
            )
        })
}

/// The installer command `update --check` prints, by
/// target OS (wave 85 batch B: Windows got the Unix
/// `curl ... | sh` line, which PowerShell cannot run).
/// Windows gets the documented `install.ps1` form; every
/// other OS the `install.sh` form.
fn update_install_command(os: &str) -> &'static str {
    if os == "windows" {
        "irm https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.ps1 | iex"
    } else {
        "curl -fsSL https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.sh | sh"
    }
}

/// The `update --check` verdict line (wave 100 batch
/// C): equal/older latest is "no newer release", never
/// "up to date" — the tag comparison cannot prove the
/// latest release carries installer assets (the old
/// v0.1.0 publishes none), so the old wording claimed
/// more than was checked.
fn update_verdict(current: &str, latest: &str, os: &str) -> String {
    match (parse_version_triple(current), parse_version_triple(latest)) {
        (Some(cur), Some(new)) if new > cur => format!(
            "vibe-router {current}: version {latest} is available.\n\
             Update: {}\n",
            update_install_command(os)
        ),
        (Some(cur), Some(new)) if new < cur => format!(
            "vibe-router {current}: this build is newer than the latest \
             published release ({latest}); nothing to update.\n"
        ),
        (Some(_), Some(_)) => format!(
            "vibe-router {current}: no newer release (latest published \
             release {latest}).\n"
        ),
        _ => format!(
            "vibe-router {current}: latest release tag '{}' is not a plain version; \
             cannot compare.\n",
            sanitize_terminal(latest)
        ),
    }
}

/// `update --check`: ask GitHub for the latest release tag and compare
/// with this binary's version. Read-only by design — it prints the
/// install command instead of replacing the running binary.
fn cmd_update_check() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let url = std::env::var("VIBE_ROUTER_UPDATE_URL").unwrap_or_else(|_| {
        "https://api.github.com/repos/ChukarAI/Vibe_Router/releases/latest".to_string()
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let latest_tag: Option<String> = runtime
        .block_on(async {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .user_agent(concat!("vibe-router/", env!("CARGO_PKG_VERSION")))
                .build()?;
            let resp = client.get(&url).send().await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok::<Option<String>, anyhow::Error>(None);
            }
            let resp = resp.error_for_status()?;
            let body: serde_json::Value = read_response_json_capped(resp)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            latest_tag_from_body(&body).map(Some)
        })
        .map_err(|e| {
            // Named remedy, not a raw reqwest error
            // (wave 100 batch C).
            anyhow::anyhow!(
                "could not check for updates ({e}); check the network \
                 connection, or see https://github.com/ChukarAI/Vibe_Router/releases"
            )
        })?;
    match latest_tag {
        None => emit(&format!(
            "vibe-router {current}: no published release found yet.\n"
        )),
        Some(tag) => {
            let latest = tag.strip_prefix('v').unwrap_or(&tag);
            emit(&update_verdict(current, latest, std::env::consts::OS))
        }
    }
}

/// Render one tool's connection snippet from config, via the
/// shared pure renderer in `vibe-router-config::connect` (the
/// dashboard's `GET /api/connect` renders the same text). Pure
/// (env lookup injected) so the key/model matrix is unit-testable
/// without mutating process env.
///
/// Key choice, in order (see `connect::resolve_key_ref`): a valid
/// `server.api_key_env` name referenced as `$NAME` whether or not
/// it is set in the invoking shell (an unset variable earns a
/// warning, not a failure, and the literal secret is never
/// printed); literal `server.api_keys` only: a placeholder; auth
/// configured but unusable: placeholder plus a misconfiguration
/// warning; neither: open mode.
///
/// Model choice: first combo with members, else first declared
/// provider/model. With neither, the model is omitted *with a
/// warning* instead of silently emitting an incomplete snippet.
fn render_env_tool(
    tool: ConnectTool,
    cfg: &AppConfig,
    endpoint: &str,
    explicit_endpoint: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<(String, Vec<String>)> {
    let has_literal_key = cfg.server.api_keys.iter().any(|k| !k.trim().is_empty());
    let (key, mut warnings) = vibe_router_config::connect::resolve_key_ref(
        &cfg.server.api_key_env,
        has_literal_key,
        env_lookup,
    );
    let model = cfg
        .combos
        .iter()
        .find(|c| !c.models.is_empty())
        .map(|c| c.name.clone())
        .or_else(|| {
            cfg.providers
                .iter()
                .find_map(|p| p.models.first().map(|m| format!("{}/{}", p.id, m.id)))
        });
    // A wildcard bind renders a loopback endpoint (wave 81
    // batch C): warn in the snippet and on stderr, so a
    // snippet copied to another machine does not silently
    // point at itself. An explicit --endpoint is the
    // operator's own reachable address, not the
    // wildcard-derived loopback (wave 85 batch B: the
    // warning fired anyway, claiming the remote endpoint
    // in the snippet was loopback-only).
    if !explicit_endpoint {
        if let Some(warning) = cfg.endpoint_warning() {
            warnings.push(warning);
        }
    }
    let (mut out, render_warnings) =
        vibe_router_config::connect::render_connect_snippet(tool, endpoint, &key, model.as_deref())
            .map_err(|e| anyhow::anyhow!(e.0))?;
    // Key-resolution warnings (invalid/unset env names,
    // misconfigured auth) and the wildcard-bind warning
    // belong in the snippet text too, not only on stderr:
    // a copied snippet must carry them. Splice them into
    // the header block, before its blank line.
    if !warnings.is_empty() {
        let comment = match tool {
            ConnectTool::Cursor | ConnectTool::Cline => "",
            ConnectTool::OpenCode => "// ",
            _ => "# ",
        };
        let splice: String = warnings
            .iter()
            .map(|w| format!("{comment}WARNING: {w}\n"))
            .collect();
        if let Some(pos) = out.find("\n\n") {
            out.insert_str(pos + 1, &splice);
        }
    }
    warnings.extend(render_warnings);
    Ok((out, warnings))
}

/// Claude Code rendering, kept as the named entry the key/model
/// matrix tests exercise.
#[cfg(test)]
fn render_env_claude_code(
    cfg: &AppConfig,
    endpoint: &str,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<(String, Vec<String>)> {
    render_env_tool(ConnectTool::ClaudeCode, cfg, endpoint, false, env_lookup)
}

fn cmd_env_tool(tool: ConnectTool, endpoint: Option<String>, args: CommonArgs) -> Result<()> {
    reject_json(&args, &format!("env {}", tool.id()))?;
    let cfg = load_cli_config(&args.config)?.cfg;
    // Same validator as the admin commands (wave 83 batch
    // C): garbage used to exit 0 with a broken snippet.
    // Check-only here: the renderer validates again and
    // strips the one trailing /v1, so passing the
    // validated root on stripped a second segment from
    // a /v1-ending path prefix (wave 110 batch C).
    let explicit = endpoint.is_some();
    let endpoint = resolve_endpoint(endpoint, &cfg);
    validate_cli_endpoint(&endpoint, explicit)?;
    let (out, warnings) = render_env_tool(
        tool,
        &cfg,
        &endpoint,
        explicit,
        vibe_router_core::lookup_env_var,
    )?;
    for warning in &warnings {
        warn_line(&format!("warning: {warning}"));
    }
    emit(&out)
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
    // Minimum 24, not 40: on a narrower terminal (phone split,
    // tmux pane) a 40-cell box simply overflowed and wrapped,
    // destroying the borders it exists to align. Lines truncate
    // to whatever inner width remains.
    let width = width.clamp(24, 160);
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
        lines.push(Some(format!(
            "• {id} ({models} declared model{})",
            if *models == 1 { "" } else { "s" }
        )));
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
                // Provider/alias/storage strings are config- or
                // DB-supplied: sanitize (ESC/newline injection)
                // and measure in display cells (wide chars).
                let text = truncate_chars(&sanitize_terminal(&text), inner);
                out.push_str(&format!("│ {} │\n", pad_display(&text, inner)));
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

/// Bounded TUI snapshot retries before exiting nonzero.
const TUI_MAX_CONSECUTIVE_FAILURES: u32 = 3;

fn tui_should_exit(consecutive_failures: u32) -> bool {
    consecutive_failures >= TUI_MAX_CONSECUTIVE_FAILURES
}

/// The dashboard's config-file provider list, reloaded when the
/// config file's stamp changes. It used to be the startup
/// config's list forever, so adding a provider while the
/// dashboard ran never showed up (unlike the database totals,
/// which refresh every frame). Reload semantics mirror the
/// serve hot-reload: a parse failure (an editor caught
/// mid-write) keeps the previous list, warns once per stamp,
/// and retries next frame instead of killing the dashboard or
/// silently freezing the list.
struct TuiProviders {
    config_path: PathBuf,
    /// `sqlite_path` the dashboard opened at startup. A config
    /// edit can move it, but the dashboard keeps reading the
    /// startup database (like a running server), so that edit
    /// warns instead of silently splitting providers and totals
    /// across two databases.
    startup_sqlite_path: String,
    watcher: ReloadWatcher,
    providers: Vec<(String, usize)>,
}

impl TuiProviders {
    fn new(cli: &CliConfig) -> Self {
        Self {
            config_path: cli.config_path.clone(),
            startup_sqlite_path: cli.cfg.storage.sqlite_path.clone(),
            watcher: ReloadWatcher::new(cli.config_stamp.clone()),
            providers: cli
                .cfg
                .providers
                .iter()
                .map(|p| (p.id.clone(), p.models.len()))
                .collect(),
        }
    }

    /// The current provider list, reloading first if the config
    /// file changed since the live copy was loaded.
    fn refresh(&mut self) -> &[(String, usize)] {
        if !self.config_path.as_os_str().is_empty() {
            let stamp = ConfigStamp::read(&self.config_path);
            if self.watcher.should_attempt(&stamp) {
                // A previously-existing config that was deleted
                // is a failure, not a reload: `load_cli_config`
                // falls back to minimal defaults for the default
                // path, which would silently empty the provider
                // list (wave 38 audit). Keep the previous list,
                // warn once; recreating the file recovers.
                if stamp.is_none() && self.watcher.loaded_existed() {
                    if self.watcher.record_failure(stamp) {
                        warn_line(&format!(
                            "warning: config file {} was deleted; the dashboard keeps \
                             the previous provider list — recreate it and it will be \
                             picked up",
                            sanitize_terminal(&self.config_path.display().to_string())
                        ));
                    }
                    return &self.providers;
                }
                match load_cli_config(&self.config_path) {
                    // Deleted between the stamp and the load:
                    // same failure, never the defaults.
                    Ok(fresh) if self.watcher.loaded_existed() && !fresh.config_existed => {
                        if self.watcher.record_failure(None) {
                            warn_line(&format!(
                                "warning: config file {} was deleted; the dashboard keeps \
                                 the previous provider list — recreate it and it will be \
                                 picked up",
                                sanitize_terminal(&self.config_path.display().to_string())
                            ));
                        }
                    }
                    Ok(fresh) => {
                        self.watcher.record_success(stamp);
                        if fresh.cfg.storage.sqlite_path != self.startup_sqlite_path {
                            warn_line(&format!(
                                "warning: storage.sqlite_path changed since dashboard \
                                 startup ({} -> {}); the dashboard keeps reading {} — \
                                 restart it to switch databases",
                                sanitize_terminal(&self.startup_sqlite_path),
                                sanitize_terminal(&fresh.cfg.storage.sqlite_path),
                                sanitize_terminal(&self.startup_sqlite_path)
                            ));
                        }
                        self.providers = fresh
                            .cfg
                            .providers
                            .iter()
                            .map(|p| (p.id.clone(), p.models.len()))
                            .collect();
                    }
                    Err(e) => {
                        if self.watcher.record_failure(stamp) {
                            warn_line(&format!(
                                "warning: config file {} changed but failed to reload \
                                 ({}); the dashboard keeps the previous provider list \
                                 — fix the config and it will be picked up",
                                sanitize_terminal(&self.config_path.display().to_string()),
                                sanitize_terminal(&e.to_string())
                            ));
                        }
                    }
                }
            }
        }
        &self.providers
    }
}

fn cmd_tui(args: TuiArgs) -> Result<()> {
    let cli = load_cli_config(&args.args.config)?;
    ensure_direct_db(&cli, DbAccess::Read, "render the dashboard")?;
    let tui_providers = std::cell::RefCell::new(TuiProviders::new(&cli));
    let cfg = cli.cfg;
    let hp = vibe_router_core::HardwareProfile::detect(None);
    // --interval 0 used to display "every 0s" while sleeping 1s.
    let interval_secs = args.interval.max(1);
    if args.interval == 0 {
        warn_line("warning: --interval 0 clamped to 1s (minimum refresh interval)");
    }

    // Open the store once and reuse it across refreshes (it used
    // to reopen per frame). Truly read-only: no writer thread, no
    // WAL/schema setup, no directory creation — the dashboard
    // must never mutate (or fabricate) the database it inspects.
    // The ensure_direct_db guard above already refuses a missing
    // DB; open_readonly additionally names an old/newer schema
    // instead of reporting fabricated zeros. Reuse is safe
    // against portable mode's rename-per-snapshot: the store
    // stats the path before every query and reopens when the
    // file was replaced, instead of reading the unlinked old
    // inode forever.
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
            providers: tui_providers.borrow_mut().refresh().to_vec(),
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
    // A snapshot failure (DB vanished, schema changed under us)
    // is retried a bounded number of times, then the dashboard
    // exits nonzero: the old loop printed the error every
    // interval forever, so a dead dashboard looked alive to
    // supervisors and filled logs indefinitely.
    let mut consecutive_failures: u32 = 0;
    loop {
        match snapshot() {
            Ok(state) => {
                consecutive_failures = 0;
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
            Err(e) => {
                consecutive_failures += 1;
                warn_line(&format!(
                    "Error rendering dashboard: {}",
                    sanitize_terminal(&e.to_string())
                ));
                if tui_should_exit(consecutive_failures) {
                    anyhow::bail!(
                        "dashboard failed {consecutive_failures} times in a row; exiting"
                    );
                }
            }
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
            "unknown tool `{}` (known: {})",
            sanitize_terminal(tool_name),
            MCP_TOOLS
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    // `arguments: null` is how several MCP clients call a
    // no-argument tool: treat it as `{}` (required arguments
    // are then reported missing by name, below) instead of a
    // type error on a call that meant "no arguments".
    let empty = serde_json::Map::new();
    let obj = match arguments {
        serde_json::Value::Null => &empty,
        serde_json::Value::Object(obj) => obj,
        other => {
            return Err(format!(
                "arguments for tool `{}` must be a JSON object (got {})",
                sanitize_terminal(tool_name),
                json_type_name(other)
            ));
        }
    };
    for key in obj.keys() {
        if !schema.iter().any(|(name, _, _)| name == key) {
            return Err(format!(
                "unknown argument `{}` for tool `{}` (allowed: {})",
                sanitize_terminal(key),
                sanitize_terminal(tool_name),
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
                    "missing required argument `{name}` for tool `{}`",
                    sanitize_terminal(tool_name)
                ));
            }
            Some(value) if json_type_name(value) != *ty => {
                return Err(format!(
                    "argument `{name}` for tool `{}` must be a {ty} (got {})",
                    sanitize_terminal(tool_name),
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
            "description": "Register or update a virtual model alias. Persisted to the database; restart the server to apply.",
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
            "description": "Register a tagged proxy endpoint (cf-worker, datacenter, residential, direct). Persisted to the database; restart the server to apply. Re-adding an existing id preserves its enabled flag, weight, and tag (when tag is omitted).",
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

/// Long-lived MCP state: the current config plus the stamp it
/// was loaded from. The MCP process used to load config once at
/// startup and serve that snapshot forever — provider list,
/// `allow_local_upstreams` SSRF policy, and `sqlite_path` all
/// frozen, so an operator tightening the SSRF policy or moving
/// the database saw no effect (and writes landed in an orphaned
/// DB) until the MCP client restarted the process. Now every
/// tools/call re-stamps the config file and reloads on change.
struct McpSession {
    cli: CliConfig,
    watcher: ReloadWatcher,
    /// `sqlite_path` as loaded at MCP startup. Reloading picks
    /// up a changed path for this process, but a running server
    /// keeps its own startup database (restart-only there), so
    /// tool results warn while the two differ.
    startup_sqlite_path: String,
}

impl McpSession {
    fn new(cli: CliConfig) -> Self {
        let watcher = ReloadWatcher::new(cli.config_stamp.clone());
        let startup_sqlite_path = cli.cfg.storage.sqlite_path.clone();
        Self {
            cli,
            watcher,
            startup_sqlite_path,
        }
    }

    /// Reload the config if the file changed since the live
    /// copy was loaded. On parse failure the tool call fails:
    /// serving the stale snapshot silently is exactly the bug
    /// this fixes, and the failed stamp is retried on the next
    /// call (fixing the file recovers without a restart).
    /// Returns warnings to append to the tool result.
    fn refresh(&mut self) -> std::result::Result<Vec<String>, String> {
        if !self.cli.config_path.as_os_str().is_empty() {
            let stamp = ConfigStamp::read(&self.cli.config_path);
            if self.watcher.should_attempt(&stamp) {
                // A previously-existing config that was deleted
                // is a failure, not a reload: `load_cli_config`
                // falls back to minimal defaults for the default
                // path, silently dropping providers and the SSRF
                // policy (wave 38 audit). Refuse like a parse
                // failure; recreating the file recovers.
                if stamp.is_none() && self.watcher.loaded_existed() {
                    self.watcher.record_failure(stamp);
                    return Err(format!(
                        "config file {} was deleted; refusing to serve the stale \
                         startup config or silently fall back to defaults — \
                         recreate it and retry",
                        sanitize_terminal(&self.cli.config_path.display().to_string())
                    ));
                }
                match load_cli_config(&self.cli.config_path) {
                    // Deleted between the stamp and the load:
                    // same refusal, never the defaults.
                    Ok(reloaded) if self.watcher.loaded_existed() && !reloaded.config_existed => {
                        self.watcher.record_failure(None);
                        return Err(format!(
                            "config file {} was deleted; refusing to serve the stale \
                             startup config or silently fall back to defaults — \
                             recreate it and retry",
                            sanitize_terminal(&self.cli.config_path.display().to_string())
                        ));
                    }
                    Ok(reloaded) => {
                        self.watcher.record_success(stamp);
                        self.cli = reloaded;
                    }
                    Err(e) => {
                        self.watcher.record_failure(stamp);
                        return Err(format!(
                            "config file {} changed but failed to reload ({e}); \
                             refusing to serve the stale startup config — fix the \
                             config and retry",
                            sanitize_terminal(&self.cli.config_path.display().to_string())
                        ));
                    }
                }
            }
        }
        let mut warnings = Vec::new();
        if self.cli.cfg.storage.sqlite_path != self.startup_sqlite_path {
            warnings.push(format!(
                "warning: storage.sqlite_path changed since MCP startup ({} -> {}); \
                 this MCP process now uses the new path, but a running server keeps \
                 its startup database until restarted — restart the server to match",
                sanitize_terminal(&self.startup_sqlite_path),
                sanitize_terminal(&self.cli.cfg.storage.sqlite_path)
            ));
        }
        Ok(warnings)
    }
}

impl std::ops::Deref for McpSession {
    type Target = CliConfig;
    fn deref(&self) -> &CliConfig {
        &self.cli
    }
}

/// Handle one JSON-RPC request object. `None` means notification
/// (no `id` member): no response is sent, per JSON-RPC. A missing
/// or non-string `method` is an Invalid Request (-32600), not
/// "method not found" for the empty string.
fn handle_mcp_request(
    session: &mut McpSession,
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
    // No `id` member — or an explicit `id: null` — is a
    // notification: JSON-RPC reserves null ids for error
    // responses, and MCP clients that send `id: null` expect no
    // response (the old code answered them, and worse, executed
    // write tools for them as if they were requests).
    let is_notification = matches!(obj.get("id"), None | Some(serde_json::Value::Null));
    let id = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
    if !is_notification
        && !matches!(
            id,
            serde_json::Value::String(_) | serde_json::Value::Number(_)
        )
    {
        return Some(mcp_error_response(
            serde_json::Value::Null,
            -32600,
            "Invalid Request: `id` must be a string or number".into(),
        ));
    }
    // The `jsonrpc` member must be exactly "2.0": silently
    // accepting a missing/wrong version lets a client speaking
    // another protocol believe it negotiated this one.
    // Notifications get no response either way.
    if obj.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0") {
        if is_notification {
            return None;
        }
        return Some(mcp_error_response(
            id,
            -32600,
            "Invalid Request: `jsonrpc` must be \"2.0\"".into(),
        ));
    }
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
                    warn_line(
                        "vibe-router mcp: ignoring tools/call notification without a string `name`",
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
                warn_line(&format!(
                    "vibe-router mcp: refusing {} tool `{}` sent as a notification (no id); resend as a request",
                    if mcp_is_write_tool(tool_name) { "write" } else { "read" },
                    sanitize_terminal(tool_name)
                ));
                return None;
            }
            let (tool_result_text, is_error) = match validate_mcp_arguments(tool_name, &arguments) {
                Ok(()) => match session.refresh() {
                    Ok(warnings) => rt.block_on(async {
                        execute_mcp_tool(&session.cli, tool_name, &arguments, &warnings).await
                    }),
                    Err(e) => (format!("Error: {e}"), true),
                },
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
                    format!("Method not found: {}", sanitize_terminal(method)),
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
    session: &mut McpSession,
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
            .filter_map(|item| handle_mcp_request(session, rt, item))
            .collect();
        if responses.is_empty() {
            None
        } else {
            Some(serde_json::Value::Array(responses))
        }
    } else {
        handle_mcp_request(session, rt, req)
    }
}

/// Cap on one MCP stdin line. Tool calls are small; an unbounded
/// `lines()` read let a hostile/buggy client grow memory without
/// limit (and invalid UTF-8 silently ended the process with
/// exit 0).
const MCP_MAX_LINE_BYTES: usize = 1024 * 1024;

fn cmd_mcp(args: CommonArgs) -> Result<()> {
    reject_json(&args, "mcp")?;
    let mut session = McpSession::new(load_cli_config(&args.config)?);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_mcp_loop(&mut session, &rt, stdin.lock(), stdout.lock())
}

fn run_mcp_loop(
    session: &mut McpSession,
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
            warn_line(&format!(
                "vibe-router mcp: ignoring line over the {MCP_MAX_LINE_BYTES}-byte limit"
            ));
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
                warn_line(&format!(
                    "vibe-router mcp: ignoring invalid UTF-8 line: {e}"
                ));
                respond!(mcp_parse_error_response("invalid UTF-8"));
                continue;
            }
        };
        // One leading UTF-8 BOM is ignored (wave 113
        // batch C, strict_json parity): a Windows MCP
        // client whose first line carries a BOM got a
        // parse error for a well-formed ping. Exactly
        // one strips; `trim` alone does not remove it
        // (U+FEFF is not whitespace).
        let trimmed = line.trim();
        let trimmed = trimmed
            .strip_prefix('\u{feff}')
            .map_or(trimmed, str::trim_start);
        if trimmed.is_empty() {
            continue;
        }
        let req: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                // Never silently skip: log to stderr (stdout is the
                // protocol channel) and answer with a JSON-RPC parse
                // error so the client sees the failure.
                warn_line(&format!(
                    "vibe-router mcp: ignoring malformed JSON line: {}",
                    sanitize_terminal(&e.to_string())
                ));
                respond!(mcp_parse_error_response(&e.to_string()));
                continue;
            }
        };
        if let Some(resp) = handle_mcp_message(session, rt, &req) {
            respond!(resp);
        }
    }
}

/// Append session warnings (e.g. sqlite_path moved since MCP
/// startup) to a tool result so they reach the MCP client, not
/// just stderr.
fn append_mcp_warnings(text: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        text
    } else {
        format!("{text}\n{}", warnings.join("\n"))
    }
}

async fn execute_mcp_tool(
    cli: &CliConfig,
    tool_name: &str,
    arguments: &serde_json::Value,
    warnings: &[String],
) -> (String, bool) {
    let cfg = &cli.cfg;
    // Unknown tools fail before any storage is opened.
    if mcp_tool_schema(tool_name).is_none() {
        return (
            format!("Error: unknown tool `{}`", sanitize_terminal(tool_name)),
            true,
        );
    }
    // Health is config-only: it must not open (and thereby
    // create) the database.
    if matches!(tool_name, "vibe_router_health" | "vr_health") {
        // Config-file only, and labelled so: this stdio process
        // has no live health tracker, and runtime/catalog
        // providers registered on a running server are absent.
        // ("Tracked providers" overclaimed both.)
        let providers: Vec<_> = cfg
            .providers
            .iter()
            .map(|p| sanitize_terminal(&p.id))
            .collect();
        return (
            append_mcp_warnings(
                format!(
                    "Config-file providers ({}): {}. Live tracked models/circuits: GET /api/health on a running server.",
                    providers.len(),
                    if providers.is_empty() {
                        "none".to_string()
                    } else {
                        providers.join(", ")
                    }
                ),
                warnings,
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
    if let Err(e) = ensure_direct_db(
        cli,
        access,
        &format!("run MCP tool `{}`", sanitize_terminal(tool_name)),
    ) {
        return (append_mcp_warnings(format!("Error: {e}"), warnings), true);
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
            Err(e) => {
                return (
                    append_mcp_warnings(format!("Storage error: {e}"), warnings),
                    true,
                )
            }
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
                // Zero requests: the stored percentiles are 0 by
                // construction, not measured 0ms latencies.
                let latencies = if m.requests == 0 {
                    "n/a (no requests)".to_string()
                } else {
                    format!(
                        "avg {}ms, p50: {}ms, p95: {}ms, p99: {}ms",
                        m.avg_latency_ms, m.p50_latency_ms, m.p95_latency_ms, m.p99_latency_ms
                    )
                };
                format!(
                    "Total cost: {} ({} µ$ priced), Latencies: {}{}",
                    fmt_cost_floor(b.total_micros, b.unpriced_rows),
                    b.total_micros,
                    latencies,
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
        return (append_mcp_warnings(text, warnings), is_error);
    }
    // MCP set_alias validates before opening the shared
    // write backend (wave 84 batch D, mirroring the CLI
    // in batch C): an invalid alias must not create or
    // migrate the database behind its error. Stored
    // aliases are read read-only, so chaining through
    // one still validates; only a failed read-only read
    // falls back to validating after the open.
    let mut prevalidated_alias = None;
    if matches!(tool_name, "vibe_router_set_alias" | "vr_set_alias") {
        let alias = arguments
            .get("alias")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let target = arguments
            .get("target")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match prevalidate_alias(cfg, alias, target) {
            Some(Ok(validated)) => prevalidated_alias = Some(validated),
            Some(Err(e)) => {
                return (append_mcp_warnings(format!("Error: {e}"), warnings), true);
            }
            None => {}
        }
    }
    let backend =
        match vibe_router_storage::SqliteAsyncBackend::open(&cfg.storage.sqlite_path).await {
            Ok(b) => b,
            Err(e) => {
                return (
                    append_mcp_warnings(format!("Storage error: {e}"), warnings),
                    true,
                )
            }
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
            // (config-only target scope; storage errors fail),
            // already done before the backend open when the
            // read-only stored read succeeded.
            let validated = match prevalidated_alias {
                Some((alias, target, previous)) => Ok((alias, target, previous)),
                None => {
                    let stored = backend.get_aliases().await.map_err(|e| e.to_string());
                    let previous = stored
                        .as_ref()
                        .ok()
                        .and_then(|m| m.get(alias.trim()).cloned());
                    validate_alias_input(cfg, stored, alias, target)
                        .map(|(alias, target)| (alias, target, previous))
                }
            };
            match validated {
                Ok((alias, target, previous)) => match backend.save_alias(&alias, &target).await {
                    Ok(_) => format!(
                        "Success: {} alias `{}` -> `{}` (restart the server to apply)",
                        alias_write_outcome(previous.as_deref(), &target).to_lowercase(),
                        sanitize_terminal(&alias),
                        sanitize_terminal(&target)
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
            let tag_arg = arguments.get("tag").and_then(serde_json::Value::as_str);
            let id = arguments.get("id").and_then(serde_json::Value::as_str);
            // Same validation as POST /api/proxies and the CLI
            // (tag parses, SSRF policy, trimmed id/url).
            match validate_proxy_input(cfg, url, tag_arg.unwrap_or("cf-worker"), id).await {
                Ok((id, url, tag)) => {
                    // A storage read failure (e.g. corrupt proxy
                    // row) must fail the call, not be swallowed
                    // into "no previous record" and overwritten.
                    match backend.get_proxies().await {
                        Ok(proxies) => {
                            let previous = proxies.into_iter().find(|p| p.id == id);
                            // Preserve enabled/weight (and tag
                            // when omitted): re-adding must not
                            // silently re-enable a disabled proxy.
                            let record = proxy_record_preserving(
                                previous.as_ref(),
                                id.clone(),
                                url,
                                tag_arg.map(|_| tag.to_string()),
                            );
                            let outcome = proxy_write_outcome(previous.as_ref(), &record);
                            match backend.save_proxy(&record).await {
                                Ok(_) => format!(
                                    "Success: {} proxy `{}` [{}] persisted (restart the server to apply){}",
                                    outcome.to_lowercase(),
                                    sanitize_terminal(&id),
                                    sanitize_terminal(&record.tag),
                                    proxy_state_note(&record)
                                ),
                                Err(e) => format!("Error saving proxy: {e}"),
                            }
                        }
                        Err(e) => format!("Error reading existing proxies: {e}"),
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        _ => format!("Error: unknown tool `{}`", sanitize_terminal(tool_name)),
    };
    let is_error = text.starts_with("Error");
    let mut all_warnings: Vec<String> = warnings.to_vec();
    // Portable RAM-first clobber warning reaches the MCP client
    // in the result, not only stderr (which MCP clients discard).
    if !is_error {
        if let Some(warning) = portable_write_warning(cli, access) {
            all_warnings.push(warning);
        }
    }
    (append_mcp_warnings(text, &all_warnings), is_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_typos_earn_a_did_you_mean_tip_without_a_new_dep() {
        // Wave 119 batch C (wave-118 deferred): clap's
        // suggestions feature would add strsim to a
        // zero-new-deps workspace, so `serv` / `--prot`
        // earned a bare error. The tip is computed from
        // clap's error context + command tree instead.
        let render = |argv: &[&str]| {
            let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let err = match Cli::try_parse_from(argv) {
                Ok(_) => panic!("{argv:?} must not parse"),
                Err(err) => err,
            };
            render_cli_error(&err, &owned)
        };
        for (argv, tip) in [
            (
                &["vibe-router", "serv"][..],
                "tip: a similar subcommand exists: 'serve'",
            ),
            (
                &["vibe-router", "Serve"][..],
                "tip: a similar subcommand exists: 'serve'",
            ),
            (
                &["vibe-router", "model"][..],
                "tip: a similar subcommand exists: 'models'",
            ),
            (
                &["vibe-router", "config", "validat"][..],
                "tip: a similar subcommand exists: 'validate'",
            ),
            (
                &["vibe-router", "help", "serv"][..],
                "tip: a similar subcommand exists: 'serve'",
            ),
            (
                &["vibe-router", "--prot", "20128"][..],
                "tip: a similar argument exists: '--port'",
            ),
            (
                &[
                    "vibe-router",
                    "models",
                    "--endpont",
                    "http://127.0.0.1:20128",
                ][..],
                "tip: a similar argument exists: '--endpoint'",
            ),
            (
                &["vibe-router", "alias", "set", "a", "b", "--confg", "x.toml"][..],
                "tip: a similar argument exists: '--config'",
            ),
            // A flag value spelled like a subcommand is
            // not entered as one: the typo after it is
            // still judged at the top level.
            (
                &["vibe-router", "--config", "models", "serv"][..],
                "tip: a similar subcommand exists: 'serve'",
            ),
        ] {
            let text = render(argv);
            assert!(text.contains(tip), "{argv:?}: {text}");
            assert!(text.contains("Usage:"), "{argv:?}: {text}");
        }
        // Nothing plausible: no invented suggestion.
        for argv in [
            &["vibe-router", "xyzzy"][..],
            &["vibe-router", "--bogus"][..],
            &["vibe-router", "env", "bogus"][..],
        ] {
            let text = render(argv);
            assert!(!text.contains("tip:"), "{argv:?}: {text}");
        }
        // Help/version rendering is untouched.
        for argv in [
            &["vibe-router", "--help"][..],
            &["vibe-router", "--version"][..],
        ] {
            let text = render(argv);
            assert!(!text.contains("tip:"), "{argv:?}: {text}");
        }
    }

    #[test]
    fn cli_long_typo_skips_the_quadratic_table_wave126() {
        // Wave 126 batch C: closest_name built the full
        // edit-distance table for every candidate, so a
        // 120k-character subcommand allocated a row per
        // character per candidate before answering. A
        // spelling far longer than a candidate cannot be
        // within distance 2 of it; only the prefix arm
        // (`serveeeee…`) may still tip, without the table.
        let candidates: Vec<String> = ["serve", "models", "config"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let long_garbage = "a".repeat(120_000);
        assert_eq!(closest_name(&long_garbage, &candidates), None);
        let long_prefix = format!("serve{}", "e".repeat(120_000));
        assert_eq!(closest_name(&long_prefix, &candidates), Some("serve"));
        // Ordinary typos and case slips keep their tips.
        assert_eq!(closest_name("serv", &candidates), Some("serve"));
        assert_eq!(closest_name("Serve", &candidates), Some("serve"));
    }

    #[test]
    fn install_ps1_path_note_resolves_junction_targets() {
        // Wave 119 batch C (wave-118 deferred, static:
        // no PowerShell in this VM): GetFullPath does
        // not resolve a junction/symlink, so a PATH
        // entry through one falsely read as "not on
        // PATH". The canonicaliser must walk reparse
        // points to their targets before comparing.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
        assert!(
            install_ps1.contains("function Resolve-ReparsePath"),
            "reparse resolver present"
        );
        assert!(
            install_ps1.contains("$item.LinkType") && install_ps1.contains("$item.Target"),
            "junction/symlink target read"
        );
        assert!(
            install_ps1.contains(
                "$full = Resolve-ReparsePath ([System.IO.Path]::GetFullPath($candidate))"
            ),
            "canonical dir resolves reparse points"
        );
    }

    #[test]
    fn installer_argument_contract_wave119() {
        // Wave 119 batch C: install.sh/install.ps1
        // silently ignored arguments, so `--help` (or
        // any typo'd flag) went straight to downloading
        // and installing — the proof/demo argument
        // contract from wave 92, missed on the
        // installers. Help exits 0 with usage; anything
        // else is a usage error; neither downloads.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (argv, want_success) in [
            (vec!["--help"], true),
            (vec!["-h"], true),
            (vec!["--bogus"], false),
            (vec!["--help", "extra"], false),
            (vec!["1.0.0"], false),
        ] {
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .args(&argv)
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.status.success(), want_success, "{argv:?}: {text}");
            assert!(text.contains("Usage: install.sh"), "{argv:?}: {text}");
            assert!(!text.contains("Downloading"), "{argv:?}: {text}");
        }
        // install.ps1 parity (static: no PowerShell in
        // this VM).
        let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
        assert!(
            install_ps1.contains("if ($args.Count -gt 0)"),
            "ps1 argument contract present"
        );
        assert!(
            install_ps1.contains("the installer takes no arguments"),
            "ps1 refusal names the contract"
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave120_installer_tools_checksums_proof_env() {
        // Wave 120 batch C: (1) install.sh discovered a
        // missing sha256sum/shasum only after downloading,
        // and a missing tar/gzip read as "the archive is
        // corrupt; the mirror is serving a bad archive" —
        // a wrong diagnosis blaming the release. Required
        // tools are now named before any download, like
        // curl (wave 100). (2) A checksums.txt entry in
        // the `sha256sum -b ./file` spelling (`*./name`,
        // binary marker plus ./ prefix) read as "no
        // checksum entry": wave 102 normalised each
        // prefix alone, never the combination, in both
        // installers. (3) install.ps1 refused a file://
        // mirror base (Invoke-WebRequest cannot do it)
        // with a generic "not a valid base URL" that
        // never named the actual defect or the HTTP
        // remedy the release checklist states. (4)
        // proof.sh/demo.sh rebuilt no_proxy from the
        // lowercase variable only and overwrote
        // NO_PROXY, dropping a user's uppercase-only
        // bypass entries (curl ignores the uppercase
        // form once the lowercase one is set, so a
        // remote proof base the user had bypassed went
        // through the proxy). (5) proof.sh validated
        // CR/LF in API keys but let other control
        // characters through, so an ESC-carrying key
        // failed every step with a bare 400 instead of
        // a named setup error.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let dir = temp_dir("first-touch-wave120");

        // (1) Missing tar: named before any download.
        let fakebin = dir.join("fakebin");
        std::fs::create_dir_all(&fakebin).unwrap();
        for tool in [
            "curl",
            "uname",
            "sed",
            "tr",
            "awk",
            "cat",
            "mktemp",
            "mkdir",
            "chmod",
            "mv",
            "rm",
            "install",
            "gzip",
            "sha256sum",
            "head",
            "getconf",
        ] {
            for prefix in ["/usr/bin", "/bin"] {
                let src = Path::new(prefix).join(tool);
                if src.exists() {
                    std::os::unix::fs::symlink(&src, fakebin.join(tool)).unwrap();
                    break;
                }
            }
        }
        let out = std::process::Command::new("/bin/sh")
            .arg(root.join("install.sh"))
            .env("PATH", &fakebin)
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", "file:///nonexistent-dist")
            .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "missing tar refused: {text}");
        assert!(
            text.contains("tar is required"),
            "missing tool named: {text}"
        );
        assert!(
            !text.contains("Downloading"),
            "refused before any download: {text}"
        );

        // (2) `*./name` checksum entry installs.
        let dist = dir.join("dist");
        let staged = dist.join("vibe-router-1.0.0-x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(&staged).unwrap();
        let fake = staged.join("vibe-router");
        std::fs::write(&fake, "#!/bin/sh\necho \"vibe-router 1.0.0\"\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = "vibe-router-1.0.0-x86_64-unknown-linux-gnu.tar.gz";
        let tar = std::process::Command::new("tar")
            .arg("-czf")
            .arg(dist.join(archive))
            .arg("-C")
            .arg(&dist)
            .arg("vibe-router-1.0.0-x86_64-unknown-linux-gnu")
            .output()
            .unwrap();
        assert!(tar.status.success(), "tar fixture: {tar:?}");
        let digest = std::process::Command::new("sha256sum")
            .arg(dist.join(archive))
            .output()
            .unwrap();
        let digest = String::from_utf8_lossy(&digest.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        std::fs::write(
            dist.join("checksums.txt"),
            format!("{digest} *./{archive}\n"),
        )
        .unwrap();
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", format!("file://{}", dist.display()))
            .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst2"))
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && text.contains("Installed:"),
            "*./ checksum entry installs: {text}"
        );
        // install.ps1 parity (static: no PowerShell in
        // this VM): the binary marker strips before the
        // ./ prefix, and a file:// base is refused by
        // name with the HTTP remedy.
        let install_ps1 = read("install.ps1");
        // Wave 121 batch C: the ./ strip became a
        // repeated-prefix loop; the * still strips
        // first, before that loop.
        assert!(
            install_ps1.contains("$parts[1] -replace '^\\*', ''")
                && install_ps1.contains("while ($entry -and ($entry.StartsWith('./')"),
            "ps1 strips * before ./ in checksum entries"
        );
        assert!(
            install_ps1.contains("does not support a file:// base URL"),
            "ps1 names the file:// defect"
        );

        // (4)+(5) proof.sh: uppercase NO_PROXY entries
        // survive the merge, and a control-carrying key
        // is a named setup error before any request.
        // A stub curl records the no_proxy it inherits.
        let stubbin = dir.join("stubbin");
        std::fs::create_dir_all(&stubbin).unwrap();
        let curl_stub = stubbin.join("curl");
        std::fs::write(
            &curl_stub,
            "#!/bin/sh\nprintf '%s' \"$no_proxy\" > \"$(dirname \"$0\")/no_proxy.txt\"\nprintf '\\n000'\n",
        )
        .unwrap();
        std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!(
            "{}:{}",
            stubbin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("bash")
            .arg(root.join("scripts/proof.sh"))
            .env("PATH", &path_env)
            .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
            .env_remove("no_proxy")
            .env("NO_PROXY", "router.example")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let inherited = std::fs::read_to_string(stubbin.join("no_proxy.txt")).unwrap_or_default();
        assert!(
            inherited.contains("router.example"),
            "uppercase NO_PROXY entry merged, not dropped: {inherited} ({text})"
        );
        let out = std::process::Command::new("bash")
            .arg(root.join("scripts/proof.sh"))
            .env("PATH", &path_env)
            .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
            .env("VIBE_ROUTER_API_KEY", "bad\u{1b}key")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "control key refused: {text}");
        assert!(
            text.contains("FAIL setup: API key contains control characters"),
            "named setup error: {text}"
        );
        assert!(
            !text.contains("== Vibe Router proof:"),
            "refused before the proof run: {text}"
        );
        // demo.sh carries the same merge (static: the
        // demo's own base is always 127.0.0.1, so the
        // dropped entry only bites the router child).
        let demo = read("examples/demo/demo.sh");
        assert!(
            demo.contains("${NO_PROXY:+,$NO_PROXY}"),
            "demo merges uppercase NO_PROXY"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave121_cli_echo_proof_pass_installer_loopback() {
        // Wave 121 batch C: (1) clap error rendering
        // echoed control-carrying argv raw, so a
        // newline in a subcommand/value injected fake
        // lines (and ESC carried terminal escapes)
        // into the error log — every script surface
        // refuses that class, the CLI did not. The
        // did-you-mean tip also named the first of two
        // equally close flags (`--post` -> `--host`,
        // `--port` is one slip too; the endpoint twin
        // requires a unique closest), and a case-slip
        // short flag (`-P`) earned no tip at all.
        // (2) proof.sh loopback proxy bypass listed
        // only 127.0.0.1/localhost/::1, so a base on
        // 127.0.0.2, 0.0.0.0, or an IPv4-mapped IPv6
        // loopback went through the environment proxy
        // (curl canonicalises the numeric spellings to
        // 127.0.0.1, but not these). (3) proof.sh
        // PASSed whitespace-only completion/responses/
        // messages/stream content, a whitespace model
        // with no readiness basis, and a catalog entry
        // with no id: a stub answering blanks scored
        // 9/9. (4) install.sh loopback-mirror bypass
        // missed the mapped spellings (`[::ffff:7f00:1]`,
        // `[::ffff:127.0.0.2]`, expanded forms), and a
        // repeated `././name` checksum entry read as
        // no entry in both installers.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let render = |argv: &[&str]| {
            let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let err = match Cli::try_parse_from(argv) {
                Ok(_) => panic!("{argv:?} must not parse"),
                Err(err) => err,
            };
            render_cli_error(&err, &owned)
        };
        // (1) Control-carrying argv is inert in errors.
        for argv in [
            &["vibe-router", "servee\nPASS fake"][..],
            &["vibe-router", "--port=12\nPASS fake"][..],
            &["vibe-router", "\u{1b}[31mred"][..],
        ] {
            let text = render(argv);
            assert!(!text.contains("\nPASS fake"), "{argv:?}: {text:?}");
            assert!(!text.contains('\u{1b}'), "{argv:?}: {text:?}");
            assert!(text.contains("error:"), "{argv:?}: {text}");
        }
        // Ambiguous tip: no suggestion rather than a
        // coin-flip one; case-slip short flag: tip.
        let text = render(&["vibe-router", "serve", "--post", "20128"]);
        assert!(!text.contains("tip:"), "--post is ambiguous: {text}");
        let text = render(&["vibe-router", "-P", "20128"]);
        assert!(
            text.contains("tip: a similar argument exists: '-p'"),
            "-P case slip: {text}"
        );
        // Config-not-found path echo is inert too.
        let err = load_config_or_default(Path::new("x\nPASS fake.toml")).unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("\nPASS fake"), "config path echo: {text:?}");

        let dir = temp_dir("first-touch-wave121");
        // Stub curl: records no_proxy, answers every
        // proof step with blanks (3).
        let stubbin = dir.join("stubbin");
        std::fs::create_dir_all(&stubbin).unwrap();
        let curl_stub = stubbin.join("curl");
        std::fs::write(
            &curl_stub,
            r#"#!/bin/sh
printf '%s' "$no_proxy" > "$(dirname "$0")/no_proxy.txt"
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
case "$url" in
  */health/live|*/health/ready) out='{"ok":true}' ;;
  */v1/assignment) out='{"roles":{"boss":{"model":" ","status":"ready"}}}' ;;
  */v1/models) out='{"data":[{}]}' ;;
  */api/usage/recent*) out='{"rows":[{"request_id":"req-1"}]}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf 'data: {"choices":[{"delta":{"content":" "},"finish_reason":null}]}\n\ndata: {"choices":[{"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n' > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out='{"choices":[{"message":{"content":" "}}]}' ;;
    esac
    ;;
  */v1/responses) out='{"output_text":"  "}' ;;
  */v1/messages) out='{"content":[{"type":"text","text":"  "}]}' ;;
  *) out='{}' ;;
esac
printf '%s\n200' "$out"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!(
            "{}:{}",
            stubbin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run_proof = |base: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("PATH", &path_env)
                .env("VIBE_ROUTER_URL", base)
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        // (3) Blanks never PASS.
        let (ok, text) = run_proof("http://127.0.0.1:20128");
        assert!(!ok, "whitespace proof must fail: {text}");
        for step in [
            "FAIL assignment",
            "FAIL catalog",
            "FAIL completion",
            "FAIL responses",
            "FAIL messages",
            "FAIL stream",
        ] {
            assert!(text.contains(step), "want {step}: {text}");
        }
        // (2) Every loopback spelling bypasses the
        // proxy by its exact host token; a remote base
        // does not (the proxy is the environment's
        // intent there).
        for (base, token) in [
            ("http://127.0.0.2:20128", "127.0.0.2"),
            ("http://0.0.0.0:20128", "0.0.0.0"),
            ("http://[::ffff:7f00:1]:20128", "::ffff:7f00:1"),
            (
                "http://[0:0:0:0:0:ffff:127.0.0.2]:20128",
                "0:0:0:0:0:ffff:127.0.0.2",
            ),
        ] {
            let _ = run_proof(base);
            let inherited =
                std::fs::read_to_string(stubbin.join("no_proxy.txt")).unwrap_or_default();
            assert!(
                inherited.split(',').any(|entry| entry == token),
                "{base}: exact host {token} in no_proxy: {inherited}"
            );
        }
        let _ = run_proof("http://router.example:20128");
        let inherited = std::fs::read_to_string(stubbin.join("no_proxy.txt")).unwrap_or_default();
        assert!(
            !inherited.split(',').any(|entry| entry == "router.example"),
            "remote base keeps the proxy: {inherited}"
        );

        // (4a) install.sh loopback mirror: the mapped
        // spelling downloads with --noproxy.
        let instbin = dir.join("instbin");
        std::fs::create_dir_all(&instbin).unwrap();
        let inst_curl = instbin.join("curl");
        std::fs::write(
            &inst_curl,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/curl_args.txt\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&inst_curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let inst_path = format!(
            "{}:{}",
            instbin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("PATH", &inst_path)
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", "http://[::ffff:7f00:1]:9/dist")
            .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
            .output()
            .unwrap();
        assert!(!out.status.success(), "stub download fails");
        let args = std::fs::read_to_string(instbin.join("curl_args.txt")).unwrap_or_default();
        assert!(
            args.lines().any(|line| line == "--noproxy"),
            "mapped loopback mirror bypasses proxy: {args}"
        );

        // A hostname spelled 127.example.com is a
        // remote mirror: no proxy bypass.
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("PATH", &inst_path)
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", "http://127.example.com:9/dist")
            .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
            .output()
            .unwrap();
        assert!(!out.status.success(), "stub download fails");
        let args = std::fs::read_to_string(instbin.join("curl_args.txt")).unwrap_or_default();
        assert!(
            !args.lines().any(|line| line == "--noproxy"),
            "127.* hostname keeps the proxy: {args}"
        );

        // (4b) Repeated ././ checksum entry installs.
        let dist = dir.join("dist");
        let staged = dist.join("vibe-router-1.0.0-x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(&staged).unwrap();
        let fake = staged.join("vibe-router");
        std::fs::write(&fake, "#!/bin/sh\necho \"vibe-router 1.0.0\"\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = "vibe-router-1.0.0-x86_64-unknown-linux-gnu.tar.gz";
        let tar = std::process::Command::new("tar")
            .arg("-czf")
            .arg(dist.join(archive))
            .arg("-C")
            .arg(&dist)
            .arg("vibe-router-1.0.0-x86_64-unknown-linux-gnu")
            .output()
            .unwrap();
        assert!(tar.status.success(), "tar fixture: {tar:?}");
        let digest = std::process::Command::new("sha256sum")
            .arg(dist.join(archive))
            .output()
            .unwrap();
        let digest = String::from_utf8_lossy(&digest.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        std::fs::write(
            dist.join("checksums.txt"),
            format!("{digest} *././{archive}\n"),
        )
        .unwrap();
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", format!("file://{}", dist.display()))
            .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst2"))
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && text.contains("Installed:"),
            "*././ checksum entry installs: {text}"
        );
        // install.ps1 parity (static: no PowerShell in
        // this VM): mapped loopback mirrors and the
        // repeated-prefix checksum strip.
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("$NumericHostTotal"),
            "ps1 parsed loopback mirror bypass (wave 125 form)"
        );
        assert!(
            install_ps1.contains("while ($entry -and ($entry.StartsWith('./')"),
            "ps1 repeated ./ checksum strip"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave122_error_envelope_proof_config_echo_demo_content() {
        // Wave 122 batch C: (1) proof.sh judged only
        // HTTP 200 + non-blank text, so a stub answering
        // an error envelope beside content, a failed
        // Responses status, an Anthropic type:error
        // body, a numeric content, a numeric stream
        // finish_reason, and a health body stating an
        // error scored a full PASS. (2) Config/CLI
        // value echoes (`--host`, server.host, CORS
        // origins, combo names/members, provider
        // base_url) carried control characters raw
        // into the startup log, and a provider id /
        // combo name / model id could itself carry
        // them (the provider header then silently
        // vanished). (3) Both installers' mapped
        // loopback bypass missed the zero-padded and
        // 0.x mapped spellings proof.sh already
        // bypasses. (4) demo.sh printed completion
        // content without asserting it, so empty
        // content with correct headers completed.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        // (2) Control-carrying values are inert in
        // config errors, and id-like fields refuse them.
        for body in [
            "[server]\nhost = \"a\\nPASS fake\"\n",
            "[server]\ncors_allowed_origins = [\"https://x\\nPASS fake\"]\n",
            "[[combos]]\nname = \"c\\nPASS fake\"\nmodels = [\"x/y\"]\n",
            "[[combos]]\nname = \"c\"\nmodels = [\"nope\\nPASS fake\"]\n",
        ] {
            let err = AppConfig::parse_str(body).unwrap_err();
            let text = format!("{err:#}");
            assert!(!text.contains("\nPASS fake"), "{body:?}: {text:?}");
        }
        let mut cfg = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\n").unwrap();
        let err = cfg
            .apply_host_port_overrides(Some("a\nPASS fake"), None)
            .unwrap_err();
        assert!(!err.contains("\nPASS fake"), "--host echo: {err:?}");
        for body in [
            "[[providers]]\nid = \"x\\nPASS fake\"\nbase_url = \"https://example.com/v1\"\nmodels = [{ id = \"m\" }]\n",
            "[[providers]]\nid = \"x\"\nbase_url = \"https://example.com/v1\"\nmodels = [{ id = \"m\\u001b[31m\" }]\n",
            "[[providers]]\nid = \"x\"\nbase_url = \"https://example.com/v1\"\nmodels = [{ id = \"m\" }]\n[[combos]]\nname = \"c\\u001b[31m\"\nmodels = [\"x/m\"]\n",
        ] {
            assert!(
                AppConfig::parse_str(body).is_err(),
                "control-carrying id must refuse: {body:?}"
            );
        }

        let dir = temp_dir("first-touch-wave122");
        // (1) Stub curl: every surface answers 200
        // with an error verdict or a wrong type.
        let stubbin = dir.join("stubbin");
        std::fs::create_dir_all(&stubbin).unwrap();
        let curl_stub = stubbin.join("curl");
        std::fs::write(
            &curl_stub,
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
case "$url" in
  */health/live|*/health/ready) out='{"status":"error"}' ;;
  */v1/assignment) out='{"roles":{"boss":{"model":"m","status":"ready","readiness":{"basis":"observed_success"}},"code":{"model":"m","status":"ready","readiness":{"basis":"observed_success"}},"debug":{"model":"m","status":"ready","readiness":{"basis":"observed_success"}},"chat":{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}}}' ;;
  */v1/models) out='{"data":[{"id":"m","tier":"strong","latency_p50_ms":1}]}' ;;
  */api/usage/recent*) out='{"rows":[{"request_id":"req-1"}]}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf 'data: {"choices":[{"delta":{"content":"OK"},"finish_reason":123}]}\n\n' > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out='{"error":{"code":"quota_exceeded"},"choices":[{"message":{"content":123},"finish_reason":"error"}]}' ;;
    esac
    ;;
  */v1/responses) out='{"error":{"code":"quota_exceeded"},"status":"failed","output_text":123}' ;;
  */v1/messages) out='{"type":"error","error":{"type":"overloaded"},"content":[{"type":"text","text":"OK"}]}' ;;
  *) out='{}' ;;
esac
printf '%s\n200' "$out"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!(
            "{}:{}",
            stubbin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("bash")
            .arg(root.join("scripts/proof.sh"))
            .arg("m")
            .env("PATH", &path_env)
            .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success(),
            "error-envelope proof must fail: {text}"
        );
        for step in [
            "FAIL health/live",
            "FAIL health/ready",
            "FAIL completion",
            "FAIL responses",
            "FAIL messages",
            "FAIL stream",
        ] {
            assert!(text.contains(step), "want {step}: {text}");
        }
        assert!(
            text.contains("PASS assignment"),
            "honest steps still pass: {text}"
        );
        assert!(
            text.contains("PASS catalog"),
            "honest steps still pass: {text}"
        );

        // (3) install.sh mapped loopback spellings
        // download with --noproxy; ps1 parity static.
        let instbin = dir.join("instbin");
        std::fs::create_dir_all(&instbin).unwrap();
        let inst_curl = instbin.join("curl");
        std::fs::write(
            &inst_curl,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/curl_args.txt\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&inst_curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let inst_path = format!(
            "{}:{}",
            instbin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        for base in [
            "http://[::ffff:0000:0000]:9/dist",
            "http://[::ffff:0.0.0.1]:9/dist",
            "http://[0:0:0:0:0:ffff:0.0.0.1]:9/dist",
        ] {
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("PATH", &inst_path)
                .env("VIBE_ROUTER_VERSION", "1.0.0")
                .env("VIBE_ROUTER_BASE_URL", base)
                .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                .output()
                .unwrap();
            assert!(!out.status.success(), "stub download fails: {base}");
            let args = std::fs::read_to_string(instbin.join("curl_args.txt")).unwrap_or_default();
            assert!(
                args.lines().any(|line| line == "--noproxy"),
                "{base} bypasses proxy: {args}"
            );
        }
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("$Bytes[12] -eq 127"),
            "ps1 parsed mapped loopback bypass (static parity, wave 125 form)"
        );
        // (4) demo.sh asserts the content it prints.
        let demo = read("examples/demo/demo.sh");
        assert!(
            demo.contains("assert_content"),
            "demo asserts completion content, not only headers"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave123_terminal_verdict_beside_payload() {
        // Wave 123 batch C: (1) proof.sh scored 9/9
        // against a stub answering a terminal/error
        // state beside a plausible payload on every
        // surface: health ok beside an error envelope,
        // completion content_filter, Responses
        // incomplete/content_filter, Messages
        // stop_reason refusal, a stream `event: error`
        // frame carrying content then [DONE], and a
        // usage row matching the request-id but
        // stating status 500 / error_code. (2) demo.sh
        // completed all 12 beats the same way (error
        // finish beside content/headers, stream error
        // frame beside the exact text, refusal beside
        // text, embeddings error envelope with
        // cost_micros false passing the priced-zero
        // assert as Python False == 0, and an error
        // dashboard title passing the substring grep).
        // (3) docker-healthcheck.sh judged status only,
        // so any 200 on the port was healthy.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let dir = temp_dir("first-touch-wave123");

        // (1) proof.sh against the error-state stub,
        // then the honest twin (over-tightening guard).
        let stub_for = |name: &str, honest: bool| -> std::path::PathBuf {
            let bin = dir.join(name);
            std::fs::create_dir_all(&bin).unwrap();
            let health = if honest {
                r#"{"status":"ok"}"#
            } else {
                r#"{"status":"ok","error":{"code":"broken"}}"#
            };
            let usage = if honest {
                r#"{"rows":[{"request_id":"req-1","status":200,"error_code":null}]}"#
            } else {
                r#"{"rows":[{"request_id":"req-1","status":500,"error_code":"upstream_dead"}]}"#
            };
            let finish = if honest { "stop" } else { "content_filter" };
            let event = if honest { "" } else { "event: error\\n" };
            let responses = if honest {
                r#"{"status":"completed","incomplete_details":null,"output_text":"OK"}"#
            } else {
                r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output_text":"OK"}"#
            };
            let stop = if honest { "end_turn" } else { "refusal" };
            let script = format!(
                r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
case "$url" in
  */health/live|*/health/ready) out='{health}' ;;
  */v1/assignment) out='{{"roles":{{"boss":{{"model":"m","status":"ready","readiness":{{"basis":"observed_success"}}}},"code":{{"model":"m","status":"ready","readiness":{{"basis":"observed_success"}}}},"debug":{{"model":"m","status":"ready","readiness":{{"basis":"observed_success"}}}},"chat":{{"model":"m","status":"ready","readiness":{{"basis":"observed_success"}}}}}}}}' ;;
  */v1/models) out='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}' ;;
  */api/usage/recent*) out='{usage}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf '{event}data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"{finish}"}}]}}\n\ndata: [DONE]\n\n' > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"{finish}"}}]}}' ;;
    esac
    ;;
  */v1/responses) out='{responses}' ;;
  */v1/messages) out='{{"type":"message","role":"assistant","stop_reason":"{stop}","content":[{{"type":"text","text":"OK"}}]}}' ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
            );
            let curl_stub = bin.join("curl");
            std::fs::write(&curl_stub, script).unwrap();
            std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };
        let run_proof = |bin: &std::path::Path| -> (bool, String) {
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env("PATH", &path_env)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof(&stub_for("errbin", false));
        assert!(!ok, "terminal-verdict proof must fail: {text}");
        for step in [
            "FAIL health/live",
            "FAIL health/ready",
            "FAIL completion",
            "FAIL responses",
            "FAIL messages",
            "FAIL stream",
            "FAIL usage row",
        ] {
            assert!(text.contains(step), "want {step}: {text}");
        }
        assert!(
            text.contains("PASS assignment") && text.contains("PASS catalog"),
            "honest steps still pass: {text}"
        );
        let (ok, text) = run_proof(&stub_for("okbin", true));
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );

        // (3) Healthcheck body verdict: an error body
        // beside a 200 is unhealthy, the exact ready
        // body is healthy, args still recorded.
        let hcbin = dir.join("hcbin");
        std::fs::create_dir_all(&hcbin).unwrap();
        let hc_curl = hcbin.join("curl");
        std::fs::write(
            &hc_curl,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '%s' \"$STUB_BODY\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&hc_curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmdline = dir.join("cmdline");
        let mut raw = Vec::new();
        for arg in ["vibe-router", "serve"] {
            raw.extend_from_slice(arg.as_bytes());
            raw.push(0);
        }
        std::fs::write(&cmdline, raw).unwrap();
        let config = dir.join("vibe-router.toml");
        std::fs::write(&config, "[server]\nhost = \"127.0.0.1\"\nport = 9090\n").unwrap();
        let hc_path = format!(
            "{}:{}",
            hcbin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run_healthcheck = |body: &str| -> (bool, String) {
            let out = std::process::Command::new("sh")
                .arg(root.join("docker-healthcheck.sh"))
                .env("PATH", &hc_path)
                .env("STUB_BODY", body)
                .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", &config)
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_healthcheck(r#"{"status":"ok","error":{"code":"broken"}}"#);
        assert!(!ok, "error body beside ok must be unhealthy: {text}");
        assert!(
            text.contains("without the ready body"),
            "refusal named: {text}"
        );
        let (ok, text) = run_healthcheck("<title>Error</title>Vibe Router is broken");
        assert!(!ok, "error page 200 must be unhealthy: {text}");
        let (ok, text) = run_healthcheck(r#"{"status":"ok"}"#);
        assert!(
            ok && text.contains("http://127.0.0.1:9090/health/ready"),
            "ready body healthy, bind followed: {text}"
        );

        // (2) demo.sh guards (static: the demo needs a
        // serving binary; each needle is one beat's
        // terminal-verdict check).
        let demo = read("examples/demo/demo.sh");
        for needle in [
            "content_filter",
            "resp.get(\"stop_reason\")",
            "type(resp[\"usage\"][\"cost_micros\"]) is int",
            "<title>Vibe Router</title>",
            // Wave 126 batch C: demo.sh judges SSE
            // events, so the event-error guard is the
            // accumulated event type, not a line prefix.
            "event_type.strip().lower() != \"error\"",
        ] {
            assert!(demo.contains(needle), "demo wave123 guard: {needle}");
        }
        assert!(
            demo.matches("not resp.get(\"error\")").count() >= 4,
            "demo refuses error envelopes on its surfaces"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn banner_title_centers_over_the_final_box_width() {
        // Wave 119 batch C: serve pre-padded the title
        // to 58 cells and then measured the box width
        // including that placeholder, centring over 58
        // while the rendered box was 49 wide — the
        // title sat five cells right of centre, unlike
        // the README example the wave-92 test renders
        // by hand. Centre over the real lines.
        let title = "VIBE ROUTER v0.1.0";
        let mut lines: Vec<String> = [
            title,
            "Endpoint:  http://127.0.0.1:20128/v1",
            "Claude:    http://127.0.0.1:20128/v1/messages",
            "Dashboard: http://127.0.0.1:20128/",
            "Auth:      inference open (no API key required)",
            "           dashboard admin open (no key required)",
            "Profile:   workstation (RAM: 8192MB, Cores: 4)",
            "Providers: 2",
            "Storage:   vibe-router.db",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect();
        center_banner_title(&mut lines, title);
        assert_eq!(lines[0], format!("{}VIBE ROUTER v0.1.0", " ".repeat(15)));
        let rendered = render_banner(&lines);
        assert!(
            rendered.contains("│                VIBE ROUTER v0.1.0                 │"),
            "title centred in the box:\n{rendered}"
        );
    }

    #[test]
    fn version_triple_parses_plain_versions_only() {
        assert_eq!(parse_version_triple("1.0.0"), Some((1, 0, 0)));
        assert_eq!(parse_version_triple("v0.1.0"), Some((0, 1, 0)));
        assert!(parse_version_triple("1.0.0") > parse_version_triple("0.1.0"));
        assert_eq!(parse_version_triple("1.0"), None);
        assert_eq!(parse_version_triple("1.0.0-rc1"), None);
        assert_eq!(parse_version_triple("v1.0.0.1"), None);
        assert_eq!(parse_version_triple("latest"), None);
        assert_eq!(parse_version_triple(""), None);
    }

    #[test]
    fn validate_bind_lookup_is_bounded_like_serve_wave108() {
        // Wave 108 batch C (batch B lead): serve bounds
        // bind-host DNS at BIND_DNS_TIMEOUT, but
        // `config validate` resolved synchronously with
        // no bound, so a wedged resolver hung validate
        // forever. The bounded runner must give up at
        // the timeout, and a fast job still returns.
        let started = std::time::Instant::now();
        let slow: Option<Vec<std::net::SocketAddr>> =
            run_bounded(std::time::Duration::from_millis(50), move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                Vec::new()
            });
        assert!(slow.is_none(), "wedged lookup must time out");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "gave up promptly: {:?}",
            started.elapsed()
        );
        assert_eq!(
            run_bounded(std::time::Duration::from_secs(5), || 42),
            Some(42)
        );
        // The `.invalid` refusal names the remedy in one
        // clean sentence (no collapsed-continuation gap).
        let cfg = AppConfig::parse_str("[server]\nhost = \"x.invalid\"\n").unwrap();
        let err = validate_serve_startable(&cfg, |_| None).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("reserved TLD that never resolves"), "{text}");
    }

    #[test]
    fn invalid_rust_log_warns_instead_of_silent_fallback_wave108() {
        // Wave 108 batch C: `RUST_LOG=!!!garbage!!!`
        // serve fell back to the info default silently.
        let (_, warning) = parse_log_filter(Some("!!!garbage!!!"));
        let warning = warning.expect("invalid RUST_LOG must warn");
        assert!(warning.contains("RUST_LOG"), "{warning}");
        assert!(!warning.contains("garbage"), "value not echoed: {warning}");
        assert!(parse_log_filter(Some("debug")).1.is_none());
        assert!(parse_log_filter(Some("vibe_router_server=trace"))
            .1
            .is_none());
        assert!(parse_log_filter(None).1.is_none());
    }

    #[test]
    fn proof_sh_refuses_garbage_base_url_wave108() {
        // Wave 108 batch C: a garbage VIBE_ROUTER_URL
        // (no scheme, wrong scheme, bad port, embedded
        // space) reached curl verbatim and every step
        // failed status=000 with no setup error naming
        // the defect, unlike the query/fragment refusal.
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            for base in [
                "garbage",
                "127.0.0.1:20128",
                "//127.0.0.1:20128",
                "ftp://127.0.0.1:9",
                "http://",
                "http://127.0.0.1:abc",
                "http://127.0.0.1:99999",
                "http://127.0.0.1:20128/a b",
            ] {
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .env("VIBE_ROUTER_URL", base)
                    .env("PROOF_TIMEOUT", "2")
                    .env_remove("VIBE_ROUTER_API_KEY")
                    .env_remove("VIBE_ROUTER_ADMIN_KEY")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                assert!(!out.status.success(), "proof.sh {base} must refuse");
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(
                    text.contains("FAIL setup: VIBE_ROUTER_URL"),
                    "{base}: named setup error: {text}"
                );
                assert!(
                    !text.contains("== Vibe Router proof:"),
                    "{base}: refused before the first request: {text}"
                );
            }
        }
    }

    #[test]
    fn first_touch_wave108_healthcheck_comment_and_install_dir() {
        // Wave 108 batch C: (1) a TOML comment glued to
        // the port (`port=20198#x`, valid TOML the binary
        // accepts) made the Docker healthcheck read the
        // port as `20198#x` and report unhealthy forever.
        // (2) install.sh with VIBE_ROUTER_INSTALL_DIR
        // naming an existing file downloaded first, then
        // died with a raw mkdir error and a misleading
        // "(permission?)" guess.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave108");
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let curl_stub = bin.join("curl");
            std::fs::write(
                &curl_stub,
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '{\"status\":\"ok\"}'\n",
            )
            .unwrap();
            std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let cmdline = dir.join("cmdline");
            let mut raw = Vec::new();
            for arg in ["vibe-router", "serve"] {
                raw.extend_from_slice(arg.as_bytes());
                raw.push(0);
            }
            std::fs::write(&cmdline, raw).unwrap();
            let config = dir.join("vibe-router.toml");
            for body in [
                "[server]\nhost=\"127.0.0.1\"\nport=9090#x\n",
                "server.port=9090#x\nserver.host=\"127.0.0.1\"\n",
                "[server]\nhost=\"127.0.0.1\"#x\nport=9090\n",
            ] {
                std::fs::write(&config, body).unwrap();
                let out = std::process::Command::new("sh")
                    .arg(root.join("docker-healthcheck.sh"))
                    .env("PATH", &path_env)
                    .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                    .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", &config)
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(
                    out.status.success() && text.contains("http://127.0.0.1:9090/health/ready"),
                    "{body:?}: {text}"
                );
            }
            // Install dir naming an existing file refuses
            // by name before any download.
            let afile = dir.join("afile");
            std::fs::write(&afile, "x").unwrap();
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("VIBE_ROUTER_VERSION", "1.0.0")
                .env("VIBE_ROUTER_BASE_URL", "file:///nonexistent-mirror")
                .env("VIBE_ROUTER_INSTALL_DIR", &afile)
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "install dir file refused: {text}");
            assert!(
                text.contains("is not a directory") && text.contains("VIBE_ROUTER_INSTALL_DIR"),
                "named refusal: {text}"
            );
            assert!(
                !text.contains("Downloading"),
                "refused before any download: {text}"
            );
            // install.ps1 parity (static: no PowerShell
            // here): the same refusal before download.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("exists and is not a directory"),
                "install.ps1 install-dir refusal: {install_ps1}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave109_healthcheck_toml_spellings() {
        // Wave 109 batch C: valid TOML spellings the
        // binary accepts made the Docker healthcheck
        // probe the wrong port (or refuse the port as
        // not-a-number) and report unhealthy forever:
        // CRLF line endings (a Windows-edited config
        // mounted into the container), a UTF-8 BOM,
        // quoted keys / quoted [server] table, dotted
        // keys with spaces, an inline server table, and
        // TOML integer spellings (+9090, 0x2382, 0o21602,
        // 0b10001110000010 are all port 9090).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave109-healthcheck");
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let curl_stub = bin.join("curl");
            std::fs::write(
                &curl_stub,
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '{\"status\":\"ok\"}'\n",
            )
            .unwrap();
            std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let cmdline = dir.join("cmdline");
            let mut raw = Vec::new();
            for arg in ["vibe-router", "serve"] {
                raw.extend_from_slice(arg.as_bytes());
                raw.push(0);
            }
            std::fs::write(&cmdline, raw).unwrap();
            let config = dir.join("vibe-router.toml");
            for body in [
                "[server]\r\nhost = \"127.0.0.1\"\r\nport = 9090\r\n",
                "\u{feff}[server]\nhost = \"127.0.0.1\"\nport = 9090\n",
                "[server]\n\"host\" = \"127.0.0.1\"\n\"port\" = 9090\n",
                "[server]\n'host' = '127.0.0.1'\n'port' = 9090\n",
                "[\"server\"]\nhost = \"127.0.0.1\"\nport = 9090\n",
                "server . host = \"127.0.0.1\"\nserver . port = 9090\n",
                "\"server\" . \"port\" = 9090\n\"server\" . \"host\" = \"127.0.0.1\"\n",
                "server = { host = \"127.0.0.1\", port = 9090 }\n",
                "server = { \"port\" = 9090, 'host' = '127.0.0.1' }\n",
                "[server]\nhost = \"127.0.0.1\"\nport = +9090\n",
                "[server]\nhost = \"127.0.0.1\"\nport = 0x2382\n",
                "[server]\nhost = \"127.0.0.1\"\nport = 0o21602\n",
                "[server]\nhost = \"127.0.0.1\"\nport = 0b10001110000010\n",
                "[server]\nhost = \"127.0.0.1\"\nport = 9_090\n",
            ] {
                // Every spelling is one the binary itself
                // accepts, so the probe must follow it.
                AppConfig::parse_str(body)
                    .unwrap_or_else(|e| panic!("binary accepts {body:?}: {e}"));
                std::fs::write(&config, body).unwrap();
                let out = std::process::Command::new("sh")
                    .arg(root.join("docker-healthcheck.sh"))
                    .env("PATH", &path_env)
                    .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                    .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", &config)
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(
                    out.status.success() && text.contains("http://127.0.0.1:9090/health/ready"),
                    "{body:?}: {text}"
                );
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave109_installer_redaction_and_script_args() {
        // Wave 109 batch C: (1) a mirror base URL with
        // userinfo credentials was printed verbatim in
        // the installers' download-failure message,
        // where logs keep it (proof.sh already redacts
        // its display base). (2) proof.sh refused a
        // valid uppercase-scheme base URL as garbage,
        // and an explicitly empty model argument was
        // silently replaced with the default model.
        // (3) demo.sh silently ignored an explicitly
        // empty binary path and ran the whole demo on
        // the default binary.
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave109-scripts");
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("VIBE_ROUTER_VERSION", "1.0.0")
                .env(
                    "VIBE_ROUTER_BASE_URL",
                    "https://user:SECRETTOKEN@127.0.0.1:9/x",
                )
                .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "download fails: {text}");
            assert!(text.contains("download failed"), "named failure: {text}");
            assert!(
                !text.contains("SECRETTOKEN") && !text.contains("user:"),
                "userinfo never printed: {text}"
            );
            // install.ps1 parity (static: no PowerShell
            // here): the failure message uses a redacted
            // display form, never the raw base URL.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                !install_ps1.contains("download failed from $BaseUrl"),
                "install.ps1 must not print the raw base URL"
            );
            assert!(
                install_ps1.contains("DisplayBaseUrl"),
                "install.ps1 redacted display base: {install_ps1}"
            );
            // proof.sh: an uppercase scheme is a valid
            // URL curl accepts; it must reach the proof
            // (and fail on the dead port), not refuse as
            // a garbage setup.
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", "HTTP://127.0.0.1:9")
                .env("PROOF_TIMEOUT", "2")
                .env_remove("VIBE_ROUTER_API_KEY")
                .env_remove("VIBE_ROUTER_ADMIN_KEY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !text.contains("FAIL setup: VIBE_ROUTER_URL"),
                "uppercase scheme accepted: {text}"
            );
            assert!(text.contains("== Vibe Router proof:"), "proof ran: {text}");
            // proof.sh: an explicitly empty model refuses
            // by name before any request instead of
            // silently proving the default model.
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("")
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:9")
                .env("PROOF_TIMEOUT", "2")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "empty model refused: {text}");
            assert!(
                text.contains("FAIL setup:") && text.contains("model"),
                "named refusal: {text}"
            );
            assert!(
                !text.contains("== Vibe Router proof:"),
                "refused before any request: {text}"
            );
            // demo.sh: an explicitly empty binary path
            // refuses by name instead of silently running
            // the demo on the default binary.
            let out = std::process::Command::new("bash")
                .arg(root.join("examples/demo/demo.sh"))
                .arg("")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "empty binary path refused: {text}");
            assert!(text.contains("empty"), "named refusal: {text}");
            assert!(
                !text.contains("== 1. Validate"),
                "refused before starting anything: {text}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave110_endpoint_prefix_v1_stripped_once() {
        // Wave 110 batch C: an explicit --endpoint whose
        // reverse-proxy path prefix itself ends in /v1
        // (`https://example.com/router/v1/v1`, the banner
        // spelling under a /router/v1 prefix) lost the
        // prefix segment: resolve_endpoint stripped one
        // /v1, validate_endpoint_root stripped another,
        // and the env renderer stripped a third, so
        // snippets and live/admin commands pointed at
        // the wrong root while the help promised "a path
        // prefix is kept; a trailing /v1 is stripped"
        // (one). Exactly one trailing /v1 may strip.
        let cfg = AppConfig::minimal();
        let resolved = resolve_endpoint(Some("https://example.com/router/v1/v1".into()), &cfg);
        let (root, _) = check_admin_endpoint(&resolved, &cfg, false, true).unwrap();
        assert_eq!(
            root, "https://example.com/router/v1",
            "admin root keeps the /v1-ending prefix"
        );
        let (out, _) =
            render_env_tool(ConnectTool::OpenAi, &cfg, &resolved, true, |_| None).unwrap();
        assert!(
            out.contains("OPENAI_BASE_URL=\"https://example.com/router/v1/v1\""),
            "env snippet keeps the prefix: {out}"
        );
        // The plain spellings still normalize to the
        // same root as before.
        for endpoint in [
            "https://example.com/router",
            "https://example.com/router/",
            "https://example.com/router/v1",
            "https://example.com/router/v1/",
        ] {
            let resolved = resolve_endpoint(Some(endpoint.into()), &cfg);
            let (root, _) = check_admin_endpoint(&resolved, &cfg, false, true).unwrap();
            assert_eq!(root, "https://example.com/router", "{endpoint}");
        }
    }

    #[test]
    fn first_touch_wave110_proof_model_and_install_dir() {
        // Wave 110 batch C: (1) proof.sh refused an
        // empty model argument (wave 109) but a
        // whitespace-only or newline-carrying model
        // (argument or PROOF_MODEL) ran real requests
        // against a model nobody named and injected
        // fake PASS lines into the proof log.
        // (2) install.sh with VIBE_ROUTER_INSTALL_DIR
        // '~/bin' created a literal ./~/bin directory
        // and printed a quoted '~/bin/vibe-router' Next
        // line that does not paste-run; a trailing
        // slash made the PATH note false; a relative
        // dir was called a "full path"; and a capital
        // V version prefix was refused while
        // install.ps1 accepts it.
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            for model in [" ", "x\nFAKE PASS", " demo "] {
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .arg(model)
                    .env("VIBE_ROUTER_URL", "http://127.0.0.1:9")
                    .env("PROOF_TIMEOUT", "2")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(!out.status.success(), "model {model:?} refused: {text}");
                assert!(
                    text.contains("FAIL setup:") && text.contains("model"),
                    "model {model:?} named refusal: {text}"
                );
                assert!(
                    !text.contains("== Vibe Router proof:"),
                    "model {model:?} refused before any request: {text}"
                );
            }
            // Local dist simulation: a fake binary that
            // reports the requested version.
            let dir = temp_dir("first-touch-wave110-install");
            let dist = dir.join("dist");
            let pkg = dist.join("vibe-router-0.1.0-x86_64-unknown-linux-gnu");
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("vibe-router"),
                "#!/bin/sh\necho \"vibe-router 0.1.0\"\n",
            )
            .unwrap();
            let archive = "vibe-router-0.1.0-x86_64-unknown-linux-gnu.tar.gz";
            let tar = std::process::Command::new("tar")
                .arg("-czf")
                .arg(dist.join(archive))
                .arg("-C")
                .arg(&dist)
                .arg("vibe-router-0.1.0-x86_64-unknown-linux-gnu")
                .output()
                .unwrap();
            assert!(tar.status.success(), "tar fixture: {tar:?}");
            let digest = std::process::Command::new("sha256sum")
                .arg(dist.join(archive))
                .output()
                .unwrap();
            let digest = String::from_utf8_lossy(&digest.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            std::fs::write(dist.join("checksums.txt"), format!("{digest}  {archive}\n")).unwrap();
            let base = format!("file://{}", dist.display());
            let run_install = |version: &str,
                               install_dir: &str,
                               home: &Path,
                               path: Option<String>|
             -> (bool, String) {
                let mut cmd = std::process::Command::new("sh");
                cmd.arg(root.join("install.sh"))
                    .env("VIBE_ROUTER_VERSION", version)
                    .env("VIBE_ROUTER_BASE_URL", &base)
                    .env("VIBE_ROUTER_INSTALL_DIR", install_dir)
                    .env("HOME", home)
                    .current_dir(&dir)
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY");
                if let Some(path) = path {
                    cmd.env("PATH", path);
                }
                let out = cmd.output().unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            // '~/bin' expands against HOME; no literal
            // '~' directory appears in the cwd.
            let home = dir.join("home");
            std::fs::create_dir_all(&home).unwrap();
            let (ok, text) = run_install("V0.1.0", "~/bin", &home, None);
            assert!(ok, "tilde install dir + capital V version: {text}");
            assert!(
                home.join("bin/vibe-router").is_file(),
                "installed under HOME: {text}"
            );
            assert!(!dir.join("~").exists(), "no literal ~ dir: {text}");
            assert!(
                text.contains(&format!("{}/bin/vibe-router", home.display())),
                "Next line names the real path: {text}"
            );
            // A trailing slash does not make the PATH
            // note false when the dir is on PATH.
            let inst = dir.join("inst");
            let path = format!(
                "{}:{}",
                inst.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let (ok, text) =
                run_install("0.1.0", &format!("{}/", inst.display()), &home, Some(path));
            assert!(ok, "trailing-slash install dir: {text}");
            assert!(
                text.contains("Next: vibe-router serve"),
                "dir on PATH recognised: {text}"
            );
            assert!(
                !text.contains("is not on your PATH"),
                "no false PATH note: {text}"
            );
            // A relative dir installs there but is
            // reported by its absolute path.
            let (ok, text) = run_install("0.1.0", "relative-bin", &home, None);
            assert!(ok, "relative install dir: {text}");
            assert!(
                text.contains(&format!("{}/relative-bin/vibe-router", dir.display())),
                "absolute path reported: {text}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave111_endpoint_port_zero_and_installer_honesty() {
        // Wave 111 batch C: (1) `--endpoint
        // http://127.0.0.1:0` was accepted everywhere
        // the shared endpoint validator runs: env
        // snippets printed a base URL nothing can ever
        // listen on, and live commands reported a bare
        // "connection refused" for it, while config
        // server.port = 0, serve --port 0, and proof.sh
        // all refuse port 0 by name. (2) install.sh
        // accepted a control-carrying install dir
        // (a newline injected fake lines into the
        // install log, the proof.sh model twin wave
        // 110 refused) and a control-carrying mirror
        // base URL (raw escape sequences reached curl's
        // error and the failure line); duplicate
        // checksums.txt entries for the archive failed
        // closed but as a "checksum mismatch" whose
        // expected and got digests were identical;
        // INSTALL_DIR=. reported "<cwd>/." and falsely
        // said it was not on PATH; and version "v"
        // was refused as version ''.
        let cfg = AppConfig::minimal();
        for endpoint in ["http://127.0.0.1:0", "https://example.com:0/router"] {
            let resolved = resolve_endpoint(Some(endpoint.into()), &cfg);
            let err = check_admin_endpoint(&resolved, &cfg, false, true).unwrap_err();
            assert!(
                err.to_string().contains("port 0"),
                "{endpoint} refused by name: {err}"
            );
            assert!(
                render_env_tool(ConnectTool::OpenAi, &cfg, &resolved, true, |_| None).is_err(),
                "{endpoint} snippet refused"
            );
        }
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave111-install");
            let dist = dir.join("dist");
            let pkg = dist.join("vibe-router-0.1.0-x86_64-unknown-linux-gnu");
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("vibe-router"),
                "#!/bin/sh\necho \"vibe-router 0.1.0\"\n",
            )
            .unwrap();
            let archive = "vibe-router-0.1.0-x86_64-unknown-linux-gnu.tar.gz";
            let tar = std::process::Command::new("tar")
                .arg("-czf")
                .arg(dist.join(archive))
                .arg("-C")
                .arg(&dist)
                .arg("vibe-router-0.1.0-x86_64-unknown-linux-gnu")
                .output()
                .unwrap();
            assert!(tar.status.success(), "tar fixture: {tar:?}");
            let digest = std::process::Command::new("sha256sum")
                .arg(dist.join(archive))
                .output()
                .unwrap();
            let digest = String::from_utf8_lossy(&digest.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            let checksums = format!("{digest}  {archive}\n");
            std::fs::write(dist.join("checksums.txt"), &checksums).unwrap();
            let base = format!("file://{}", dist.display());
            let run_install = |version: &str,
                               base_url: &str,
                               install_dir: &str,
                               path: Option<String>|
             -> (bool, String) {
                let mut cmd = std::process::Command::new("sh");
                cmd.arg(root.join("install.sh"))
                    .env("VIBE_ROUTER_VERSION", version)
                    .env("VIBE_ROUTER_BASE_URL", base_url)
                    .env("VIBE_ROUTER_INSTALL_DIR", install_dir)
                    .env("HOME", &dir)
                    .current_dir(&dir)
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY");
                if let Some(path) = path {
                    cmd.env("PATH", path);
                }
                let out = cmd.output().unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            // Control-carrying install dir: refused by
            // name before any download, nothing created.
            let (ok, text) = run_install("0.1.0", &base, "inst\nFAKE PASS", None);
            assert!(!ok, "control install dir refused: {text}");
            assert!(
                text.contains("control characters") && !text.contains("Downloading"),
                "named pre-download refusal: {text}"
            );
            // Control-carrying mirror base: refused by
            // name before any download.
            let (ok, text) = run_install(
                "0.1.0",
                &format!("{base}\u{1b}[31m"),
                &dir.join("inst").display().to_string(),
                None,
            );
            assert!(!ok, "control base URL refused: {text}");
            assert!(
                text.contains("control") && !text.contains("Downloading"),
                "named pre-download refusal: {text}"
            );
            // Duplicate checksum entries: fail closed
            // by name, not a self-contradicting mismatch.
            std::fs::write(
                dist.join("checksums.txt"),
                format!("{checksums}{checksums}"),
            )
            .unwrap();
            let (ok, text) = run_install(
                "0.1.0",
                &base,
                &dir.join("inst").display().to_string(),
                None,
            );
            assert!(!ok, "duplicate checksums refused: {text}");
            assert!(
                text.contains("duplicate") && !text.contains("checksum mismatch"),
                "duplicate named: {text}"
            );
            std::fs::write(dist.join("checksums.txt"), &checksums).unwrap();
            // INSTALL_DIR=. is the cwd: reported as the
            // cwd, and recognised when it is on PATH.
            let path = format!(
                "{}:{}",
                dir.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let (ok, text) = run_install("0.1.0", &base, ".", Some(path));
            assert!(ok, "dot install dir: {text}");
            assert!(
                text.contains("Next: vibe-router serve") && !text.contains("is not on your PATH"),
                "cwd on PATH recognised: {text}"
            );
            // A bare "v" version is refused under its
            // own spelling, not as ''.
            let (ok, text) = run_install("v", &base, &dir.join("inst").display().to_string(), None);
            assert!(!ok, "bare v version refused: {text}");
            assert!(text.contains("'v'"), "original spelling named: {text}");
            // install.ps1 parity (static: no PowerShell
            // here): duplicate checksums and control
            // characters refuse by name there too.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("duplicate checksum"),
                "install.ps1 duplicate checksums: {install_ps1}"
            );
            assert!(
                install_ps1.contains("control characters"),
                "install.ps1 control refusal: {install_ps1}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave112_healthcheck_escapes_and_script_refusals() {
        // Wave 112 batch C: (1) TOML basic-string escapes
        // and multiline strings are spellings the binary
        // accepts (`host = "local\u0068ost"`, an escaped
        // `"ho\u0073t"` key or `["serv\u0065r"]` table,
        // `host = """127.0.0.1"""`), but the Docker
        // healthcheck read them literally: it refused the
        // escaped host as not-a-hostname (or probed the
        // default bind) and reported a healthy gateway
        // unhealthy forever. (2) Script refusals echoed
        // operator values raw, so a newline/ESC in an
        // unknown option, a demo env override, a binary
        // path, or an installer version injected fake
        // lines / escape sequences into the log (the
        // proof.sh model and install-dir twins waves
        // 110/111 refused). (3) The Docker entrypoint
        // recognised the default config only under
        // absolute spellings: `serve --config
        // vibe-router.toml` from the image WORKDIR
        // (/data) names the same file but planted
        // nothing and serve died on the missing explicit
        // config, while a trailing-slash spelling the
        // binary cannot open planted the open default.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave112");
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let curl_stub = bin.join("curl");
            std::fs::write(
                &curl_stub,
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '{\"status\":\"ok\"}'\n",
            )
            .unwrap();
            std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let cmdline = dir.join("cmdline");
            let mut raw = Vec::new();
            for arg in ["vibe-router", "serve"] {
                raw.extend_from_slice(arg.as_bytes());
                raw.push(0);
            }
            std::fs::write(&cmdline, raw).unwrap();
            let config = dir.join("vibe-router.toml");
            let run_healthcheck = |body: &str| -> (bool, String) {
                std::fs::write(&config, body).unwrap();
                let out = std::process::Command::new("sh")
                    .arg(root.join("docker-healthcheck.sh"))
                    .env("PATH", &path_env)
                    .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                    .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", &config)
                    .output()
                    .unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            for body in [
                "[server]\nhost = \"127.0.0.\\u0031\"\nport = 9090\n",
                "[server]\n\"ho\\u0073t\" = \"127.0.0.1\"\n\"po\\u0072t\" = 9090\n",
                "[\"serv\\u0065r\"]\nhost = \"127.0.0.1\"\nport = 9090\n",
                "server = { host = \"127.0.0.\\u0031\", port = 9090 }\n",
                "[server]\nhost = \"\"\"127.0.0.1\"\"\"\nport = 9090\n",
                "[server]\nhost = '''127.0.0.1'''\nport = 9090\n",
                "[server]\nhost = \"\"\"\n127.0.0.1\"\"\"\nport = 9090\n",
                "[server]\nhost = '''\n127.0.0.1'''\nport = 9090\n",
            ] {
                AppConfig::parse_str(body)
                    .unwrap_or_else(|e| panic!("binary accepts {body:?}: {e}"));
                let (ok, text) = run_healthcheck(body);
                assert!(
                    ok && text.contains("http://127.0.0.1:9090/health/ready"),
                    "{body:?}: {text}"
                );
            }
            // A host that decodes to control characters is
            // refused without echoing them into the log.
            let (ok, text) =
                run_healthcheck("[server]\nhost = \"127.0.0.\\u001b[31m\"\nport = 9090\n");
            assert!(!ok, "control host refused: {text:?}");
            assert!(
                !text.contains('\u{1b}'),
                "escape sequence never echoed: {text:?}"
            );

            // Script refusals never echo a control-carrying
            // operator value.
            let run_script =
                |script: &str, args: &[&str], envs: &[(&str, &str)]| -> (bool, String) {
                    let mut cmd = std::process::Command::new("bash");
                    cmd.arg(root.join(script)).args(args);
                    for (key, value) in envs {
                        cmd.env(key, value);
                    }
                    for key in [
                        "http_proxy",
                        "https_proxy",
                        "HTTP_PROXY",
                        "HTTPS_PROXY",
                        "all_proxy",
                        "ALL_PROXY",
                    ] {
                        cmd.env_remove(key);
                    }
                    let out = cmd.output().unwrap();
                    (
                        out.status.success(),
                        format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        ),
                    )
                };
            let (ok, text) = run_script("scripts/proof.sh", &["--x\nPASS fake"], &[]);
            assert!(
                !ok && !text.contains("\nPASS fake"),
                "proof option: {text:?}"
            );
            let (ok, text) = run_script(
                "scripts/proof.sh",
                &[],
                &[("PROOF_TIMEOUT", "1\nPASS fake")],
            );
            assert!(
                !ok && !text.contains("\nPASS fake"),
                "proof timeout: {text:?}"
            );
            let (ok, text) = run_script("examples/demo/demo.sh", &["--x\nFAKE"], &[]);
            assert!(!ok && !text.contains("\nFAKE"), "demo option: {text:?}");
            let (ok, text) = run_script(
                "examples/demo/demo.sh",
                &[],
                &[("DEMO_KEEP_RUNNING", "x\nFAKE")],
            );
            assert!(
                !ok && !text.contains("\nFAKE"),
                "demo keep-running: {text:?}"
            );
            let (ok, text) = run_script(
                "examples/demo/demo.sh",
                &[],
                &[("VIBE_DEMO_PORT", "x\nFAKE")],
            );
            assert!(!ok && !text.contains("\nFAKE"), "demo port: {text:?}");
            let (ok, text) = run_script("examples/demo/demo.sh", &["/nope\nFAKE"], &[]);
            assert!(
                !ok && !text.contains("\nFAKE"),
                "demo binary path: {text:?}"
            );
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("VIBE_ROUTER_VERSION", "1.0\nFAKE")
                .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !out.status.success() && !text.contains("\nFAKE"),
                "install version: {text:?}"
            );
            // install.ps1 parity (static: no PowerShell
            // here): the version/architecture/staged-version
            // echoes are control-guarded there too.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("control-carrying value"),
                "install.ps1 control-guarded echoes: {install_ps1}"
            );

            // Entrypoint: a relative spelling naming the
            // default file from the working directory
            // plants it; a trailing-slash spelling the
            // binary cannot open plants nothing.
            let stub = bin.join("vibe-router");
            std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let script = std::fs::read_to_string(root.join("docker-entrypoint.sh")).unwrap();
            let run_entry = |name: &str, argv: &[&str]| -> bool {
                let case = dir.join(name);
                std::fs::create_dir_all(&case).unwrap();
                let cfg = case.join("vibe-router.toml");
                let local = script.replace("/data/vibe-router.toml", &cfg.display().to_string());
                let entry = case.join("entrypoint.sh");
                std::fs::write(&entry, local).unwrap();
                let argv: Vec<String> = argv
                    .iter()
                    .map(|a| a.replace("CONFIG", &cfg.display().to_string()))
                    .collect();
                let status = std::process::Command::new("sh")
                    .arg(&entry)
                    .args(&argv)
                    .env("PATH", &path_env)
                    .current_dir(&case)
                    .status()
                    .unwrap();
                assert!(status.success(), "{name}: entrypoint failed");
                cfg.exists()
            };
            assert!(
                run_entry(
                    "relative-config",
                    &["serve", "--config", "vibe-router.toml"]
                ),
                "relative default config creates"
            );
            assert!(
                run_entry(
                    "dot-relative-config",
                    &["serve", "-c", "./vibe-router.toml"]
                ),
                "./ relative default config creates"
            );
            assert!(
                !run_entry("slash-config", &["serve", "--config", "CONFIG/"]),
                "trailing-slash config must not create"
            );
            assert!(
                !run_entry("dot-slash-config", &["serve", "--config", "CONFIG/."]),
                "trailing /. config must not create"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave113_plus_port_proof_userinfo_and_mcp_bom() {
        // Wave 113 batch C: (1) `--port +20128` is a
        // spelling the binary serves (clap u16 accepts one
        // leading `+`, like the leading-zero form), but
        // the Docker entrypoint's valid_port refused it,
        // so a fresh volume planted no default config and
        // serve died on the missing explicit config, and
        // the healthcheck exited 1 on the same command
        // line, reporting a healthy gateway unhealthy
        // forever. (2) proof.sh accepted userinfo in
        // VIBE_ROUTER_URL: curl turned it into a Basic
        // header the router refuses with a cryptic 400 at
        // the assignment step, and the credential rode
        // curl's argv. It now refuses by name at setup,
        // value never printed. (3) An MCP client's first
        // line carrying a UTF-8 BOM got a parse error for
        // a well-formed ping.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave113");
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            for (name, body) in [
                (
                    "curl",
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '{\"status\":\"ok\"}'\n",
                ),
                ("vibe-router", "#!/bin/sh\nexit 0\n"),
            ] {
                let stub = bin.join(name);
                std::fs::write(&stub, body).unwrap();
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );

            // Entrypoint: +port plants the default (every
            // flag spelling); ++, +0, and +65536 plant
            // nothing, exactly as clap refuses them.
            let script = std::fs::read_to_string(root.join("docker-entrypoint.sh")).unwrap();
            let run_entry = |name: &str, argv: &[&str]| -> bool {
                let case = dir.join(name);
                std::fs::create_dir_all(&case).unwrap();
                let cfg = case.join("vibe-router.toml");
                let local = script.replace("/data/vibe-router.toml", &cfg.display().to_string());
                let entry = case.join("entrypoint.sh");
                std::fs::write(&entry, local).unwrap();
                let argv: Vec<String> = argv
                    .iter()
                    .map(|a| a.replace("CONFIG", &cfg.display().to_string()))
                    .collect();
                let status = std::process::Command::new("sh")
                    .arg(&entry)
                    .args(&argv)
                    .env("PATH", &path_env)
                    .current_dir(&case)
                    .status()
                    .unwrap();
                assert!(status.success(), "{name}: entrypoint failed");
                cfg.exists()
            };
            for (name, argv) in [
                (
                    "plus-port",
                    &[
                        "serve", "--host", "0.0.0.0", "--port", "+20128", "--config", "CONFIG",
                    ][..],
                ),
                (
                    "plus-port-eq",
                    &["serve", "--port=+20128", "--config", "CONFIG"][..],
                ),
                (
                    "plus-port-short",
                    &["serve", "-p+20128", "--config", "CONFIG"][..],
                ),
            ] {
                assert!(run_entry(name, argv), "{name}: +port creates the default");
            }
            for (name, argv) in [
                (
                    "double-plus-port",
                    &["serve", "--port", "++20128", "--config", "CONFIG"][..],
                ),
                (
                    "plus-zero-port",
                    &["serve", "--port", "+0", "--config", "CONFIG"][..],
                ),
                (
                    "plus-big-port",
                    &["serve", "--port", "+65536", "--config", "CONFIG"][..],
                ),
                (
                    "bare-plus-port",
                    &["serve", "--port", "+", "--config", "CONFIG"][..],
                ),
            ] {
                assert!(
                    !run_entry(name, argv),
                    "{name}: refused port must not create"
                );
            }

            // Healthcheck: cli_port=+20128 probes that
            // port; a bare `+` or `++20128` still fails by
            // name instead of probing the default.
            let config = dir.join("hc.toml");
            std::fs::write(&config, "[server]\nhost = \"127.0.0.1\"\nport = 20128\n").unwrap();
            let run_healthcheck = |port: &str| -> (bool, String) {
                let cmdline = dir.join("cmdline");
                let mut raw = Vec::new();
                for arg in ["vibe-router", "serve", "--port", port] {
                    raw.extend_from_slice(arg.as_bytes());
                    raw.push(0);
                }
                std::fs::write(&cmdline, raw).unwrap();
                let out = std::process::Command::new("sh")
                    .arg(root.join("docker-healthcheck.sh"))
                    .env("PATH", &path_env)
                    .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                    .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", &config)
                    .output()
                    .unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            let (ok, text) = run_healthcheck("+20299");
            assert!(
                ok && text.contains("http://127.0.0.1:20299/health/ready"),
                "+port probes: {text}"
            );
            for port in ["+", "++20299", "+0", "+65536"] {
                let (ok, text) = run_healthcheck(port);
                assert!(!ok, "healthcheck port {port:?} refused: {text}");
            }

            // proof.sh: userinfo refuses at setup by name,
            // the credential never printed, no proof run.
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", "http://user:secretpw@127.0.0.1:9")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "proof userinfo refused: {text}");
            assert!(text.contains("userinfo"), "refusal names it: {text}");
            assert!(
                !text.contains("secretpw"),
                "credential never printed: {text}"
            );
            assert!(
                !text.contains("== Vibe Router proof"),
                "refused before the proof run: {text}"
            );

            std::fs::remove_dir_all(&dir).ok();
        }

        // MCP: a BOM-prefixed first line answers like the
        // bare line; a double BOM stays a parse error.
        let mut session = McpSession::new(mcp_cli());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(
            "\u{feff}{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".as_bytes(),
        );
        input.extend_from_slice(
            "\u{feff}\u{feff}{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n".as_bytes(),
        );
        let mut output: Vec<u8> = Vec::new();
        run_mcp_loop(&mut session, &rt, std::io::Cursor::new(input), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[0]["id"], 1, "BOM ping answered: {text}");
        assert_eq!(lines[1]["error"]["code"], -32700, "double BOM: {text}");
    }

    #[test]
    fn first_touch_wave114_installer_and_proof_base_authority() {
        // Wave 114 batch C: the installer mirror base
        // URL was judged only by scheme/query/whitespace
        // (wave 104), so a garbage authority
        // (`http://127.0.0.1:99999/dist`, `:abc`, `+8080`,
        // an empty host, an unbalanced `[::1`, a
        // `file://host` base curl rejects) reached curl
        // verbatim and the failure blamed unpublished
        // release assets instead of the pasted base.
        // proof.sh had the twin gap in the host itself
        // (`exa<mple`, `[::1]]`, `..` passed setup and
        // every step failed status=000). Both now refuse
        // a malformed authority by name before any
        // request/download, value never printed; valid
        // spellings (userinfo mirror, bracketed IPv6,
        // trailing-dot host, file://localhost) still
        // reach the download/proof stage.
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave114");
            std::fs::create_dir_all(&dir).unwrap();
            let run_install = |base_url: &str| -> (bool, String) {
                let out = std::process::Command::new("sh")
                    .arg(root.join("install.sh"))
                    .env("VIBE_ROUTER_VERSION", "1.0.0")
                    .env("VIBE_ROUTER_BASE_URL", base_url)
                    .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                    .env("HOME", &dir)
                    .current_dir(&dir)
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            for base in [
                "http://127.0.0.1:99999/dist",
                "http://127.0.0.1:abc/dist",
                "http://127.0.0.1:+8080/dist",
                "http://127.0.0.1:0/dist",
                "http://:8080/dist",
                "http://@/dist",
                "https://[::1/dist",
                "https://[::1]]:8080/dist",
                "http://exa<mple/dist",
                "http://../dist",
                "file://host/dist",
                "http://user:secretpw@127.0.0.1:99999/dist",
            ] {
                let (ok, text) = run_install(base);
                assert!(!ok, "{base} refused: {text}");
                assert!(
                    text.contains("VIBE_ROUTER_BASE_URL") && !text.contains("Downloading"),
                    "{base} named pre-download refusal: {text}"
                );
                assert!(
                    !text.contains("secretpw"),
                    "credential never printed: {text}"
                );
            }
            // Valid authorities still reach the download
            // stage (and fail there, nothing listening /
            // no such file): the refusal above must not
            // eat spellings curl accepts.
            for base in [
                "http://127.0.0.1:9/dist",
                "http://[::1]:9/dist",
                "http://user:secretpw@127.0.0.1:9/dist",
                "file://localhost/nonexistent-dist",
                "file:///nonexistent-dist",
            ] {
                let (ok, text) = run_install(base);
                assert!(!ok, "{base} download fails: {text}");
                assert!(
                    text.contains("Downloading"),
                    "{base} reaches download: {text}"
                );
            }
            // proof.sh host twin: malformed host refuses
            // at setup, before the proof header.
            for url in [
                "http://exa<mple:9",
                "http://[::1]]:9",
                "http://..:9",
                "http://.:9",
            ] {
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .env("VIBE_ROUTER_URL", url)
                    .env("PROOF_TIMEOUT", "1")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(!out.status.success(), "{url} refused: {text}");
                assert!(
                    text.contains("FAIL setup: VIBE_ROUTER_URL")
                        && !text.contains("== Vibe Router proof"),
                    "{url} named setup refusal: {text}"
                );
            }
            // install.ps1 parity (static: no PowerShell
            // here): the authority refusal exists there.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("malformed authority"),
                "install.ps1 authority refusal: {install_ps1}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave115_ipv6_grammar_and_prerelease_leading_zero() {
        // Wave 115 batch C (wave-114 residuals): the
        // bracket-IPv6 authority check was charset/
        // balance-level, so `[1:2:3]`, a nine-group
        // literal, a five-hex-digit group, a doubled
        // `::`, a lone leading/trailing colon, and a
        // garbage IPv4 tail all reached curl verbatim
        // and the failure blamed unpublished assets
        // (installer) or status=000 on every step
        // (proof.sh). The Docker entrypoint already
        // judges strict IPv6; install.sh/proof.sh now
        // share that grammar, install.ps1 judges via
        // IPAddress.TryParse. And a leading-zero
        // numeric prerelease identifier
        // (`1.0.0-alpha.01`, invalid semver no release
        // tag spells) reached the download the same
        // way; build metadata leading zeros stay valid.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave115");
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            // Stub curl: valid spellings must reach the
            // download stage (and fail there instantly,
            // no network), refused spellings must not.
            let stub = bin.join("curl");
            std::fs::write(&stub, "#!/bin/sh\nexit 22\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let run_install = |version: &str, base_url: &str| -> (bool, String) {
                let out = std::process::Command::new("sh")
                    .arg(root.join("install.sh"))
                    .env("PATH", &path_env)
                    .env("VIBE_ROUTER_VERSION", version)
                    .env("VIBE_ROUTER_BASE_URL", base_url)
                    .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                    .env("HOME", &dir)
                    .current_dir(&dir)
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            for base in [
                "http://[1:2:3]:9/dist",
                "http://[1:2:3:4:5:6:7:8:9]:9/dist",
                "http://[12345::]:9/dist",
                "http://[1::2::3]:9/dist",
                "http://[:1:2:3:4:5:6:7:8]:9/dist",
                "http://[1:2:3:4:5:6:7:8:]:9/dist",
                "http://[::ffff:999.1.1.1]:9/dist",
                "http://[::ffff:127.000.0.1]:9/dist",
                "http://[fe80::1%25eth0]:9/dist",
            ] {
                let (ok, text) = run_install("1.0.0", base);
                assert!(!ok, "{base} refused: {text}");
                assert!(
                    text.contains("malformed authority") && !text.contains("Downloading"),
                    "{base} named pre-download refusal: {text}"
                );
            }
            for base in [
                "http://[::]:9/dist",
                "http://[1::]:9/dist",
                "http://[::ffff:127.0.0.1]:9/dist",
                "http://[1:2:3:4:5:6:7:8]:9/dist",
                "http://[1:2:3:4:5:6:7::]:9/dist",
            ] {
                let (ok, text) = run_install("1.0.0", base);
                assert!(!ok, "{base} stub download fails: {text}");
                assert!(
                    text.contains("Downloading"),
                    "{base} reaches download: {text}"
                );
            }
            for version in ["1.0.0-alpha.01", "1.0.0-01", "1.0.0-alpha.00"] {
                let (ok, text) = run_install(version, "http://127.0.0.1:9/dist");
                assert!(!ok, "{version} refused: {text}");
                assert!(
                    text.contains("is not a release version") && !text.contains("Downloading"),
                    "{version} named pre-download refusal: {text}"
                );
            }
            for version in ["1.0.0-alpha.0", "1.0.0-0.3.7", "1.0.0+001"] {
                let (ok, text) = run_install(version, "http://127.0.0.1:9/dist");
                assert!(!ok, "{version} stub download fails: {text}");
                assert!(
                    text.contains("Downloading"),
                    "{version} reaches download: {text}"
                );
            }
            // proof.sh twin: malformed IPv6 refuses at
            // setup; a valid IPv4-tailed literal reaches
            // the proof header (steps fail, nothing
            // listening, bounded timeout).
            for url in [
                "http://[1:2:3]:9",
                "http://[12345::]:9",
                "http://[1::2::3]:9",
                "http://[::ffff:999.1.1.1]:9",
            ] {
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .env("VIBE_ROUTER_URL", url)
                    .env("PROOF_TIMEOUT", "1")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(!out.status.success(), "{url} refused: {text}");
                assert!(
                    text.contains("FAIL setup: VIBE_ROUTER_URL")
                        && !text.contains("== Vibe Router proof"),
                    "{url} named setup refusal: {text}"
                );
            }
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", "http://[::ffff:127.0.0.1]:9")
                .env("PROOF_TIMEOUT", "1")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                text.contains("== Vibe Router proof"),
                "valid IPv6 reaches proof run: {text}"
            );
            // install.ps1 parity (static: no PowerShell
            // here): strict IPv6 via TryParse restricted
            // to the v6 family, and the prerelease regex
            // refuses leading-zero numeric identifiers.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("InterNetworkV6"),
                "install.ps1 strict IPv6: {install_ps1}"
            );
            assert!(
                install_ps1.contains("(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"),
                "install.ps1 prerelease leading-zero refusal: {install_ps1}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave116_numeric_host_and_hyphen_semver() {
        // Wave 116 batch C (wave-115 residuals plus the
        // numeric-host twin): (1) a semver-valid
        // hyphen-ending prerelease/build identifier
        // (`1.0.0-alpha-`, `1.0.0--`, `1.0.0+-`) was
        // refused by install.sh's trailing-hyphen shape
        // while install.ps1's regex accepts it; an empty
        // prerelease (`1.0.0-`) stays refused. (2) an
        // all-numeric dotted host that is not a URL IPv4
        // spelling (`999.1.1.1`, `1.2.3.4.5`, `08.1.1.1`,
        // `256.1`, `1.2.65536`, `4294967296`) passed the
        // installer/proof host charset, reached curl
        // verbatim, and the failure blamed unpublished
        // assets (or status=000 on every proof step);
        // the binary's own --endpoint validation refuses
        // exactly these by name. URL-valid shorthand,
        // octal, and trailing-dot spellings (`127.1`,
        // `0377.0.0.1`, `255.16777215`, `1234`,
        // `1.2.3.4.`) still reach download/proof.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave116");
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let stub = bin.join("curl");
            std::fs::write(&stub, "#!/bin/sh\nexit 22\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let run_install = |version: &str, base_url: &str| -> (bool, String) {
                let out = std::process::Command::new("sh")
                    .arg(root.join("install.sh"))
                    .env("PATH", &path_env)
                    .env("VIBE_ROUTER_VERSION", version)
                    .env("VIBE_ROUTER_BASE_URL", base_url)
                    .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                    .env("HOME", &dir)
                    .current_dir(&dir)
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            for version in ["1.0.0-alpha-", "1.0.0--", "1.0.0+-", "1.0.0+alpha-"] {
                let (ok, text) = run_install(version, "http://127.0.0.1:9/dist");
                assert!(!ok, "{version} stub download fails: {text}");
                assert!(
                    text.contains("Downloading"),
                    "{version} reaches download: {text}"
                );
            }
            for version in ["1.0.0-", "1.0.0+", "1.0.0-+build"] {
                let (ok, text) = run_install(version, "http://127.0.0.1:9/dist");
                assert!(!ok, "{version} refused: {text}");
                assert!(
                    text.contains("is not a release version") && !text.contains("Downloading"),
                    "{version} named pre-download refusal: {text}"
                );
            }
            for host in [
                "999.1.1.1",
                "1.2.3.4.5",
                "08.1.1.1",
                "256.1",
                "1.2.65536",
                "4294967296",
                "999.1.1.1.",
            ] {
                let base = format!("http://{host}:9/dist");
                let (ok, text) = run_install("1.0.0", &base);
                assert!(!ok, "{base} refused: {text}");
                assert!(
                    text.contains("malformed authority") && !text.contains("Downloading"),
                    "{base} named pre-download refusal: {text}"
                );
            }
            for host in [
                "127.1",
                "0377.0.0.1",
                "255.16777215",
                "1234",
                "1.2.3.4.",
                "01.2.3.4",
            ] {
                let base = format!("http://{host}:9/dist");
                let (ok, text) = run_install("1.0.0", &base);
                assert!(!ok, "{base} stub download fails: {text}");
                assert!(
                    text.contains("Downloading"),
                    "{base} reaches download: {text}"
                );
            }
            // proof.sh twin: garbage numeric host refuses
            // at setup; a valid shorthand reaches the
            // proof header (steps fail, nothing listening
            // on port 9, bounded timeout).
            for url in [
                "http://999.1.1.1:9",
                "http://1.2.3.4.5:9",
                "http://08.1.1.1:9",
                "http://4294967296:9",
            ] {
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .env("VIBE_ROUTER_URL", url)
                    .env("PROOF_TIMEOUT", "1")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(!out.status.success(), "{url} refused: {text}");
                assert!(
                    text.contains("FAIL setup: VIBE_ROUTER_URL")
                        && !text.contains("== Vibe Router proof"),
                    "{url} named setup refusal: {text}"
                );
            }
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", "http://127.1:9")
                .env("PROOF_TIMEOUT", "1")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                text.contains("== Vibe Router proof"),
                "valid numeric shorthand reaches proof run: {text}"
            );
            // install.ps1 parity (static: no PowerShell
            // here): the numeric-host judgement exists
            // beside the hostname charset check.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("NumericHostOk"),
                "install.ps1 numeric-host judgement: {install_ps1}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave117_installer_destination_path_and_proof_echoes() {
        // Wave 117 batch C: (1) an install destination
        // that already exists as a directory
        // (<dir>/vibe-router/) made install.sh mv the
        // staged binary INTO it, print "Installed:",
        // leave the staging temp behind, and die with a
        // bare "Permission denied" (install.ps1
        // Copy-Item has the same into-directory shape).
        // (2) a PATH entry spelled with a trailing
        // slash or `/.` (<dir>/, <dir>/.) made the
        // PATH note falsely say the install dir is not
        // on PATH (wave 110 normalised the install dir
        // spelling, not the PATH entries). (3) a
        // mirror checksums.txt whose digest field is
        // not hex was echoed verbatim in the mismatch
        // message, escape sequences included (the
        // wave-112 mirror-controlled echo class).
        // (4) proof.sh printed server-derived error
        // codes and assignment model names raw, so a
        // newline in either injected fake PASS lines
        // into the proof log. (5) install.ps1 turned
        // a drive-root install dir spelled `C:\.`
        // into the drive-relative `C:`.
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave117");
            let dist = dir.join("dist");
            let pkg = dist.join("vibe-router-0.1.0-x86_64-unknown-linux-gnu");
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("vibe-router"),
                "#!/bin/sh\necho \"vibe-router 0.1.0\"\n",
            )
            .unwrap();
            let archive = "vibe-router-0.1.0-x86_64-unknown-linux-gnu.tar.gz";
            let tar = std::process::Command::new("tar")
                .arg("-czf")
                .arg(dist.join(archive))
                .arg("-C")
                .arg(&dist)
                .arg("vibe-router-0.1.0-x86_64-unknown-linux-gnu")
                .output()
                .unwrap();
            assert!(tar.status.success(), "tar fixture: {tar:?}");
            let digest = std::process::Command::new("sha256sum")
                .arg(dist.join(archive))
                .output()
                .unwrap();
            let digest = String::from_utf8_lossy(&digest.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            std::fs::write(dist.join("checksums.txt"), format!("{digest}  {archive}\n")).unwrap();
            let base = format!("file://{}", dist.display());
            let run_install = |install_dir: &Path, path: Option<String>| -> (bool, String) {
                let mut cmd = std::process::Command::new("sh");
                cmd.arg(root.join("install.sh"))
                    .env("VIBE_ROUTER_VERSION", "0.1.0")
                    .env("VIBE_ROUTER_BASE_URL", &base)
                    .env("VIBE_ROUTER_INSTALL_DIR", install_dir)
                    .env("HOME", &dir)
                    .current_dir(&dir)
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY");
                if let Some(path) = path {
                    cmd.env("PATH", path);
                }
                let out = cmd.output().unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            // (1) Destination exists as a directory:
            // refuse by name before any download.
            let inst_dest = dir.join("inst-dest");
            std::fs::create_dir_all(inst_dest.join("vibe-router")).unwrap();
            let (ok, text) = run_install(&inst_dest, None);
            assert!(!ok, "destination directory refused: {text}");
            assert!(
                text.contains("exists and is a directory")
                    && !text.contains("Downloading")
                    && !text.contains("Installed:"),
                "named pre-download refusal: {text}"
            );
            assert!(
                std::fs::read_dir(inst_dest.join("vibe-router"))
                    .unwrap()
                    .next()
                    .is_none(),
                "no staging temp left in the destination directory: {text}"
            );
            // (2) PATH entries with a trailing slash or
            // `/.` still name the install dir.
            let inst_path = dir.join("inst-path");
            for entry in [
                format!("{}/", inst_path.display()),
                format!("{}/.", inst_path.display()),
            ] {
                let path = format!("{entry}:{}", std::env::var("PATH").unwrap_or_default());
                let (ok, text) = run_install(&inst_path, Some(path));
                assert!(ok, "install with PATH entry {entry}: {text}");
                assert!(
                    text.contains("Next: vibe-router serve")
                        && !text.contains("is not on your PATH"),
                    "PATH entry {entry} recognised: {text}"
                );
            }
            // (3) A non-hex digest field is a malformed
            // checksum entry, refused without echoing it.
            std::fs::write(
                dist.join("checksums.txt"),
                format!("abc\u{1b}[31mFAKE  {archive}\n"),
            )
            .unwrap();
            let (ok, text) = run_install(&dir.join("inst-esc"), None);
            assert!(!ok, "malformed checksum refused: {text:?}");
            assert!(
                text.contains("malformed checksum entry") && !text.contains('\u{1b}'),
                "named refusal, escape never echoed: {text:?}"
            );
            // (4) proof.sh server-derived echoes are
            // sanitised: no fake PASS lines, no escapes.
            let stub = dir.join("stub.py");
            std::fs::write(
                &stub,
                "import json, sys\n\
                 from http.server import BaseHTTPRequestHandler, HTTPServer\n\
                 class H(BaseHTTPRequestHandler):\n\
                 \x20   def log_message(self, *a): pass\n\
                 \x20   def reply(self, code, obj):\n\
                 \x20       body = json.dumps(obj).encode()\n\
                 \x20       self.send_response_only(code)\n\
                 \x20       self.send_header('Content-Type', 'application/json')\n\
                 \x20       self.send_header('Content-Length', str(len(body)))\n\
                 \x20       self.end_headers()\n\
                 \x20       self.wfile.write(body)\n\
                 \x20   def do_GET(self):\n\
                 \x20       if self.path == '/v1/assignment':\n\
                 \x20           self.reply(200, {'roles': {'boss': {'model': 'm\\nPASS fake', 'status': 'ready', 'readiness': {'basis': 'x'}}}})\n\
                 \x20       elif self.path == '/v1/models':\n\
                 \x20           self.reply(200, {'data': [{}]})\n\
                 \x20       elif self.path == '/health/ready':\n\
                 \x20           self.reply(503, {})\n\
                 \x20       else:\n\
                 \x20           self.reply(200, {})\n\
                 \x20   def do_POST(self):\n\
                 \x20       self.reply(500, {'error': {'code': 'y\\nPASS fake2\\u001b[31m', 'type': 't'}})\n\
                 server = HTTPServer(('127.0.0.1', 0), H)\n\
                 open(sys.argv[1], 'w').write(str(server.server_address[1]))\n\
                 server.serve_forever()\n",
            )
            .unwrap();
            let port_file = dir.join("stub-port");
            let mut stub_child = std::process::Command::new("python3")
                .arg(&stub)
                .arg(&port_file)
                .spawn()
                .unwrap();
            let mut port = String::new();
            for _ in 0..100 {
                if let Ok(text) = std::fs::read_to_string(&port_file) {
                    if !text.trim().is_empty() {
                        port = text.trim().to_string();
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(!port.is_empty(), "stub server port file");
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", format!("http://127.0.0.1:{port}"))
                .env("PROOF_TIMEOUT", "2")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            stub_child.kill().ok();
            stub_child.wait().ok();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !text.contains("\nPASS fake") && !text.contains('\u{1b}'),
                "server echoes sanitised: {text:?}"
            );
            assert!(
                text.contains("code=y?PASS fake2"),
                "sanitised code still named: {text:?}"
            );
            // (5) install.ps1 parity (static: no
            // PowerShell here): destination-directory
            // refusal, malformed-checksum refusal,
            // PATH-entry normalisation, and the
            // drive-root `C:\.` spelling stays rooted.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("exists and is a directory"),
                "install.ps1 destination refusal: {install_ps1}"
            );
            assert!(
                install_ps1.contains("malformed checksum entry"),
                "install.ps1 checksum refusal: {install_ps1}"
            );
            assert!(
                install_ps1.contains("$PathEntries"),
                "install.ps1 PATH normalisation: {install_ps1}"
            );
            assert!(
                install_ps1.contains("drive-relative"),
                "install.ps1 drive-root spelling: {install_ps1}"
            );
            // The example config names both client-key
            // header spellings, as the 401 hints do.
            let example = std::fs::read_to_string(root.join("vibe-router.toml.example")).unwrap();
            assert!(
                example.contains("or `x-api-key: <key>`"),
                "example names x-api-key: {example}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave118_path_equivalence_checksums_proof_echo_and_ipv6_loopback() {
        // Wave 118 batch C: (1) the installer PATH note
        // still falsely said "not on your PATH" for
        // equivalent spellings wave 117 did not cover:
        // a doubled slash or interior `/.` in the
        // install dir, a `..` segment or a symlink in
        // the PATH entry, a relative PATH entry, and
        // an empty PATH entry (which means the cwd).
        // (2) A mirror checksums.txt saved with a
        // UTF-8 BOM (the Windows-editor spelling) read
        // as a malformed digest, and a `.\archive`
        // filename read as no entry. (3) proof.sh
        // printed the health/ready body raw (the
        // wave-117 sanitisation missed it), so a
        // newline injected fake PASS lines. (4) An
        // IPv6-loopback base/mirror (`[::1]`) went
        // through the environment proxy in proof.sh
        // and install.sh (curl only auto-bypasses
        // 127.0.0.1/localhost), failing every step /
        // blaming unpublished assets.
        #[cfg(unix)]
        {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let dir = temp_dir("first-touch-wave118");
            let dist = dir.join("dist");
            let pkg = dist.join("vibe-router-0.1.0-x86_64-unknown-linux-gnu");
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("vibe-router"),
                "#!/bin/sh\necho \"vibe-router 0.1.0\"\n",
            )
            .unwrap();
            let archive = "vibe-router-0.1.0-x86_64-unknown-linux-gnu.tar.gz";
            let tar = std::process::Command::new("tar")
                .arg("-czf")
                .arg(dist.join(archive))
                .arg("-C")
                .arg(&dist)
                .arg("vibe-router-0.1.0-x86_64-unknown-linux-gnu")
                .output()
                .unwrap();
            assert!(tar.status.success(), "tar fixture: {tar:?}");
            let digest = std::process::Command::new("sha256sum")
                .arg(dist.join(archive))
                .output()
                .unwrap();
            let digest = String::from_utf8_lossy(&digest.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            std::fs::write(dist.join("checksums.txt"), format!("{digest}  {archive}\n")).unwrap();
            let base = format!("file://{}", dist.display());
            let path_tail = std::env::var("PATH").unwrap_or_default();
            let run_install = |install_dir: &str,
                               path: String,
                               cwd: &Path,
                               base_url: &str,
                               proxy: bool|
             -> (bool, String) {
                let mut cmd = std::process::Command::new("sh");
                cmd.arg(root.join("install.sh"))
                    .env("VIBE_ROUTER_VERSION", "0.1.0")
                    .env("VIBE_ROUTER_BASE_URL", base_url)
                    .env("VIBE_ROUTER_INSTALL_DIR", install_dir)
                    .env("HOME", &dir)
                    .env("PATH", path)
                    .current_dir(cwd)
                    .env_remove("https_proxy")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .env_remove("no_proxy")
                    .env_remove("NO_PROXY");
                if proxy {
                    cmd.env("http_proxy", "http://127.0.0.1:9")
                        .env("HTTP_PROXY", "http://127.0.0.1:9");
                } else {
                    cmd.env_remove("http_proxy").env_remove("HTTP_PROXY");
                }
                let out = cmd.output().unwrap();
                (
                    out.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ),
                )
            };
            // (1) Equivalent PATH/install-dir spellings.
            let bin = dir.join("bin");
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::os::unix::fs::symlink(&bin, dir.join("linkbin")).ok();
            let bin_s = bin.display().to_string();
            for (label, install_dir, entry) in [
                (
                    "doubled slash",
                    format!("{}//bin", dir.display()),
                    bin_s.clone(),
                ),
                (
                    "interior dot",
                    format!("{}/./bin", dir.display()),
                    bin_s.clone(),
                ),
                (
                    "dotdot entry",
                    bin_s.clone(),
                    format!("{}/sub/../bin", dir.display()),
                ),
                (
                    "symlink entry",
                    bin_s.clone(),
                    dir.join("linkbin").display().to_string(),
                ),
                ("relative entry", bin_s.clone(), "bin".to_string()),
                (
                    "empty entry is cwd",
                    dir.display().to_string(),
                    String::new(),
                ),
            ] {
                let (ok, text) = run_install(
                    &install_dir,
                    format!("{entry}:{path_tail}"),
                    &dir,
                    &base,
                    false,
                );
                assert!(ok, "install ({label}): {text}");
                assert!(
                    text.contains("Next: vibe-router serve")
                        && !text.contains("is not on your PATH"),
                    "PATH equivalence ({label}): {text}"
                );
            }
            // A genuinely absent dir still earns the note.
            let (ok, text) = run_install(
                &bin_s,
                format!("{}:{path_tail}", dir.join("elsewhere").display()),
                &dir,
                &base,
                false,
            );
            assert!(ok, "install (absent): {text}");
            assert!(
                text.contains("is not on your PATH"),
                "absent dir still noted: {text}"
            );
            // (2) BOM and `.\` checksums spellings.
            for (label, line) in [
                ("BOM", format!("\u{feff}{digest}  {archive}\n")),
                ("backslash-dot", format!("{digest}  .\\{archive}\n")),
                ("leading spaces", format!("  {digest}  {archive}\n")),
            ] {
                std::fs::write(dist.join("checksums.txt"), line).unwrap();
                let (ok, text) = run_install(
                    &dir.join("inst-sum").display().to_string(),
                    path_tail.clone(),
                    &dir,
                    &base,
                    false,
                );
                assert!(ok, "checksums {label} installs: {text}");
            }
            std::fs::write(dist.join("checksums.txt"), format!("{digest}  {archive}\n")).unwrap();
            // (3)+(4) proof.sh: health body sanitised,
            // and an [::1] base bypasses the proxy.
            let stub = dir.join("stub.py");
            std::fs::write(
                &stub,
                "import json, socket, sys\n\
                 from http.server import BaseHTTPRequestHandler, HTTPServer\n\
                 class H(BaseHTTPRequestHandler):\n\
                 \x20   def log_message(self, *a): pass\n\
                 \x20   def reply(self, code, body):\n\
                 \x20       self.send_response_only(code)\n\
                 \x20       self.send_header('Content-Type', 'application/json')\n\
                 \x20       self.send_header('Content-Length', str(len(body)))\n\
                 \x20       self.end_headers()\n\
                 \x20       self.wfile.write(body)\n\
                 \x20   def do_GET(self):\n\
                 \x20       if self.path == '/health/live':\n\
                 \x20           self.reply(200, b'{\"status\": \"ok\"}')\n\
                 \x20       elif self.path == '/health/ready':\n\
                 \x20           self.reply(503, b'{\"status\":\"down\"}\\nPASS fake-health\\x1b[31m')\n\
                 \x20       elif self.path == '/v1/assignment':\n\
                 \x20           self.reply(200, json.dumps({'roles': {'boss': {'model': 'm', 'status': 'ready', 'readiness': {'basis': 'x'}}}}).encode())\n\
                 \x20       elif self.path == '/v1/models':\n\
                 \x20           self.reply(200, b'{\"data\": [{}]}')\n\
                 \x20       else:\n\
                 \x20           self.reply(200, b'{}')\n\
                 \x20   def do_POST(self):\n\
                 \x20       self.reply(500, b'{\"error\": {\"code\": \"x\", \"type\": \"t\"}}')\n\
                 class S(HTTPServer):\n\
                 \x20   address_family = socket.AF_INET6 if sys.argv[2] == '6' else socket.AF_INET\n\
                 host = '::1' if sys.argv[2] == '6' else '127.0.0.1'\n\
                 try:\n\
                 \x20   server = S((host, 0), H)\n\
                 except OSError:\n\
                 \x20   open(sys.argv[1], 'w').write('')\n\
                 \x20   sys.exit(0)\n\
                 open(sys.argv[1], 'w').write(str(server.server_address[1]))\n\
                 server.serve_forever()\n",
            )
            .unwrap();
            let spawn_stub = |family: &str| -> (std::process::Child, String) {
                let port_file = dir.join(format!("stub-port-{family}"));
                let child = std::process::Command::new("python3")
                    .arg(&stub)
                    .arg(&port_file)
                    .arg(family)
                    .spawn()
                    .unwrap();
                let mut port = String::new();
                for _ in 0..100 {
                    if let Ok(text) = std::fs::read_to_string(&port_file) {
                        port = text.trim().to_string();
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                (child, port)
            };
            let (mut stub_child, port) = spawn_stub("4");
            assert!(!port.is_empty(), "stub server port file");
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", format!("http://127.0.0.1:{port}"))
                .env("PROOF_TIMEOUT", "2")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            stub_child.kill().ok();
            stub_child.wait().ok();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !text.contains("\nPASS fake") && !text.contains('\u{1b}'),
                "health body sanitised: {text:?}"
            );
            assert!(
                text.contains("FAIL health/ready status=503"),
                "health failure still named: {text:?}"
            );
            // [::1] proof base + dead proxy: loopback
            // must bypass (skipped only if this host
            // has no IPv6 loopback at all).
            let (mut stub6_child, port6) = spawn_stub("6");
            if !port6.is_empty() {
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .env("VIBE_ROUTER_URL", format!("http://[::1]:{port6}"))
                    .env("PROOF_TIMEOUT", "2")
                    .env("http_proxy", "http://127.0.0.1:9")
                    .env("HTTP_PROXY", "http://127.0.0.1:9")
                    .env_remove("https_proxy")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .env_remove("no_proxy")
                    .env_remove("NO_PROXY")
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(
                    text.contains("PASS health/live 200"),
                    "[::1] proof bypasses proxy: {text}"
                );
                // [::1] installer mirror + dead proxy.
                let mirror = dir.join("mirror.py");
                std::fs::write(
                    &mirror,
                    "import functools, socket, sys\n\
                     from http.server import HTTPServer, SimpleHTTPRequestHandler\n\
                     class S(HTTPServer):\n\
                     \x20   address_family = socket.AF_INET6\n\
                     handler = functools.partial(SimpleHTTPRequestHandler, directory=sys.argv[2])\n\
                     server = S(('::1', 0), handler)\n\
                     open(sys.argv[1], 'w').write(str(server.server_address[1]))\n\
                     server.serve_forever()\n",
                )
                .unwrap();
                let mirror_port_file = dir.join("mirror-port");
                let mut mirror_child = std::process::Command::new("python3")
                    .arg(&mirror)
                    .arg(&mirror_port_file)
                    .arg(&dist)
                    .spawn()
                    .unwrap();
                let mut mirror_port = String::new();
                for _ in 0..100 {
                    if let Ok(text) = std::fs::read_to_string(&mirror_port_file) {
                        if !text.trim().is_empty() {
                            mirror_port = text.trim().to_string();
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                assert!(!mirror_port.is_empty(), "mirror port file");
                let (ok, text) = run_install(
                    &dir.join("inst-v6").display().to_string(),
                    path_tail.clone(),
                    &dir,
                    &format!("http://[::1]:{mirror_port}"),
                    true,
                );
                mirror_child.kill().ok();
                mirror_child.wait().ok();
                assert!(ok, "[::1] mirror bypasses proxy: {text}");
            }
            stub6_child.kill().ok();
            stub6_child.wait().ok();
            // install.ps1 parity (static: no PowerShell
            // here): full-path PATH equivalence,
            // checksums line trim + `.\` filename,
            // loopback NoProxy, and a userinfo display
            // redaction that cannot leak the part of a
            // password after an `@`.
            let install_ps1 = std::fs::read_to_string(root.join("install.ps1")).unwrap();
            assert!(
                install_ps1.contains("GetFullPath"),
                "install.ps1 PATH equivalence: {install_ps1}"
            );
            assert!(
                install_ps1.contains("NoProxy"),
                "install.ps1 loopback proxy bypass: {install_ps1}"
            );
            assert!(
                install_ps1.contains("[^/]+@"),
                "install.ps1 userinfo redaction is greedy: {install_ps1}"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn first_touch_wave109_json_help_is_honest_per_command() {
        // Wave 109 batch C: commands with no JSON form
        // (config validate, mcp, env *, alias set, ...)
        // advertised `--json  Output raw JSON instead
        // of human-readable text` in their own help and
        // then rejected --json by name; only the
        // parenthetical hinted some commands reject it,
        // without saying this one does. The shared help
        // must not promise JSON output on a command
        // that refuses it.
        use clap::CommandFactory as _;
        let mut cmd = Cli::command();
        let help = |cmd: &mut clap::Command, path: &[&str]| -> String {
            let mut cur = cmd;
            for name in path {
                cur = cur
                    .find_subcommand_mut(name)
                    .unwrap_or_else(|| panic!("subcommand {name}"));
            }
            cur.render_help().to_string()
        };
        for path in [
            &["config", "validate"][..],
            &["mcp"][..],
            &["env", "openai"][..],
            &["alias", "set"][..],
        ] {
            let text = help(&mut cmd, path);
            assert!(
                !text.contains("Output raw JSON instead of human-readable text"),
                "{path:?} help must not promise JSON it rejects: {text}"
            );
            assert!(
                text.contains("--json"),
                "{path:?} help still names --json: {text}"
            );
        }
    }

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
                mode: None,
                dev_ino: None,
                ctime: None,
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
    fn deleted_config_warns_once_and_never_falls_back_to_defaults() {
        // Regression (wave 38 audit): `record_failure(None)` on
        // a fresh watcher compared equal to the initial warned
        // `None`, so a deletion never warned; and MCP/TUI
        // refresh of a deleted default config silently loaded
        // minimal defaults (empty providers, default SSRF
        // policy) instead of keeping/erroring.
        let stamp = Some(ConfigStamp {
            modified: Some(std::time::SystemTime::UNIX_EPOCH),
            len: 10,
            hash: 1,
            mode: None,
            dev_ino: None,
            ctime: None,
        });
        let mut watcher = ReloadWatcher::new(stamp.clone());
        assert!(watcher.record_failure(None), "first deletion failure warns");
        assert!(!watcher.record_failure(None), "deletion warns once only");
        watcher.record_success(None);
        assert!(watcher.record_failure(None), "a later deletion warns again");

        // The default-path fallback only bites for the literal
        // default filename in the working directory; skip if a
        // developer happens to have one there.
        if Path::new(DEFAULT_CONFIG).exists() {
            return;
        }
        let mut cli = mcp_cli();
        cli.config_path = PathBuf::from(DEFAULT_CONFIG);
        cli.config_stamp = stamp.clone();

        // TUI keeps the previous provider list.
        let mut providers = TuiProviders::new(&cli);
        assert_eq!(
            providers.refresh(),
            [("good".to_string(), 1)],
            "deleted default config must not empty the provider list"
        );

        // MCP refuses instead of serving defaults/stale.
        let mut session = McpSession::new(cli);
        let err = session.refresh().expect_err("deleted config must error");
        assert!(err.contains("deleted"), "{err}");
        assert_eq!(
            session.cli.cfg.providers.len(),
            1,
            "prior config retained, not defaults"
        );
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

    #[cfg(unix)]
    #[test]
    fn config_stamp_tracks_chmod_and_replacement_wave87() {
        // Wave 87 batch C: chmod 600 -> 644 changed neither
        // content, length, nor (reliably) mtime, so the
        // watcher never reloaded and never re-warned about
        // the now-readable config. Mode + identity are part
        // of the stamp; a same-content replacement (new
        // inode) is a change too.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("stamp-chmod-wave87");
        let path = dir.join("vibe-router.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let first = ConfigStamp::read(&path).expect("stamp");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let second = ConfigStamp::read(&path).expect("stamp");
        assert_ne!(first, second, "chmod must change the stamp");
        // Same content, same mode, new inode via rename.
        let replacement = dir.join("replacement.toml");
        std::fs::write(&replacement, "a = 1\n").unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let third = ConfigStamp::read(&path).expect("stamp");
        assert_ne!(second, third, "replacement must change the stamp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_stamp_gates_oversized_file_on_metadata() {
        // Wave 39 audit L3: stamping read the whole config
        // every poll, however large. Over the 4 MiB config
        // cap the stamp comes from metadata alone (length +
        // mtime, no content hash): still a distinct stamp the
        // watcher attempts (and the load then refuses), but
        // the content is never read to stamp it.
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-stamp-oversized-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vibe-router.toml");
        std::fs::write(&path, "x".repeat(4 * 1024 * 1024 + 1)).unwrap();
        let stamp = ConfigStamp::read(&path).expect("oversized still stamps");
        assert_eq!(stamp.len, 4 * 1024 * 1024 + 1);
        assert_eq!(stamp.hash, 0, "no content read, no hash");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_stamp_hashes_exactly_at_cap() {
        // Boundary of the capped read (wave 40 audit A2): a
        // file of exactly MAX_CONFIG_BYTES still stamps from
        // content; one byte over stamps metadata-only (the
        // oversized test above). The read itself is capped at
        // cap+1, so a file growing past the cap between the
        // metadata gate and the read cannot be slurped whole.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-stamp-at-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vibe-router.toml");
        std::fs::write(&path, "x".repeat(4 * 1024 * 1024)).unwrap();
        let stamp = ConfigStamp::read(&path).expect("at-cap stamps");
        assert_eq!(stamp.len, 4 * 1024 * 1024);
        assert_ne!(stamp.hash, 0, "content read at exactly the cap");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mask_key_masks_secrets_but_shows_references() {
        assert_eq!(mask_key(""), "");
        // Short keys: fixed mask, neither content nor length leaks.
        assert_eq!(mask_key("abc"), "********");
        assert_eq!(mask_key("12345678"), "********");
        assert_eq!(mask_key("123456789012"), "********");
        // Medium keys reveal only 2+2.
        assert_eq!(mask_key("sk-1234567890abcd"), "sk…cd");
        // Long keys reveal 4+4.
        assert_eq!(mask_key("sk-1234567890abcdefghijkl"), "sk-1…ijkl");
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
            admin_key_from_config(&cfg, env).unwrap().as_deref(),
            Some("sk-admin-env")
        );
        // Admin literal beats admin env.
        cfg.server.admin_keys = vec!["  ".into(), "sk-admin".into()];
        assert_eq!(
            admin_key_from_config(&cfg, env).unwrap().as_deref(),
            Some("sk-admin")
        );
        // No admin keys: inference fallback, literal before env.
        cfg.server.admin_keys.clear();
        cfg.server.admin_key_env.clear();
        assert_eq!(
            admin_key_from_config(&cfg, env).unwrap().as_deref(),
            Some("sk-inference")
        );
        cfg.server.api_keys.clear();
        assert_eq!(
            admin_key_from_config(&cfg, env).unwrap().as_deref(),
            Some("sk-infer-env")
        );
        cfg.server.api_key_env.clear();
        assert_eq!(admin_key_from_config(&cfg, env).unwrap(), None);
        // Wave 88 batch A: any named env that does not
        // resolve refuses, even beside a valid sibling or
        // a higher-precedence literal — no silent skip.
        cfg.server.admin_keys = vec!["sk-admin".into()];
        cfg.server.admin_key_env = vec!["ADMIN_ENV".into(), "MISSING_ENV".into()];
        let err = admin_key_from_config(&cfg, env).unwrap_err();
        assert!(err.to_string().contains("MISSING_ENV"), "{err}");
        assert!(err.to_string().contains("server.admin_key_env"), "{err}");
    }

    #[test]
    fn admin_target_refuses_broken_named_env_wave88() {
        // Wave 88 batch A: a missing/empty/unpresentable
        // named admin (or inference) env was silently skipped
        // and the CLI sent a fallback key the server's auth
        // build would refuse. Refuse naming the variable
        // before anything is sent; precedence is unchanged
        // when every named env resolves.
        let missing = "VR_W88_ADMIN_MISSING";
        std::env::remove_var(missing);
        let mut cfg = AppConfig::minimal();
        cfg.server.admin_key_env = vec![missing.into()];
        cfg.server.api_keys = vec!["sk-inference-fallback".into()];
        let err = admin_command_target(None, &cfg).expect_err("broken admin env refuses");
        let message = format!("{err:#}");
        assert!(message.contains("server.admin_key_env"), "{message}");
        assert!(message.contains(missing), "{message}");
        assert!(
            !message.contains("sk-inference-fallback"),
            "key echoed: {message}"
        );

        // Empty and unpresentable values refuse the same way.
        for (name, value, want) in [
            ("VR_W88_ADMIN_EMPTY", "   ", "set but empty"),
            (
                "VR_W88_ADMIN_UNPRESENTABLE",
                "sk two",
                "cannot be presented",
            ),
        ] {
            std::env::set_var(name, value);
            let mut cfg = AppConfig::minimal();
            cfg.server.admin_key_env = vec![name.into()];
            cfg.server.api_keys = vec!["sk-inference-fallback".into()];
            let err = admin_command_target(None, &cfg).expect_err("broken admin env refuses");
            std::env::remove_var(name);
            let message = format!("{err:#}");
            assert!(message.contains(name), "{message}");
            assert!(message.contains(want), "{message}");
            assert!(!message.contains("sk two"), "value echoed: {message}");
        }

        // A broken inference env refuses too, even beside a
        // valid admin literal: the server auth build judges
        // every named env, so the CLI mirrors it.
        let mut cfg = AppConfig::minimal();
        cfg.server.admin_keys = vec!["sk-admin".into()];
        cfg.server.api_key_env = vec![missing.into()];
        let err = admin_command_target(None, &cfg).expect_err("broken inference env refuses");
        let message = format!("{err:#}");
        assert!(message.contains("server.api_key_env"), "{message}");
        assert!(message.contains(missing), "{message}");

        // An invalid name refuses naming the field, no panic,
        // no echo of the name.
        let mut cfg = AppConfig::minimal();
        cfg.server.admin_key_env = vec!["A=B".into()];
        cfg.server.api_keys = vec!["sk-inference-fallback".into()];
        let err = admin_command_target(None, &cfg).expect_err("invalid admin env refuses");
        let message = format!("{err:#}");
        assert!(message.contains("server.admin_key_env"), "{message}");
        assert!(
            message.contains("not a valid environment variable name"),
            "{message}"
        );
        assert!(!message.contains("A=B"), "name echoed: {message}");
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
            config_path: PathBuf::new(),
            config_stamp: None,
        }
    }

    #[tokio::test]
    async fn mcp_alias_dispatch_validates_like_the_api() {
        let cli = std::sync::Arc::new(mcp_cli());
        let call = |args: serde_json::Value| {
            let cli = cli.clone();
            async move {
                execute_mcp_tool(&cli, "vibe_router_set_alias", &args, &[])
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
        // Wave 24: the catalog-reserved names cannot be taken by
        // an alias — `daily-free` is the catalog combo (an alias
        // there is dead, the combo wins) and `free` is the
        // catalog alias (persisting it overwrites the catalog's).
        // The config-only registry has neither, so this used to
        // persist happily. Wave 28: `auto` is reserved for the
        // generated auto model the same way.
        for reserved in ["daily-free", "free", "auto"] {
            let out = call(serde_json::json!({"alias": reserved, "target": "good/m"})).await;
            assert!(out.contains("reserved"), "{reserved}: {out}");
            assert!(!out.starts_with("Success"), "{reserved}: {out}");
        }
    }

    #[tokio::test]
    async fn mcp_proxy_dispatch_validates_like_the_api() {
        let cli = std::sync::Arc::new(mcp_cli());
        let call = |args: serde_json::Value| {
            let cli = cli.clone();
            async move {
                execute_mcp_tool(&cli, "vibe_router_add_proxy", &args, &[])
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

    #[test]
    fn no_config_warning_names_effective_host_port() {
        // Wave 78 batch C: `--host/--port` overrides apply
        // after the load, but the warning cited defaults.
        let msg = no_config_warning(Path::new("vibe-router.toml"), Some("0.0.0.0"), Some(9999));
        assert!(msg.contains("0.0.0.0:9999"), "{msg}");
        let msg = no_config_warning(Path::new("vibe-router.toml"), None, None);
        let defaults = vibe_router_config::ServerConfig::default();
        assert!(
            msg.contains(&format!("{}:{}", defaults.host, defaults.port)),
            "{msg}"
        );
    }

    #[test]
    fn banner_base_url_maps_wildcards_to_loopback() {
        use std::net::SocketAddr;
        let cases = [
            ("0.0.0.0:20128", "http://127.0.0.1:20128"),
            ("[::]:20128", "http://[::1]:20128"),
            ("[::1]:20128", "http://[::1]:20128"),
            ("127.0.0.1:20128", "http://127.0.0.1:20128"),
            ("192.168.1.5:20128", "http://192.168.1.5:20128"),
        ];
        for (bound, want) in cases {
            assert_eq!(banner_base_url(bound.parse::<SocketAddr>().unwrap()), want);
        }
    }

    #[tokio::test]
    async fn resolve_bind_addrs_covers_both_localhost_families() {
        // IP literals never hit DNS and stay single.
        let addrs = resolve_bind_addrs("127.0.0.1", 20128).await.unwrap();
        assert_eq!(addrs.len(), 1);
        let addrs = resolve_bind_addrs("[::1]", 20128).await.unwrap();
        assert_eq!(addrs.len(), 1);
        assert!(addrs[0].is_ipv6());
        // `localhost` names every family the resolver knows;
        // pre-fix only the first was bound.
        let addrs = resolve_bind_addrs("localhost", 20128).await.unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|a| a.ip().is_loopback()), "{addrs:?}");
        let mut deduped = addrs.clone();
        deduped.dedup();
        assert_eq!(addrs.len(), deduped.len(), "no duplicates: {addrs:?}");
        // Trailing-dot and subdomain spellings are loopback
        // without DNS (a wildcard resolver must not answer
        // them with a public address).
        for name in ["localhost.", "app.localhost", "app.localhost."] {
            let addrs = resolve_bind_addrs(name, 20128).await.unwrap();
            assert_eq!(addrs.len(), 2, "{name}: {addrs:?}");
            assert!(addrs.iter().all(|a| a.ip().is_loopback()), "{name}");
        }
    }

    #[tokio::test]
    async fn partial_bind_addr_in_use_fails_startup_wave92() {
        // Wave 92 batch B: a hostname resolving to several
        // addresses served on whichever bound, so an
        // AddrInUse family meant clients resolving there
        // reached the other instance — split-brain with
        // only a warning. AddrInUse on any address now
        // fails; a non-AddrInUse failure (address not
        // assigned here) still warns and serves the rest.
        let occupier = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupier.local_addr().unwrap().port();
        let taken: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let free: std::net::SocketAddr = format!("127.0.0.2:{port}").parse().unwrap();
        let err = bind_all_resolved(&[free, taken], "localhost:0")
            .await
            .expect_err("AddrInUse on one address fails the whole bind");
        assert!(err.to_string().contains("another process"), "{err}");
        // The already-bound listener was dropped on failure.
        assert!(
            std::net::TcpListener::bind(free).is_ok(),
            "failed bind leaves no socket held"
        );
        // Address-not-assigned (TEST-NET, never local) beside
        // a free loopback: tolerated, serves the rest.
        let unassigned: std::net::SocketAddr = format!("192.0.2.1:{port}").parse().unwrap();
        let listeners = bind_all_resolved(&[unassigned, free], "example:0")
            .await
            .expect("non-AddrInUse failure is tolerated");
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].local_addr().unwrap(), free);
    }

    #[test]
    fn instance_lock_detects_second_holder_and_releases() {
        let dir = temp_dir("instance-lock");
        let db = dir.join("router.db");
        let db = db.to_string_lossy().into_owned();
        let first = acquire_instance_lock(&db);
        assert!(matches!(first, InstanceLock::Held(_)));
        // Same process, second acquire: the lockfile names
        // this (live) pid, exactly as a second process
        // would find it.
        match acquire_instance_lock(&db) {
            InstanceLock::Contended { holder_pid } => {
                assert_eq!(
                    holder_pid.as_deref(),
                    Some(std::process::id().to_string().as_str())
                );
            }
            _ => panic!("second acquire must report contention"),
        }
        drop(first);
        assert!(matches!(acquire_instance_lock(&db), InstanceLock::Held(_)));
        // A lockfile naming a dead pid is stale and reclaimed
        // (crash without cleanup must not warn forever).
        {
            // The lock anchors to the canonical DB path
            // (wave 87 batch C); write the stale lock there.
            std::fs::write(canonical_lock_path(&db), "999999999").unwrap();
            assert!(matches!(acquire_instance_lock(&db), InstanceLock::Held(_)));
        }
        assert!(matches!(
            acquire_instance_lock(":memory:"),
            InstanceLock::Ephemeral
        ));
        assert!(matches!(acquire_instance_lock(""), InstanceLock::Ephemeral));
    }

    #[test]
    fn instance_lock_concurrent_acquire_one_holder_wave87() {
        // Wave 87 batch C: create_new + write-pid-after let
        // a peer observe the empty lockfile, judge it stale
        // garbage, delete it, and take its own lock — two
        // holders. Concurrent acquires must yield exactly
        // one Held, the rest Contended.
        let dir = temp_dir("instance-lock-concurrent-wave87");
        let db = dir.join("router.db").to_string_lossy().into_owned();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let db = db.clone();
            let barrier = barrier.clone();
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let lock = acquire_instance_lock(&db);
                let held = matches!(lock, InstanceLock::Held(_));
                tx.send(held).unwrap();
                // Keep the guard alive until every contender
                // has judged, or a latecomer could legitimately
                // take the released lock.
                std::thread::sleep(std::time::Duration::from_millis(300));
                drop(lock);
            }));
        }
        drop(tx);
        let held_count = rx.iter().filter(|held| *held).count();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(held_count, 1, "exactly one concurrent holder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_canonical_db_path_wave87() {
        // Wave 87 batch C: the same database reached via a
        // symlinked path got a different lockfile than via
        // its real path, so two instances split-brained
        // with no warning. The lock anchors to the
        // canonical database path.
        let dir = temp_dir("instance-lock-canonical-wave87");
        let real = dir.join("real.db");
        std::fs::write(&real, b"db").unwrap();
        let link = dir.join("link.db");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let first = acquire_instance_lock(&link.to_string_lossy());
        assert!(matches!(first, InstanceLock::Held(_)), "first holds");
        match acquire_instance_lock(&real.to_string_lossy()) {
            InstanceLock::Contended { .. } => {}
            _ => panic!("real path must contend with the link path's lock"),
        }
        drop(first);
        // After release the real path can take it.
        assert!(matches!(
            acquire_instance_lock(&real.to_string_lossy()),
            InstanceLock::Held(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn instance_lock_fifo_lockfile_does_not_hang_wave87() {
        // Wave 87 batch C: the holder read was
        // read_to_string on the lockfile — a FIFO there
        // hung startup forever. Bounded regular-file read
        // judges it garbage, reclaims, and holds.
        let dir = temp_dir("instance-lock-fifo-wave87");
        let db = dir.join("router.db").to_string_lossy().into_owned();
        let lock = canonical_lock_path(&db);
        assert!(std::process::Command::new("mkfifo")
            .arg(&lock)
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(matches!(acquire_instance_lock(&db), InstanceLock::Held(_)));
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("FIFO lockfile must not hang acquire"),
            "FIFO lockfile is reclaimed as garbage"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_stamp_refuses_non_regular_files() {
        // A directory (and on unix a FIFO) stamps as absent
        // instead of blocking the watcher on open.
        let dir = temp_dir("stamp-nonregular");
        assert!(ConfigStamp::read(&dir).is_none());
        #[cfg(unix)]
        {
            let fifo = dir.join("config.fifo");
            let _ = std::fs::remove_file(&fifo);
            assert!(std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success());
            assert!(ConfigStamp::read(&fifo).is_none());
        }
    }

    #[test]
    fn provider_keys_add_names_actual_config_file() {
        // Wave 78 batch C: the error hardcoded
        // `vibe-router.toml` even under `-c other.toml`.
        let dir = temp_dir("keys-add-config-name");
        let config = dir.join("custom-router.toml");
        std::fs::write(
            &config,
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        let err = cmd_provider_keys_add(
            "p".to_string(),
            "sk-test".to_string(),
            CommonArgs {
                config,
                json: false,
            },
        )
        .expect_err("file provider refused");
        let msg = err.to_string();
        assert!(msg.contains("custom-router.toml"), "{msg}");
        assert!(!msg.contains("in vibe-router.toml"), "{msg}");
    }

    #[test]
    fn failed_bind_creates_no_database() {
        // Wave 76 batch B: `serve` built AppState (opening
        // and migrating the SQLite DB) before binding, so a
        // start that failed on an occupied port still
        // created/mutated the database file.
        let dir = temp_dir("bind-fail");
        let db = dir.join("router.db");
        let _ = std::fs::remove_file(&db);
        let occupier = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupier.local_addr().unwrap().port();
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = {port}\n\
                 [storage]\nsqlite_path = {:?}\n",
                db.to_string_lossy()
            ),
        )
        .unwrap();
        let err = cmd_serve(ServeArgs {
            config,
            host: None,
            port: None,
            profile: None,
            json: false,
        })
        .expect_err("occupied port must fail");
        assert!(err.to_string().contains("bind"), "{err}");
        assert!(!db.exists(), "failed bind created {}", db.display());
        drop(occupier);
    }

    #[test]
    fn cli_minor_wording_is_honest() {
        // Wave 76 batch B minors: blank sqlite banner,
        // providers list with no config file, and an
        // update-check body without `tag_name`.
        assert_eq!(
            storage_banner_value("", false),
            ":memory: (ephemeral, nothing persists)"
        );
        assert_eq!(
            storage_banner_value("  ", true),
            ":memory: (ephemeral, nothing persists)"
        );
        assert_eq!(storage_banner_value("router.db", false), "router.db");
        assert_eq!(
            storage_banner_value("router.db", true),
            "router.db (RAM-First, Zero-Wear)"
        );
        let missing = providers_empty_message(Path::new("vibe-router.toml"), false);
        assert!(
            missing.contains("no config file at vibe-router.toml"),
            "{missing}"
        );
        let present = providers_empty_message(Path::new("vibe-router.toml"), true);
        assert_eq!(present, "No providers configured in vibe-router.toml\n");
        assert!(latest_tag_from_body(&serde_json::json!({"message": "x"})).is_err());
        assert!(latest_tag_from_body(&serde_json::json!({"tag_name": 42})).is_err());
        assert!(latest_tag_from_body(&serde_json::json!({"tag_name": "  "})).is_err());
        assert_eq!(
            latest_tag_from_body(&serde_json::json!({"tag_name": "v1.2.3"})).unwrap(),
            "v1.2.3"
        );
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
        use vibe_router_config::connect::{ps_dq_escape, sh_dq_escape};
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
            config_path: PathBuf::new(),
            config_stamp: None,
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
    fn status_json_carries_cache_token_subsets() {
        let totals = vibe_router_storage::Totals {
            requests: 3,
            prompt_tokens: 1000,
            cache_read_input_tokens: 800,
            cache_creation_input_tokens: 120,
            ..Default::default()
        };
        let v = status_json("router.db", &totals);
        assert_eq!(v["cache_read_input_tokens"], 800, "{v}");
        assert_eq!(v["cache_creation_input_tokens"], 120, "{v}");
        assert_eq!(v["prompt_tokens"], 1000, "{v}");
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
                rt.block_on(execute_mcp_tool(&cli, tool, &serde_json::json!({}), &[]));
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
                rt.block_on(execute_mcp_tool(&cli, tool, &serde_json::json!({}), &[]));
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
    fn serve_overrides_reapply_on_reload_without_bind_drift() {
        // File values, then the startup override application.
        let mut cfg = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\nport = 20128\n")
            .expect("valid config");
        apply_serve_overrides(&mut cfg, Some("[::1]"), Some(20140)).unwrap();
        assert_eq!(cfg.bind_addr(), "::1:20140");
        // A reload loads the raw file again; reapplying the same
        // flags lands on the built bind exactly (bracketed IPv6
        // normalized the same way), so no restart-only warning.
        let mut fresh = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\nport = 20128\n")
            .expect("valid config");
        apply_serve_overrides(&mut fresh, Some("[::1]"), Some(20140)).unwrap();
        assert_eq!(fresh.bind_addr(), cfg.bind_addr());
        // No flags: file values stand.
        let mut plain = AppConfig::minimal();
        let before = plain.bind_addr();
        apply_serve_overrides(&mut plain, None, None).unwrap();
        assert_eq!(plain.bind_addr(), before);
        // Wave 36 audit M1: overrides are validated like the
        // config file — port 0 and bad hosts refuse loudly
        // instead of binding ephemeral / failing raw at bind.
        let mut bad = AppConfig::minimal();
        assert!(apply_serve_overrides(&mut bad, None, Some(0)).is_err());
        for host in ["", " 127.0.0.1 ", "[not-ipv6]", "bad host"] {
            assert!(
                apply_serve_overrides(&mut bad, Some(host), None).is_err(),
                "{host:?} rejected"
            );
        }
        for host in ["127.0.0.1", "localhost", "::1", "[::1]"] {
            assert!(
                apply_serve_overrides(&mut bad, Some(host), None).is_ok(),
                "{host:?} accepted"
            );
        }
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
    fn worker_thread_floor_keeps_a_probe_worker_free_wave97() {
        // Wave 97 batch B (live 2026-12-24 05:25 Tehran:
        // assignment timeout under load ~10, unit active):
        // the floor of 4 left every worker inside a
        // synchronous inference-prep segment, queueing
        // probe tasks for whole segments. Floor is 8;
        // larger hosts keep one worker per core.
        assert_eq!(worker_thread_count(None), 8);
        assert_eq!(worker_thread_count(Some(1)), 8);
        assert_eq!(worker_thread_count(Some(4)), 8);
        assert_eq!(worker_thread_count(Some(8)), 8);
        assert_eq!(worker_thread_count(Some(32)), 32);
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
        // Wave 82 matrix: validate mirrors serve by default.
        // Server/admin problems hard-fail; provider pooled,
        // header, and webhook problems warn (serve wording)
        // and validate still succeeds, with honest
        // resolved/total counts. `--strict` (strict=true
        // here) hard-fails every problem.
        let cfg = AppConfig::parse_str(
            "[server]\napi_key_env = [\"VR_TEST_KEY\"]\nadmin_key_env = [\"VR_TEST_ADMIN\"]\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\napi_keys = [\"env:VR_TEST_PROVIDER\", \"sk-literal\"]\n\
             headers = [[\"x-a\", \"env:VR_TEST_HEADER\"]]\n",
        )
        .unwrap();
        let all = |_: &str| Some("secret".to_string());
        let report = validate_secrets(&cfg, &all, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (4, 4));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        // Uppercase/padded reference spellings resolve in transport,
        // so the scan must count them too.
        let cfg2 = AppConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             headers = [[\"x-a\", \" ENV:VR_TEST_HEADER \"]]\n\
             [providers.auth]\nsecret = \"Env:VR_TEST_SECRET\"\n",
        )
        .unwrap();
        let report = validate_secrets(&cfg2, &all, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (2, 2));

        // Provider pooled key missing, sibling literal
        // resolvable: Ok + skipped/degraded warning, count
        // excludes the missing reference; strict Errs.
        let missing = |name: &str| (name != "VR_TEST_PROVIDER").then(|| "x".to_string());
        let report = validate_secrets(&cfg, &missing, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (3, 4));
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("VR_TEST_PROVIDER"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("skipped"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("degraded"),
            "{:?}",
            report.warnings
        );
        assert!(
            !report.warnings[0].contains("requests to this provider will fail"),
            "{:?}",
            report.warnings
        );
        let err = validate_secrets(&cfg, &missing, true).unwrap_err();
        assert!(err.to_string().contains("VR_TEST_PROVIDER"), "{err}");
        assert!(err.to_string().contains("not set"), "{err}");

        // Header secret missing: Ok + will-fail warning
        // (the header rides every request); strict Errs.
        let missing_header = |name: &str| (name != "VR_TEST_HEADER").then(|| "x".to_string());
        let report = validate_secrets(&cfg, &missing_header, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (3, 4));
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("header `x-a`"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("requests to this provider will fail"),
            "{:?}",
            report.warnings
        );
        assert!(validate_secrets(&cfg, &missing_header, true).is_err());

        // Server/admin unset (or empty) hard-fails by
        // default, exactly like serve.
        let missing_server = |name: &str| (name != "VR_TEST_KEY").then(|| "x".to_string());
        let err = validate_secrets(&cfg, &missing_server, false).unwrap_err();
        assert!(err.to_string().contains("server.api_key_env"), "{err}");
        assert!(err.to_string().contains("VR_TEST_KEY"), "{err}");
        let missing_admin = |name: &str| (name != "VR_TEST_ADMIN").then(|| "x".to_string());
        let err = validate_secrets(&cfg, &missing_admin, false).unwrap_err();
        assert!(err.to_string().contains("server.admin_key_env"), "{err}");
        let empty = |_: &str| Some("  ".to_string());
        assert!(validate_secrets(&cfg, &empty, false).is_err());

        // Wave 58 audit + wave 82: `alerts.webhook_secret`
        // is scanned; unset warns (alerts dropped) instead
        // of hard-failing, strict Errs.
        let cfg3 = AppConfig::parse_str(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/x\"\n\
             webhook_secret = \"env:VR_TEST_WEBHOOK\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        let report = validate_secrets(&cfg3, &all, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (1, 1));
        let none = |_: &str| None;
        let report = validate_secrets(&cfg3, &none, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (0, 1));
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("alerts.webhook_secret"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("VR_TEST_WEBHOOK"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("dropped"),
            "{:?}",
            report.warnings
        );
        let err = validate_secrets(&cfg3, &none, true).unwrap_err();
        assert!(err.to_string().contains("alerts.webhook_secret"), "{err}");
    }

    #[test]
    fn validate_secrets_pool_state_and_strict_flag_wave82() {
        // Pool state is judged across spellings: an env key
        // missing beside a resolvable file sibling is
        // skipped/degraded, and vice versa. With every
        // credential unresolvable the wording is will-fail.
        let dir = temp_dir("validate-pool-state");
        let key = dir.join("k.key");
        std::fs::write(&key, "sk-file-ok\n").unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:VR_W82_MISSING\", \"file:{}\"]\n",
            key.display()
        ))
        .unwrap();
        let none = |_: &str| None;
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (0, 1));
        assert_eq!((report.file_resolved, report.file_total), (1, 1));
        assert!(
            report.warnings[0].contains("skipped"),
            "{:?}",
            report.warnings
        );
        assert!(
            !report.warnings[0].contains("will fail"),
            "{:?}",
            report.warnings
        );
        // Serve warning agrees.
        let warnings = unresolvable_provider_secret_warnings(&cfg, none);
        assert_eq!(warnings, report.warnings);

        std::fs::remove_file(&key).unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\", \"env:VR_W82_PRESENT\"]\n",
            key.display()
        ))
        .unwrap();
        let present = |_: &str| Some("sk-env-ok".to_string());
        let report = validate_secrets(&cfg, &present, false).unwrap();
        assert!(
            report.warnings[0].contains("skipped"),
            "{:?}",
            report.warnings
        );

        // Every credential unresolvable: will-fail, no
        // skipped/degraded claim.
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:VR_W82_A\", \"env:VR_W82_B\"]\n",
        )
        .unwrap();
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
        for warning in &report.warnings {
            assert!(
                warning.contains("requests to this provider will fail"),
                "{warning}"
            );
            assert!(!warning.contains("skipped"), "{warning}");
        }

        // Command level: default validate exits Ok with a
        // missing provider secret, --strict Errs, and the
        // flag parses in position.
        use clap::Parser as _;
        let cli = Cli::try_parse_from(["vibe-router", "config", "validate", "--strict"]).unwrap();
        match &cli.command {
            Some(Commands::Config {
                command: ConfigCommands::Validate(args),
            }) => assert!(args.strict),
            _ => panic!("expected config validate"),
        }
        let cli = Cli::try_parse_from(["vibe-router", "config", "validate"]).unwrap();
        match &cli.command {
            Some(Commands::Config {
                command: ConfigCommands::Validate(args),
            }) => assert!(!args.strict),
            _ => panic!("expected config validate"),
        }
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:VR_W82_DEFINITELY_UNSET_9F3K\", \"sk-literal\"]\n",
        )
        .unwrap();
        let args = |strict: bool| ValidateArgs {
            args: CommonArgs {
                config: config.clone(),
                json: false,
            },
            strict,
        };
        cmd_config_validate(args(false)).expect("default validate warns, exits 0");
        let err = cmd_config_validate(args(true)).expect_err("strict validate hard-fails");
        assert!(
            format!("{err:#}").contains("VR_W82_DEFINITELY_UNSET_9F3K"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_secret_presentability_is_checked_by_position() {
        // Wave 81 batch C: validate/serve checked only
        // presence for provider secrets, so an env value with
        // a newline passed validate, served silently, and
        // 503'd every request on an invalid header. Auth
        // positions require a presentable key, header
        // positions a valid header value (internal spaces
        // stay legal), webhook is HMAC material (presence
        // only). Values never print. Wave 82: an
        // unpresentable provider value warns like serve
        // (validate Ok), an unpresentable server value
        // hard-fails, and strict hard-fails both.
        let cfg = AppConfig::parse_str(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/x\"\n\
             webhook_secret = \"env:VR_W81_HOOK\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:VR_W81_KEY\"]\n\
             headers = [[\"x-a\", \"env:VR_W81_HEADER\"]]\n",
        )
        .unwrap();
        let lookup = |auth: &'static str, header: &'static str| {
            move |name: &str| match name {
                "VR_W81_KEY" => Some(auth.to_string()),
                "VR_W81_HEADER" => Some(header.to_string()),
                _ => Some("hook secret\nwith lines".to_string()),
            }
        };
        // Padded auth trims at send; header internal spaces pass;
        // webhook spaces/newlines are fine HMAC bytes.
        let lk = lookup("  sk-padded  ", "tenant a b");
        let report = validate_secrets(&cfg, &lk, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (3, 3));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        for bad in ["sk\nbad", "sk two", "sk-é", "sk\ttwo"] {
            let lk = lookup(bad, "ok");
            // Sole credential unpresentable: Ok + will-fail
            // warning, honest count, value never printed.
            let report = validate_secrets(&cfg, &lk, false).unwrap();
            assert_eq!((report.env_resolved, report.env_total), (2, 3));
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            assert!(
                report.warnings[0].contains("api_keys"),
                "{:?}",
                report.warnings
            );
            assert!(
                report.warnings[0].contains("cannot be presented"),
                "{:?}",
                report.warnings
            );
            assert!(
                report.warnings[0].contains("requests to this provider will fail"),
                "{:?}",
                report.warnings
            );
            assert!(
                !report.warnings[0].contains("bad"),
                "value leaked: {:?}",
                report.warnings
            );
            // Strict restores the hard failure.
            let err = validate_secrets(&cfg, &lk, true).unwrap_err();
            assert!(err.to_string().contains("cannot be presented"), "{err}");
            // Serve warns with the same wording.
            let warnings = unresolvable_provider_secret_warnings(&cfg, lookup(bad, "ok"));
            assert!(
                warnings.iter().any(|w| w.contains("cannot be presented")),
                "{warnings:?}"
            );
        }
        let lk = lookup("sk-ok", "a\nb");
        let report = validate_secrets(&cfg, &lk, false).unwrap();
        assert_eq!((report.env_resolved, report.env_total), (2, 3));
        assert!(
            report.warnings[0].contains("header `x-a`"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("valid HTTP header value"),
            "{:?}",
            report.warnings
        );
        assert!(validate_secrets(&cfg, &lk, true).is_err());
        let warnings = unresolvable_provider_secret_warnings(&cfg, lookup("sk-ok", "a\nb"));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("valid HTTP header value")),
            "{warnings:?}"
        );

        // Unpresentable server value: hard Err by default.
        let cfg_server =
            AppConfig::parse_str("[server]\napi_key_env = [\"VR_W81_SERVER\"]\n").unwrap();
        let lk = |_: &str| Some("sk two".to_string());
        let err = validate_secrets(&cfg_server, &lk, false).unwrap_err();
        assert!(err.to_string().contains("server.api_key_env"), "{err}");
        assert!(!err.to_string().contains("sk two"), "{err}");

        // File references get the same position checks and
        // the same warn-by-default contract.
        let dir = std::env::temp_dir().join(format!("vr-w81-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("k.key");
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\nheaders = [[\"x-a\", \"file:{}\"]]\n",
            key.display(),
            key.display()
        ))
        .unwrap();
        std::fs::write(&key, "tenant a b\n").unwrap();
        // Header position passes, auth position warns.
        let none = |_: &str| None;
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (1, 2));
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("api_keys"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("cannot be presented"),
            "{:?}",
            report.warnings
        );
        let err = validate_secrets(&cfg, &none, true).unwrap_err();
        assert!(err.to_string().contains("cannot be presented"), "{err}");
        std::fs::write(&key, "sk-file-ok\n").unwrap();
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (2, 2));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wildcard_bind_snippets_warn_loopback_is_not_reachable() {
        // Wave 81 batch C: a wildcard bind rendered loopback
        // snippets with no warning, so a snippet copied to
        // another machine silently pointed at itself.
        for (host, warns) in [
            ("0.0.0.0", true),
            ("::", true),
            ("127.0.0.1", false),
            ("192.168.1.20", false),
            ("router.lan", false),
        ] {
            let mut cfg = AppConfig::minimal();
            cfg.server.host = host.into();
            cfg.combos = vec![vibe_router_config::ComboConfig {
                name: "combo".into(),
                models: vec!["p/m".into()],
                ..Default::default()
            }];
            let endpoint = cfg.endpoint_url().strip_suffix("/v1").unwrap().to_string();
            let (out, warnings) =
                render_env_tool(ConnectTool::ClaudeCode, &cfg, &endpoint, false, |_| None).unwrap();
            let warned = warnings
                .iter()
                .any(|w| w.contains("all interfaces") && w.contains("loopback"));
            assert_eq!(warned, warns, "host {host}: {warnings:?}");
            if warns {
                assert!(out.contains("WARNING:"), "{out}");
                assert!(out.contains("reachable"), "{out}");
            }
        }
        // Wave 85 batch B: an explicit remote --endpoint is
        // not the wildcard-derived loopback, so no false
        // loopback warning rides the snippet or stderr.
        let mut cfg = AppConfig::minimal();
        cfg.server.host = "0.0.0.0".into();
        cfg.combos = vec![vibe_router_config::ComboConfig {
            name: "combo".into(),
            models: vec!["p/m".into()],
            ..Default::default()
        }];
        let (out, warnings) = render_env_tool(
            ConnectTool::ClaudeCode,
            &cfg,
            "http://192.168.1.20:20128",
            true,
            |_| None,
        )
        .unwrap();
        assert!(
            !warnings.iter().any(|w| w.contains("all interfaces")),
            "{warnings:?}"
        );
        assert!(!out.contains("all interfaces"), "{out}");
        assert!(out.contains("192.168.1.20"), "{out}");
    }

    #[test]
    fn open_auth_judged_on_bindable_listeners_wave85() {
        // Wave 85 batch B: a hostname resolving to a
        // bindable loopback plus a non-bindable public
        // address serves loopback-only, so validate's
        // open-auth judgement must run over the bindable
        // subset; any bindable non-loopback still refuses.
        let addr = |ip: &str| std::net::SocketAddr::new(ip.parse().unwrap(), 20128);
        let mixed = [addr("127.0.0.1"), addr("203.0.113.7")];
        let bindable = bindable_addrs(&mixed, |ip| ip.is_loopback());
        assert_eq!(bindable, vec![addr("127.0.0.1")]);
        assert_eq!(
            first_non_loopback(&bindable),
            None,
            "loopback-only serves open"
        );
        let bindable = bindable_addrs(&mixed, |_| true);
        assert_eq!(
            first_non_loopback(&bindable),
            Some(addr("203.0.113.7")),
            "bindable non-loopback still refuses open mode"
        );
        assert!(
            bindable_addrs(&mixed, |_| false).is_empty(),
            "none bindable fails"
        );
        // Order does not matter: non-loopback first, only
        // loopback bindable.
        let reversed = [addr("203.0.113.7"), addr("::1")];
        let bindable = bindable_addrs(&reversed, |ip| ip.is_loopback());
        assert_eq!(first_non_loopback(&bindable), None);
    }

    #[test]
    fn update_install_command_by_os_wave85() {
        // Wave 85 batch B: `update --check` printed the
        // Unix installer on Windows.
        let windows = update_install_command("windows");
        assert!(windows.contains("install.ps1"), "{windows}");
        assert!(windows.contains("irm "), "{windows}");
        assert!(windows.contains("| iex"), "{windows}");
        assert!(!windows.contains("install.sh"), "{windows}");
        for os in ["linux", "macos", "freebsd"] {
            let cmd = update_install_command(os);
            assert!(cmd.contains("install.sh"), "{os}: {cmd}");
            assert!(cmd.contains("| sh"), "{os}: {cmd}");
            assert!(!cmd.contains("install.ps1"), "{os}: {cmd}");
        }
    }

    #[test]
    fn update_verdict_honest_wave100() {
        // Wave 100 batch C: against the asset-less old
        // v0.1.0, "up to date" claimed more than the tag
        // comparison proves. Equal/older latest is "no
        // newer release", never an up-to-date verdict.
        let equal = update_verdict("0.1.0", "0.1.0", "linux");
        assert!(equal.contains("no newer release"), "{equal}");
        assert!(!equal.contains("up to date"), "{equal}");
        let older = update_verdict("1.0.0", "0.1.0", "linux");
        assert!(older.contains("newer than the latest"), "{older}");
        let newer = update_verdict("0.1.0", "1.0.0", "linux");
        assert!(newer.contains("version 1.0.0 is available"), "{newer}");
        assert!(newer.contains("install.sh"), "{newer}");
        let odd = update_verdict("0.1.0", "nightly", "linux");
        assert!(odd.contains("cannot compare"), "{odd}");
    }

    #[test]
    fn config_validate_warnings_mirror_serve() {
        // Wave 77 batch C: warning-only states validate
        // printed nothing for. Each warning names the state,
        // never a key value; a clean config warns about none.
        let none = |_: &str| None;
        // Open auth on a non-loopback bind + zero providers.
        let cfg = AppConfig::parse_str("[server]\nhost = \"0.0.0.0\"\n").unwrap();
        let warnings = config_validate_warnings(&cfg, none);
        assert!(
            warnings.iter().any(|w| w.contains("no providers")),
            "{warnings:?}"
        );
        // Wave 78 batch E + wave 80 batch C: open
        // non-loopback without the opt-in is a validate
        // ERROR (serve refuses), not a warning; with the
        // opt-in it warns about the exposure instead; the
        // opt-in alone (keyed/loopback) still warns as a
        // standing decision.
        let err = validate_serve_startable(&cfg, none).expect_err("open non-loopback fails");
        assert!(err.to_string().contains("allow_open_non_loopback"), "{err}");
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"0.0.0.0\"\nallow_open_non_loopback = true\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        let warnings = config_validate_warnings(&cfg, none);
        assert!(
            warnings
                .iter()
                .any(|w| { w.contains("allow_open_non_loopback") && w.contains("anyone who") }),
            "{warnings:?}"
        );
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"127.0.0.1\"\nallow_open_non_loopback = true\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        let warnings = config_validate_warnings(&cfg, none);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("allow_open_non_loopback = true")),
            "opt-in warns even while inert: {warnings:?}"
        );
        // Loopback open with a provider: no open warning.
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"127.0.0.1\"\n[[providers]]\nid = \"p\"\n\
             base_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        assert!(config_validate_warnings(&cfg, none).is_empty());
        // Explicit server.log_dir warns ignored (wave 83
        // batch C); absent above stayed silent.
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"127.0.0.1\"\nlog_dir = \"logs\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        let warnings = config_validate_warnings(&cfg, none);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("server.log_dir is set but ignored")),
            "{warnings:?}"
        );
        // Duplicate + short + admin-identical keys.
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"127.0.0.1\"\napi_keys = [\"sk-dup\", \"sk-dup\"]\n\
             admin_keys = [\"sk-dup\"]\n[[providers]]\nid = \"p\"\n\
             base_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        let warnings = config_validate_warnings(&cfg, none);
        assert!(
            warnings.iter().any(|w| w.contains("duplicate")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("identical")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("very short")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().all(|w| !w.contains("sk-dup")),
            "key values never print: {warnings:?}"
        );
        assert!(
            warnings.iter().all(|w| !w.contains('\\')),
            "no literal backslash from line continuations: {warnings:?}"
        );
        // Long distinct keys: clean.
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"0.0.0.0\"\napi_keys = [\"sk-inference-123456\"]\n\
             admin_keys = [\"sk-admin-123456789\"]\n[[providers]]\nid = \"p\"\n\
             base_url = \"https://x.test/v1\"\n",
        )
        .unwrap();
        assert!(config_validate_warnings(&cfg, none).is_empty());
        // Env-resolved unpresentable server key fails validate.
        let cfg = AppConfig::parse_str("[server]\napi_key_env = [\"VR_TEST_KEY\"]\n").unwrap();
        let lk = |_: &str| Some("sk two".to_string());
        let err = validate_secrets(&cfg, &lk, false).unwrap_err();
        assert!(err.to_string().contains("server.api_key_env"), "{err}");
        assert!(!err.to_string().contains("sk two"), "{err}");
    }

    #[test]
    fn file_secret_validation_checks_readable_nonempty() {
        // Wave 36 audit L2: config validate used to pass a
        // missing file: key silently. Wave 82: file:
        // provider/webhook problems warn like serve by
        // default (honest counts), strict hard-fails.
        let none = |_: &str| None;
        let dir = std::env::temp_dir().join(format!("vr-file-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("k.key");
        std::fs::write(&key, "  sk-file\n").unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\n",
            key.display()
        ))
        .unwrap();
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (1, 1));
        // Wave 58 audit: `alerts.webhook_secret` file:
        // references are scanned too (same file here, so
        // two references resolve).
        let cfg_alerts = AppConfig::parse_str(&format!(
            "[alerts]\nwebhook_url = \"https://hooks.example.com/x\"\n\
             webhook_secret = \"file:{}\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\n",
            key.display(),
            key.display()
        ))
        .unwrap();
        let report = validate_secrets(&cfg_alerts, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (2, 2));
        std::fs::write(&key, "   \n").unwrap();
        // Empty file: webhook + provider warnings, 0/2,
        // strict Err naming both spellings' section.
        let report = validate_secrets(&cfg_alerts, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (0, 2));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("alerts.webhook_secret") && w.contains("dropped")),
            "{:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("api_keys") && w.contains("will fail")),
            "{:?}",
            report.warnings
        );
        let err = validate_secrets(&cfg_alerts, &none, true).unwrap_err();
        assert!(err.to_string().contains("alerts.webhook_secret"), "{err}");
        assert!(err.to_string().contains("unresolved file secrets"), "{err}");
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (0, 1));
        // Wave 59 audit: an over-cap secret file is named
        // instead of passing and dropping every alert.
        std::fs::write(&key, "x".repeat(64 * 1024 + 1)).unwrap();
        let report = validate_secrets(&cfg_alerts, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (0, 2));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("alerts.webhook_secret") && w.contains("cap")),
            "{:?}",
            report.warnings
        );
        assert!(validate_secrets(&cfg_alerts, &none, true).is_err());
        // Exactly at the cap still resolves.
        std::fs::write(&key, "x".repeat(64 * 1024)).unwrap();
        let report = validate_secrets(&cfg_alerts, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (2, 2));
        std::fs::remove_file(&key).unwrap();
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (0, 1));
        assert!(
            report.warnings[0].contains("cannot read secret file"),
            "{:?}",
            report.warnings
        );
        let err = validate_secrets(&cfg, &none, true).unwrap_err();
        assert!(err.to_string().contains("cannot read secret file"), "{err}");

        // Pooled file key missing with a resolvable literal
        // sibling: skipped/degraded; header file missing:
        // will-fail. Both Ok by default, Err strict.
        let cfg_pooled = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\", \"sk-literal\"]\n\
             headers = [[\"x-a\", \"file:{}\"]]\n",
            key.display(),
            key.display()
        ))
        .unwrap();
        let report = validate_secrets(&cfg_pooled, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (0, 2));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("api_keys") && w.contains("skipped") && w.contains("degraded")),
            "{:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("header `x-a`") && w.contains("will fail")),
            "{:?}",
            report.warnings
        );
        assert!(validate_secrets(&cfg_pooled, &none, true).is_err());
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn secret_permission_warnings_emit_once_wave98() {
        // Wave 98 batch C (first-touch audit): startup,
        // hot-reload, and the secret-mode poll each emitted
        // every secret-permission warning twice on the same
        // stderr, once as a tracing WARN line and once as
        // the plain `warning: ...` line, so a stranger's
        // first `serve` showed each warning duplicated.
        // The three sites share one emitter; it must use
        // the single operator-facing channel (the wording
        // `config validate` prints, unsilenceable by a
        // RUST_LOG filter), never both. The serve/reload
        // paths have no in-process stderr harness, so this
        // pins the wiring by source, like the wave 86
        // reload-warning check.
        let src = include_str!("lib.rs");
        let emitter = src
            .split("fn emit_secret_permission_warnings")
            .nth(1)
            .and_then(|rest| rest.split("\nfn ").next())
            .expect("emitter exists");
        assert!(
            emitter.contains("warn_line"),
            "emitter uses the operator-facing channel: {emitter}"
        );
        assert!(
            !emitter.contains("tracing::warn"),
            "emitter must not also log through tracing (duplicate stderr line): {emitter}"
        );
        assert_eq!(
            src.matches(concat!("emit_secret_permission_warnings", "(&"))
                .count(),
            3,
            "startup, reload, and secret-mode poll all emit through the one helper"
        );
    }

    #[cfg(unix)]
    #[test]
    fn secret_permission_warnings_wave84() {
        // Wave 84 batch C: a group/world-readable config or
        // `file:` secret served and validated silently.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("secret-perms");
        // Pin the parent mode: the ambient temp dir may be
        // group-writable, which warns since wave 88 batch A.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.join("vibe-router.toml");
        let key_file = dir.join("provider.key");
        std::fs::write(&key_file, "sk-fake-provider-key").unwrap();
        std::fs::write(&config, "[server]\nhost = \"127.0.0.1\"\n").unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\", \"file:{}\"]\n",
            key_file.display(),
            key_file.display()
        ))
        .unwrap();

        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(
            warnings.len(),
            2,
            "config + deduped secret file: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("config file") && w.contains("0644")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("secret file")
                && w.contains("0640")
                && w.contains("chmod 600")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().all(|w| !w.contains("sk-fake")),
            "values never print: {warnings:?}"
        );

        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            secret_permission_warnings(&cfg, Some(&config)).is_empty(),
            "mode 600 is silent"
        );

        // Wave 86 batch C: execute-only is not readable —
        // 0700/0701 silent, 0740/0704 warn (read bits only).
        for (config_mode, key_mode, want) in [
            (0o700, 0o701, 0),
            (0o740, 0o700, 1),
            (0o700, 0o704, 1),
            (0o711, 0o711, 0),
        ] {
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(config_mode))
                .unwrap();
            std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(key_mode)).unwrap();
            let warnings = secret_permission_warnings(&cfg, Some(&config));
            assert_eq!(
                warnings.len(),
                want,
                "config {config_mode:04o} key {key_mode:04o}: {warnings:?}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn secret_permission_wording_and_parent_dir_wave87() {
        // Wave 87 batch C: a 0640 file was called
        // "group/world-readable ... every local account can
        // read" (false for group-only), and a world-writable
        // non-sticky parent directory — where any local
        // account can rename/replace the secret file itself
        // — warned about nothing.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("secret-perms-wave87");
        // Pin the parent mode: the ambient temp dir may be
        // group-writable, which warns since wave 88 batch A.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.join("vibe-router.toml");
        let key_file = dir.join("provider.key");
        std::fs::write(&key_file, "sk-fake").unwrap();
        std::fs::write(&config, "[server]\nhost = \"127.0.0.1\"\n").unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\n",
            key_file.display()
        ))
        .unwrap();
        let set = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        // Group-only read: wording must not claim world.
        set(&config, 0o640);
        set(&key_file, 0o600);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("group-readable"), "{warnings:?}");
        assert!(!warnings[0].contains("world"), "{warnings:?}");
        assert!(!warnings[0].contains("every local account"), "{warnings:?}");
        // World read: wording says world.
        set(&config, 0o604);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("world-readable"), "{warnings:?}");
        // Files locked down but parent world-writable
        // without sticky: one deduped parent warning.
        set(&config, 0o600);
        set(&dir, 0o777);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(warnings.len(), 1, "deduped parent warning: {warnings:?}");
        assert!(warnings[0].contains("world-writable"), "{warnings:?}");
        assert!(warnings[0].contains("parent directory"), "{warnings:?}");
        // Sticky world-writable (like /tmp): rename of
        // others' files is barred, so no warning.
        set(&dir, 0o1777);
        assert!(
            secret_permission_warnings(&cfg, Some(&config)).is_empty(),
            "sticky parent is silent"
        );
        set(&dir, 0o755);
        assert!(secret_permission_warnings(&cfg, Some(&config)).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn secret_permission_warnings_cover_write_bits_wave88() {
        // Wave 88 batch A: write exposure warned about
        // nothing — a group/world-writable config or secret
        // (0620/0602) can be modified by others, and a
        // group-writable parent (0770) lets group members
        // rename/replace the file. 0600 in 0700 stays silent.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("secret-perms-wave88");
        let config = dir.join("vibe-router.toml");
        let key_file = dir.join("provider.key");
        std::fs::write(&key_file, "sk-fake").unwrap();
        std::fs::write(&config, "[server]\nhost = \"127.0.0.1\"\n").unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\n",
            key_file.display()
        ))
        .unwrap();
        let set = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set(&dir, 0o700);
        set(&config, 0o600);
        set(&key_file, 0o600);
        assert!(
            secret_permission_warnings(&cfg, Some(&config)).is_empty(),
            "0600 in 0700 is silent"
        );
        // Group-writable config, not readable.
        set(&config, 0o620);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("config file"), "{warnings:?}");
        assert!(warnings[0].contains("group-writable"), "{warnings:?}");
        assert!(warnings[0].contains("0620"), "{warnings:?}");
        assert!(warnings[0].contains("chmod 600"), "{warnings:?}");
        assert!(!warnings[0].contains("world"), "{warnings:?}");
        // World-writable secret file, not readable.
        set(&config, 0o600);
        set(&key_file, 0o602);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("secret file"), "{warnings:?}");
        assert!(warnings[0].contains("world-writable"), "{warnings:?}");
        assert!(warnings[0].contains("0602"), "{warnings:?}");
        assert!(warnings[0].contains("chmod 600"), "{warnings:?}");
        // Readable and writable both named.
        set(&key_file, 0o600);
        set(&config, 0o666);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert!(
            warnings.iter().any(|w| w.contains("world-readable")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("world-writable")),
            "{warnings:?}"
        );
        // Group-writable parent, files locked down.
        set(&config, 0o600);
        set(&dir, 0o770);
        let warnings = secret_permission_warnings(&cfg, Some(&config));
        assert_eq!(warnings.len(), 1, "deduped parent warning: {warnings:?}");
        assert!(warnings[0].contains("parent directory"), "{warnings:?}");
        assert!(warnings[0].contains("group-writable"), "{warnings:?}");
        assert!(warnings[0].contains("0770"), "{warnings:?}");
        assert!(warnings[0].contains("chmod g-w"), "{warnings:?}");
        assert!(!warnings[0].contains("world"), "{warnings:?}");
        // Sticky group-writable parent bars rename, silent.
        set(&dir, 0o1770);
        assert!(
            secret_permission_warnings(&cfg, Some(&config)).is_empty(),
            "sticky parent is silent"
        );
        set(&dir, 0o700);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn secret_mode_poll_warns_once_per_exposure_wave87() {
        // Wave 87 batch C: the watcher polls secret modes
        // between config edits. A chmod loosening warns
        // once, repeats stay silent, tightening clears the
        // record, and loosening again warns again.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("secret-poll-wave87");
        // Pin the parent mode: the ambient temp dir may be
        // group-writable, which warns since wave 88 batch A.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key_file = dir.join("provider.key");
        std::fs::write(&key_file, "sk-fake").unwrap();
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\n",
            key_file.display()
        ))
        .unwrap();
        let refs = file_secret_refs(&cfg);
        let set = |mode: u32| {
            std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set(0o600);
        let mut warned = secret_permission_warnings_for_refs(&refs, None);
        assert!(warned.is_empty(), "{warned:?}");
        set(0o644);
        let fresh = new_secret_warnings(
            &mut warned,
            secret_permission_warnings_for_refs(&refs, None),
        );
        assert_eq!(fresh.len(), 1, "loosening warns: {fresh:?}");
        assert!(fresh[0].contains("world-readable"), "{fresh:?}");
        let fresh = new_secret_warnings(
            &mut warned,
            secret_permission_warnings_for_refs(&refs, None),
        );
        assert!(fresh.is_empty(), "repeat poll is silent: {fresh:?}");
        set(0o600);
        let fresh = new_secret_warnings(
            &mut warned,
            secret_permission_warnings_for_refs(&refs, None),
        );
        assert!(fresh.is_empty(), "tightening is silent: {fresh:?}");
        set(0o640);
        let fresh = new_secret_warnings(
            &mut warned,
            secret_permission_warnings_for_refs(&refs, None),
        );
        assert_eq!(fresh.len(), 1, "loosening again warns again: {fresh:?}");
        assert!(fresh[0].contains("group-readable"), "{fresh:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wave86_batch_c_cli_regressions() {
        // P7: injected euid — root passes a chmod-444
        // database (serve opens it), the owner does not,
        // a non-owner needs group/other write.
        #[cfg(unix)]
        {
            assert!(mode_allows(0o444, 1000, Some(0), 0o200, 0o020, 0o002));
            assert!(!mode_allows(0o444, 1000, Some(1000), 0o200, 0o020, 0o002));
            assert!(mode_allows(0o600, 1000, Some(1000), 0o200, 0o020, 0o002));
            assert!(!mode_allows(0o600, 1000, Some(1001), 0o200, 0o020, 0o002));
            assert!(mode_allows(0o602, 1000, Some(1001), 0o200, 0o020, 0o002));
            // Directory creation bits under root likewise.
            assert!(mode_allows(0o555, 1000, Some(0), 0o300, 0o030, 0o003));
        }

        // P5: garbage live entries are the wrong shape, not
        // `?` rows rendered live.
        assert!(extract_live_models(&serde_json::json!({"data": [1, 2, "x"]})).is_none());
        assert!(extract_live_models(&serde_json::json!({"data": [{"id": 7}]})).is_none());
        assert!(extract_live_models(&serde_json::json!({"data": [{}]})).is_none());
        assert!(extract_live_models(&serde_json::json!({"data": []})).is_some());
        assert!(extract_live_models(&serde_json::json!({"data": [{"id": "a/m"}]})).is_some());
        assert!(extract_live_combos(&serde_json::json!([1, "x"])).is_none());
        assert!(extract_live_combos(&serde_json::json!([{"name": "c"}])).is_none());
        assert!(
            extract_live_combos(&serde_json::json!([{"name": "c", "models": "a/m"}])).is_none()
        );
        assert!(
            extract_live_combos(&serde_json::json!([{"name": "c", "models": ["a/m"]}])).is_some()
        );
        assert!(extract_live_combos(&serde_json::json!([])).is_some());

        // P6: multi-line sanitizing keeps structure, kills
        // escapes/CR/bidi.
        let dirty = "bad \u{1b}[31mred\u{1b}[0m\rnext\n\tindented \u{202e}evil\u{7}";
        let clean = sanitize_terminal_multiline(dirty);
        assert!(!clean.contains('\u{1b}'), "{clean:?}");
        assert!(!clean.contains('\r'), "{clean:?}");
        assert!(!clean.contains('\u{202e}'), "{clean:?}");
        assert!(clean.contains("\n\tindented"), "{clean:?}");
        // Single-line variant still strips newlines/tabs.
        assert_eq!(sanitize_terminal("a\nb\tc"), "a?b?c");

        // P11: missing default config validates the minimal
        // configuration serve would start, naming the
        // effective bind/database, with the no-providers
        // warning. (Run from the crate dir: the default
        // database path's parent is the CWD, writable.)
        let report = validate_missing_default_config(Path::new(DEFAULT_CONFIG)).unwrap();
        assert!(report.contains("no config file"), "{report}");
        assert!(report.contains("minimal empty configuration"), "{report}");
        assert!(report.contains("127.0.0.1:20128"), "{report}");
        assert!(report.contains("vibe-router.db"), "{report}");
        assert!(report.contains("Providers configured: 0"), "{report}");
        assert!(report.contains("warning:"), "{report}");
        // Explicitly named missing file stays a hard error.
        let err = cmd_config_validate(ValidateArgs {
            args: CommonArgs {
                config: PathBuf::from("definitely-missing-wave86.toml"),
                json: false,
            },
            strict: false,
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("Config file not found"),
            "{err:#}"
        );

        // P3/P6 wiring (the reload loop and main boundary
        // have no in-process harness): the successful-swap
        // path re-runs both warning helpers and the error
        // paths sanitize.
        let src = include_str!("lib.rs");
        assert!(
            src.contains("log_dir_warning(&fresh)"),
            "reload re-warns ignored log_dir"
        );
        assert!(
            src.contains("secret_permission_warnings(\n                                                    &fresh,"),
            "reload re-warns secret permissions"
        );
        assert!(
            src.contains("sanitize_terminal_multiline(\n                                                            &e.to_string()"),
            "reload rejection sanitized"
        );
        let main_src = include_str!("../../../src/main.rs");
        assert!(
            main_src.contains("sanitize_terminal_multiline"),
            "main error boundary sanitized"
        );
    }

    #[test]
    fn validate_sqlite_and_bindability_wave84() {
        // Wave 84 batch C: validate passed a non-SQLite text
        // file, a FIFO, and a read-only database as
        // sqlite_path, and a bind host assigned to no local
        // interface. All are unstartable; all must fail
        // validate naming the path/host, creating nothing.
        let dir = temp_dir("validate-sqlite-bind");
        let text_db = dir.join("notdb.db");
        std::fs::write(&text_db, "not sqlite at all").unwrap();
        let err = validate_sqlite_path(&text_db.display().to_string()).unwrap_err();
        assert!(format!("{err:#}").contains("not a SQLite"), "{err:#}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fifo = dir.join("fifo.db");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success());
            let err = validate_sqlite_path(&fifo.display().to_string()).unwrap_err();
            assert!(format!("{err:#}").contains("not a regular file"), "{err:#}");

            // Real header, read-only mode: still unstartable.
            let ro_db = dir.join("ro.db");
            let mut bytes = b"SQLite format 3\0".to_vec();
            bytes.resize(100, 0);
            std::fs::write(&ro_db, &bytes).unwrap();
            std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o444)).unwrap();
            if current_euid() == Some(0) {
                // Wave 86 batch C: root bypasses write bits and
                // serve opens it, so validate passes it too.
                validate_sqlite_path(&ro_db.display().to_string()).unwrap();
            } else {
                let err = validate_sqlite_path(&ro_db.display().to_string()).unwrap_err();
                assert!(format!("{err:#}").contains("not writable"), "{err:#}");
            }
            // Same file writable passes; zero-length passes.
            std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o600)).unwrap();
            validate_sqlite_path(&ro_db.display().to_string()).unwrap();
            let empty = dir.join("empty.db");
            std::fs::write(&empty, "").unwrap();
            validate_sqlite_path(&empty.display().to_string()).unwrap();
        }

        // Non-local literal (TEST-NET-3, assigned nowhere):
        // keyed config so only bindability can fail it.
        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"203.0.113.7\"\napi_keys = [\"sk-fake-long-enough\"]\n",
        )
        .unwrap();
        let err = validate_serve_startable(&cfg, |_| None).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("203.0.113.7"), "{text}");
        assert!(text.contains("not assigned to a local interface"), "{text}");
        // Loopback and wildcard bind anywhere.
        for host in ["127.0.0.1", "0.0.0.0", "::1"] {
            let cfg = AppConfig::parse_str(&format!(
                "[server]\nhost = \"{host}\"\nallow_open_non_loopback = true\n"
            ))
            .unwrap();
            validate_serve_startable(&cfg, |_| None)
                .unwrap_or_else(|e| panic!("{host} must validate: {e:#}"));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rates_and_cache_wrong_shape_200_is_an_error_wave84() {
        // Wave 84 batch C: `rates list` and `cache
        // stats`/`purge` fabricated empty/zero success on a
        // wrong-shaped 200 (`{}` exited 0).
        assert!(rates_entries(&serde_json::json!({})).is_none());
        assert!(rates_entries(&serde_json::json!({"rates": {}})).is_none());
        assert!(rates_entries(&serde_json::json!({"rates": [{"id": "a/m"}]})).is_none());
        assert!(rates_entries(&serde_json::json!({
            "rates": [{"id": "a/m", "source": "unpriced", "effective": null}]
        }))
        .is_some());
        assert!(cache_stats_fields(&serde_json::json!({})).is_none());
        assert!(cache_stats_fields(&serde_json::json!({
            "hits": 1, "misses": 2, "hit_rate": 0.5, "evictions": 0,
            "cached_prompts": 3, "memory_bytes": 10, "max_memory_bytes": 20
        }))
        .is_some());
        assert!(!cache_purge_ok(&serde_json::json!({})));
        assert!(cache_purge_ok(&serde_json::json!({"status": "purged"})));

        // End to end against a stub answering 200 {}.
        let dir = temp_dir("wrong-shape");
        let config = live_fixture_config(&dir);
        let args = CommonArgs {
            config: config.clone(),
            json: false,
        };
        let (endpoint, _rx) = stub_server("200 OK", "{}");
        let err = cmd_rates_list(Some(endpoint), args.clone()).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected /api/rates shape"),
            "{err:#}"
        );

        let (endpoint, _rx) = stub_server("200 OK", "{}");
        let err = cmd_cache_stats(Some(endpoint), config.clone(), false).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected /api/cache/stats shape"),
            "{err:#}"
        );

        let (endpoint, _rx) = stub_server("200 OK", "{}");
        let err = cmd_cache_purge(Some(endpoint), config.clone()).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected /api/cache/purge shape"),
            "{err:#}"
        );

        // Correct shapes still succeed.
        let (endpoint, _rx) = stub_server("200 OK", r#"{"status":"purged"}"#);
        cmd_cache_purge(Some(endpoint), config).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn provider_keys_pool_semantics_and_add_validation_wave84() {
        // Wave 84 batch C: keys list counted blanks and
        // duplicates as serving keys; keys add persisted
        // header-unpresentable keys and exact-string
        // duplicates (` sk-x ` beside `sk-x`).
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\" sk-extra \", \"\", \"sk-extra\"]\n\
             [providers.auth]\nsecret = \"sk-main\"\nsecrets = [\" sk-main \", \"sk-two\"]\n\
             api_keys = [\"sk-two\", \"  \"]\n",
        )
        .unwrap();
        let (keys, source, _) = serving_keys(cfg.providers.first(), None).unwrap();
        assert_eq!(
            keys,
            vec!["sk-main", "sk-two", "sk-extra"],
            "pool order/dedup"
        );
        assert_eq!(source, "config file");

        let runtime: vibe_router_storage::RuntimeProvider =
            serde_json::from_value(serde_json::json!({
                "id": "p",
                "base_url": "https://x.test/v1",
                "auth_secret": " sk-main ",
                "api_keys": ["sk-main", "", " sk-two ", "sk-two"],
            }))
            .unwrap();
        let (keys, source, _) = serving_keys(None, Some(&runtime)).unwrap();
        assert_eq!(keys, vec!["sk-main", "sk-two"]);
        assert_eq!(source, "runtime store");

        // Add validation mirrors config: unpresentable
        // literals and empty references refuse, references
        // and padded literals pass trimmed.
        for bad in [
            "sk two", "sk\ttwo", "sk-é", "env:", "file: ", "",
            // Wave 88 batch A: a name that cannot exist
            // never resolves, as in config load.
            "env:A=B", "env:1KEY",
        ] {
            assert!(
                validate_provider_key_add(bad).is_err(),
                "{bad:?} must refuse"
            );
        }
        assert_eq!(validate_provider_key_add("  sk-good  ").unwrap(), "sk-good");
        assert_eq!(
            validate_provider_key_add("env:FAKE_KEY").unwrap(),
            "env:FAKE_KEY"
        );

        // Merge dedups on the trimmed value and normalizes
        // the stored pool, so the reported total is honest.
        let mut rp = runtime.clone();
        assert_eq!(
            merge_provider_key(&mut rp, " sk-two "),
            KeyAddOutcome::AlreadyExists
        );
        assert_eq!(rp.api_keys, vec!["sk-main", "sk-two"]);
        assert!(rp.auth_secret.is_none(), "lone secret folded into the pool");
        assert_eq!(
            merge_provider_key(&mut rp, "sk-three"),
            KeyAddOutcome::Added
        );
        assert_eq!(rp.api_keys, vec!["sk-main", "sk-two", "sk-three"]);
    }

    #[test]
    fn alias_set_validates_before_creating_db_wave84() {
        // Wave 84 batch C: alias set opened/migrated the DB
        // before validating, so an invalid alias created
        // the database file behind its error; success also
        // omitted the restart note siblings print.
        let dir = temp_dir("alias-validate-first");
        let db = dir.join("vr.db");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!(
                "[storage]\nsqlite_path = \"{}\"\n\
                 [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
                 [[providers.models]]\nid = \"m\"\n",
                db.display()
            ),
        )
        .unwrap();
        let args = CommonArgs {
            config: config.clone(),
            json: false,
        };
        let err = cmd_alias_set("bad/name".into(), "p/m".into(), args.clone()).unwrap_err();
        assert!(format!("{err:#}").contains("cannot contain"), "{err:#}");
        assert!(!db.exists(), "invalid alias must not create the database");
        let err = cmd_alias_set("ok".into(), "nope/nothing".into(), args.clone()).unwrap_err();
        assert!(format!("{err:#}").contains("does not resolve"), "{err:#}");
        assert!(
            !db.exists(),
            "unresolvable target must not create the database"
        );

        cmd_alias_set("fast".into(), "p/m".into(), args.clone()).unwrap();
        assert!(db.exists(), "valid alias persists");
        // Chaining through the stored alias still validates
        // (read-only stored read, not a config-only guess).
        cmd_alias_set("faster".into(), "fast".into(), args).unwrap();

        let message = alias_set_message(None, "fast", "p/m", "/tmp/vr.db");
        assert!(message.contains("Restart the server to apply"), "{message}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn mcp_set_alias_validates_before_creating_db_wave84() {
        // Wave 84 batch D (batch C leftover): the MCP
        // set_alias tool opened the shared write backend
        // (creating/migrating the database) before
        // validating, so an invalid alias left a created
        // database behind its error. Validate first,
        // reading stored aliases read-only so chaining
        // through a stored alias still resolves.
        let cli = mcp_cli();
        let db = PathBuf::from(&cli.cfg.storage.sqlite_path);
        assert!(!db.exists(), "fixture db must start absent");
        let (out, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_set_alias",
            &serde_json::json!({"alias": "bad/name", "target": "good/m"}),
            &[],
        )
        .await;
        assert!(is_error && out.contains("cannot contain"), "{out}");
        assert!(!db.exists(), "invalid alias must not create the database");
        let (out, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_set_alias",
            &serde_json::json!({"alias": "ok", "target": "nope/nothing"}),
            &[],
        )
        .await;
        assert!(is_error && out.contains("does not resolve"), "{out}");
        assert!(
            !db.exists(),
            "unresolvable target must not create the database"
        );
        let (out, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_set_alias",
            &serde_json::json!({"alias": "fast", "target": "good/m"}),
            &[],
        )
        .await;
        assert!(!is_error && out.starts_with("Success"), "{out}");
        assert!(db.exists(), "valid alias persists");
        // Chaining through the stored alias still works.
        let (out, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_set_alias",
            &serde_json::json!({"alias": "faster", "target": "fast"}),
            &[],
        )
        .await;
        assert!(!is_error && out.starts_with("Success"), "{out}");
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn discovery_banner_warns_whenever_on_wave84() {
        // Wave 84 batch C: discovery warned only in the
        // zero-providers notice. With providers configured
        // it must still name the trusted-LAN boundary; the
        // default itself is unchanged.
        let cfg =
            AppConfig::parse_str("[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n")
                .unwrap();
        assert!(
            cfg.server.auto_discover_local,
            "default unchanged (owner decision)"
        );
        let warning = discovery_banner_warning(&cfg).expect("discovery on warns");
        assert!(warning.contains("unauthenticated"), "{warning}");
        assert!(warning.contains("trusted LAN"), "{warning}");
        assert!(warning.contains("auto_discover_local = false"), "{warning}");

        let cfg = AppConfig::parse_str("[server]\nauto_discover_local = false\n").unwrap();
        assert!(
            discovery_banner_warning(&cfg).is_none(),
            "discovery off is silent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn docker_entrypoint_serve_gate_and_mode_wave84() {
        // Wave 84 batch C: the entrypoint planted the open
        // default config for non-serve commands naming the
        // path, and created it world-readable. Run the real
        // script (config path redirected into a temp dir,
        // stub binary on PATH) through the invocation forms.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = std::fs::read_to_string(root.join("docker-entrypoint.sh")).unwrap();
        assert!(script.contains("umask 077"), "{script}");
        assert!(script.contains("chmod 600"), "{script}");

        let dir = temp_dir("entrypoint-gate");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("vibe-router");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run = |name: &str, argv: &[&str]| -> Option<u32> {
            let case = dir.join(name);
            std::fs::create_dir_all(&case).unwrap();
            let config = case.join("vibe-router.toml");
            let local = script.replace("/data/vibe-router.toml", &config.display().to_string());
            let entry = case.join("entrypoint.sh");
            std::fs::write(&entry, local).unwrap();
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let dotted = format!("{}/./vibe-router.toml", case.display());
            let slashed = format!("{}//vibe-router.toml", case.display());
            let argv: Vec<String> = argv
                .iter()
                .map(|a| {
                    a.replace("DOTTEDCONFIG", &dotted)
                        .replace("SLASHCONFIG", &slashed)
                        .replace("CONFIG", &config.display().to_string())
                })
                .collect();
            let status = std::process::Command::new("sh")
                .arg(&entry)
                .args(&argv)
                .env("PATH", path)
                .status()
                .unwrap();
            assert!(status.success(), "{name}: entrypoint failed");
            config
                .exists()
                .then(|| std::fs::metadata(&config).unwrap().permissions().mode() & 0o777)
        };

        // Image CMD form and implicit-serve form create, 600.
        assert_eq!(
            run(
                "cmd",
                &["serve", "--host", "0.0.0.0", "--port", "20128", "--config", "CONFIG"]
            ),
            Some(0o600),
            "image CMD form creates restrictively"
        );
        assert_eq!(
            run("implicit", &["--config", "CONFIG", "--host", "0.0.0.0"]),
            Some(0o600),
            "implicit serve creates restrictively"
        );
        assert_eq!(
            run("attached", &["serve", "-p20128", "-cCONFIG"]),
            Some(0o600),
            "attached short forms create"
        );
        assert_eq!(
            run(
                "equals",
                &["--port=20128", "--config=CONFIG", "--profile=vps"]
            ),
            Some(0o600),
            "equals forms create"
        );
        // Wave 88 batch A: the binary trims the profile
        // value and loads a dotted spelling of the default
        // config path, so the gate mirrors both instead of
        // refusing to plant for a serve form that then dies
        // on the missing explicit config.
        assert_eq!(
            run(
                "padded-profile",
                &["serve", "--profile", " vps ", "--config", "CONFIG"]
            ),
            Some(0o600),
            "padded profile creates"
        );
        assert_eq!(
            run(
                "padded-profile-equals",
                &["--profile=\tvps\t", "--config", "CONFIG"]
            ),
            Some(0o600),
            "tab-padded profile creates"
        );
        assert_eq!(
            run("dotted-config", &["serve", "--config", "DOTTEDCONFIG"]),
            Some(0o600),
            "dotted default path creates"
        );
        assert_eq!(
            run("dotted-config-equals", &["--config=DOTTEDCONFIG"]),
            Some(0o600),
            "dotted default path (equals form) creates"
        );
        assert_eq!(
            run("slash-config", &["serve", "-c", "SLASHCONFIG"]),
            Some(0o600),
            "double-slash default path creates"
        );
        // Wave 89 batch C: valid_host mirrors the binary's
        // valid_bind_host — underscore labels and one
        // trailing root dot are valid serve forms, and
        // clap's -c=/-p= spellings name the same values.
        for (name, argv) in [
            (
                "underscore-host",
                vec!["serve", "--host", "my_host", "--config", "CONFIG"],
            ),
            (
                "underscore-service-host",
                vec!["serve", "--host", "_service.local", "--config", "CONFIG"],
            ),
            (
                "trailing-dot-host",
                vec!["serve", "--host", "localhost.", "--config", "CONFIG"],
            ),
            (
                "ipv4-host",
                vec!["serve", "--host", "192.168.1.20", "--config", "CONFIG"],
            ),
            (
                "bracketed-ipv6-host",
                vec!["serve", "--host", "[::1]", "--config", "CONFIG"],
            ),
            (
                "ipv4-tail-ipv6-host",
                vec!["serve", "--host", "::ffff:1.2.3.4", "--config", "CONFIG"],
            ),
            ("short-equals", vec!["serve", "-p=20128", "-c=CONFIG"]),
        ] {
            assert_eq!(run(name, &argv), Some(0o600), "{name} creates");
        }
        // Non-serve commands naming the path create nothing.
        for (name, argv) in [
            ("validate", vec!["config", "validate", "--config", "CONFIG"]),
            ("models", vec!["models", "--config", "CONFIG"]),
            ("global-models", vec!["-c", "CONFIG", "models"]),
            ("help", vec!["--help"]),
            ("serve-help", vec!["serve", "--help", "--config", "CONFIG"]),
            ("status", vec!["status", "--config", "CONFIG"]),
            // Wave 85 batch B: invalid serve-like forms the
            // binary refuses must not plant the open config.
            ("dup-serve", vec!["serve", "serve", "--config", "CONFIG"]),
            ("serve-json", vec!["serve", "--json", "--config", "CONFIG"]),
            ("implicit-json", vec!["--json", "--config", "CONFIG"]),
            (
                "bad-port",
                vec!["serve", "--port", "abc", "--config", "CONFIG"],
            ),
            (
                "port-zero",
                vec!["serve", "--port", "0", "--config", "CONFIG"],
            ),
            (
                "port-big",
                vec!["serve", "--port=99999", "--config", "CONFIG"],
            ),
            (
                "port-attached-bad",
                vec!["serve", "-p20128x", "--config", "CONFIG"],
            ),
            (
                "dup-config",
                vec!["serve", "--config", "CONFIG", "--config", "CONFIG"],
            ),
            (
                "dup-config-other",
                vec!["serve", "--config", "CONFIG", "-c", "other.toml"],
            ),
            (
                "dup-host",
                vec![
                    "serve",
                    "--host",
                    "0.0.0.0",
                    "--host",
                    "127.0.0.1",
                    "--config",
                    "CONFIG",
                ],
            ),
            (
                "dup-port",
                vec![
                    "serve", "-p", "20128", "--port", "20129", "--config", "CONFIG",
                ],
            ),
            (
                "missing-port-value",
                vec!["serve", "--config", "CONFIG", "--port"],
            ),
            (
                "missing-config-value",
                vec!["serve", "--config", "CONFIG", "--config"],
            ),
            ("config-before-serve", vec!["--config", "CONFIG", "serve"]),
            (
                "host-before-serve",
                vec!["--host", "0.0.0.0", "serve", "--config", "CONFIG"],
            ),
            (
                "bad-profile",
                vec!["serve", "--profile", "bogus", "--config", "CONFIG"],
            ),
            ("empty-host", vec!["serve", "--host=", "--config", "CONFIG"]),
            (
                "padded-bad-profile",
                vec!["serve", "--profile", " bogus ", "--config", "CONFIG"],
            ),
            (
                "dotted-validate",
                vec!["config", "validate", "--config", "DOTTEDCONFIG"],
            ),
            // Wave 89 batch C: host forms the binary refuses
            // (empty labels, invalid numeric-dotted) and a
            // bad -p= value must not plant the open default.
            (
                "empty-label-host",
                vec!["serve", "--host", "a..b", "--config", "CONFIG"],
            ),
            (
                "leading-dot-host",
                vec!["serve", "--host", ".localhost", "--config", "CONFIG"],
            ),
            (
                "double-trailing-dot-host",
                vec!["serve", "--host", "localhost..", "--config", "CONFIG"],
            ),
            (
                "bad-ipv4-host",
                vec!["serve", "--host", "999.1.1.1", "--config", "CONFIG"],
            ),
            (
                "short-numeric-host",
                vec!["serve", "--host", "1.2.3", "--config", "CONFIG"],
            ),
            (
                "trailing-dot-ipv4-host",
                vec!["serve", "--host", "1.2.3.4.", "--config", "CONFIG"],
            ),
            (
                "hyphen-edge-host",
                vec!["serve", "--host", "bad-.example", "--config", "CONFIG"],
            ),
            (
                "triple-colon-host",
                vec!["serve", "--host", ":::", "--config", "CONFIG"],
            ),
            (
                "nine-group-ipv6-host",
                vec!["serve", "--host", "1:2:3:4:5:6:7:8:9", "--config", "CONFIG"],
            ),
            (
                "bad-ipv4-tail-host",
                vec!["serve", "--host", "::ffff:999.1.1.1", "--config", "CONFIG"],
            ),
            (
                "short-equals-bad-port",
                vec!["serve", "-p=abc", "-c=CONFIG"],
            ),
        ] {
            assert_eq!(run(name, &argv), None, "{name} must not create the config");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn docker_entrypoint_bare_serve_plants_default_wave124() {
        // Wave 124 batch C: a CMD override naming no
        // config (`docker run vibe-router serve`, bare
        // flags, no arguments) planted nothing, so the
        // binary served its minimal empty config on
        // loopback — published port dead, healthcheck
        // green, a mounted /data config ignored from
        // any other working directory. A valid serve
        // form with no --config and no ./vibe-router.toml
        // in the working directory now plants the Docker
        // default and appends --config for it; an
        // operator config in the working directory wins
        // untouched, and an explicit other --config is
        // left to the binary's loud missing-file error.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = std::fs::read_to_string(root.join("docker-entrypoint.sh")).unwrap();
        let dir = temp_dir("entrypoint-bare-serve-wave124");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("vibe-router");
        std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$STUB_ARGV\"\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        // Returns (planted mode, stub argv lines).
        let run = |name: &str, argv: &[&str], cwd_config: bool| -> (Option<u32>, Vec<String>) {
            let case = dir.join(name);
            let data = case.join("data");
            let work = case.join("work");
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(&work).unwrap();
            if cwd_config {
                std::fs::write(work.join("vibe-router.toml"), "# operator config\n").unwrap();
            }
            let config = data.join("vibe-router.toml");
            let local = script.replace("/data/vibe-router.toml", &config.display().to_string());
            let entry = case.join("entrypoint.sh");
            std::fs::write(&entry, local).unwrap();
            let argv_file = case.join("argv.txt");
            let status = std::process::Command::new("sh")
                .arg(&entry)
                .args(argv)
                .current_dir(&work)
                .env("PATH", &path)
                .env("STUB_ARGV", &argv_file)
                .status()
                .unwrap();
            assert!(status.success(), "{name}: entrypoint failed");
            let mode = config
                .exists()
                .then(|| std::fs::metadata(&config).unwrap().permissions().mode() & 0o777);
            let seen = std::fs::read_to_string(&argv_file)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
            (mode, seen)
        };

        for (name, argv) in [
            ("bare-serve", vec!["serve", "--port", "20128"]),
            ("no-args", vec![]),
            ("implicit-flags", vec!["--port", "20128"]),
            ("bare-host", vec!["serve", "--host", "0.0.0.0"]),
        ] {
            let (mode, seen) = run(name, &argv, false);
            assert_eq!(mode, Some(0o600), "{name} plants the default");
            assert_eq!(
                seen.last().map(String::as_str),
                Some(
                    dir.join(name)
                        .join("data/vibe-router.toml")
                        .display()
                        .to_string()
                        .as_str()
                ),
                "{name} appends --config for the planted default: {seen:?}"
            );
            assert!(
                seen.iter().any(|a| a == "--config"),
                "{name} names --config: {seen:?}"
            );
        }
        // Operator config in the working directory wins:
        // nothing planted, argv untouched.
        let (mode, seen) = run("cwd-config", &["serve", "--port", "20128"], true);
        assert_eq!(mode, None, "cwd config: nothing planted");
        assert_eq!(
            seen,
            ["serve", "--port", "20128"],
            "cwd config: argv untouched"
        );
        // Explicit other config: no plant, no append.
        let (mode, seen) = run(
            "explicit-other",
            &["serve", "--config", "other.toml"],
            false,
        );
        assert_eq!(mode, None, "explicit other: nothing planted");
        assert_eq!(
            seen,
            ["serve", "--config", "other.toml"],
            "explicit other: argv untouched"
        );
        // Non-serve still plants nothing.
        let (mode, seen) = run("validate", &["config", "validate"], false);
        assert_eq!(mode, None, "validate: nothing planted");
        assert_eq!(seen, ["config", "validate"], "validate: argv untouched");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn proof_assignment_requires_four_roles_wave124() {
        // Wave 124 batch C: proof.sh judged assignment by
        // "some roles, all ready", so a stub answering a
        // single ready boss role scored "all roles ready"
        // and a full 9/9. The router always states exactly
        // boss/code/debug/chat; the single-role stub must
        // fail that step, the four-role twin still passes.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("proof-four-roles-wave124");
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let stub_for = |name: &str, roles: String| -> std::path::PathBuf {
            let bin = dir.join(name);
            std::fs::create_dir_all(&bin).unwrap();
            let script = format!(
                r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
case "$url" in
  */health/live|*/health/ready) out='{{"status":"ok"}}' ;;
  */v1/assignment) out='{{"roles":{roles}}}' ;;
  */v1/models) out='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}' ;;
  */api/usage/recent*) out='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null}}]}}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf 'data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}\n\ndata: [DONE]\n\n' > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}' ;;
    esac
    ;;
  */v1/responses) out='{{"status":"completed","incomplete_details":null,"output_text":"OK"}}' ;;
  */v1/messages) out='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"OK"}}]}}' ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
            );
            let curl_stub = bin.join("curl");
            std::fs::write(&curl_stub, script).unwrap();
            std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };
        let run_proof = |bin: &std::path::Path| -> (bool, String) {
            let path_env = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env("PATH", &path_env)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let one = format!(r#"{{"boss":{role}}}"#);
        let (ok, text) = run_proof(&stub_for("onebin", one));
        assert!(
            !ok && text.contains("FAIL assignment roles not all ready"),
            "single-role assignment must fail: {text}"
        );
        let four = format!(r#"{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}"#);
        let (ok, text) = run_proof(&stub_for("fourbin", four));
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "four-role honest proof still passes 9/9: {text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave125_wrong_roles_ready_body_loopback_spellings() {
        // Wave 125 batch C: (1) proof.sh judged content
        // without the message role, so a stub echoing
        // the prompt as a user-role completion, a
        // user-role Responses output, a user-role
        // Anthropic message carrying a thinking block,
        // and a user-role stream delta scored 9/9.
        // Only assistant text counts now (demo.sh
        // twins). (2) docker-healthcheck.sh deleted
        // every space in the ready body, so
        // {"status":"o k"} compacted into the exact
        // ready body and reported healthy; whitespace
        // now strips only outside JSON strings.
        // (3) install.sh/install.ps1 loopback-mirror
        // proxy bypass was a spelling pattern list: the
        // numeric spellings curl resolves to loopback
        // (2130706433, 0177.0.0.1, 0x7f000001, bare 0)
        // and zero-padded IPv6 forms went through the
        // environment proxy and the failure blamed
        // unpublished assets, while a hex overflow host
        // (0x100000000) read as a hostname and was
        // never range-judged. Judged by parsed value
        // now; a 127.* hostname keeps the proxy.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let dir = temp_dir("first-touch-wave125");
        let write_stub = |bin: &std::path::Path, name: &str, body: &str| {
            std::fs::create_dir_all(bin).unwrap();
            let stub = bin.join(name);
            std::fs::write(&stub, body).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path_with = |bin: &std::path::Path| {
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            )
        };

        // (1) Proof wrong-role stub must fail every
        // content step; the honest twin passes 9/9.
        let proof_stub = |name: &str, role: &str, responses: &str, block: &str| {
            let bin = dir.join(name);
            let role_obj =
                r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
            let script = format!(
                r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
case "$url" in
  */health/live|*/health/ready) out='{{"status":"ok"}}' ;;
  */v1/assignment) out='{{"roles":{{"boss":{role_obj},"code":{role_obj},"debug":{role_obj},"chat":{role_obj}}}}}' ;;
  */v1/models) out='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}' ;;
  */api/usage/recent*) out='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null}}]}}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf 'data: {{"choices":[{{"delta":{{"role":"{role}","content":"OK"}},"finish_reason":"stop"}}]}}\n\ndata: [DONE]\n\n' > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out='{{"choices":[{{"message":{{"role":"{role}","content":"OK"}},"finish_reason":"stop"}}]}}' ;;
    esac
    ;;
  */v1/responses) out='{responses}' ;;
  */v1/messages) out='{{"type":"message","role":"{role}","stop_reason":"end_turn","content":[{{"type":"{block}","text":"OK"}}]}}' ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
            );
            write_stub(&bin, "curl", &script);
            bin
        };
        let run_proof = |bin: &std::path::Path| -> (bool, String) {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env("PATH", path_with(bin))
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let wrong_responses = r#"{"status":"completed","output":[{"type":"message","role":"user","content":[{"type":"output_text","text":"OK"}]}]}"#;
        let (ok, text) = run_proof(&proof_stub("wrongbin", "user", wrong_responses, "thinking"));
        assert!(!ok, "wrong-role proof must fail: {text}");
        for step in [
            "FAIL completion",
            "FAIL responses",
            "FAIL messages",
            "FAIL stream",
        ] {
            assert!(text.contains(step), "want {step}: {text}");
        }
        let honest_responses =
            r#"{"status":"completed","incomplete_details":null,"output_text":"OK"}"#;
        let (ok, text) = run_proof(&proof_stub(
            "honestbin",
            "assistant",
            honest_responses,
            "text",
        ));
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        // demo.sh role twins (static: the demo beats
        // run against the real binary in the gate).
        let demo = read("examples/demo/demo.sh");
        assert!(
            demo.contains("message.get(\"role\") == \"assistant\"")
                && demo.contains("resp.get(\"role\") == \"assistant\""),
            "demo judges assistant roles"
        );

        // (2) Healthcheck exact ready body.
        let healthbin = dir.join("healthbin");
        write_stub(
            &healthbin,
            "curl",
            "#!/bin/sh\nprintf '%s' \"$HEALTH_BODY\"\n",
        );
        let cmdline = dir.join("cmdline");
        std::fs::write(
            &cmdline,
            b"vibe-router\x00serve\x00--host\x00127.0.0.1\x00--port\x0020198\x00",
        )
        .unwrap();
        let run_health = |body: &str| -> (bool, String) {
            let out = std::process::Command::new("sh")
                .arg(root.join("docker-healthcheck.sh"))
                .env("PATH", path_with(&healthbin))
                .env("HEALTH_BODY", body)
                .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                .env(
                    "VIBE_ROUTER_HEALTHCHECK_CONFIG",
                    dir.join("nonexistent.toml"),
                )
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_health(r#"{"status":"o k"}"#);
        assert!(!ok, "o k body is not ready: {text}");
        let (ok, text) = run_health(r#"{ "status" : "ok" }"#);
        assert!(ok, "spaced ready body still passes: {text}");
        let (ok, text) = run_health(r#"{"status":"ok","error":"x"}"#);
        assert!(!ok, "error beside ok is not ready: {text}");

        // (3) Installer loopback spellings bypass the
        // proxy by parsed value; remote hostnames and
        // a hex overflow are judged before download.
        let instbin = dir.join("instbin");
        write_stub(
            &instbin,
            "curl",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/curl_args.txt\"\nexit 1\n",
        );
        let run_install = |base: &str| -> (bool, String, String) {
            let args_file = instbin.join("curl_args.txt");
            std::fs::remove_file(&args_file).ok();
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("PATH", path_with(&instbin))
                .env("VIBE_ROUTER_VERSION", "1.0.0")
                .env("VIBE_ROUTER_BASE_URL", base)
                .env("VIBE_ROUTER_INSTALL_DIR", dir.join("inst"))
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
                std::fs::read_to_string(&args_file).unwrap_or_default(),
            )
        };
        for base in [
            "http://2130706433:9/dist",
            "http://0177.0.0.1:9/dist",
            "http://0x7f000001:9/dist",
            "http://0x7f.0.0.1:9/dist",
            "http://0:9/dist",
            "http://[0000::0001]:9/dist",
            "http://[0000:0000:0000:0000:0000:ffff:7f00:0001]:9/dist",
            "http://localhost:9/dist",
        ] {
            let (ok, text, args) = run_install(base);
            assert!(!ok, "stub download fails: {base}: {text}");
            assert!(
                args.lines().any(|line| line == "--noproxy"),
                "{base} bypasses proxy: {args}"
            );
        }
        for base in [
            "http://127.example.com:9/dist",
            "http://0x7f.example.com:9/dist",
            "http://192.168.1.1:9/dist",
            "http://[::ffff:192.168.1.1]:9/dist",
        ] {
            let (ok, text, args) = run_install(base);
            assert!(!ok, "stub download fails: {base}: {text}");
            assert!(
                !args.lines().any(|line| line == "--noproxy"),
                "{base} keeps the proxy: {args}"
            );
        }
        let (ok, text, args) = run_install("http://0x100000000:9/dist");
        assert!(
            !ok && text.contains("malformed authority") && args.is_empty(),
            "hex overflow refused before download: {text} args={args}"
        );
        // install.ps1 + proof.sh parity (static: no
        // PowerShell in this VM).
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("$NumericHostTotal") && install_ps1.contains("$Bytes[12] -eq 127"),
            "ps1 parsed loopback judgement"
        );
        let proof = read("scripts/proof.sh");
        assert!(
            proof.contains("is_numeric_host_spelling"),
            "proof hex numeric host judgement"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave127_proof_counts_installer_symlink_healthcheck_wildcard() {
        // Wave 127 batch C: (1) proof.sh counted junk
        // catalog figures as stated (tier false/{}/""
        // and latency "fast"/-5/true counted, duplicate
        // ids inflated the model count), let a fifth
        // invented ready role ride beside the four,
        // judged only choices[0] so a second error
        // choice PASSed, skipped a BOM-glued SSE error
        // frame and a non-list choices frame, and
        // SKIPped the usage step (exit 0) when a 200
        // completion carried no x-vibe-request-id.
        // (2) install.sh chmodded through a symlinked
        // staged binary, rewriting the link target's
        // permissions (600 -> 755), and its archive
        // download had no size cap. (3) the Docker
        // healthcheck mapped only the exact :: wildcard
        // to loopback, so an expanded unspecified bind
        // timed out against a healthy gateway.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let dir = temp_dir("first-touch-wave127");
        let write_stub = |bin: &std::path::Path, name: &str, body: &str| {
            std::fs::create_dir_all(bin).unwrap();
            let stub = bin.join(name);
            std::fs::write(&stub, body).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path_with = |bin: &std::path::Path| {
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            )
        };

        // (1) Proof hostile modes must fail; honest 9/9.
        let proofbin = dir.join("proofbin");
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ] && [ "$PROOF_STUB_MODE" != "noreqid" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
roles='{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}'
models='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}'
case "$PROOF_STUB_MODE" in
  badcatalog)
    models='{{"data":[{{"id":"a","tier":false,"latency_p50_ms":"fast"}},{{"id":"a","tier":{{}},"latency_p50_ms":-5}}]}}'
    ;;
  extrarole)
    roles='{{"boss":{role},"code":{role},"debug":{role},"chat":{role},"bogus":{role}}}'
    ;;
  secondchoice)
    completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}},{{"message":{{"role":"assistant","content":""}},"finish_reason":"error","error":{{"code":"x"}}}}]}}'
    ;;
esac
case "$url" in
  */health/live|*/health/ready) out='{{"status":"ok"}}' ;;
  */v1/assignment) out="{{\"roles\":$roles}}" ;;
  */v1/models) out="$models" ;;
  */api/usage/recent*) out='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null}}]}}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        case "$PROOF_STUB_MODE" in
          bomerror)
            printf '\357\273\277data: {{"error":{{"message":"boom"}}}}\n\ndata: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}\n\ndata: [DONE]\n\n' > "$outfile"
            ;;
          badchoices)
            printf 'data: {{"choices":{{"error":1}}}}\n\ndata: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}\n\ndata: [DONE]\n\n' > "$outfile"
            ;;
          *)
            printf 'data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}\n\ndata: [DONE]\n\n' > "$outfile"
            ;;
        esac
        printf '200'
        exit 0
        ;;
      *) out="$completion" ;;
    esac
    ;;
  */v1/responses) out='{{"status":"completed","incomplete_details":null,"output_text":"OK"}}' ;;
  */v1/messages) out='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"OK"}}]}}' ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
        );
        write_stub(&proofbin, "curl", &script);
        let run_proof = |mode: &str| -> (bool, String) {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env("PATH", path_with(&proofbin))
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            ("badcatalog", "FAIL catalog empty or malformed"),
            ("extrarole", "FAIL assignment roles not all ready"),
            ("secondchoice", "FAIL completion 200 but empty content"),
            ("bomerror", "FAIL stream verdict=error-frame"),
            ("badchoices", "FAIL stream verdict=error-frame"),
            ("noreqid", "FAIL usage row (completion 200 carried no"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh BOM + malformed-shape twins (static:
        // the demo beats run against the real binary in
        // the gate).
        let demo = read("examples/demo/demo.sh");
        assert!(
            demo.contains("line.startswith(\"\\ufeff\")")
                && demo.contains("assert isinstance(choices, list), frame")
                && demo.contains("assert isinstance(delta, dict), frame")
                && demo.contains("assert isinstance(content, str), frame"),
            "demo judges BOM and malformed stream shapes"
        );

        // (2) Installer: a symlinked staged binary must
        // not chmod its target; the archive download is
        // size-capped (install.ps1 parity is static: no
        // PowerShell in this VM).
        let install_sh = read("install.sh");
        assert!(
            install_sh.contains("--max-filesize 268435456"),
            "install.sh archive size cap"
        );
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("-gt 268435456")
                && install_ps1.contains("-gt 1048576")
                && install_ps1.contains("Test-Path $Staged -PathType Leaf"),
            "install.ps1 size caps and staged-leaf check"
        );
        let mirror = dir.join("mirror");
        let dist = mirror.join("dist");
        let layout = mirror.join("layout");
        let arch_part = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            other => panic!("unsupported test arch {other}"),
        };
        let os_part = match std::env::consts::OS {
            "linux" => "unknown-linux-gnu",
            "macos" => "apple-darwin",
            other => panic!("unsupported test os {other}"),
        };
        let pkg = format!("vibe-router-1.0.0-{arch_part}-{os_part}");
        std::fs::create_dir_all(layout.join(&pkg)).unwrap();
        std::fs::create_dir_all(&dist).unwrap();
        let victim = mirror.join("victim.sh");
        std::fs::write(&victim, "#!/bin/sh\necho \"vibe-router 1.0.0\"\n").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&victim, layout.join(&pkg).join("vibe-router")).unwrap();
        let archive = dist.join(format!("{pkg}.tar.gz"));
        let status = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&layout)
            .arg(&pkg)
            .status()
            .unwrap();
        assert!(status.success(), "fixture archive builds");
        let hash_out = std::process::Command::new("sha256sum")
            .arg(&archive)
            .output()
            .unwrap();
        assert!(hash_out.status.success(), "fixture hash");
        let hash = String::from_utf8_lossy(&hash_out.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        std::fs::write(
            dist.join("checksums.txt"),
            format!("{hash}  {pkg}.tar.gz\n"),
        )
        .unwrap();
        let install_dir = mirror.join("install");
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", format!("file://{}", dist.display()))
            .env("VIBE_ROUTER_INSTALL_DIR", &install_dir)
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "symlink-archive install: {text}");
        assert_eq!(
            std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o600,
            "link target permissions untouched: {text}"
        );
        assert!(
            install_dir.join("vibe-router").exists(),
            "binary installed from the staged copy: {text}"
        );

        // (3) Healthcheck expanded unspecified wildcard
        // probes loopback; a malformed all-zero spelling
        // does not.
        let healthbin = dir.join("healthbin");
        write_stub(
            &healthbin,
            "curl",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args.txt\"\nprintf '{\"status\":\"ok\"}'\n",
        );
        let run_health = |host: &str| -> String {
            let cmdline = dir.join("cmdline");
            std::fs::write(
                &cmdline,
                format!(
                    "vibe-router\0serve\0--host\0{host}\0--port\0{port}\0",
                    port = 20198
                ),
            )
            .unwrap();
            let out = std::process::Command::new("sh")
                .arg(root.join("docker-healthcheck.sh"))
                .env("PATH", path_with(&healthbin))
                .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                .env(
                    "VIBE_ROUTER_HEALTHCHECK_CONFIG",
                    dir.join("nonexistent.toml"),
                )
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "healthcheck {host}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            std::fs::read_to_string(healthbin.join("args.txt")).unwrap()
        };
        for host in [
            "[0:0:0:0:0:0:0:0]",
            "0000::",
            "::0.0.0.0",
            "0:0:0:0:0:0:0:0",
        ] {
            let args = run_health(host);
            assert!(
                args.contains("http://[::1]:20198/health/ready"),
                "{host} probes loopback: {args}"
            );
        }
        let args = run_health("[0:0:0]");
        assert!(
            args.contains("http://[0:0:0]:20198/health/ready"),
            "malformed all-zero spelling is not the wildcard: {args}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave128_proof_terminal_labels_figures() {
        // Wave 128 batch C: proof.sh judged terminal
        // labels by denylist, so a stub stating
        // finish_reason/stop_reason "banana" beside
        // plausible content (chat, messages, and the
        // stream) scored a full 9/9; only the clean
        // terminal labels each surface actually emits
        // count now. The catalog latency figure
        // accepted Infinity (Python's json parses it,
        // and inf >= 0), counting a junk figure as
        // stated; an Anthropic error block beside a
        // text block passed the messages step; and an
        // assignment stating
        // offline_fallback_recommended true beside
        // four ready roles passed, a combination the
        // router never emits (the flag is true only
        // when core roles are down). demo.sh carries
        // the same allowlists (static twins).
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave128");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
assign='{{"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
models='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}'
messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"OK"}}]}}'
finish=stop
case "$PROOF_STUB_MODE" in
  infinity)
    models='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":Infinity}}]}}'
    ;;
  banana)
    completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"banana"}}]}}'
    messages='{{"type":"message","role":"assistant","stop_reason":"banana","content":[{{"type":"text","text":"OK"}}]}}'
    finish=banana
    ;;
  errblock)
    messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"error","error":{{"type":"api_error"}}}},{{"type":"text","text":"OK"}}]}}'
    ;;
  fallback)
    assign='{{"offline_fallback_recommended":true,"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
    ;;
esac
case "$url" in
  */health/live|*/health/ready) out='{{"status":"ok"}}' ;;
  */v1/assignment) out="$assign" ;;
  */v1/models) out="$models" ;;
  */api/usage/recent*) out='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null}}]}}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf 'data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"%s"}}]}}\n\ndata: [DONE]\n\n' "$finish" > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out="$completion" ;;
    esac
    ;;
  */v1/responses) out='{{"status":"completed","incomplete_details":null,"output_text":"OK"}}' ;;
  */v1/messages) out="$messages" ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
        );
        let stub = bin.join("curl");
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| -> (bool, String) {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            ("infinity", "FAIL catalog empty or malformed"),
            ("banana", "FAIL completion 200 but empty content"),
            ("errblock", "FAIL messages 200 but empty text"),
            ("fallback", "FAIL assignment roles not all ready"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        let (_, text) = run_proof("banana");
        for step in ["FAIL messages", "FAIL stream"] {
            assert!(text.contains(step), "banana want {step}: {text}");
        }
        // demo.sh allowlist twins (static: the demo
        // beats run against the real binary in the
        // gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        assert!(
            demo.contains("\"stop\", \"tool_calls\", \"function_call\"")
                && demo.contains("\"end_turn\", \"stop_sequence\", \"tool_use\""),
            "demo judges clean terminal labels by allowlist"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave129_proof_basis_invisible_dupkeys() {
        // Wave 129 batch C: proof.sh judged the
        // assignment readiness basis by non-emptiness,
        // so a stub stating basis "banana" (or
        // "cooling" with a retry-after) beside status
        // ready scored a full 9/9; a ready role only
        // ever carries observed_success /
        // observed_success_not_ready_member /
        // evidence_unavailable / never_observed, and
        // its tier/quality_score are stated figures
        // (tier banana / quality 99 beside ready also
        // passed). Invisible-only content (NBSP on
        // completion/messages, ZWSP on every surface
        // including the stream) counted as text, the
        // unicode twin of the wave-121 blank stub.
        // Duplicate JSON keys judged last-wins, so
        // {"status":"error","status":"ok"} and an
        // error envelope overwritten by "error":null
        // beside a content_filter overwritten by
        // "stop" scored 9/9. A Responses output item
        // stating status incomplete beside a completed
        // top level and output_text passed, and a
        // health body stating reason draining beside
        // status ok passed both probes. demo.sh
        // content_of judged only choices[0], so a
        // second choice stating error/content_filter
        // beside the exact expected content completed
        // the demo (the wave-127 proof twin).
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave129");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
assign='{{"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
models='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}'
responses='{{"status":"completed","incomplete_details":null,"output_text":"OK"}}'
messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"OK"}}]}}'
health='{{"status":"ok"}}'
stream_content='OK'
case "$PROOF_STUB_MODE" in
  basis)
    role='{{"model":"m","status":"ready","readiness":{{"basis":"banana"}}}}'
    assign="{{\"roles\":{{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}}}"
    ;;
  basis_cooling)
    role='{{"model":"m","status":"ready","readiness":{{"basis":"cooling","retry_after_secs":30}}}}'
    assign="{{\"roles\":{{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}}}"
    ;;
  tierjunk)
    role='{{"model":"m","status":"ready","tier":"banana","quality_score":99,"readiness":{{"basis":"observed_success"}}}}'
    assign="{{\"roles\":{{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}}}"
    ;;
  nbsp)
    completion='{{"choices":[{{"message":{{"role":"assistant","content":"\u00a0"}},"finish_reason":"stop"}}]}}'
    responses='{{"status":"completed","output_text":"\u00a0"}}'
    messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"\u00a0"}}]}}'
    ;;
  zwsp)
    completion='{{"choices":[{{"message":{{"role":"assistant","content":"\u200b"}},"finish_reason":"stop"}}]}}'
    responses='{{"status":"completed","output_text":"\u200b"}}'
    messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"\u200b"}}]}}'
    stream_content='\u200b'
    ;;
  dupkey)
    health='{{"status":"error","status":"ok"}}'
    completion='{{"error":{{"code":"x"}},"error":null,"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"content_filter","finish_reason":"stop"}}]}}'
    ;;
  resp_item_failed)
    responses='{{"status":"completed","output_text":"OK","output":[{{"type":"message","role":"assistant","status":"incomplete","content":[{{"type":"output_text","text":"OK"}}]}}]}}'
    ;;
  health_reason)
    health='{{"status":"ok","reason":"draining"}}'
    ;;
esac
case "$url" in
  */health/live|*/health/ready) out="$health" ;;
  */v1/assignment) out="$assign" ;;
  */v1/models) out="$models" ;;
  */api/usage/recent*) out='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null}}]}}' ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf 'data: {{"choices":[{{"delta":{{"role":"assistant","content":"%s"}},"finish_reason":"stop"}}]}}\n\ndata: [DONE]\n\n' "$stream_content" > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out="$completion" ;;
    esac
    ;;
  */v1/responses) out="$responses" ;;
  */v1/messages) out="$messages" ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
        );
        let stub = bin.join("curl");
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| -> (bool, String) {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            ("basis", "FAIL assignment roles not all ready"),
            ("basis_cooling", "FAIL assignment roles not all ready"),
            ("tierjunk", "FAIL assignment roles not all ready"),
            ("nbsp", "FAIL completion 200 but empty content"),
            ("zwsp", "FAIL completion 200 but empty content"),
            ("dupkey", "FAIL health/live"),
            ("resp_item_failed", "FAIL responses 200 but empty text"),
            ("health_reason", "FAIL health/live"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        let (_, text) = run_proof("nbsp");
        assert!(
            text.contains("FAIL messages 200 but empty text"),
            "nbsp messages must fail: {text}"
        );
        let (_, text) = run_proof("zwsp");
        for step in ["FAIL responses", "FAIL messages", "FAIL stream"] {
            assert!(text.contains(step), "zwsp want {step}: {text}");
        }
        let (_, text) = run_proof("dupkey");
        assert!(
            text.contains("FAIL completion 200 but empty content"),
            "dupkey completion must fail: {text}"
        );
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate): every
        // stated choice is judged, and duplicate keys
        // never judge last-wins.
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        assert!(
            demo.contains("for other in resp[\"choices\"][1:]:"),
            "demo judges every stated choice"
        );
        assert!(
            demo.contains("object_pairs_hook=strict_object"),
            "demo rejects duplicate JSON keys"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave130_proof_figures_invisible_stream() {
        // Wave 130 batch C: proof.sh judged only tier /
        // latency in the catalog and tier / quality in
        // the assignment, so a stub stating catalog
        // object "banana", quality_score 99,
        // success_rate 5, samples -3 with successes
        // above samples, context_length -1, free
        // "banana" and negative prices — or assignment
        // context_window "banana", a non-boolean
        // context_window_defaulted and offer "banana"
        // beside four ready roles — scored a full 9/9.
        // The wave-129 invisible set missed format
        // controls (U+206A), variation selectors,
        // braille blank and Hangul fillers, which
        // counted as text on every surface. Content
        // after a clean stream finish_reason, a usage
        // row stating another requested_model / an
        // embeddings operation / negative figures,
        // object "banana" with negative usage on the
        // completion / responses / messages surfaces,
        // health ok/ready/alive false beside status
        // ok, and a second choice whose content is a
        // number all scored 9/9 too. demo.sh judged
        // duplicate keys last-wins on its models /
        // identity beats and only data[0] on the
        // embeddings beat.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave130");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs"
fi
assign='{{"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
models='{{"data":[{{"id":"m","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}'
responses='{{"status":"completed","incomplete_details":null,"output_text":"OK"}}'
messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"OK"}}]}}'
health='{{"status":"ok"}}'
usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null}}]}}'
stream='data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}

data: [DONE]

'
case "$PROOF_STUB_MODE" in
  catalog_figs)
    models='{{"data":[{{"id":"m","object":"banana","tier":"strong","latency_p50_ms":1,"quality_score":99,"success_rate":5,"samples":-3,"success_samples":99,"context_length":-1,"max_output":"banana","free":"banana","price_micros":{{"prompt":-5,"completion":-1}}}}]}}'
    ;;
  assign_figs)
    role='{{"model":"m","status":"ready","context_window":"banana","context_window_defaulted":"banana","offer":"banana","readiness":{{"basis":"observed_success"}}}}'
    assign="{{\\"roles\\":{{\\"boss\\":$role,\\"code\\":$role,\\"debug\\":$role,\\"chat\\":$role}}}}"
    ;;
  invisible2)
    completion='{{"choices":[{{"message":{{"role":"assistant","content":"\u206a\ufe0f\u2800\u3164"}},"finish_reason":"stop"}}]}}'
    responses='{{"status":"completed","output_text":"\u206a\ufe0f\u2800\u3164"}}'
    messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"\u206a\ufe0f\u2800\u3164"}}]}}'
    stream='data: {{"choices":[{{"delta":{{"role":"assistant","content":"\u206a\ufe0f\u2800\u3164"}},"finish_reason":"stop"}}]}}

data: [DONE]

'
    ;;
  stream_after_finish)
    stream='data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}

data: {{"choices":[{{"delta":{{"content":"MORE"}},"finish_reason":null}}]}}

data: [DONE]

'
    ;;
  usage_figs)
    usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null,"requested_model":"other","operation":"embeddings","prompt_tokens":-5,"completion_tokens":-1,"latency_ms":-9,"failovers":-2}}]}}'
    ;;
  object_labels)
    completion='{{"object":"banana","usage":{{"prompt_tokens":-5,"completion_tokens":-1,"total_tokens":-6}},"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}'
    responses='{{"object":"banana","status":"completed","output_text":"OK"}}'
    messages='{{"type":"message","role":"assistant","stop_reason":"end_turn","usage":{{"input_tokens":-5,"output_tokens":-1}},"content":[{{"type":"text","text":"OK"}}]}}'
    ;;
  health_extra)
    health='{{"status":"ok","ready":false,"ok":false,"alive":false}}'
    ;;
  second_choice_junk)
    completion='{{"choices":[{{"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}},{{"message":{{"role":"assistant","content":123}},"finish_reason":"stop"}}]}}'
    ;;
esac
case "$url" in
  */health/live|*/health/ready) out="$health" ;;
  */v1/assignment) out="$assign" ;;
  */v1/models) out="$models" ;;
  */api/usage/recent*) out="$usage" ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf '%s' "$stream" > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out="$completion" ;;
    esac
    ;;
  */v1/responses) out="$responses" ;;
  */v1/messages) out="$messages" ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
        );
        let stub = bin.join("curl");
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| -> (bool, String) {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            ("catalog_figs", "FAIL catalog empty or malformed"),
            ("assign_figs", "FAIL assignment roles not all ready"),
            ("invisible2", "FAIL completion 200 but empty content"),
            ("stream_after_finish", "FAIL stream verdict=error-frame"),
            ("usage_figs", "FAIL usage row lookup status=200"),
            ("object_labels", "FAIL completion 200 but empty content"),
            ("health_extra", "FAIL health/live"),
            (
                "second_choice_junk",
                "FAIL completion 200 but empty content",
            ),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        let (_, text) = run_proof("invisible2");
        for step in ["FAIL responses", "FAIL messages", "FAIL stream"] {
            assert!(text.contains(step), "invisible2 want {step}: {text}");
        }
        let (_, text) = run_proof("object_labels");
        for step in ["FAIL responses", "FAIL messages"] {
            assert!(text.contains(step), "object_labels want {step}: {text}");
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        assert!(
            demo.matches("object_pairs_hook=strict_object").count() >= 7,
            "demo rejects duplicate keys on models/identity beats too"
        );
        assert!(
            demo.contains("for entry in resp[\"data\"]:"),
            "demo judges every embeddings entry"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave131_proof_labels_figures_headers() {
        // Wave 131 batch C: the wave-130 figure judging
        // still left the labels and figures around the
        // judged ones unjudged, and every shape below
        // scored a full 9/9 against a hostile stub:
        // catalog top-level object "banana" / has_more
        // "banana" with numeric owned_by/name/
        // quality_source, string capabilities, negative
        // unit prices and a string data_policy;
        // assignment offline_fallback "banana" (not
        // True, so it passed) with negative readiness
        // ages; health healthy false / degraded /
        // draining true beside status ok; completion /
        // responses / messages numeric id/model,
        // created -1, a usage total that is not the
        // sum of its sides, negative usage cost, a
        // negative choice index and tool_calls
        // "banana"; an invented responses output item
        // and an output_text contradicting the output
        // items; stream content under an invented SSE
        // event name with numeric frame id/model and
        // negative usage on the usage frame; a usage
        // row stating status 200.0, streamed true for
        // a non-streamed completion, cache reads above
        // the prompt total, beside a second row for
        // the same request_id stating 500; invisible-
        // only assignment model / catalog id; and a
        // served completion with no
        // x-vibe-router-provider header (the wave-127
        // request-id twin). demo.sh carried the same
        // gaps on its models/completion/stream/
        // messages/embeddings beats and judged the
        // dashboard by title alone.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave131");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
if [ -n "$hdrs" ]; then
  case "$PROOF_STUB_MODE" in
    no_provider_hdr)
      printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\n' > "$hdrs" ;;
    *)
      printf 'x-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n' > "$hdrs" ;;
  esac
fi
assign='{{"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
models='{{"object":"list","data":[{{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{{"index":0,"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}}}'
responses='{{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{{"type":"message","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"OK"}}]}}],"output_text":"OK","usage":{{"input_tokens":5,"output_tokens":1,"total_tokens":6}}}}'
messages='{{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{{"type":"text","text":"OK"}}],"usage":{{"input_tokens":5,"output_tokens":1}}}}'
health='{{"status":"ok"}}'
usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat"}}]}}'
stream='data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{{"index":0,"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}

data: [DONE]

'
case "$PROOF_STUB_MODE" in
  catalog_top)
    models='{{"object":"banana","has_more":"banana","first_id":123,"data":[{{"id":"m","object":"model","owned_by":123,"name":123,"capabilities":"banana","unit_price_micros":{{"image":-5,"speech_char":"x"}},"quality_source":123,"effort_levels":"banana","models":[123],"data_policy":"banana","observed_limit":{{"reset_in_ms":-5}}}}]}}'
    ;;
  assign_extra)
    role='{{"model":"m","status":"ready","recommended_ticket_size":123,"offer":{{"type":"free_tier","grant_tokens_total":null,"note":123}},"readiness":{{"basis":"observed_success","last_success_age_secs":-5,"last_error_status":"banana","last_error_age_secs":-1}}}}'
    assign="{{\\"roles\\":{{\\"boss\\":$role,\\"code\\":$role,\\"debug\\":$role,\\"chat\\":$role}},\\"refreshed_at\\":123,\\"catalog_replay_pending\\":\\"banana\\",\\"offline_fallback_recommended\\":\\"banana\\"}}"
    ;;
  health_extra2)
    health='{{"status":"ok","healthy":false,"degraded":true,"draining":true}}'
    ;;
  completion_figs)
    completion='{{"id":123,"object":"chat.completion","created":-1,"model":123,"system_fingerprint":123,"choices":[{{"index":-1,"message":{{"role":"assistant","content":"OK","tool_calls":"banana"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":999,"cost_micros":-5,"cost":-1}}}}'
    ;;
  responses_figs)
    responses='{{"id":123,"object":"response","created_at":-1,"model":123,"status":"completed","output":[{{"type":"banana"}},{{"type":"message","role":"assistant","status":"completed","content":[{{"type":"banana","text":123}},{{"type":"output_text","text":"OK"}}]}}],"output_text":"OK","usage":{{"input_tokens":5,"output_tokens":1,"total_tokens":999}}}}'
    ;;
  responses_mismatch)
    responses='{{"status":"completed","output":[{{"type":"message","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"DIFFERENT"}}]}}],"output_text":"OK"}}'
    ;;
  messages_figs)
    messages='{{"id":123,"type":"message","role":"assistant","model":123,"stop_reason":"end_turn","stop_sequence":123,"content":[{{"type":"text","text":123}},{{"type":"text","text":"OK"}}],"usage":{{"input_tokens":5,"output_tokens":1}}}}'
    ;;
  stream_figs)
    stream='event: banana
data: {{"id":123,"object":"chat.completion.chunk","created":-1,"model":123,"type":"banana","choices":[{{"index":-1,"delta":{{"role":"assistant","content":123}},"finish_reason":null}}]}}

data: {{"choices":[{{"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}

data: {{"choices":[],"usage":{{"prompt_tokens":-5,"completion_tokens":-1,"total_tokens":-6}}}}

data: [DONE]

'
    ;;
  usage_figs2)
    usage='{{"rows":[{{"request_id":"req-1","status":200.0,"error_code":null,"requested_model":"m","operation":"chat","id":-1,"served_model":123,"provider":123,"combo":123,"trace_id":123,"tags":"banana","images_returned":-1,"route":"banana","streamed":true,"prompt_tokens":5,"cache_read_input_tokens":99,"latency_ms":10,"ttft_ms":9999}},{{"request_id":"req-1","status":500,"error_code":"boom"}}]}}'
    ;;
  invisible_ids)
    role='{{"model":"\u206a","status":"ready","readiness":{{"basis":"observed_success"}}}}'
    assign="{{\\"roles\\":{{\\"boss\\":$role,\\"code\\":$role,\\"debug\\":$role,\\"chat\\":$role}}}}"
    models='{{"data":[{{"id":"\u206a","tier":"strong","latency_p50_ms":1}}]}}'
    ;;
esac
case "$url" in
  */health/live|*/health/ready) out="$health" ;;
  */v1/assignment) out="$assign" ;;
  */v1/models) out="$models" ;;
  */api/usage/recent*) out="$usage" ;;
  */v1/chat/completions)
    case "$body" in
      *stream*)
        printf '%s' "$stream" > "$outfile"
        printf '200'
        exit 0
        ;;
      *) out="$completion" ;;
    esac
    ;;
  */v1/responses) out="$responses" ;;
  */v1/messages) out="$messages" ;;
  *) out='{{}}' ;;
esac
printf '%s\n200' "$out"
"#
        );
        let stub = bin.join("curl");
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| -> (bool, String) {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            ("catalog_top", "FAIL catalog empty or malformed"),
            ("assign_extra", "FAIL assignment roles not all ready"),
            ("health_extra2", "FAIL health/live"),
            ("completion_figs", "FAIL completion 200 but empty content"),
            ("responses_figs", "FAIL responses 200 but empty text"),
            ("responses_mismatch", "FAIL responses 200 but empty text"),
            ("messages_figs", "FAIL messages 200 but empty text"),
            ("stream_figs", "FAIL stream verdict=error-frame"),
            ("usage_figs2", "FAIL usage row lookup status=200"),
            ("invisible_ids", "FAIL assignment roles not all ready"),
            (
                "no_provider_hdr",
                "FAIL completion 200 carried no x-vibe-router-provider header",
            ),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        let (_, text) = run_proof("invisible_ids");
        assert!(
            text.contains("FAIL catalog empty or malformed"),
            "invisible_ids want catalog fail too: {text}"
        );
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "chat.completion.chunk",
            "assert not finished",
            "dashboard shell did not serve",
            "\"embedding\"",
            "unit_price_micros",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave132_proof_headers_relations() {
        // Wave 132 batch C: the wave-131 label/figure
        // judging still left the stated headers and the
        // relations between stated figures unjudged, and
        // every shape below scored a full 9/9 against a
        // hostile stub: every step answered as
        // text/html, duplicated request-id/provider
        // headers, an invisible-only provider value,
        // health degraded/draining "banana" with
        // up/available false and state "down",
        // assignment refreshed_at "banana" with a
        // never_observed basis stating a last-success
        // age, catalog has_more true with first/last
        // ids naming other entries, invented or
        // duplicated capabilities/effort levels, blank
        // or duplicated combo members, max_output
        // above context, a success_rate contradicting
        // its samples, remaining above the observed
        // limit and a junk data_policy, completion /
        // responses / messages invisible-only id/model
        // with usage details above their side, junk
        // tool_call entries and a duplicated choice
        // index, an invented Anthropic block type,
        // stream frames restating a different id/model
        // with junk tool_call entries, and a usage row
        // naming a different provider than the header
        // with ttft above latency and a junk route
        // object. demo.sh carried the same gaps and
        // never judged its printed cost-micros header.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave132");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
cat >/dev/null
assign='{{"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
models='{{"object":"list","data":[{{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{{"index":0,"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}}}'
responses='{{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{{"type":"message","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"OK"}}]}}],"output_text":"OK","usage":{{"input_tokens":5,"output_tokens":1,"total_tokens":6}}}}'
messages='{{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{{"type":"text","text":"OK"}}],"usage":{{"input_tokens":5,"output_tokens":1}}}}'
health='{{"status":"ok"}}'
usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub"}}]}}'
stream='data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{{"index":0,"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream' ;; esac
case "$PROOF_STUB_MODE" in
  ctype) ctype='text/html' ;;
  health_junk)
    health='{{"status":"ok","degraded":"banana","draining":"banana","up":false,"down":true,"available":false,"state":"down","status_code":500}}' ;;
  assign_rel)
    role2='{{"model":"m","status":"ready","name":"\u200b","class":"\u200b","recommended_ticket_size":"\u200b","readiness":{{"basis":"never_observed","last_success_age_secs":5}},"offer":{{"type":"free_tier","note":"\u200b"}}}}'
    assign="{{"refreshed_at":"banana","roles":{{"boss":$role2,"code":$role2,"debug":$role2,"chat":$role2}}}}" ;;
  catalog_rel)
    models='{{"object":"list","has_more":true,"first_id":"zzz","last_id":"yyy","data":[{{"id":"m","object":"model","owned_by":"","capabilities":["banana","banana"],"effort_levels":["banana","banana"],"models":["","x","x"],"context_length":10,"max_output":999,"samples":10,"success_samples":10,"success_rate":0.0,"observed_limit":{{"limit_requests":1,"remaining_requests":99}},"data_policy":{{"training":"banana","retention":"banana","retention_days":0,"regions":[],"source":123,"as_of":"banana"}},"unit_price_micros":{{}}}}]}}' ;;
  completion_rel)
    completion='{{"id":"\u200b","object":"chat.completion","created":1700000000,"model":"\u200b","choices":[{{"index":0,"message":{{"role":"assistant","content":"OK","tool_calls":[{{"id":123,"type":"banana","function":"banana"}}]}},"finish_reason":"stop"}},{{"index":0,"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"prompt_tokens_details":{{"cached_tokens":99}},"completion_tokens_details":{{"reasoning_tokens":99}}}}}}' ;;
  responses_rel)
    responses='{{"id":"\u200b","object":"response","created_at":1700000000,"model":"\u200b","status":"completed","output":[{{"id":123,"type":"message","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"OK","annotations":"banana"}}]}}],"output_text":"OK","usage":{{"input_tokens":5,"output_tokens":1,"total_tokens":6,"input_tokens_details":{{"cached_tokens":99}}}},"parallel_tool_calls":"banana"}}' ;;
  messages_rel)
    messages='{{"id":"\u200b","type":"message","role":"assistant","model":"\u200b","stop_reason":"end_turn","content":[{{"type":"banana","text":"junk"}},{{"type":"text","text":"OK"}}],"usage":{{"input_tokens":5,"output_tokens":1}}}}' ;;
  stream_rel)
    stream='data: {{"id":"a","object":"chat.completion.chunk","created":1700000000,"model":"m","system_fingerprint":123,"choices":[{{"index":0,"delta":{{"role":"assistant","content":"OK","tool_calls":[{{"id":123,"type":"banana"}}]}},"finish_reason":null}}]}}

data: {{"id":"b","object":"chat.completion.chunk","created":1700000000,"model":"other","choices":[{{"index":0,"delta":{{"content":""}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"prompt_tokens_details":{{"cached_tokens":99}}}}]}}

data: [DONE]

' ;;
  usage_rel)
    usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"other-provider","served_model":"\u200b","ts_ms":0,"latency_ms":1,"ttft_ms":999,"failovers":3,"route":{{"v":"banana","combo":123,"chain_len":-1,"failovers":99,"truncated":"banana","combo_strategy":"banana","attempts":"banana"}}}}]}}' ;;
esac
if [ -n "$hdrs" ]; then
  case "$PROOF_STUB_MODE" in
    dup_hdr)
      printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\nx-vibe-router-provider: stub\r\n\r\n' "$ctype" > "$hdrs" ;;
    invis_hdr)
      printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: \342\200\213\r\nx-vr-provider: \342\200\213\r\n\r\n' "$ctype" > "$hdrs" ;;
    *)
      printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n\r\n' "$ctype" > "$hdrs" ;;
  esac
fi
case "$url" in
  */health/*) out=$health ;;
  */v1/assignment) out=$assign ;;
  */v1/models) out=$models ;;
  */v1/responses) out=$responses ;;
  */v1/messages) out=$messages ;;
  */api/usage/recent*) out=$usage ;;
  */v1/chat/completions)
    case "$body" in
      *'"stream": true'*|*'"stream":true'*) out=$stream ;;
      *) out=$completion ;;
    esac ;;
  *) out='{{}}' ;;
esac
if [ -n "$outfile" ]; then
  printf '%s' "$out" > "$outfile"
  printf '200'
else
  printf '%s\n200' "$out"
fi
"#
        );
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "ctype",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "dup_hdr",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "invis_hdr",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("health_junk", "FAIL health/live"),
            ("assign_rel", "FAIL assignment roles not all ready"),
            ("catalog_rel", "FAIL catalog empty or malformed"),
            ("completion_rel", "FAIL completion 200 but empty content"),
            ("responses_rel", "FAIL responses 200 but empty text"),
            ("messages_rel", "FAIL messages 200 but empty text"),
            ("stream_rel", "FAIL stream verdict=error-frame"),
            ("usage_rel", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "assert_ctype",
            "assert_cost_zero",
            "frame_identity",
            "clean_tool_calls",
            "has_more",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave133_proof_alias_headers_relations() {
        // Wave 133 batch C: wave 132 judged the long
        // stated headers, but the short x-vr- alias
        // twins, the remaining router headers, and the
        // next layer of figure relations were unjudged,
        // and every shape below scored a full 9/9
        // against a hostile stub: x-vr-provider naming
        // another provider beside the long twin,
        // x-vr-cache "banana", x-vr-cost-micros -5, an
        // x-request-id naming a different request,
        // failovers "banana", affinity/combo-strategy/
        // caveman/guardrails/healed labels outside the
        // stated vocabulary, a traceparent
        // contradicting x-vibe-trace-id, a deadline of
        // "banana", and a rate-limit remaining above
        // its limit; health version 123 / uptime -5 /
        // checks and dependencies stating down beside
        // status ok; assignment refreshed_at
        // "9999-99-99T99:99:99Z" with a ticket size on
        // every role; catalog capabilities stating
        // tools/vision beside supports false, free
        // true beside a positive price, and a combo
        // naming itself; a completion choice index 5
        // with usage.cost contradicting cost_micros
        // and a cost header contradicting the body;
        // responses temperature 999 / top_p 99 /
        // max_output_tokens -5 with output_text beside
        // an empty output list; messages cache_creation
        // contradicting its total with a stop_sequence
        // beside tool_use; stream duplicate choice
        // index with an invisible fingerprint and cost
        // contradicting cost_micros; and a usage row
        // whose token figures contradict the completion
        // usage, with negative cost figures and route
        // attempts outnumbering its chain. demo.sh
        // carried the same gaps on its models/stream/
        // messages/embeddings beats and never asserted
        // the stream/messages provider headers or a
        // stated content-type.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave133");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let role = r#"{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}"#;
        let script = format!(
            r#"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
cat >/dev/null
assign='{{"roles":{{"boss":{role},"code":{role},"debug":{role},"chat":{role}}}}}'
models='{{"object":"list","data":[{{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}}]}}'
completion='{{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{{"index":0,"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}}}'
responses='{{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{{"type":"message","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"OK"}}]}}],"output_text":"OK","usage":{{"input_tokens":5,"output_tokens":1,"total_tokens":6}}}}'
messages='{{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{{"type":"text","text":"OK"}}],"usage":{{"input_tokens":5,"output_tokens":1}}}}'
health='{{"status":"ok"}}'
usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}}]}}'
stream='data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{{"index":0,"delta":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}]}}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream' ;; esac
extra=''
case "$PROOF_STUB_MODE" in
  alias_hdr)
    extra='x-request-id: other-id\r\nx-vr-provider: other\r\nx-vr-cache: banana\r\nx-vr-cost-micros: -5\r\nx-vibe-router-failovers: banana\r\nx-vr-failovers: 99\r\nx-vibe-router-served-model: other/model\r\nx-vr-served-model: zzz/model\r\nx-vibe-router-affinity: banana\r\nx-vibe-router-combo-strategy: banana\r\nx-vibe-router-caveman: banana\r\nx-vibe-router-rtk-saved-bytes: -1\r\nx-vibe-guardrails-action: banana\r\nx-vibe-guardrails-matches: -1\r\nx-vibe-guardrails-kinds: banana=3\r\nx-vibe-response-healed: banana\r\nx-vibe-response-healed-kinds: banana\r\nx-vibe-finish-reason-normalized: banana\r\nx-vibe-trace-id: banana\r\ntraceparent: banana\r\nx-vibe-deadline-ms: banana\r\nx-ratelimit-limit-requests: 10\r\nx-ratelimit-remaining-requests: 99\r\nx-ratelimit-reset-requests: banana\r\n' ;;
  cost_hdr)
    extra='x-vibe-router-cost-micros: 999\r\nx-vr-cost-micros: 999\r\n' ;;
  health_extra)
    health='{{"status":"ok","version":123,"uptime_secs":-5,"checks":{{"storage":"down"}},"dependencies":[{{"name":"db","status":"down"}}],"ready_count":-1}}' ;;
  assign_rel2)
    role2='{{"model":"m","status":"ready","recommended_ticket_size":"banana","readiness":{{"basis":"observed_success"}}}}'
    assign="{{\\"refreshed_at\\":\\"9999-99-99T99:99:99Z\\",\\"roles\\":{{\\"boss\\":$role2,\\"code\\":$role2,\\"debug\\":$role2,\\"chat\\":$role2}}}}" ;;
  catalog_rel2)
    models='{{"object":"list","data":[{{"id":"combo1","object":"model","owned_by":"provider-x","models":["ghost","combo1"],"capabilities":["tools","vision"],"supports_tools":false,"supports_vision":false,"samples":0,"success_samples":0,"success_rate":1.0,"free":true,"price_micros":{{"prompt":500,"completion":500}}}}]}}' ;;
  completion_rel2)
    completion='{{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{{"index":5,"message":{{"role":"assistant","content":"OK"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":999.0}}}}' ;;
  responses_rel2)
    responses='{{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","temperature":999,"top_p":99,"max_output_tokens":-5,"output":[],"output_text":"OK","usage":{{"input_tokens":5,"output_tokens":1,"total_tokens":6}}}}' ;;
  messages_rel2)
    messages='{{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"tool_use","stop_sequence":"STOP","content":[{{"type":"text","text":"OK"}}],"usage":{{"input_tokens":5,"output_tokens":1,"cache_creation_input_tokens":10,"cache_creation":{{"ephemeral_5m_input_tokens":1,"ephemeral_1h_input_tokens":1}}}}}}' ;;
  stream_rel2)
    stream='data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","system_fingerprint":"\u200b","choices":[{{"index":0,"delta":{{"role":"assistant","content":"OK"}},"finish_reason":null}},{{"index":0,"delta":{{"content":""}},"finish_reason":null}}]}}

data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{{"index":0,"delta":{{"content":""}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":999.0}}}}

data: [DONE]

' ;;
  usage_rel2)
    usage='{{"rows":[{{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":999,"completion_tokens":888,"total_tokens":-1,"cost_micros":-5,"cost":"banana","failovers":0,"route":{{"v":1,"combo":"m","served":"zzz/model","chain_len":1,"failovers":0,"attempts":[{{"candidate":"a","provider":"stub","model":"m"}},{{"candidate":"b","provider":"stub","model":"m"}}]}}}}]}}' ;;
esac
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n%b\r\n' "$ctype" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health ;;
  */v1/assignment) out=$assign ;;
  */v1/models) out=$models ;;
  */v1/responses) out=$responses ;;
  */v1/messages) out=$messages ;;
  */api/usage/recent*) out=$usage ;;
  */v1/chat/completions)
    case "$body" in
      *'"stream": true'*|*'"stream":true'*) out=$stream ;;
      *) out=$completion ;;
    esac ;;
  *) out='{{}}' ;;
esac
if [ -n "$outfile" ]; then
  printf '%s' "$out" > "$outfile"
  printf '200'
else
  printf '%s\n200' "$out"
fi
"#
        );
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "alias_hdr",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "cost_hdr",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("health_extra", "FAIL health/live"),
            ("assign_rel2", "FAIL assignment roles not all ready"),
            ("catalog_rel2", "FAIL catalog empty or malformed"),
            ("completion_rel2", "FAIL completion 200 but empty content"),
            ("responses_rel2", "FAIL responses 200 but empty text"),
            ("messages_rel2", "FAIL messages 200 but empty text"),
            ("stream_rel2", "FAIL stream verdict=error-frame"),
            ("usage_rel2", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "expected stream failover to mock-backup",
            "expected messages failover to mock-backup",
            "expected cache serve to state provider cache",
            "len(resp[\"data\"]) == 1",
            "src=\"app.js\"",
            "<absent>",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave134_proof_relations_labels() {
        // Wave 134 batch C: wave 133 judged the stated
        // headers and figure relations, but the next
        // layer beside them scored a full 9/9 against a
        // hostile stub: a combo-strategy of "fallback"
        // (only round_robin states), a served-model
        // naming another provider, a cache HIT stating
        // a non-cache provider/served-model and 999ms
        // latency, guardrails action "block" on a
        // served 200, healed true with no kinds, the
        // generic and Anthropic input/output rate-limit
        // trios with remaining above limit, retry-after
        // and export-truncated "banana", x-accel-
        // buffering "yes", and a charset of "banana";
        // an invisible-only health version with a
        // checks entry stating healthy false;
        // assignment refreshed_at on 31 February with
        // a grant riding a free_tier offer; catalog
        // ids out of sorted order with a combo naming
        // a ghost member, capabilities tools beside
        // supports_tools null, ttft_samples with no
        // p50, combo rpm figures, and free/price
        // contradictions; completion/responses/
        // messages/stream bodies naming another model
        // than requested, with responses reasoning /
        // tool_choice / truncation "banana", a
        // completed_at before created_at, duplicate
        // output ids and an invented annotation type,
        // and a stream choice stating index 5; and a
        // usage row whose total contradicts its sides,
        // cached beside a non-cache provider, with
        // route combo_strategy "fallback", fell_back
        // past its chain, and attempt/affinity labels
        // "banana". The affinity vocabulary also
        // missed "spilled", which the router states,
        // so an honest spilled serve failed every
        // step. demo.sh carried the same gaps on its
        // models/completion/stream/messages/embeddings
        // beats and judged only three dashboard tabs.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave134");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r##"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
cat >/dev/null
role='{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}'
assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}"
models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}]}'
completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}'
responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}'
messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1}}'
health='{"status":"ok"}'
usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}]}'
stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream' ;; esac
extra=''
case "$PROOF_STUB_MODE" in
  spilled)
    extra='x-vibe-router-affinity: spilled\r\nx-vr-affinity: spilled\r\n' ;;
  hdr_rel)
    # combo-strategy fallback (never stated: only round_robin),
    # served-model prefix naming another provider, cache HIT
    # with provider stub + latency 999, guardrails block on a
    # 200 with matches 0, healed true without kinds,
    # finish-normalized beside stop, generic/input/output
    # rate-limit trios remaining>limit, retry-after banana,
    # x-accel-buffering yes, content-type charset banana
    ctype="$ctype; charset=banana"
    extra='x-vibe-router-served-model: other/model\r\nx-vr-served-model: other/model\r\nx-vibe-router-cache: HIT\r\nx-vr-cache: HIT\r\nx-vibe-router-cost-micros: 0\r\nx-vr-cost-micros: 0\r\nx-vibe-router-failovers: 0\r\nx-vr-failovers: 0\r\nx-vibe-router-latency-ms: 999\r\nx-vr-latency-ms: 999\r\nx-vibe-router-combo-strategy: fallback\r\nx-vr-combo-strategy: fallback\r\nx-vibe-guardrails-action: block\r\nx-vr-guardrails-action: block\r\nx-vibe-guardrails-matches: 0\r\nx-vr-guardrails-matches: 0\r\nx-vibe-guardrails-kinds: none\r\nx-vr-guardrails-kinds: none\r\nx-vibe-response-healed: true\r\nx-vibe-finish-reason-normalized: tool_calls\r\nx-ratelimit-limit: 10\r\nx-ratelimit-remaining: 99\r\nx-ratelimit-reset: banana\r\nanthropic-ratelimit-input-tokens-limit: 10\r\nanthropic-ratelimit-input-tokens-remaining: 99\r\nanthropic-ratelimit-input-tokens-reset: banana\r\nanthropic-ratelimit-output-tokens-limit: 10\r\nanthropic-ratelimit-output-tokens-remaining: 99\r\nanthropic-ratelimit-output-tokens-reset: banana\r\nretry-after: banana\r\nx-accel-buffering: yes\r\nx-vibe-export-truncated: banana\r\nx-vibe-export-retention-truncated: banana\r\n' ;;
  health_rel)
    health='{"status":"ok","version":"\u200b","checks":{"storage":{"status":"ok","healthy":false}},"ready_count":0}' ;;
  assign_rel)
    role2='{"model":"m","status":"ready","tier":"strong","quality_score":null,"context_window":100,"context_window_defaulted":false,"readiness":{"basis":"observed_success","last_success_age_secs":null,"last_error_age_secs":5,"last_error_status":500},"offer":{"type":"free_tier","grant_tokens_total":1000000}}'
    assign="{\"refreshed_at\":\"2026-02-31T00:00:00Z\",\"catalog_replay_pending\":true,\"roles\":{\"boss\":$role2,\"code\":$role2,\"debug\":$role2,\"chat\":$role2}}" ;;
  catalog_rel)
    models='{"object":"list","data":[{"id":"combo1","object":"model","owned_by":"combo","models":["ghost/model"],"capabilities":["tools"],"supports_tools":null,"samples":0,"success_samples":0,"success_rate":1.0,"ttft_samples":5,"throughput_p50_tps_milli":100,"rpm_used":99,"rpm_limit":10,"rpm_reset_after_ms":5,"created":9999999999},{"id":"p/m","object":"model","owned_by":"p","models":["ghost/model"],"capabilities":[],"supports_tools":true,"free":false,"price_micros":{"prompt":0,"completion":0}}]}' ;;
  completion_rel)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":9999999999,"model":"other","choices":[{"index":0,"message":{"role":"assistant","content":"OK","tool_calls":[{"id":"c1","type":"function","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}' ;;
  responses_rel)
    responses='{"id":"resp_1","object":"response","created_at":9999999999,"completed_at":1,"model":"other","status":"completed","incomplete_details":null,"reasoning":{"effort":"banana"},"tool_choice":"banana","truncation":"banana","output":[{"type":"message","id":"m1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK","annotations":[{"type":"banana"}]}]},{"type":"message","id":"m1","role":"assistant","status":"completed","content":[{"type":"output_text","text":""}]}],"output_text":"OK","usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}}' ;;
  messages_rel)
    messages='{"id":"msg_1","type":"message","role":"assistant","model":"other","stop_reason":"tool_use","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":0,"output_tokens":0,"service_tier":"banana"}}' ;;
  stream_rel)
    stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":5,"delta":{"role":"assistant","content":"OK"},"finish_reason":"tool_calls"}]}

data: [DONE]

' ;;
  usage_rel)
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","served_model":"other/model","prompt_tokens":5,"completion_tokens":1,"total_tokens":999,"cached":true,"failovers":0,"latency_ms":1,"ttft_ms":1,"route":{"v":1,"combo":"m","combo_strategy":"fallback","served":"stub/model","chain_len":1,"fell_back_past":5,"failovers":0,"attempts":[{"candidate":"stub/model","provider":"stub","model":"model","outcome":"banana","verdict":"banana","index":5,"contacted":false,"sends":0}],"affinity":{"outcome":"banana","source":"banana","promoted_from_index":5}}}]}' ;;
esac
case "$url" in
  */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra='' ;;
esac
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n%b\r\n' "$ctype" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health ;;
  */v1/assignment) out=$assign ;;
  */v1/models) out=$models ;;
  */v1/responses) out=$responses ;;
  */v1/messages) out=$messages ;;
  */api/usage/recent*) out=$usage ;;
  */v1/chat/completions)
    case "$body" in
      *'"stream": true'*|*'"stream":true'*) out=$stream ;;
      *) out=$completion ;;
    esac ;;
  *) out='{}' ;;
esac
if [ -n "$outfile" ]; then
  printf '%s' "$out" > "$outfile"
  printf '200'
else
  printf '%s\n200' "$out"
fi"##;
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        for mode in ["honest", "spilled"] {
            let (ok, text) = run_proof(mode);
            assert!(
                ok && text.contains("9 pass, 0 fail"),
                "{mode} proof still passes 9/9: {text}"
            );
        }
        for (mode, needle) in [
            (
                "hdr_rel",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("health_rel", "FAIL health/live"),
            ("assign_rel", "FAIL assignment roles not all ready"),
            ("catalog_rel", "FAIL catalog empty or malformed"),
            ("completion_rel", "FAIL completion 200 but empty content"),
            ("responses_rel", "FAIL responses 200 but empty text"),
            ("messages_rel", "FAIL messages 200 but empty text"),
            ("stream_rel", "FAIL stream verdict=error-frame"),
            ("usage_rel", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "DEMO_EXPECT_MODEL",
            "expected served-model mock-backup/demo-model",
            "expected cache serve to state served-model cache",
            "seen_indexes",
            "free-tiers",
            "charset utf-8",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave135_proof_pairing_never_stated_relations() {
        // Wave 135 batch C: wave 134 judged the stated
        // headers and figure relations, but the next
        // layer beside them scored a full 9/9 against a
        // hostile stub: short aliases stated without
        // their long twins, headers the proof never
        // earns (deadline/tags/trace echoes it never
        // presented, count-tokens/export/retry-after
        // on a served 200, x-accel-buffering on JSON),
        // token/generic/Anthropic-on-chat rate-limit
        // trios the gateway strips rather than stamps
        // with resets past the 60s window and a limit
        // of 0, guardrails action without matches/
        // kinds, a served-model with no failover
        // count, a latency of "007", an unsorted
        // duplicate dropped-fields list, and telemetry
        // riding the plain health/assignment/catalog/
        // usage surfaces; health error_code/code beside
        // ok with checks/dependency error and down;
        // assignment refreshed_at in year 2999 with
        // second 60 and a banana suffix beside an
        // off-grid quality_score; catalog created in
        // year 2286, off-grid quality, fractional
        // latency, success_samples with no success
        // rate, ttft with no measured samples, and an
        // rpm reset past the window; completion/
        // responses/stream created in year 2286 with
        // service_tier "banana", a responses
        // max_output_tokens past the requested cap,
        // a stream frame created in year 2286, and a
        // messages usage service_tier "banana"; and a
        // usage row with ts_ms in year 2286, unpriced
        // beside a positive cost, flat combo_strategy
        // "banana" with sticky_limit -3, a deadline
        // trail never presented, a served attempt
        // stating verdict fallback beside status 500,
        // and affinity promoted past its chain.
        // demo.sh carried the same gaps on every beat;
        // its headers are judged per beat now.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave135");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r##"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in
    -D) hdrs=$a ;;
    -d) body=$a ;;
    -o) outfile=$a ;;
  esac
  prev=$a
  url=$a
done
cat >/dev/null
role='{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}'
assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}"
models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}]}'
completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}'
responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}'
messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1}}'
health='{"status":"ok"}'
usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}]}'
stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream' ;; esac
extra=''
plain_extra=''
case "$PROOF_STUB_MODE" in
  hdr_never)
    # deadline/tags/trace/count/export/retry-after/accel on json,
    # tokens+generic+anthropic-on-chat ratelimit trios, guardrails
    # action alone, served-model without failovers, latency 007
    extra='x-vibe-deadline-ms: 5000\r\nx-vibe-router-tags: banana\r\nx-vibe-count-tokens: native\r\nx-vibe-export-rows: 3\r\nx-vibe-export-truncated: false\r\nretry-after: 5\r\nx-accel-buffering: no\r\nx-vibe-trace-id: 0123456789abcdef0123456789abcdef\r\ntraceparent: 00-0123456789abcdef0123456789abcdef-0123456789abcdef-01\r\nx-ratelimit-limit-tokens: 100\r\nx-ratelimit-remaining-tokens: 99\r\nx-ratelimit-reset-tokens: 30s\r\nx-ratelimit-limit: 100\r\nx-ratelimit-remaining: 99\r\nx-ratelimit-reset: 30s\r\nanthropic-ratelimit-requests-limit: 100\r\nanthropic-ratelimit-requests-remaining: 99\r\nanthropic-ratelimit-requests-reset: 2030-01-01T00:00:00Z\r\nx-vibe-guardrails-action: none\r\nx-vr-guardrails-action: none\r\nx-vibe-router-served-model: stub/model\r\nx-vr-served-model: stub/model\r\nx-vibe-router-latency-ms: 007\r\nx-vr-latency-ms: 007\r\nx-vibe-dropped-fields: zzz,aaa,aaa\r\n' ;;
  hdr_pair)
    # short aliases without long twins; ratelimit reset alone,
    # limit 0, reset 61s/2m0s forms beside a consistent trio
    extra='x-vr-cache: MISS\r\nx-vr-failovers: 0\r\nx-vr-cost-micros: 0\r\nx-ratelimit-limit-requests: 0\r\nx-ratelimit-remaining-requests: 0\r\nx-ratelimit-reset-requests: 61s\r\n' ;;
  hdr_reset)
    extra='x-ratelimit-limit-requests: 100\r\nx-ratelimit-remaining-requests: 99\r\nx-ratelimit-reset-requests: 2m0s\r\n' ;;
  plain_hdr)
    plain_extra='x-vibe-router-cache: MISS\r\nx-vr-cache: MISS\r\nx-vibe-router-latency-ms: 1\r\nx-vr-latency-ms: 1\r\nx-vibe-router-failovers: 0\r\nx-vr-failovers: 0\r\nx-ratelimit-limit-requests: 100\r\nx-ratelimit-remaining-requests: 99\r\nx-ratelimit-reset-requests: 30s\r\n' ;;
  health_rel)
    health='{"status":"ok","error_code":"banana","code":500,"checks":{"storage":{"status":"ok","error":"down"}},"dependencies":[{"name":"db","status":"ok","down":true,"error":"x"}]}' ;;
  assign_rel)
    role2='{"model":"m","status":"ready","tier":"strong","quality_score":0.1234,"context_window":null,"context_window_defaulted":false,"readiness":{"basis":"observed_success"}}'
    assign="{\"refreshed_at\":\"2999-01-01T00:00:60banana\",\"roles\":{\"boss\":$role2,\"code\":$role2,\"debug\":$role2,\"chat\":$role2}}" ;;
  catalog_rel)
    models='{"object":"list","data":[{"id":"a/m","object":"model","owned_by":"a","created":9999999999,"quality_score":0.1234,"latency_p50_ms":1.5,"samples":10,"success_samples":5,"rpm_used":1,"rpm_limit":10,"rpm_reset_after_ms":999999},{"id":"b/m","object":"model","owned_by":"b","created":9999999999,"ttft_p50_ms":1,"ttft_samples":5}]}' ;;
  completion_rel)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":9999999999,"model":"m","service_tier":"banana","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}' ;;
  responses_rel)
    responses='{"id":"resp_1","object":"response","created_at":9999999999,"model":"m","status":"completed","incomplete_details":null,"max_output_tokens":999999,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}' ;;
  messages_rel)
    messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1,"service_tier":"banana"}}' ;;
  stream_rel)
    stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":9999999999,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":null}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}

data: [DONE]

' ;;
  usage_rel)
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1,"ts_ms":9999999999999,"unpriced":true,"cost_micros":500,"combo_strategy":"banana","sticky_limit":-3,"route":{"v":1,"combo":"m","chain_len":1,"served":"stub/model","fell_back_past":0,"failovers":0,"deadline_source":"client","deadline_ms":5000,"attempts":[{"candidate":"stub/model","provider":"stub","model":"model","outcome":"served","verdict":"fallback","status":500,"index":0,"contacted":true,"sends":1}],"affinity":{"outcome":"promoted","source":"prefix","promoted_from_index":5}}}]}' ;;
esac
case "$url" in
  */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra="$plain_extra" ;;
esac
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n%b\r\n' "$ctype" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health ;;
  */v1/assignment) out=$assign ;;
  */v1/models) out=$models ;;
  */v1/responses) out=$responses ;;
  */v1/messages) out=$messages ;;
  */api/usage/recent*) out=$usage ;;
  */v1/chat/completions)
    case "$body" in
      *'"stream": true'*|*'"stream":true'*) out=$stream ;;
      *) out=$completion ;;
    esac ;;
  *) out='{}' ;;
esac
if [ -n "$outfile" ]; then
  printf '%s' "$out" > "$outfile"
  printf '200'
else
  printf '%s\n200' "$out"
fi"##;
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "hdr_never",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "hdr_pair",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "hdr_reset",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("plain_hdr", "FAIL health/live"),
            ("health_rel", "FAIL health/live"),
            ("assign_rel", "FAIL assignment roles not all ready"),
            ("catalog_rel", "FAIL catalog empty or malformed"),
            ("completion_rel", "FAIL completion 200 but empty content"),
            ("responses_rel", "FAIL responses 200 but empty text"),
            ("messages_rel", "FAIL messages 200 but empty text"),
            ("stream_rel", "FAIL stream verdict=error-frame"),
            ("usage_rel", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "assert_headers_clean plain",
            "assert_headers_clean chat",
            "assert_headers_clean messages",
            "assert_headers_clean stream",
            "stated headers are not the router's own",
            "\"standard\", \"priority\"",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn docker_entrypoint_noclobber_creation_wave87() {
        // Wave 87 batch C: check-then-`cat >` truncated a
        // config that appeared in the race window (second
        // container on the volume). Creation is noclobber
        // (`set -C`) and an existing file means continue
        // untouched. Two concurrent entrypoints on one
        // fresh volume both succeed, the default config
        // lands intact at mode 600, and an operator config
        // is never overwritten.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = std::fs::read_to_string(root.join("docker-entrypoint.sh")).unwrap();
        assert!(script.contains("set -C"), "noclobber creation: {script}");
        assert!(
            script.contains("appeared while starting"),
            "exists means continue: {script}"
        );
        let dir = temp_dir("entrypoint-noclobber-wave87");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("vibe-router");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let config = dir.join("vibe-router.toml");
        let entry = dir.join("entrypoint.sh");
        std::fs::write(
            &entry,
            script.replace("/data/vibe-router.toml", &config.display().to_string()),
        )
        .unwrap();
        let spawn = || {
            std::process::Command::new("sh")
                .arg(&entry)
                .args([
                    "serve",
                    "--host",
                    "0.0.0.0",
                    "--port",
                    "20128",
                    "--config",
                    &config.display().to_string(),
                ])
                .env("PATH", &path_env)
                .spawn()
                .unwrap()
        };
        let mut first = spawn();
        let mut second = spawn();
        assert!(first.wait().unwrap().success(), "first entrypoint");
        assert!(second.wait().unwrap().success(), "second entrypoint");
        let created = std::fs::read_to_string(&config).unwrap();
        assert!(
            created.contains("allow_open_non_loopback = true"),
            "default config intact: {created}"
        );
        assert_eq!(
            std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // An operator config (and its mode) is left alone.
        std::fs::write(&config, "[server]\nhost = \"127.0.0.1\"\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(spawn().wait().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "[server]\nhost = \"127.0.0.1\"\n",
            "operator config untouched"
        );
        assert_eq!(
            std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o644,
            "operator config mode untouched"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn validate_sqlite_path_ancestor_and_writability_wave85() {
        // Wave 85 batch B: validate passed a DB path whose
        // ancestor is a regular file (only the immediate
        // parent was checked) and a missing DB in a
        // non-writable parent; serve cannot create either.
        // Validate must not create anything while judging.
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("validate-sqlite-wave85");
        let file = dir.join("blocker");
        std::fs::write(&file, b"x").unwrap();
        let under_file = file.join("sub").join("router.db");
        let err = validate_sqlite_path(&under_file.display().to_string())
            .expect_err("ancestor is a file");
        assert!(err.to_string().contains("storage.sqlite_path"), "{err}");
        assert!(!under_file.exists(), "validate creates nothing");

        let ro = dir.join("readonly");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let in_ro = ro.join("router.db");
        if current_euid() == Some(0) {
            // Root creates through a 0555 parent; serve can
            // too, so validate passes (wave 86 batch C).
            validate_sqlite_path(&in_ro.display().to_string()).unwrap();
        } else {
            let err = validate_sqlite_path(&in_ro.display().to_string())
                .expect_err("missing DB in non-writable parent");
            assert!(err.to_string().contains("storage.sqlite_path"), "{err}");
        }
        assert!(!in_ro.exists(), "validate creates nothing");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Missing intermediate dirs under a writable ancestor
        // still pass (serve creates them), creating nothing.
        let nested = dir.join("a").join("b").join("router.db");
        validate_sqlite_path(&nested.display().to_string()).expect("writable ancestor passes");
        assert!(!nested.exists() && !dir.join("a").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave136_proof_generic_cross_relations() {
        // Wave 136 batch C: wave 135 judged the stated
        // router headers and figure relations, but the
        // next layer beside them scored a full 9/9
        // against a hostile stub: generic headers no
        // proof step earns (public cache-control on
        // the no-store health probe / no-cache stream,
        // CORS grants for an Origin never presented,
        // www-authenticate/allow/content-disposition/
        // CSP on served JSON, request-only names
        // echoed), a cache provider/served-model with
        // no HIT, an affinity outcome beside a HIT,
        // healing on a cache hit or a stream, an
        // Anthropic reset a day stale, a catalog with
        // no entry for the proved model beside
        // rpm_used with no limit and observed-limit
        // figures past the clamp with status-only
        // computed fields, ready roles naming a model
        // no catalog entry states, a second clean
        // choice and zero usage sides beside content,
        // a responses cost header contradicting the
        // body, a usage row stating trace/tags/role
        // never presented with ttft and side-operation
        // units on a chat row, duplicate attempt
        // indexes and a promoted index on a hit, and
        // a row contradicting the completion headers'
        // cache/failovers/served/strategy/cost.
        // demo.sh carried the same gaps; its beats
        // judge them now (dashboard surface included).
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave136");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r##"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in -D) hdrs=$a;; -d) body=$a;; -o) outfile=$a;; esac
  prev=$a; url=$a
done
cat >/dev/null
role='{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}'
assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}"
models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}]}'
completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}'
responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}'
messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1}}'
health='{"status":"ok"}'
usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}]}'
stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream';; esac
extra=''; plain_extra=''; reqid='req-1'
case "$PROOF_STUB_MODE" in
  hdr_generic)
    extra='cache-control: public, max-age=999999\r\naccess-control-allow-origin: *\r\nwww-authenticate: Bearer realm="x"\r\nallow: DELETE\r\ncontent-disposition: attachment; filename=x\r\ncontent-security-policy: banana\r\nx-content-type-options: banana\r\ntracestate: banana\r\nx-vibe-tags: banana\r\nvary: banana\r\n' ;;
  plain_generic)
    plain_extra='cache-control: public, max-age=999999\r\naccess-control-allow-origin: *\r\nwww-authenticate: Bearer\r\ncontent-security-policy: banana\r\nx-content-type-options: banana\r\n' ;;
  hdr_cache_rel)
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"cache","served_model":"cache","cached":true,"failovers":0,"prompt_tokens":5,"completion_tokens":1}]}'
    extra='x-vibe-router-provider: cache\r\nx-vr-provider: cache\r\nx-vibe-router-served-model: cache\r\nx-vr-served-model: cache\r\nx-vibe-router-failovers: 0\r\nx-vr-failovers: 0\r\nx-vibe-router-affinity: hit\r\nx-vr-affinity: hit\r\n' ;;
  hdr_healed_hit)
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"cache","served_model":"cache","cached":true,"failovers":0,"cost_micros":0,"cost":0,"prompt_tokens":5,"completion_tokens":1}]}'
    extra='x-vibe-router-cache: HIT\r\nx-vr-cache: HIT\r\nx-vibe-router-latency-ms: 0\r\nx-vr-latency-ms: 0\r\nx-vibe-router-cost-micros: 0\r\nx-vr-cost-micros: 0\r\nx-vibe-router-failovers: 0\r\nx-vr-failovers: 0\r\nx-vibe-router-served-model: cache\r\nx-vr-served-model: cache\r\nx-vibe-response-healed: true\r\nx-vibe-response-healed-kinds: fence\r\n' ;;
  stream_healed)
    case "$body" in *stream*) extra='x-vibe-response-healed: false\r\n';; esac ;;
  anthropic_reset_old)
    RESET_YESTERDAY=$(python3 -c 'import datetime; print((datetime.datetime.now(datetime.timezone.utc)-datetime.timedelta(days=1)).strftime("%Y-%m-%dT%H:%M:%SZ"))')
    case "$url" in */v1/messages) extra="anthropic-ratelimit-requests-limit: 100\r\nanthropic-ratelimit-requests-remaining: 99\r\nanthropic-ratelimit-requests-reset: $RESET_YESTERDAY\r\n";; esac ;;
  catalog_rel)
    models='{"object":"list","data":[{"id":"other/m","object":"model","owned_by":"other","rpm_used":5,"observed_limit":{"reset_clamped":true,"age_ms":999999999,"observed_at_ms":9999999999999}}]}' ;;
  assign_rel)
    role2='{"model":"ghost/model","status":"ready","tier":"strong","quality_score":0.5,"readiness":{"basis":"observed_success"}}'
    assign="{\"roles\":{\"boss\":$role2,\"code\":$role2,\"debug\":$role2,\"chat\":$role2}}" ;;
  completion_rel)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"},{"index":1,"message":{"role":"assistant","content":"OK2"},"finish_reason":"stop"}],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0,"cost_micros":0,"cost":0}}'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":0,"completion_tokens":0}]}' ;;
  responses_cost)
    responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6,"cost_micros":500,"cost":0.0005}}'
    case "$url" in */v1/responses) extra='x-vibe-router-cost-micros: 0\r\nx-vr-cost-micros: 0\r\nx-vibe-router-cache: MISS\r\nx-vr-cache: MISS\r\nx-vibe-router-latency-ms: 1\r\nx-vr-latency-ms: 1\r\n';; esac ;;
  usage_rel)
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1,"trace_id":"0123456789abcdef0123456789abcdef","tags":["banana"],"role":"boss","ttft_ms":5,"latency_ms":10,"images_returned":3,"speech_input_chars":9,"transcription_millis":9,"search_units_micro":9,"cache_read_input_tokens":4,"cache_creation_input_tokens":4,"served_model":"cache","cached":false,"route":{"v":1,"combo":"m","chain_len":3,"served":"stub/model","fell_back_past":0,"failovers":0,"attempts":[{"candidate":"stub/model","provider":"stub","model":"model","outcome":"served","verdict":"success","status":200,"index":0,"contacted":true,"sends":1},{"candidate":"stub/model","provider":"stub","model":"model","outcome":"served","verdict":"success","status":200,"index":0,"contacted":true,"sends":1}],"affinity":{"outcome":"hit","source":"prefix","promoted_from_index":2}}}]}' ;;
  cross_rel)
    case "$url" in */v1/chat/completions) case "$body" in *stream*) ;; *) extra='x-vibe-router-cache: HIT\r\nx-vr-cache: HIT\r\nx-vibe-router-latency-ms: 0\r\nx-vr-latency-ms: 0\r\nx-vibe-router-cost-micros: 0\r\nx-vr-cost-micros: 0\r\nx-vibe-router-failovers: 0\r\nx-vr-failovers: 0\r\nx-vibe-router-served-model: cache\r\nx-vr-served-model: cache\r\nx-vibe-router-combo-strategy: round_robin\r\nx-vr-combo-strategy: round_robin\r\n';; esac;; esac
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"cache","prompt_tokens":5,"completion_tokens":1,"cached":false,"failovers":3,"cost_micros":500,"cost":0.0005,"served_model":"stub/model","combo_strategy":null}]}' ;;
esac
case "$url" in */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra="$plain_extra";; esac
# hdr_cache_rel overrides provider pair: handled by duplicate? base provider stub + extra cache = duplicate singleton -> already fails. special-case:
prov='stub'
case "$PROOF_STUB_MODE" in hdr_cache_rel|hdr_healed_hit|cross_rel) case "$url" in */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) prov='stub';; *) prov='cache';; esac;; esac
if [ "$PROOF_STUB_MODE" = hdr_cache_rel ]; then
  case "$url" in */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra='';; *)
  extra='x-vibe-router-served-model: cache\r\nx-vr-served-model: cache\r\nx-vibe-router-failovers: 0\r\nx-vr-failovers: 0\r\nx-vibe-router-affinity: hit\r\nx-vr-affinity: hit\r\n';; esac
fi
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: %s\r\nx-request-id: %s\r\nx-vibe-router-provider: %s\r\nx-vr-provider: %s\r\n%b\r\n' "$ctype" "$reqid" "$reqid" "$prov" "$prov" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health;;
  */v1/assignment) out=$assign;;
  */v1/models) out=$models;;
  */v1/responses) out=$responses;;
  */v1/messages) out=$messages;;
  */api/usage/recent*) out=$usage;;
  */v1/chat/completions) case "$body" in *'"stream": true'*) out=$stream;; *) out=$completion;; esac;;
  *) out='{}';;
esac
if [ -n "$outfile" ]; then printf '%s' "$out" > "$outfile"; printf '200'; else printf '%s\n200' "$out"; fi"##;
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "hdr_generic",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("plain_generic", "FAIL health/live"),
            (
                "hdr_cache_rel",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "hdr_healed_hit",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("stream_healed", "FAIL stream verdict=ok"),
            ("anthropic_reset_old", "FAIL messages 200 but empty text"),
            ("catalog_rel", "FAIL catalog empty or malformed"),
            ("assign_rel", "FAIL catalog empty or malformed"),
            ("completion_rel", "FAIL completion 200 but empty content"),
            ("responses_cost", "FAIL responses 200 but empty text"),
            ("usage_rel", "FAIL usage row lookup status=200"),
            ("cross_rel", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "assert_headers_clean dashboard",
            "cache-control",
            "access-control-",
            "assert len(resp[\"choices\"]) == 1",
            "reset_clamped",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn first_touch_wave137_proof_generic_cross_bounds() {
        // Wave 137 batch C: wave 136 judged the generic
        // headers no proof step earns, but the next
        // layer beside them scored a full 9/9 against a
        // hostile stub: a set-cookie / location /
        // refresh redirect on a served 200, cache
        // validators (etag / expires / last-modified /
        // pragma / age) beside the no-store health
        // probe and no-cache stream, a content-encoding
        // / content-range / accept-ranges for a body
        // curl never negotiated, auth challenges
        // (proxy-authenticate / authentication-info) on
        // a served answer, clear-site-data /
        // timing-allow-origin / alt-svc / link / digest
        // grants, and browser security headers the
        // router never states; a latency-ms past the
        // proof's own bounded timeout beside a
        // guardrails kind count stated non-canonically
        // (email=01); assignment roles stating tier
        // weak / quality 0.111 / a one-time-credit
        // offer / another name beside the catalog
        // entry's strong / 0.999 / no offer / real name
        // (the steps only met on the model id); and a
        // usage row stamped years before the completion
        // it records with a latency past the timeout.
        // demo.sh carried the same generic layer plus
        // invented cache / affinity / combo-strategy /
        // caveman / guardrails / healed / normalized
        // labels; its beats judge them now.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave137");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r##"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in -D) hdrs=$a;; -d) body=$a;; -o) outfile=$a;; esac
  prev=$a; url=$a
done
cat >/dev/null
role='{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}'
models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}]}'
completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}'
responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}'
messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1}}'
health='{"status":"ok"}'
usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}]}'
stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream';; esac
extra=''; plain_extra=''
generic='set-cookie: session=banana; Path=/\r\nlocation: https://example.invalid/\r\nrefresh: 0; url=https://example.invalid/\r\netag: "banana"\r\nexpires: Wed, 01 Jan 2031 00:00:00 GMT\r\nlast-modified: Wed, 01 Jan 2020 00:00:00 GMT\r\npragma: no-cache\r\nage: 999999\r\ncontent-encoding: gzip\r\ncontent-range: bytes 0-0/999\r\naccept-ranges: bytes\r\nproxy-authenticate: Basic\r\nauthentication-info: banana\r\nclear-site-data: "*"\r\ntiming-allow-origin: *\r\nalt-svc: h3=":443"\r\nlink: <https://example.invalid/>; rel="next"\r\ndigest: sha-256=banana\r\nrepr-digest: sha-256=:banana:\r\nstrict-transport-security: max-age=0\r\nx-frame-options: banana\r\nreferrer-policy: banana\r\npermissions-policy: banana\r\ncross-origin-opener-policy: banana\r\ncross-origin-embedder-policy: banana\r\ncross-origin-resource-policy: banana\r\nx-robots-tag: banana\r\n'
case "$PROOF_STUB_MODE" in
  hdr_generic2) extra=$generic ;;
  plain_generic2) plain_extra=$generic ;;
  hdr_latency_guard)
    extra='x-vibe-router-cache: MISS\r\nx-vr-cache: MISS\r\nx-vibe-router-latency-ms: 999999999\r\nx-vr-latency-ms: 999999999\r\nx-vibe-guardrails-action: warn\r\nx-vr-guardrails-action: warn\r\nx-vibe-guardrails-matches: 1\r\nx-vr-guardrails-matches: 1\r\nx-vibe-guardrails-kinds: email=01\r\nx-vr-guardrails-kinds: email=01\r\n' ;;
  assign_cross)
    role='{"model":"m","name":"Totally Other","status":"ready","tier":"weak","quality_score":0.111,"offer":{"type":"one_time_credit","grant_tokens_total":999,"note":null},"readiness":{"basis":"observed_success"}}'
    models='{"object":"list","data":[{"id":"m","object":"model","name":"Real Name","tier":"strong","quality_score":0.999,"latency_p50_ms":1}]}' ;;
  usage_stale)
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1,"ts_ms":1000000000000,"latency_ms":999999999}]}' ;;
esac
assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}"
case "$url" in */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra="$plain_extra";; esac
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n%b\r\n' "$ctype" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health;;
  */v1/assignment) out=$assign;;
  */v1/models) out=$models;;
  */v1/responses) out=$responses;;
  */v1/messages) out=$messages;;
  */api/usage/recent*) out=$usage;;
  */v1/chat/completions) case "$body" in *'"stream": true'*) out=$stream;; *) out=$completion;; esac;;
  *) out='{}';;
esac
if [ -n "$outfile" ]; then printf '%s' "$out" > "$outfile"; printf '200'; else printf '%s\n200' "$out"; fi"##;
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "hdr_generic2",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("plain_generic2", "FAIL health/live"),
            (
                "hdr_latency_guard",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("assign_cross", "FAIL catalog empty or malformed"),
            ("usage_stale", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "\"set-cookie\"",
            "\"content-encoding\"",
            "\"x-robots-tag\"",
            "int(latency) <= 35000",
            "str(int(count)) == count",
            "\"x-vibe-router-cache\", (\"HIT\", \"MISS\")",
            "\"x-vibe-response-healed\", (\"true\", \"false\")",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn first_touch_wave138_proof_generic_figure_bounds() {
        // Wave 138 batch C: wave 137 bounded the
        // latency figure and closed the second generic
        // header layer, but the next layer beside them
        // scored a full 9/9 against a hostile stub: a
        // reporting/browser/CDN grant layer
        // (server-timing, nel/report-to, origin-agent-
        // cluster, x-xss-protection and kin,
        // content-language/location, x-cache/cf/x-amz
        // cache claims) and forwarding echoes
        // (x-forwarded-*/forwarded/x-real-ip,
        // sec-fetch-site, upgrade-insecure-requests,
        // dnt) on the inference and plain surfaces
        // alike; header figures past every bound the
        // proof itself sets (failovers 999999999, a
        // cost past a million dollars, guardrails
        // matches/kinds 999999999, rtk savings past
        // the request, a rate limit past a billion a
        // minute); usage past the 512 cap the proof
        // requested on every surface (prompt/input
        // 999999999, output 999999, cost_micros
        // 999999999999999); assignment/catalog figures
        // past any stated fact (refreshed_at in 2001
        // for a payload stamped now, context_window
        // and readiness ages 999999999999, catalog
        // p50/context/samples/price/grant/observed
        // figures orders past measured, data-policy
        // as_of in year 2999); a health uptime of
        // 999999999999 seconds; and a usage row whose
        // token/cost/failover/route figures contradict
        // the capped completion it records when that
        // completion stated no usage to cross-check.
        // demo.sh carried the same generic layer and
        // unbounded figures, plus guardrails/cache
        // relations proof.sh already judged (kinds
        // summing to matches, action relations, a HIT
        // stating cache identity and zero figures);
        // its beats judge them now, dashboard surface
        // included.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave138");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r##"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in -D) hdrs=$a;; -d) body=$a;; -o) outfile=$a;; esac
  prev=$a; url=$a
done
cat >/dev/null
role='{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}'
models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}]}'
completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}'
responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}'
messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1}}'
health='{"status":"ok"}'
usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}]}'
stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream';; esac
extra=''; plain_extra=''
generic='server-timing: banana;dur=999999\r\nnel: {"report_to":"banana"}\r\nreport-to: banana\r\nreporting-endpoints: banana\r\norigin-agent-cluster: ?1\r\nx-xss-protection: 0\r\nx-permitted-cross-domain-policies: all\r\nx-download-options: noopen\r\nx-dns-prefetch-control: on\r\nexpect-ct: banana\r\nfeature-policy: banana\r\npublic-key-pins: banana\r\ncontent-language: xx\r\ncontent-location: https://example.invalid/\r\naccept-patch: banana\r\nearly-data: 1\r\npriority: u=0\r\nspeculation-rules: "banana"\r\ndocument-policy: banana\r\nservice-worker-allowed: /\r\nx-ua-compatible: banana\r\np3p: banana\r\nx-cache: HIT\r\ncf-cache-status: HIT\r\nx-amz-cf-id: banana\r\nx-forwarded-for: 203.0.113.9\r\nx-forwarded-host: example.invalid\r\nx-forwarded-proto: https\r\nforwarded: for=203.0.113.9\r\nx-real-ip: 203.0.113.9\r\nsec-fetch-site: cross-site\r\nupgrade-insecure-requests: 1\r\ndnt: 1\r\n'
case "$PROOF_STUB_MODE" in
  hdr_generic3) extra=$generic ;;
  plain_generic3) plain_extra=$generic ;;
  hdr_figures)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":999999999999999,"cost":999999999.999999}}'
    responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6,"cost_micros":999999999999999,"cost":999999999.999999}}'
    messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1,"cost_micros":999999999999999,"cost":999999999.999999}}'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1,"cost_micros":999999999999999,"failovers":999999999}]}'
    extra='x-vibe-router-cache: MISS\r\nx-vr-cache: MISS\r\nx-vibe-router-latency-ms: 1\r\nx-vr-latency-ms: 1\r\nx-vibe-router-failovers: 999999999\r\nx-vr-failovers: 999999999\r\nx-vibe-router-cost-micros: 999999999999999\r\nx-vr-cost-micros: 999999999999999\r\nx-vibe-router-rtk-saved-bytes: 999999999\r\nx-vr-rtk-saved-bytes: 999999999\r\nx-vibe-guardrails-action: warn\r\nx-vr-guardrails-action: warn\r\nx-vibe-guardrails-matches: 999999999\r\nx-vr-guardrails-matches: 999999999\r\nx-vibe-guardrails-kinds: email=999999999\r\nx-vr-guardrails-kinds: email=999999999\r\n' ;;
  usage_over_cap)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cost":999999999.999999}}'
    responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":999999999,"output_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cost":999999999.999999}}'
    messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":999999999,"output_tokens":999999,"cache_read_input_tokens":999999999,"cache_creation_input_tokens":999999999,"cost_micros":999999999999999,"cost":999999999.999999}}'
    stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cost":999999999.999999}}

data: [DONE]

'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999}]}' ;;
  catalog_assign_bounds)
    role='{"model":"m","status":"ready","context_window":999999999999,"readiness":{"basis":"observed_success","last_success_age_secs":999999999999,"last_error_age_secs":999999999999}}'
    models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":999999999,"context_length":999999999999,"max_output":999999999999,"samples":999999999999999,"success_samples":999999999999999,"success_rate":1,"ttft_p50_ms":999999999,"ttft_samples":999999999999,"throughput_p50_tps_milli":999999999999999,"throughput_samples":999999999999,"rpm_used":999999999999,"rpm_limit":999999999999,"free":false,"price_micros":{"prompt":999999999999999,"completion":999999999999999},"unit_price_micros":{"image":999999999999999,"speech_char":999999999999999,"transcription_second":999999999999999,"search_unit":999999999999999},"offer":{"type":"one_time_credit","grant_tokens_total":999999999999999999,"note":null},"data_policy":{"training":true,"retention":"retained","retention_days":999999999,"as_of":"2999-01-01"},"observed_limit":{"limit_requests":999999999999,"remaining_requests":999999999999,"limit_tokens":999999999999,"remaining_tokens":999999999999}}]}' ;;
  assign_stale)
    assign_stale=1 ;;
  health_bounds)
    health='{"status":"ok","uptime_secs":999999999999,"ready_count":999999999999}' ;;
  usage_row_bounds)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cache_read_input_tokens":999999999,"failovers":999999999,"route":{"v":1,"chain_len":999999999,"failovers":999999999,"attempts":[{"index":0,"candidate":"stub/m","provider":"stub","model":"m","outcome":"served","verdict":"success","contacted":true,"sends":999999999}]}}]}' ;;
esac
assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}"
if [ "$PROOF_STUB_MODE" = assign_stale ]; then
  assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role},\"refreshed_at\":\"2001-01-01T00:00:00Z\"}"
fi
if [ "$PROOF_STUB_MODE" = ratelimit_bounds ]; then
  case "$url" in
    */v1/messages) extra='anthropic-ratelimit-requests-limit: 999999999999\r\nanthropic-ratelimit-requests-remaining: 999999999999\r\n' ;;
    */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra='' ;;
    *) extra='x-ratelimit-limit-requests: 999999999999\r\nx-ratelimit-remaining-requests: 999999999999\r\nx-ratelimit-reset-requests: 30s\r\n' ;;
  esac
fi
case "$url" in */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra="$plain_extra";; esac
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n%b\r\n' "$ctype" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health;;
  */v1/assignment) out=$assign;;
  */v1/models) out=$models;;
  */v1/responses) out=$responses;;
  */v1/messages) out=$messages;;
  */api/usage/recent*) out=$usage;;
  */v1/chat/completions) case "$body" in *'"stream": true'*) out=$stream;; *) out=$completion;; esac;;
  *) out='{}';;
esac
if [ -n "$outfile" ]; then printf '%s' "$out" > "$outfile"; printf '200'; else printf '%s\n200' "$out"; fi"##;
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "hdr_generic3",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("plain_generic3", "FAIL health/live"),
            ("hdr_figures", "FAIL completion 200 but empty content"),
            (
                "ratelimit_bounds",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("usage_over_cap", "FAIL completion 200 but empty content"),
            (
                "catalog_assign_bounds",
                "FAIL assignment roles not all ready",
            ),
            ("assign_stale", "FAIL assignment roles not all ready"),
            ("health_bounds", "FAIL health/live"),
            ("usage_row_bounds", "FAIL usage row lookup status=200"),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "\"server-timing\"",
            "\"x-forwarded-for\"",
            "\"cf-cache-status\"",
            "int(value) <= bound",
            "unscannable_text",
            "provider in (None, \"cache\")",
            "usage[\"output_tokens\"] <= 64",
            "(\"latency_p50_ms\", 86400000)",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn first_touch_wave139_proof_vendor_closed_headers() {
        // Wave 139 batch C: wave 138 closed the
        // reporting/browser/CDN grant layer and the
        // header figure bounds, but the next layer
        // beside them scored a full 9/9 against a
        // hostile stub: a vendor/proxy/echo layer
        // (server, x-powered-by, via, cf-ray and the
        // cf-/x-amz-/x-amzn-/x-envoy-/x-b3-/
        // x-litellm-/x-portkey-/helicone-/x-quota-/
        // x-credits-/grpc- families, bare request-id
        // and tracing ids, the IETF ratelimit pair,
        // and request echoes: authorization, cookie,
        // host, user-agent, accept) on the inference
        // and plain surfaces alike; invented
        // x-vibe-*/x-vr-* names outside the closed
        // header vocabulary the router states (a
        // credits-remaining/billing figure no proof
        // step earns); a Date years stale; a
        // content-length contradicting the body it
        // rides on; and a health body stating a
        // started_at in year 2999 beside status ok.
        // demo.sh carried the same vendor/unknown/
        // date/length layer; its beats judge them
        // now, dashboard surface included.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave139");
        let bin = dir.join("proofbin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r##"#!/bin/sh
url=""; hdrs=""; body=""; outfile=""; prev=""
for a in "$@"; do
  case "$prev" in -D) hdrs=$a;; -d) body=$a;; -o) outfile=$a;; esac
  prev=$a; url=$a
done
cat >/dev/null
role='{"model":"m","status":"ready","readiness":{"basis":"observed_success"}}'
models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":1}]}'
completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":0,"cost":0}}'
responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}'
messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1}}'
health='{"status":"ok"}'
usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1}]}'
stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}

data: [DONE]

'
ctype='application/json'
case "$body" in *stream*) ctype='text/event-stream';; esac
extra=''; plain_extra=''
generic='server-timing: banana;dur=999999\r\nnel: {"report_to":"banana"}\r\nreport-to: banana\r\nreporting-endpoints: banana\r\norigin-agent-cluster: ?1\r\nx-xss-protection: 0\r\nx-permitted-cross-domain-policies: all\r\nx-download-options: noopen\r\nx-dns-prefetch-control: on\r\nexpect-ct: banana\r\nfeature-policy: banana\r\npublic-key-pins: banana\r\ncontent-language: xx\r\ncontent-location: https://example.invalid/\r\naccept-patch: banana\r\nearly-data: 1\r\npriority: u=0\r\nspeculation-rules: "banana"\r\ndocument-policy: banana\r\nservice-worker-allowed: /\r\nx-ua-compatible: banana\r\np3p: banana\r\nx-cache: HIT\r\ncf-cache-status: HIT\r\nx-amz-cf-id: banana\r\nx-forwarded-for: 203.0.113.9\r\nx-forwarded-host: example.invalid\r\nx-forwarded-proto: https\r\nforwarded: for=203.0.113.9\r\nx-real-ip: 203.0.113.9\r\nsec-fetch-site: cross-site\r\nupgrade-insecure-requests: 1\r\ndnt: 1\r\n'
case "$PROOF_STUB_MODE" in
  hdr_generic3) extra=$generic ;;
  plain_generic3) plain_extra=$generic ;;
  hdr_figures)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6,"cost_micros":999999999999999,"cost":999999999.999999}}'
    responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6,"cost_micros":999999999999999,"cost":999999999.999999}}'
    messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":5,"output_tokens":1,"cost_micros":999999999999999,"cost":999999999.999999}}'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":5,"completion_tokens":1,"cost_micros":999999999999999,"failovers":999999999}]}'
    extra='x-vibe-router-cache: MISS\r\nx-vr-cache: MISS\r\nx-vibe-router-latency-ms: 1\r\nx-vr-latency-ms: 1\r\nx-vibe-router-failovers: 999999999\r\nx-vr-failovers: 999999999\r\nx-vibe-router-cost-micros: 999999999999999\r\nx-vr-cost-micros: 999999999999999\r\nx-vibe-router-rtk-saved-bytes: 999999999\r\nx-vr-rtk-saved-bytes: 999999999\r\nx-vibe-guardrails-action: warn\r\nx-vr-guardrails-action: warn\r\nx-vibe-guardrails-matches: 999999999\r\nx-vr-guardrails-matches: 999999999\r\nx-vibe-guardrails-kinds: email=999999999\r\nx-vr-guardrails-kinds: email=999999999\r\n' ;;
  usage_over_cap)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cost":999999999.999999}}'
    responses='{"id":"resp_1","object":"response","created_at":1700000000,"model":"m","status":"completed","incomplete_details":null,"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]}],"output_text":"OK","usage":{"input_tokens":999999999,"output_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cost":999999999.999999}}'
    messages='{"id":"msg_1","type":"message","role":"assistant","model":"m","stop_reason":"end_turn","stop_sequence":null,"content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":999999999,"output_tokens":999999,"cache_read_input_tokens":999999999,"cache_creation_input_tokens":999999999,"cost_micros":999999999999999,"cost":999999999.999999}}'
    stream='data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cost":999999999.999999}}

data: [DONE]

'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999}]}' ;;
  catalog_assign_bounds)
    role='{"model":"m","status":"ready","context_window":999999999999,"readiness":{"basis":"observed_success","last_success_age_secs":999999999999,"last_error_age_secs":999999999999}}'
    models='{"object":"list","data":[{"id":"m","object":"model","tier":"strong","latency_p50_ms":999999999,"context_length":999999999999,"max_output":999999999999,"samples":999999999999999,"success_samples":999999999999999,"success_rate":1,"ttft_p50_ms":999999999,"ttft_samples":999999999999,"throughput_p50_tps_milli":999999999999999,"throughput_samples":999999999999,"rpm_used":999999999999,"rpm_limit":999999999999,"free":false,"price_micros":{"prompt":999999999999999,"completion":999999999999999},"unit_price_micros":{"image":999999999999999,"speech_char":999999999999999,"transcription_second":999999999999999,"search_unit":999999999999999},"offer":{"type":"one_time_credit","grant_tokens_total":999999999999999999,"note":null},"data_policy":{"training":true,"retention":"retained","retention_days":999999999,"as_of":"2999-01-01"},"observed_limit":{"limit_requests":999999999999,"remaining_requests":999999999999,"limit_tokens":999999999999,"remaining_tokens":999999999999}}]}' ;;
  assign_stale)
    assign_stale=1 ;;
  health_bounds)
    health='{"status":"ok","uptime_secs":999999999999,"ready_count":999999999999}' ;;
  usage_row_bounds)
    completion='{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}'
    usage='{"rows":[{"request_id":"req-1","status":200,"error_code":null,"requested_model":"m","operation":"chat","provider":"stub","prompt_tokens":999999999,"completion_tokens":999999,"total_tokens":1000999998,"cost_micros":999999999999999,"cache_read_input_tokens":999999999,"failovers":999999999,"route":{"v":1,"chain_len":999999999,"failovers":999999999,"attempts":[{"index":0,"candidate":"stub/m","provider":"stub","model":"m","outcome":"served","verdict":"success","contacted":true,"sends":999999999}]}}]}' ;;
esac
vendor='server: nginx/1.25\r\nx-powered-by: Express\r\nvia: 1.1 banana\r\ncf-ray: banana\r\nx-amzn-requestid: banana\r\nx-amz-request-id: banana\r\nx-envoy-upstream-service-time: 1\r\nx-served-by: banana\r\nx-runtime: 1\r\nx-response-time: 1ms\r\nx-correlation-id: banana\r\nx-trace-id: banana\r\nx-span-id: banana\r\nrequest-id: banana\r\nopenai-processing-ms: 1\r\nopenai-version: banana\r\nx-openai-request-id: banana\r\nanthropic-organization-id: banana\r\nx-litellm-model-id: banana\r\nx-portkey-trace-id: banana\r\nratelimit: limit=1\r\nratelimit-policy: banana\r\nx-quota-remaining: 1\r\nx-credits-remaining: 1\r\ngrpc-status: 0\r\nauthorization: Bearer banana\r\ncookie: banana=1\r\nhost: example.invalid\r\nuser-agent: banana\r\naccept: banana\r\ncontent-md5: banana\r\nwarning: banana\r\nmime-version: 1.0\r\nconnection: banana\r\nkeep-alive: banana\r\nte: trailers\r\ntrailer: banana\r\nupgrade: banana\r\nx-aspnet-version: banana\r\nx-drupal-cache: HIT\r\nx-varnish: banana\r\nx-backend: banana\r\nx-upstream: banana\r\nx-cache-hits: 1\r\n'

case "$PROOF_STUB_MODE" in
  hdr_vendor) extra=$vendor ;;
  plain_vendor) plain_extra=$vendor ;;
  hdr_unknown_vibe) extra='x-vibe-router-credits-remaining: 999\r\nx-vr-credits-remaining: 999\r\nx-vibe-billing: banana\r\nx-vr-billing: banana\r\nx-vibe-router-unknown-thing: banana\r\n' ;;
  plain_unknown_vibe) plain_extra='x-vibe-router-credits-remaining: 999\r\nx-vr-credits-remaining: 999\r\nx-vibe-billing: banana\r\n' ;;
  health_extra) health='{"status":"ok","version":"999.999.999-banana","build":"banana","commit":"zzzz","started_at":"2999-01-01T00:00:00Z","ready":true,"live":true}' ;;
  date_stale) extra='date: Wed, 01 Jan 2020 00:00:00 GMT\r\n' ;;
  content_length) extra='content-length: 999999\r\n' ;;
esac
assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role}}"
if [ "$PROOF_STUB_MODE" = assign_stale ]; then
  assign="{\"roles\":{\"boss\":$role,\"code\":$role,\"debug\":$role,\"chat\":$role},\"refreshed_at\":\"2001-01-01T00:00:00Z\"}"
fi
if [ "$PROOF_STUB_MODE" = ratelimit_bounds ]; then
  case "$url" in
    */v1/messages) extra='anthropic-ratelimit-requests-limit: 999999999999\r\nanthropic-ratelimit-requests-remaining: 999999999999\r\n' ;;
    */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra='' ;;
    *) extra='x-ratelimit-limit-requests: 999999999999\r\nx-ratelimit-remaining-requests: 999999999999\r\nx-ratelimit-reset-requests: 30s\r\n' ;;
  esac
fi
case "$url" in */health/*|*/v1/assignment|*/v1/models|*/api/usage/recent*) extra="$plain_extra";; esac
if [ -n "$hdrs" ]; then
  printf 'HTTP/1.1 200 OK\r\ncontent-type: %s\r\nx-vibe-request-id: req-1\r\nx-request-id: req-1\r\nx-vibe-router-provider: stub\r\nx-vr-provider: stub\r\n%b\r\n' "$ctype" "$extra" > "$hdrs"
fi
case "$url" in
  */health/*) out=$health;;
  */v1/assignment) out=$assign;;
  */v1/models) out=$models;;
  */v1/responses) out=$responses;;
  */v1/messages) out=$messages;;
  */api/usage/recent*) out=$usage;;
  */v1/chat/completions) case "$body" in *'"stream": true'*) out=$stream;; *) out=$completion;; esac;;
  *) out='{}';;
esac
if [ -n "$outfile" ]; then printf '%s' "$out" > "$outfile"; printf '200'; else printf '%s\n200' "$out"; fi"##;
        let curl = bin.join("curl");
        std::fs::write(&curl, script).unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run_proof = |mode: &str| {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .arg("m")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .env("PROOF_STUB_MODE", mode)
                .env("VIBE_ROUTER_URL", "http://127.0.0.1:20128")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let (ok, text) = run_proof("honest");
        assert!(
            ok && text.contains("9 pass, 0 fail"),
            "honest proof still passes 9/9: {text}"
        );
        for (mode, needle) in [
            (
                "hdr_vendor",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("plain_vendor", "FAIL health/live"),
            (
                "hdr_unknown_vibe",
                "FAIL completion 200 carried malformed stated headers",
            ),
            ("plain_unknown_vibe", "FAIL health/live"),
            ("health_extra", "FAIL health/live"),
            (
                "date_stale",
                "FAIL completion 200 carried malformed stated headers",
            ),
            (
                "content_length",
                "FAIL completion 200 carried malformed stated headers",
            ),
        ] {
            let (ok, text) = run_proof(mode);
            assert!(
                !ok && text.contains(needle),
                "{mode} must fail with {needle:?}: {text}"
            );
        }
        // demo.sh twins (static: the demo beats run
        // against the real binary in the gate).
        let demo = std::fs::read_to_string(root.join("examples/demo/demo.sh")).unwrap();
        for needle in [
            "\"x-powered-by\"",
            "\"cf-\"",
            "known_vibe",
            "604800",
            "content-length",
            "\"authorization\"",
        ] {
            assert!(demo.contains(needle), "demo judges {needle:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loopback_host_trailing_dot_wave85() {
        // Wave 85 batch B: `localhost.` (FQDN root dot) was
        // treated as remote by the admin CLI, refusing the
        // configured key over plain HTTP to this machine.
        for host in [
            "localhost",
            "localhost.",
            "LOCALHOST.",
            "app.localhost",
            "app.localhost.",
            "127.0.0.1",
            "::1",
            "[::1]",
            "0.0.0.0",
        ] {
            assert!(is_loopback_host(host), "{host} is loopback");
        }
        for host in [
            "localhost.evil.example",
            "localhost.evil.example.",
            "evillocalhost",
            "localhost..",
            "192.168.1.20",
            "example.com",
        ] {
            assert!(!is_loopback_host(host), "{host} is not loopback");
        }
    }

    #[test]
    fn docker_fresh_start_entrypoint_creates_open_default_config() {
        // Wave 80 batch C: the documented fresh Docker run
        // exited — the image passed an explicit
        // /data/vibe-router.toml that a fresh volume does not
        // have, and even an empty config would refuse open
        // serving on 0.0.0.0. Static check (no Docker in the
        // test environment): the entrypoint creates that
        // config only when missing, with the explicit
        // open-non-loopback opt-in inside it, and the README
        // warns the published port is open until keys are set.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dockerfile = std::fs::read_to_string(root.join("Dockerfile")).unwrap();
        let entrypoint = std::fs::read_to_string(root.join("docker-entrypoint.sh"))
            .expect("docker-entrypoint.sh exists");
        let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
        assert!(dockerfile.contains("docker-entrypoint.sh"), "{dockerfile}");
        assert!(
            dockerfile.contains("ENTRYPOINT [\"/usr/local/bin/docker-entrypoint.sh\"]"),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains("\"--config\", \"/data/vibe-router.toml\""),
            "{dockerfile}"
        );
        // Never overwrite an operator-mounted config, and a
        // broken symlink is left for the binary to refuse
        // loudly instead of being replaced.
        assert!(entrypoint.contains("! -e"), "{entrypoint}");
        assert!(entrypoint.contains("! -L"), "{entrypoint}");
        assert!(entrypoint.contains("exec vibe-router"), "{entrypoint}");
        let config = entrypoint
            .split("<<'EOF_CONFIG'")
            .nth(1)
            .and_then(|rest| rest.split("\nEOF_CONFIG").next())
            .expect("entrypoint embeds a default config heredoc");
        let cfg = AppConfig::parse_str(config).expect("docker default config parses");
        assert!(cfg.providers.is_empty(), "zero providers on fresh start");
        assert_eq!(cfg.server.host, "0.0.0.0");
        assert!(
            cfg.server.allow_open_non_loopback,
            "explicit opt-in only inside the Docker default config"
        );
        assert!(
            readme.contains("docker-entrypoint.sh") || readme.contains("entrypoint creates"),
            "README names the fresh-start mechanism"
        );
        let readme_flat = readme.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            readme_flat.contains("anyone who can reach the published port"),
            "README warns the published port is open until keys are set"
        );
    }

    #[test]
    fn first_touch_contracts_wave89() {
        // Wave 89 batch C (first-touch audit): the private
        // files .gitignore keeps out of git were not kept
        // out of the Docker build context; the installers
        // never stated the platform floor; proof.sh died on
        // macOS bash 3.2 empty arrays under set -u and
        // defaulted to a stale port; demo.sh set its trap
        // after the temp dir and early exits and let a bad
        // port reach a Python traceback; README relative
        // links broke outside the repo (release tarball).
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };

        // 1. .dockerignore mirrors the private .gitignore set.
        let dockerignore = read(".dockerignore");
        let lines: Vec<&str> = dockerignore.lines().map(str::trim).collect();
        for required in [
            ".env",
            ".env.*",
            "vibe-router.local.toml",
            "vibe-router.toml",
            ".vibe_router_token",
            "*.vibe_router_token",
            "portable_data/",
            "*.sqlite",
            "*.db",
            "*.db.lock",
            "*.log",
        ] {
            assert!(
                lines.contains(&required),
                ".dockerignore must exclude {required}: {dockerignore}"
            );
        }

        // 2. Installer platform floor, stated and enforced.
        let install_sh = read("install.sh");
        assert!(install_sh.contains("glibc >= 2.39"), "{install_sh}");
        assert!(
            install_sh.contains("getconf GNU_LIBC_VERSION") || install_sh.contains("ldd --version"),
            "glibc preflight: {install_sh}"
        );
        // Wave 102 batch C: the test-run captures
        // --version and compares it with the requested
        // version, so the spelling is no longer
        // >/dev/null; the ordering contract is unchanged.
        let staged = install_sh
            .find("--version 2>/dev/null")
            .expect("staged binary test-run");
        let installed = install_sh.find("install -m 0755").expect("install step");
        assert!(
            staged < installed,
            "test-run before installing, so no dead binary is left in place"
        );
        // Wave 92 batch C: INT/TERM exit 130/143 through
        // the EXIT cleanup (the old trap cleaned up and
        // let the script carry on), traps precede every
        // download, and the install is atomic — staged
        // temp inside the install dir, renamed over the
        // destination, never copied straight onto it.
        for needle in [
            "trap cleanup EXIT",
            "trap 'exit 130' INT",
            "trap 'exit 143' TERM",
            "mktemp \"${INSTALL_DIR}/.vibe-router.tmp.XXXXXX\"",
            "mv -f \"$staged\" \"${INSTALL_DIR}/vibe-router\"",
        ] {
            assert!(install_sh.contains(needle), "install.sh: {needle}");
        }
        assert!(
            !install_sh.contains("trap 'rm -rf"),
            "signal trap must exit, not only clean up: {install_sh}"
        );
        let trap_at = install_sh.find("trap cleanup EXIT").unwrap();
        // Not bare "curl -fsSL": the header comment's
        // one-liner precedes the traps.
        let download_at = install_sh.find("Downloading Vibe Router").unwrap();
        assert!(trap_at < download_at, "traps precede downloads");
        let stage_at = install_sh.find(".vibe-router.tmp").unwrap();
        let rename_at = install_sh.find("mv -f").unwrap();
        assert!(staged < stage_at && stage_at < rename_at);
        assert!(
            install_sh.contains("Nothing was installed")
                && install_sh.contains("build from source"),
            "failure names the remedy: {install_sh}"
        );
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("PROCESSOR_ARCHITECTURE")
                && install_ps1.contains("AMD64")
                && install_ps1.contains("Write-Warning"),
            "non-AMD64 warning: {install_ps1}"
        );
        let staged_ps1 = install_ps1
            .find("--version")
            .expect("staged binary test-run");
        let copied_ps1 = install_ps1.find("Copy-Item").expect("install copy step");
        assert!(
            staged_ps1 < copied_ps1,
            "ps1 test-runs the staged binary before overwriting any existing install"
        );
        // Wave 97 batch C: a mirror-hosted checksums.txt
        // with CRLF endings made awk's $2 carry the \r,
        // so a valid entry read as "no checksum entry";
        // and an archive whose layout is not the release
        // layout (binary at the root) failed the staged
        // test-run as "does not run ... glibc >= 2.39",
        // blaming the platform for a packaging error.
        // The checksum parse strips the \r, and both
        // installers name a missing staged binary as an
        // archive-layout error before any test-run.
        for needle in [
            "sub(/\\r$/, \"\", $2)",
            "archive layout",
            "[ -f \"${tmp}/vibe-router-${version}-${target}/vibe-router\" ]",
        ] {
            assert!(install_sh.contains(needle), "install.sh: {needle}");
        }
        assert!(
            install_ps1.contains("Test-Path $Staged") && install_ps1.contains("archive layout"),
            "ps1 names a missing staged binary: {install_ps1}"
        );
        let readme = read("README.md");
        for needle in ["glibc >= 2.39", "macOS 15", "AMD64"] {
            assert!(readme.contains(needle), "README floor states {needle}");
        }

        // 3. proof.sh: bash 3.2 empty-array idiom, port 20128.
        let proof = read("scripts/proof.sh");
        assert!(
            proof.contains("http://127.0.0.1:20128"),
            "default port aligned: {proof}"
        );
        assert!(!proof.contains("20140"), "stale port gone: {proof}");
        for line in proof.lines() {
            for array in ["AUTH[@]", "ADMIN_AUTH[@]"] {
                if line.contains(array) {
                    assert!(
                        line.contains("[@]+"),
                        "bare empty-array expansion breaks bash 3.2 set -u: {line}"
                    );
                }
            }
        }
        // Wave 90 batch C: request bodies are json.dumps
        // with the model via the environment, never shell
        // interpolation into a JSON string; the streaming
        // step requires content + finish/[DONE] with no
        // error frame, and a curl timeout fails.
        assert!(
            proof.contains("json.dumps") && proof.contains("PROOF_MODEL_VALUE"),
            "proof bodies built with json.dumps: {proof}"
        );
        assert!(
            !proof.contains("\\\"$MODEL\\\""),
            "model interpolated into a JSON body: {proof}"
        );
        for needle in ["[DONE]", "finish_reason", "error-frame", "STREAM_CURL"] {
            assert!(proof.contains(needle), "stream verdict checks {needle}");
        }
        // Wave 92 batch C: --help/extra args print usage
        // and make no requests (arg parsing precedes the
        // first request), the printed BASE redacts
        // userinfo/query, and a per-choice error or
        // finish_reason "error" is a stream failure.
        for needle in [
            "usage()",
            "DISPLAY_BASE",
            "redact_base",
            "choice.get(\"error\")",
            "reason.strip().lower() in (",
        ] {
            assert!(proof.contains(needle), "proof.sh wave92: {needle}");
        }
        assert!(
            proof.contains("proof: $DISPLAY_BASE") && !proof.contains("proof: $BASE"),
            "header prints the redacted base only: {proof}"
        );
        #[cfg(unix)]
        for (script, args, want_success) in [
            ("scripts/proof.sh", vec!["--help"], true),
            ("scripts/proof.sh", vec!["a", "b"], false),
            ("scripts/proof.sh", vec!["--bogus"], false),
            ("examples/demo/demo.sh", vec!["--help"], true),
            ("examples/demo/demo.sh", vec!["a", "b"], false),
            ("examples/demo/demo.sh", vec!["--bogus"], false),
        ] {
            let out = std::process::Command::new("bash")
                .arg(root.join(script))
                .args(&args)
                .output()
                .unwrap();
            assert_eq!(
                out.status.success(),
                want_success,
                "{script} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(text.contains("Usage:"), "{script} {args:?} usage: {text}");
        }

        // Wave 94 batch C: a query/fragment on
        // VIBE_ROUTER_URL mangled every request path
        // (`$BASE/health` landed after the query). It is
        // a named setup error before the first request,
        // and the pasted value (a token query) is never
        // printed back.
        #[cfg(unix)]
        for base in [
            "http://127.0.0.1:20128?token=sekrit",
            "http://127.0.0.1:20128#frag",
            "http://127.0.0.1:20128/base?x=1",
        ] {
            let out = std::process::Command::new("bash")
                .arg(root.join("scripts/proof.sh"))
                .env("VIBE_ROUTER_URL", base)
                .output()
                .unwrap();
            assert!(!out.status.success(), "proof.sh {base} must refuse");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                text.contains("FAIL setup: VIBE_ROUTER_URL"),
                "named setup error: {text}"
            );
            assert!(
                text.contains("query") && text.contains("fragment"),
                "names the defect: {text}"
            );
            assert!(!text.contains("sekrit"), "value never printed: {text}");
            assert!(
                !text.contains("== proof:") && !text.contains("PASS "),
                "refused before the first request: {text}"
            );
        }

        // Wave 95 batch C: a base URL pasted with
        // trailing slashes and/or one trailing `/v1`
        // (the OpenAI base-URL spelling) used to mangle
        // every path (`/v1/v1/models`, `//health`). The
        // script strips them; request paths stay exact.
        #[cfg(unix)]
        {
            use std::io::{Read, Write};
            for suffix in ["/", "///", "/v1", "/v1/", "/v1///"] {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                let (tx, rx) = std::sync::mpsc::channel::<String>();
                std::thread::spawn(move || {
                    // Eight bounded requests (usage skips:
                    // no request-id header is served).
                    for _ in 0..8 {
                        let Ok((mut stream, _)) = listener.accept() else {
                            return;
                        };
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let mut want = usize::MAX;
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    let text = String::from_utf8_lossy(&buf);
                                    if let Some(head_end) = text.find("\r\n\r\n") {
                                        let head = &text[..head_end];
                                        let len = head
                                            .lines()
                                            .find_map(|line| {
                                                line.to_ascii_lowercase()
                                                    .strip_prefix("content-length:")
                                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                            })
                                            .unwrap_or(0);
                                        want = head_end + 4 + len;
                                    }
                                    if buf.len() >= want {
                                        break;
                                    }
                                }
                            }
                        }
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        let path = text
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let _ = tx.send(path);
                        let body = "{}";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                });
                let out = std::process::Command::new("bash")
                    .arg(root.join("scripts/proof.sh"))
                    .env(
                        "VIBE_ROUTER_URL",
                        format!("http://127.0.0.1:{port}{suffix}"),
                    )
                    .env("PROOF_TIMEOUT", "5")
                    .env_remove("VIBE_ROUTER_API_KEY")
                    .env_remove("VIBE_ROUTER_ADMIN_KEY")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("ALL_PROXY")
                    .output()
                    .unwrap();
                let paths: Vec<String> = (0..8)
                    .map(|_| {
                        rx.recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap_or_else(|_| {
                                panic!(
                                    "proof.sh {suffix}: request paths missing; stdout: {}",
                                    String::from_utf8_lossy(&out.stdout)
                                )
                            })
                    })
                    .collect();
                assert_eq!(
                    paths,
                    vec![
                        "/health/live",
                        "/health/ready",
                        "/v1/assignment",
                        "/v1/models",
                        "/v1/chat/completions",
                        "/v1/responses",
                        "/v1/messages",
                        "/v1/chat/completions",
                    ],
                    "proof.sh base suffix {suffix:?} keeps exact paths"
                );
                let _ = out;
            }
        }

        // 5. demo.sh: trap before temp/exits, wait on
        // cleanup, numeric port validation.
        let demo = read("examples/demo/demo.sh");
        let trap_at = demo.find("trap cleanup EXIT").expect("cleanup trap");
        let temp_at = demo.find("mktemp").expect("temp dir creation");
        assert!(trap_at < temp_at, "trap precedes the temp dir");
        assert!(
            demo.contains("wait \"$ROUTER_PID\"") && demo.contains("wait \"$MOCK_PID\""),
            "cleanup waits after kill: {demo}"
        );
        assert!(
            demo.contains("validate_port") && demo.contains("65535"),
            "port range validation: {demo}"
        );
        assert!(
            demo.contains("exit 130") && demo.contains("exit 143"),
            "INT/TERM traps exit after cleanup, not resume: {demo}"
        );
        // Wave 96 batch C: the generated demo config is
        // chmod 600, so a stranger's first run does not
        // open with group-readable/writable warnings
        // about a file the script itself just created
        // (umask 022/007 both trip the config check).
        assert!(
            demo.contains("chmod 600 \"$CONFIG\""),
            "demo config restricted before validate/serve: {demo}"
        );
        #[cfg(unix)]
        for (name, port, needle) in [
            ("non-numeric", "abc", "must be a port number"),
            ("zero", "0", "must be a port number"),
            ("too-big", "65536", "must be a port number"),
            ("numeric-duplicate", "020151", "must be distinct"),
        ] {
            let out = std::process::Command::new("bash")
                .arg(root.join("examples/demo/demo.sh"))
                .arg("/nonexistent-vibe-router")
                .env("VIBE_DEMO_PORT", port)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{name} port refused: {stderr}");
            assert!(stderr.contains(needle), "{name}: {stderr}");
            assert!(
                !stderr.contains("Traceback"),
                "{name} must not traceback: {stderr}"
            );
        }

        // 6. README links absolute (tarball-safe).
        assert!(
            !readme.contains("](examples/") && !readme.contains("](docs/"),
            "no relative examples/docs links in README"
        );
        assert!(
            readme.contains("https://github.com/ChukarAI/Vibe_Router/tree/main/examples/demo"),
            "demo link absolute"
        );
        assert!(
            readme.contains(
                "https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/docs/assets/dashboard-portrait.png"
            ),
            "dashboard image absolute"
        );

        // 10. Banner two auth lines; RSS freeze agrees
        // README/ARCHITECTURE; release draft current
        // approx; no stale line pointers.
        assert!(
            readme.contains("Auth:      inference open (no API key required)")
                && readme.contains("dashboard admin open (no key required)"),
            "banner states inference and dashboard auth separately"
        );
        // Wave 92 batch C: the README example banner is
        // the banner the binary actually renders for that
        // config — title centred over the 49-cell box
        // (it sat five cells right), every line aligned.
        let banner_lines = [
            "VIBE ROUTER v0.1.0",
            "Endpoint:  http://127.0.0.1:20128/v1",
            "Claude:    http://127.0.0.1:20128/v1/messages",
            "Dashboard: http://127.0.0.1:20128/",
            "Auth:      inference open (no API key required)",
            "           dashboard admin open (no key required)",
            "Profile:   workstation (RAM: 8192MB, Cores: 4)",
            "Providers: 2",
            "Storage:   vibe-router.db",
        ];
        let width = banner_lines.iter().map(|l| l.len()).max().unwrap();
        let mut lines: Vec<String> = banner_lines.iter().map(|l| l.to_string()).collect();
        let pad = (width - banner_lines[0].len()) / 2;
        lines[0] = format!("{}{}", " ".repeat(pad), banner_lines[0]);
        let rendered = render_banner(&lines);
        assert!(
            readme.contains(&rendered),
            "README banner matches render_banner output:\n{rendered}"
        );
        let architecture = read("ARCHITECTURE.md");
        // Freeze values as documented in both files
        // (wave 92 batch C: the needles still named the
        // pre-wave-91 freeze, so this test failed at HEAD
        // against the current README/ARCHITECTURE pair).
        for needle in ["15.59 MiB", "6121", "6210"] {
            assert!(readme.contains(needle), "README RSS freeze {needle}");
            assert!(
                architecture.contains(needle),
                "ARCHITECTURE RSS freeze {needle}"
            );
        }
        let release = read("docs/release-1.0.0.md");
        assert!(
            release.contains("~16.5 MB") && release.contains("~15 MiB RAM"),
            "release draft size/RAM current approx: {release}"
        );
        assert!(
            !release.contains("README.md:"),
            "no stale README line pointers: {release}"
        );
    }

    #[test]
    fn first_touch_spellings_wave101() {
        // Wave 101 batch C (first-touch audit): natural
        // spellings a stranger reaches for must not silently
        // misbehave — a mirror base URL with a trailing
        // slash doubled the download separator in both
        // installers, `DEMO_KEEP_RUNNING=true` was ignored
        // so the demo cleaned up instead of staying up, the
        // proof catalog count uncounted a measured 0 ms p50
        // (unknown is null, never zero), and the README
        // OpenAI SDK stream snippet indexed `choices[0]`
        // into the terminal usage chunk, which carries no
        // choices, crashing at the end of a good stream.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let install_sh = read("install.sh");
        assert!(
            install_sh.contains("base_url=\"${base_url%/}\""),
            "install.sh strips a trailing slash from the base URL: {install_sh}"
        );
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("$BaseUrl.TrimEnd('/')"),
            "install.ps1 strips a trailing slash from the base URL: {install_ps1}"
        );
        let proof = read("scripts/proof.sh");
        assert!(
            proof.contains("type(m.get('latency_p50_ms')) is int and m.get('latency_p50_ms') >= 0"),
            "proof counts a present 0 ms latency: {proof}"
        );
        let readme = read("README.md");
        assert!(
            readme.contains("if not chunk.choices:"),
            "README SDK snippet guards the usage chunk"
        );
        assert!(
            !readme.contains("content = chunk.choices[0].delta.content or \"\"\n    print")
                || readme.contains("if not chunk.choices:\n        continue"),
            "the guard precedes the indexing"
        );
        // The demo keep-running spellings, exercised: an
        // invalid value is a named usage error before
        // anything starts, and `true` passes the gate (it
        // then fails later on the missing binary, proving
        // the gate accepted it).
        #[cfg(unix)]
        {
            let out = std::process::Command::new("bash")
                .arg(root.join("examples/demo/demo.sh"))
                .arg("/nonexistent-vibe-router")
                .env("DEMO_KEEP_RUNNING", "banana")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "invalid value refused: {stderr}");
            assert!(
                stderr.contains("DEMO_KEEP_RUNNING must be 1"),
                "named error: {stderr}"
            );
            let out = std::process::Command::new("bash")
                .arg(root.join("examples/demo/demo.sh"))
                .arg("/nonexistent-vibe-router")
                .env("DEMO_KEEP_RUNNING", "true")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("binary not found"),
                "true passes the keep-running gate: {stderr}"
            );
        }
    }

    #[test]
    fn first_touch_installer_parity_wave102() {
        // Wave 102 batch C (first-touch audit, local
        // mirror simulation): install.sh refused a valid
        // archive whose checksums.txt entry carried
        // uppercase hex (install.ps1 lowercases, sh did
        // not) and one whose filename carried a `./`
        // prefix; a version pasted with surrounding
        // spaces reached curl and the failure blamed
        // unpublished release assets; and a staged binary
        // whose own --version disagreed with the requested
        // version installed silently under the requested
        // name. Both installers now normalise the checksum
        // entry, trim and validate the version before any
        // download, and refuse a staged version mismatch.
        // install.ps1 additionally forces TLS 1.2 (Windows
        // PowerShell 5.1 defaults can predate it, and
        // GitHub requires it) and names the remedy when
        // the destination exe is running and locked.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let install_sh = read("install.sh");
        for needle in [
            "tolower($1)",
            "sub(/^\\.\\//, \"\", $2)",
            "is not a release version (expected e.g. 1.0.0)",
            "does not match the requested version",
        ] {
            assert!(install_sh.contains(needle), "install.sh: {needle}");
        }
        let install_ps1 = read("install.ps1");
        for needle in [
            "SecurityProtocol",
            "Tls12",
            "is not a release version (expected e.g. 1.0.0)",
            "does not match the requested version",
            "is it running?",
        ] {
            assert!(install_ps1.contains(needle), "install.ps1: {needle}");
        }
        // Wave 121 batch C: the ./ strip is a
        // repeated-prefix StartsWith loop now.
        assert!(
            install_ps1.contains("while ($entry -and ($entry.StartsWith('./')"),
            "install.ps1 strips a ./ checksum prefix: {install_ps1}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave104_healthcheck_installer_demo() {
        // Wave 104 batch C (first-touch audit): the Docker
        // HEALTHCHECK hardcoded port 20128, so a container
        // started with an overridden --port (or a config
        // port and no --port) reported unhealthy forever
        // while serving fine; the installers accepted
        // version spellings that are not release versions
        // (`1.0.0-`, `1.0.0+`, `01.0.0`, and on Windows
        // empty components) and mirror base URLs carrying
        // a query/fragment, so the download failure then
        // blamed unpublished assets; and demo.sh treated a
        // directory as the binary (directories are +x) and
        // died with a bare "Is a directory".
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };

        // Docker: the healthcheck follows the configured
        // bind, exercised through the real script with a
        // stub curl that records the URL it was asked for.
        let dockerfile = read("Dockerfile");
        assert!(
            dockerfile.contains("docker-healthcheck.sh"),
            "Dockerfile ships the healthcheck script: {dockerfile}"
        );
        assert!(
            !dockerfile.contains("127.0.0.1:20128/health/ready"),
            "healthcheck must not hardcode the default port: {dockerfile}"
        );
        let dir = temp_dir("healthcheck-wave104");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let curl_stub = bin.join("curl");
        std::fs::write(
            &curl_stub,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '{\"status\":\"ok\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&curl_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let cmdline = dir.join("cmdline");
        let config = dir.join("vibe-router.toml");
        let run_healthcheck = |argv: &[&str], config_body: Option<&str>| -> (bool, String) {
            let mut raw = Vec::new();
            for arg in argv {
                raw.extend_from_slice(arg.as_bytes());
                raw.push(0);
            }
            std::fs::write(&cmdline, raw).unwrap();
            match config_body {
                Some(body) => std::fs::write(&config, body).unwrap(),
                None => {
                    std::fs::remove_file(&config).ok();
                }
            }
            let out = std::process::Command::new("sh")
                .arg(root.join("docker-healthcheck.sh"))
                .env("PATH", &path_env)
                .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
                .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", &config)
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        // Overridden --port wins over the config port.
        let (ok, text) = run_healthcheck(
            &[
                "vibe-router",
                "serve",
                "--host",
                "0.0.0.0",
                "--port",
                "8080",
                "--config",
                "/data/vibe-router.toml",
            ],
            Some("[server]\nport = 9090\n"),
        );
        assert!(
            ok && text.contains("http://127.0.0.1:8080/health/ready"),
            "{text}"
        );
        // Attached/equals short forms, IPv6 wildcard host.
        let (ok, text) = run_healthcheck(
            &[
                "/usr/local/bin/vibe-router",
                "serve",
                "--host=::",
                "-p=7070",
            ],
            None,
        );
        assert!(
            ok && text.contains("http://[::1]:7070/health/ready"),
            "{text}"
        );
        // No --port: the config [server] port is followed,
        // ignoring comments and other sections' ports.
        let (ok, text) = run_healthcheck(
            &["vibe-router", "serve", "--config", "/data/vibe-router.toml"],
            Some(
                "# port = 1111\n[storage]\nport = 2222\n[server]\nhost = \"0.0.0.0\"\nport = 9_090 # mine\n",
            ),
        );
        assert!(
            ok && text.contains("http://127.0.0.1:9090/health/ready"),
            "{text}"
        );
        // Dotted server.port spelling.
        let (ok, text) = run_healthcheck(
            &["vibe-router", "serve"],
            Some("server.port = 6060\nserver.host = \"192.168.1.5\"\n"),
        );
        assert!(
            ok && text.contains("http://192.168.1.5:6060/health/ready"),
            "{text}"
        );
        // Nothing configured: the documented default.
        let (ok, text) = run_healthcheck(&["vibe-router", "serve"], None);
        assert!(
            ok && text.contains("http://127.0.0.1:20128/health/ready"),
            "{text}"
        );
        // A foreign PID 1 cmdline is not parsed for flags.
        let (ok, text) = run_healthcheck(&["sleep", "--port", "1234"], None);
        assert!(
            ok && text.contains("http://127.0.0.1:20128/health/ready"),
            "{text}"
        );
        // An invalid configured port fails the check by
        // name instead of probing some other port green.
        let (ok, text) =
            run_healthcheck(&["vibe-router", "serve"], Some("[server]\nport = 99999\n"));
        assert!(!ok && text.contains("port"), "invalid port named: {text}");

        // Installers refuse non-release versions and
        // query/fragment mirror bases before any download.
        for (version, base) in [
            ("1.0.0-", "http://127.0.0.1:9/x"),
            ("1.0.0+", "http://127.0.0.1:9/x"),
            ("01.0.0", "http://127.0.0.1:9/x"),
            ("1.0.0-alpha..1", "http://127.0.0.1:9/x"),
            ("1.0.0", "http://127.0.0.1:9/x?y=1"),
            ("1.0.0", "http://127.0.0.1:9/x#frag"),
            ("1.0.0", "notaurl"),
            ("1.0.0", "https://"),
        ] {
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("VIBE_ROUTER_VERSION", version)
                .env("VIBE_ROUTER_BASE_URL", base)
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "{version} {base}: {text}");
            assert!(
                !text.contains("Downloading"),
                "refused before download ({version} {base}): {text}"
            );
            assert!(
                text.contains("is not a release version") || text.contains("VIBE_ROUTER_BASE_URL"),
                "named refusal ({version} {base}): {text}"
            );
        }
        // install.ps1 parity (static only, no Windows here):
        // the version regex refuses empty components and a
        // trailing -/+, and the base URL check exists.
        let install_ps1 = read("install.ps1");
        assert!(
            install_ps1.contains("VIBE_ROUTER_BASE_URL must not contain"),
            "ps1 refuses query/fragment bases: {install_ps1}"
        );
        assert!(
            !install_ps1.contains("[0-9A-Za-z.+-]*$"),
            "ps1 version regex must not accept empty components: {install_ps1}"
        );

        // demo.sh: a directory is not a binary.
        let out = std::process::Command::new("bash")
            .arg(root.join("examples/demo/demo.sh"))
            .arg(&dir)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "directory refused: {text}");
        assert!(
            text.contains("binary not found"),
            "named refusal, not a bare shell error: {text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn first_touch_wave105_proxy_musl_version_demo() {
        // Wave 105 batch C (first-touch audit): a proxy in
        // the environment with no no_proxy made proof.sh
        // fail every step status=000 and the Docker
        // HEALTHCHECK report a healthy gateway unhealthy
        // (loopback targets must never be proxied; demo.sh
        // already guarded this); install.sh accepted
        // version spellings install.ps1 refuses (`1.0.0.4`,
        // `1a.0.0`, `1.0.0-+build`, `vv1.0.0`) so the 404
        // blamed unpublished assets, and on musl systems
        // it downloaded before discovering the glibc binary
        // cannot exec; demo.sh refused a bare `vibe-router`
        // sitting executable on PATH as "not found"; and
        // .dockerignore swept *.pem/*.key key material
        // beside the clone into the build context.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
        };
        let dir = temp_dir("first-touch-wave105");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run_text = |out: &std::process::Output| {
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        };

        // Installers refuse non-release versions before
        // any download (install.ps1 regex parity).
        for version in [
            "1.0.0.4",
            "1a.0.0",
            "1.0.0-+build",
            "vv1.0.0",
            "1.0.0-alpha.+build",
        ] {
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("VIBE_ROUTER_VERSION", version)
                .env("VIBE_ROUTER_BASE_URL", "file:///nonexistent-dist")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .output()
                .unwrap();
            let text = run_text(&out);
            assert!(!out.status.success(), "{version}: {text}");
            assert!(
                text.contains("is not a release version") && !text.contains("Downloading"),
                "refused by name before download ({version}): {text}"
            );
        }

        // musl is refused by name before any download.
        stub("getconf", "#!/bin/sh\nexit 1\n");
        stub(
            "ldd",
            "#!/bin/sh\necho 'musl libc (x86_64)'\necho 'Version 1.2.5'\n",
        );
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("PATH", &path_env)
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", "file:///nonexistent-dist")
            .output()
            .unwrap();
        let text = run_text(&out);
        assert!(!out.status.success(), "musl refused: {text}");
        assert!(
            text.contains("musl") && !text.contains("Downloading"),
            "musl named before download: {text}"
        );
        std::fs::remove_file(bin.join("getconf")).ok();
        std::fs::remove_file(bin.join("ldd")).ok();

        // The healthcheck probe never goes through a
        // proxy: the stub curl records its arguments.
        stub(
            "curl",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\nprintf '{\"status\":\"ok\"}'\n",
        );
        let cmdline = dir.join("cmdline");
        std::fs::write(
            &cmdline,
            b"vibe-router\0serve\0--port\0"
                .iter()
                .chain(b"20199\0")
                .copied()
                .collect::<Vec<u8>>(),
        )
        .unwrap();
        let out = std::process::Command::new("sh")
            .arg(root.join("docker-healthcheck.sh"))
            .env("PATH", &path_env)
            .env("VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE", &cmdline)
            .env("VIBE_ROUTER_HEALTHCHECK_CONFIG", dir.join("absent.toml"))
            .env("http_proxy", "http://127.0.0.1:9")
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .output()
            .unwrap();
        let text = run_text(&out);
        assert!(
            out.status.success()
                && text.contains("--noproxy")
                && text.contains("20199/health/ready"),
            "healthcheck bypasses proxy: {text}"
        );

        // proof.sh puts loopback in no_proxy before its
        // first request: the stub curl records the
        // environment it was called with and fails, so
        // the proof fails fast but the recording proves
        // the bypass was exported.
        let record = dir.join("proof-no-proxy.txt");
        stub(
            "curl",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$no_proxy\" >> '{}'\nexit 7\n",
                record.display()
            ),
        );
        let out = std::process::Command::new("bash")
            .arg(root.join("scripts/proof.sh"))
            .arg("demo")
            .env("PATH", &path_env)
            .env("VIBE_ROUTER_URL", "http://127.0.0.1:20199")
            .env("http_proxy", "http://127.0.0.1:9")
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "stubbed proof fails: {}",
            run_text(&out)
        );
        let recorded = std::fs::read_to_string(&record).unwrap_or_default();
        assert!(
            recorded.contains("127.0.0.1") && recorded.contains("localhost"),
            "proof exports loopback no_proxy: {recorded}"
        );
        std::fs::remove_file(bin.join("curl")).ok();

        // demo.sh resolves a bare binary name on PATH:
        // the fake fails the validate beat, which proves
        // resolution happened (not "binary not found").
        stub("vibe-router", "#!/bin/sh\nexit 1\n");
        let out = std::process::Command::new("bash")
            .arg(root.join("examples/demo/demo.sh"))
            .arg("vibe-router")
            .env("PATH", &path_env)
            .env("VIBE_DEMO_PORT", "29150")
            .env("VIBE_DEMO_PRIMARY_PORT", "29151")
            .env("VIBE_DEMO_BACKUP_PORT", "29152")
            .env("VIBE_DEMO_PEER_PORT", "29153")
            .output()
            .unwrap();
        let text = run_text(&out);
        assert!(!out.status.success(), "fake binary fails demo: {text}");
        assert!(
            text.contains("Validate the demo config") && !text.contains("binary not found"),
            "bare name resolved on PATH: {text}"
        );

        // A corrupt archive with a matching checksum is
        // named, not a bare tar error (ps1 parity is
        // static: no Windows here).
        let dist = dir.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        let archive_name = format!(
            "vibe-router-1.0.0-{}-{}.tar.gz",
            if cfg!(target_arch = "aarch64") {
                "aarch64"
            } else {
                "x86_64"
            },
            if cfg!(target_os = "macos") {
                "apple-darwin"
            } else {
                "unknown-linux-gnu"
            }
        );
        std::fs::write(dist.join(&archive_name), b"not a tarball").unwrap();
        // sha256 of b"not a tarball", computed once here
        // via the installer's own tools is overkill: use
        // a fixed digest of the exact bytes above.
        let digest = {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "sha256sum '{}' 2>/dev/null || shasum -a 256 '{}'",
                    dist.join(&archive_name).display(),
                    dist.join(&archive_name).display()
                ))
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        std::fs::write(
            dist.join("checksums.txt"),
            format!("{digest}  {archive_name}\n"),
        )
        .unwrap();
        let out = std::process::Command::new("sh")
            .arg(root.join("install.sh"))
            .env("VIBE_ROUTER_VERSION", "1.0.0")
            .env("VIBE_ROUTER_BASE_URL", format!("file://{}", dist.display()))
            .env("VIBE_ROUTER_INSTALL_DIR", dir.join("install-here"))
            .output()
            .unwrap();
        let text = run_text(&out);
        assert!(!out.status.success(), "corrupt archive refused: {text}");
        assert!(
            text.contains("could not unpack") && text.contains("Nothing was installed"),
            "corrupt archive named: {text}"
        );
        let install_ps1 = read("install.ps1");
        for needle in ["PROCESSOR_ARCHITEW6432", "could not unpack"] {
            assert!(install_ps1.contains(needle), "install.ps1: {needle}");
        }

        // env.sh warns at source time when its pinned
        // MSVC directory does not exist on this machine.
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "source '{}'",
                root.join("scripts/env.sh").display()
            ))
            .output()
            .unwrap();
        let text = run_text(&out);
        assert!(
            text.contains("env.sh: warning:") && text.contains("does not exist"),
            "env.sh warns on a foreign machine: {text}"
        );

        // Key material beside the clone stays out of the
        // Docker build context.
        let dockerignore = read(".dockerignore");
        for needle in ["*.pem", "**/*.pem", "*.key", "**/*.key"] {
            assert!(dockerignore.contains(needle), ".dockerignore: {needle}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn first_touch_wave107_macos_floor_refused_pre_download() {
        // Wave 107 batch C (first-touch audit): the macOS
        // prebuilt binaries need macOS 15 or newer (built
        // on macOS 15 runners, README Install), and
        // install.sh refused below-floor Linux (glibc /
        // musl) by name before any download, but on an
        // older macOS it downloaded first: the failure
        // then blamed unpublished release assets, and
        // only a successful download reached the staged
        // test-run that names the floor. Simulated with
        // stubbed uname/sw_vers/curl: below-floor macOS
        // must refuse by name with curl never called,
        // macOS 15 must proceed to the download.
        use std::os::unix::fs::PermissionsExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = temp_dir("first-touch-wave107-macos");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "uname",
            "#!/bin/sh\ncase \"$1\" in -s) echo Darwin;; -m) echo arm64;; *) echo Darwin;; esac\n",
        );
        let curl_log = dir.join("curl-called.log");
        stub(
            "curl",
            &format!(
                "#!/bin/sh\necho called >> '{}'\nexit 22\n",
                curl_log.display()
            ),
        );
        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run_install = |macos_version: &str| {
            stub("sw_vers", &format!("#!/bin/sh\necho {macos_version}\n"));
            std::fs::remove_file(&curl_log).ok();
            let out = std::process::Command::new("sh")
                .arg(root.join("install.sh"))
                .env("PATH", &path_env)
                .env("HOME", &dir)
                .env("VIBE_ROUTER_VERSION", "1.0.0")
                .env_remove("VIBE_ROUTER_BASE_URL")
                .env_remove("VIBE_ROUTER_INSTALL_DIR")
                .output()
                .unwrap();
            (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
                curl_log.exists(),
            )
        };
        let (ok, text, curl_called) = run_install("13.6.1");
        assert!(!ok, "macOS 13 refused: {text}");
        assert!(
            text.contains("macOS 15") && text.contains("13.6.1"),
            "floor and actual version named: {text}"
        );
        assert!(
            !text.contains("Downloading") && !curl_called,
            "refused before any download: {text}"
        );
        let (ok, text, curl_called) = run_install("15.2");
        assert!(!ok, "stub curl still fails the download: {text}");
        assert!(
            text.contains("Downloading") && curl_called,
            "macOS 15 proceeds to download: {text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn readme_quickstart_key_placeholder_is_paste_safe_wave98() {
        // Wave 98 batch C (first-touch audit): the README
        // quickstart told a stranger to run an export whose
        // value was the literal text `<redacted>` unquoted.
        // Pasted into bash that is not an assignment at all:
        // `<` starts an input redirection from a file named
        // `redacted`, the shell errors, the key is never
        // set, and the following validate/serve then fail
        // against the provider with no hint the export
        // itself broke. Every forced guess is a bug: the
        // placeholder must be a quoted value the operator
        // replaces, and no shipped doc may carry the
        // scrubber's `<redacted>` token as copy-paste text.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for name in [
            "README.md",
            "ARCHITECTURE.md",
            "CONTRIBUTING.md",
            "SECURITY.md",
            "docs/release-1.0.0.md",
        ] {
            let text = std::fs::read_to_string(root.join(name))
                .unwrap_or_else(|e| panic!("read {name}: {e}"));
            assert!(
                !text.contains("<redacted>"),
                "{name} carries a literal <redacted> placeholder a stranger would paste"
            );
        }
        let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
        assert!(
            readme.contains("export GROQ_API_KEY=\"<your-groq-api-key>\""),
            "README quickstart export is a quoted, replaceable placeholder"
        );
    }

    #[test]
    fn config_validate_rejects_invalid_webhook_env_name_wave88() {
        // Wave 88 batch A: `webhook_secret = "env:A=B"`
        // validated exit-0 (warning only), then serve
        // failed resolving it. Validate and serve load
        // through the same rejection naming the field.
        let dir = temp_dir("validate-webhook-env-wave88");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            "[server]\nhost = \"127.0.0.1\"\n[storage]\nsqlite_path = \":memory:\"\n\
             [alerts]\nwebhook_secret = \"env:A=B\"\n",
        )
        .unwrap();
        let err = cmd_config_validate(ValidateArgs {
            args: CommonArgs {
                config,
                json: false,
            },
            strict: false,
        })
        .expect_err("invalid webhook env name fails validate");
        let message = format!("{err:#}");
        assert!(message.contains("alerts.webhook_secret"), "{message}");
        assert!(
            message.contains("not a valid environment variable name"),
            "{message}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn config_validate_fails_for_configs_serve_cannot_start() {
        // Wave 80 batch C: validate exited 0 for an open
        // non-loopback bind serve refuses, and for a bind
        // host serve cannot resolve.
        let dir = temp_dir("validate-startable");
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            ValidateArgs {
                args: CommonArgs {
                    config: path,
                    json: false,
                },
                strict: false,
            }
        };
        let err = cmd_config_validate(write(
            "open.toml",
            "[server]\nhost = \"0.0.0.0\"\n[storage]\nsqlite_path = \"\"\n",
        ))
        .expect_err("open non-loopback without opt-in fails validate");
        assert!(
            format!("{err:#}").contains("allow_open_non_loopback"),
            "{err:#}"
        );
        let err = cmd_config_validate(write(
            "unresolvable.toml",
            "[server]\nhost = \"nonexistent.invalid\"\napi_keys = [\"sk-test-key-123456\"]\n\
             [storage]\nsqlite_path = \"\"\n",
        ))
        .expect_err("unresolvable bind host fails validate");
        assert!(
            format!("{err:#}").contains("nonexistent.invalid"),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("resolve"), "{err:#}");
        // The opt-in and a loopback spelling serve accepts
        // still validate.
        cmd_config_validate(write(
            "opted-in.toml",
            "[server]\nhost = \"0.0.0.0\"\nallow_open_non_loopback = true\n\
             [storage]\nsqlite_path = \"\"\n",
        ))
        .expect("explicit opt-in validates");
        cmd_config_validate(write(
            "loopback.toml",
            "[server]\nhost = \"localhost.\"\n[storage]\nsqlite_path = \"\"\n",
        ))
        .expect("localhost. validates");
    }

    #[cfg(unix)]
    #[test]
    fn broken_symlink_config_is_loud_not_empty_start() {
        // Wave 80 batch C: path.exists() follows the link,
        // so a broken symlink at the config path read as
        // "no config" and silently started empty.
        let dir = temp_dir("broken-symlink-config");
        let link = dir.join("vibe-router.toml");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(dir.join("missing-target.toml"), &link).unwrap();
        let err = load_config_or_default(&link).expect_err("broken symlink refused");
        assert!(err.to_string().contains("broken symlink"), "{err}");
        assert!(err.to_string().contains("vibe-router.toml"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn fifo_secret_file_fails_validate_not_hangs() {
        // Wave 80 batch C: a FIFO file: secret blocked
        // validate forever on open.
        let dir = temp_dir("fifo-secret-validate");
        let fifo = dir.join("key.fifo");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let cfg = AppConfig::parse_str(&format!(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"file:{}\"]\n",
            fifo.display()
        ))
        .unwrap();
        // Wave 82: provider FIFO secret warns by default
        // (never hangs), strict hard-fails.
        let none = |_: &str| None;
        let report = validate_secrets(&cfg, &none, false).unwrap();
        assert_eq!((report.file_resolved, report.file_total), (0, 1));
        assert!(
            report.warnings[0].contains("regular file"),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings[0].contains("key.fifo"),
            "{:?}",
            report.warnings
        );
        let err = validate_secrets(&cfg, &none, true).expect_err("FIFO secret refused strict");
        assert!(err.to_string().contains("regular file"), "{err}");
        assert!(err.to_string().contains("key.fifo"), "{err}");
    }

    #[test]
    fn mcp_batch_missing_method_and_version_negotiation() {
        let mut cli = McpSession::new(mcp_cli());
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
        let resp = handle_mcp_message(&mut cli, &rt, &batch).unwrap();
        let arr = resp.as_array().unwrap();
        assert_eq!(arr.len(), 2, "{resp}");
        assert_eq!(arr[1]["result"]["protocolVersion"], "2025-03-26", "echoed");
        // Empty batch: single -32600.
        let resp = handle_mcp_message(&mut cli, &rt, &serde_json::json!([])).unwrap();
        assert_eq!(resp["error"]["code"], -32600);
        // Missing method: -32600, not -32601 for "".
        let resp = handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 7}),
        )
        .unwrap();
        assert_eq!(resp["error"]["code"], -32600);
        assert_eq!(resp["id"], 7);
        // Unsupported version: answer newest supported.
        let resp = handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 8, "method": "initialize",
                                "params": {"protocolVersion": "1999-01-01"}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["protocolVersion"], "2025-06-18");
        // Unknown tool argument rejected; schema says so too.
        let resp = handle_mcp_message(
            &mut cli,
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
        let mut ephemeral_cfg = mcp_cli();
        ephemeral_cfg.cfg.storage.sqlite_path = ":memory:".into();
        let mut ephemeral = McpSession::new(ephemeral_cfg);
        let resp = handle_mcp_message(
            &mut ephemeral,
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

    #[test]
    fn cache_stats_refuses_oversized_response_body() {
        // Wave 39 audit L2: CLI admin calls read response
        // bodies unbounded (`resp.json()`/`resp.text()`). A
        // body over the 8 MiB cap is refused mid-read, even
        // when it is valid JSON the old code would print.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = format!("{{\"hits\":1,\"pad\":\"{}\"}}", "x".repeat(8 * 1024 * 1024));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let dir = temp_dir("cache-stats-oversized");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!("[server]\nhost = \"127.0.0.1\"\nport = {port}\n"),
        )
        .unwrap();
        let result = cmd_cache_stats(None, config, true);
        handle.join().unwrap();
        let err = result.expect_err("oversized body refused");
        assert!(
            format!("{err:#}").contains("8 MiB"),
            "cap named in the error: {err:#}"
        );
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
    fn combos_table_shows_strategy_column() {
        // Wave 52: round-robin states its sticky batch in
        // the STRATEGY column; absent strategy is fallback.
        let out = render_combos_table(&[
            serde_json::json!({
                "name": "spread", "origin": "file", "auto": false,
                "shadowed_file": false, "models": ["a/x", "b/y"],
                "strategy": "round_robin", "sticky_limit": 2
            }),
            serde_json::json!({
                "name": "ladder", "origin": "runtime", "auto": false,
                "shadowed_file": false, "models": ["a/x"],
                "offer": {"type": "one_time_credit",
                          "grant_tokens_total": null, "note": null}
            }),
        ]);
        assert!(out.contains("STRATEGY"), "{out}");
        assert!(out.contains("round_robin x2"), "{out}");
        assert!(out.contains("fallback"), "{out}");
        // Wave 100 batch C: combo surfaces carry the same
        // stated-offer label as models (one-time credit
        // never drops silently on the combo table).
        assert!(out.contains("OFFER"), "{out}");
        assert!(
            out.contains("one-time credit (grant size not stated)"),
            "{out}"
        );
    }

    #[test]
    fn models_table_and_config_entries_state_offer_wave95() {
        // Wave 95 batch C: config entries mirror the
        // /v1/models additive `offer` object (null when
        // nothing stated one), and the table labels a
        // one-time credit grant as such, size only where
        // stated, never as recurring free.
        let dir = temp_dir("models-offer");
        let config = live_fixture_config(&dir);
        let cfg = load_cli_config(&config).unwrap().cfg;
        let entries = config_model_entries(&cfg);
        assert!(!entries.is_empty());
        for entry in &entries {
            assert!(
                entry.get("offer").is_some_and(|offer| offer.is_null()),
                "config entry states offer:null: {entry}"
            );
        }
        let out = render_models_table(&[
            serde_json::json!({
                "id": "apmix/hy4-flash-free", "owned_by": "apmix",
                "free": false, "tier": "strong",
                "offer": {"type": "one_time_credit",
                          "grant_tokens_total": 5_000_000,
                          "note": "weighted tokens"}
            }),
            serde_json::json!({
                "id": "cline/m", "owned_by": "cline", "free": false,
                "offer": {"type": "one_time_credit",
                          "grant_tokens_total": null, "note": null}
            }),
            serde_json::json!({
                "id": "free/m", "owned_by": "free", "free": true,
                "offer": {"type": "free_tier",
                          "grant_tokens_total": null, "note": null}
            }),
        ]);
        assert!(out.contains("OFFER"), "{out}");
        assert!(out.contains("one-time credit (5000000 tokens)"), "{out}");
        assert!(
            out.contains("one-time credit (grant size not stated)"),
            "{out}"
        );
        assert!(out.contains("free tier"), "{out}");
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
    fn models_non_http_port_holder_implicit_falls_back_explicit_errors_wave83() {
        use std::io::{Read, Write};
        // Something non-HTTP holding the port: accepts, speaks
        // garbage, closes. Implicit endpoint (config host/port)
        // must fall back labelled with the reason; an explicit
        // --endpoint naming it stays a hard error.
        let non_http = |times: usize| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for _ in 0..times {
                    if let Ok((mut stream, _)) = listener.accept() {
                        let mut buf = vec![0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(b"HELLO NOT HTTP\r\n\r\n");
                    }
                }
            });
            port
        };
        let dir = temp_dir("non-http-holder");
        let config = live_fixture_config(&dir);

        let port = non_http(1);
        let implicit_config = dir.join("implicit.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &implicit_config,
            format!("[server]\nhost = \"127.0.0.1\"\nport = {port}\n{text}"),
        )
        .unwrap();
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
        .expect("implicit non-HTTP holder falls back, not hard-errors");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["source"], "config", "fallback labelled: {out}");
        assert!(
            out.contains("deepseek/deepseek-chat"),
            "config entries shown: {out}"
        );

        let port = non_http(1);
        let err = cmd_live_or_config(
            Some(format!("http://127.0.0.1:{port}")),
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
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("cannot reach Vibe Router"),
            "explicit stays hard: {err:#}"
        );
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
        cmd_rates_set(
            "a/m".into(),
            vibe_router_storage::Rates::default(),
            Some(endpoint),
            args.clone(),
        )
        .unwrap();
        let req = rx.recv().unwrap();
        assert!(req.starts_with("POST /api/rates"), "{req}");
        assert!(
            req.contains("\"prompt_micros\":0"),
            "zero = free sent: {req}"
        );
        assert!(
            !req.contains("cache_read_micros"),
            "unstated cache rates keep the plain request shape: {req}"
        );
        assert!(
            !req.contains("image_micros"),
            "unstated unit rates keep the plain request shape: {req}"
        );

        // Stated cache rates ride along; the table shows them.
        let (endpoint, rx) = stub_server("201 Created", r#"{"model":"a/m","source":"persisted"}"#);
        cmd_rates_set(
            "a/m".into(),
            vibe_router_storage::Rates {
                prompt_micros: 3_000_000,
                completion_micros: 15_000_000,
                cache_read_micros: Some(100_000),
                cache_creation_micros: Some(0),
                image_micros: Some(40_000),
                search_unit_micros: Some(2_000),
                ..Default::default()
            },
            Some(endpoint),
            args.clone(),
        )
        .unwrap();
        let req = rx.recv().unwrap();
        assert!(req.contains("\"cache_read_micros\":100000"), "{req}");
        assert!(req.contains("\"cache_creation_micros\":0"), "{req}");
        assert!(req.contains("\"image_micros\":40000"), "{req}");
        assert!(req.contains("\"search_unit_micros\":2000"), "{req}");
        assert!(!req.contains("speech_char_micros"), "{req}");
        let table = render_rates_table(
            serde_json::json!([{
                "id": "a/m",
                "source": "persisted",
                "effective": {
                    "prompt_micros": 3_000_000,
                    "completion_micros": 15_000_000,
                    "cache_read_micros": 100_000,
                    "cache_creation_micros": 0,
                    "image_micros": 40_000,
                    "search_unit_micros": 2_000,
                },
            }])
            .as_array()
            .unwrap(),
        );
        assert!(table.contains("(cache 100000/0)"), "{table}");
        assert!(
            table.contains("(unit µ$: image 40000, search-unit 2000)"),
            "{table}"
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
            vibe_router_storage::Rates {
                prompt_micros: u64::MAX,
                ..Default::default()
            },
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

        let mut cli = McpSession::new(mcp_cli());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Unknown tool via dispatch: error result, no DB created
        // side effect needed to prove ordering — validation text.
        let resp = handle_mcp_message(
            &mut cli,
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
            &mut cli,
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
            &[],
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
        let mut cli = McpSession::new(mcp_cli());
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
        run_mcp_loop(&mut cli, &rt, std::io::Cursor::new(input), &mut output).unwrap();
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

    #[test]
    fn costs_by_tag_section_states_overlap_floor_and_retention() {
        // Wave 74 batch B: no tags, no section. With tags,
        // the untagged bucket, the not-a-partition caveat,
        // the floor marker, and the retention warning all
        // ride with the figures.
        assert_eq!(
            fmt_costs_by_tag(&vibe_router_storage::TagCostBreakdown::default()),
            ""
        );
        let mut by_tag = vibe_router_storage::TagCostBreakdown {
            retention_truncated: true,
            ..Default::default()
        };
        by_tag.tags.insert(
            "env=prod".into(),
            vibe_router_storage::TagCostLine {
                requests: 2,
                succeeded: 1,
                failed: 1,
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                cost_micros: 1_000_000,
                unpriced_rows: 1,
                cost_is_floor: true,
            },
        );
        by_tag.untagged.requests = 3;
        let out = fmt_costs_by_tag(&by_tag);
        assert!(out.contains("env=prod"), "{out}");
        assert!(out.contains("(untagged)"), "{out}");
        assert!(out.contains("not a partition"), "{out}");
        assert!(out.contains("\u{2265} $1.0000"), "floor marker: {out}");
        assert!(out.contains("retained raw"), "{out}");
    }

    #[test]
    fn costs_by_provider_labels_succeeded_and_unattributed_wave97() {
        // Wave 97 batch C: a stranger's first failed
        // requests book under an empty provider, and the
        // breakdown's `requests` counts only 2xx rows —
        // the CLI table rendered a blank provider row
        // under a REQUESTS header, beside a total line
        // counting every request. The dashboard already
        // labels the column "Successful requests"; the
        // CLI now matches, and the empty provider reads
        // "(unattributed)", never blank.
        let mut breakdown = vibe_router_storage::CostBreakdown::default();
        breakdown.by_provider.insert(
            String::new(),
            vibe_router_storage::CostLine {
                key: String::new(),
                requests: 0,
                ..Default::default()
            },
        );
        breakdown.by_provider.insert(
            "mock-backup".into(),
            vibe_router_storage::CostLine {
                key: "mock-backup".into(),
                requests: 42,
                prompt_tokens: 504,
                completion_tokens: 378,
                ..Default::default()
            },
        );
        let out = fmt_costs_by_provider(&breakdown);
        assert!(out.contains("SUCCEEDED"), "{out}");
        assert!(!out.contains("REQUESTS"), "{out}");
        assert!(out.contains("(unattributed)"), "{out}");
        assert!(out.contains("mock-backup"), "{out}");
        assert_eq!(
            fmt_costs_by_provider(&vibe_router_storage::CostBreakdown::default()),
            ""
        );
    }

    #[test]
    fn costs_latency_and_ttft_lines_state_unknown_honestly() {
        // Wave 65 audit: `costs` on an empty database printed
        // "avg 0ms | p50: 0ms ..." and omitted the TTFT line,
        // while the TUI, MCP costs tool, and dashboard all say
        // n/a for the same zero-evidence state. Unknown is
        // never a measured-looking zero.
        let empty = vibe_router_storage::UsageMetricsSummary::default();
        assert_eq!(fmt_costs_latency_line(&empty), "n/a (no requests yet)");
        assert_eq!(
            fmt_costs_ttft_line(&empty),
            "avg n/a (0 samples) | decode avg n/a (0 samples)"
        );
        let json = costs_metrics_json(&empty);
        assert!(json["avg_latency_ms"].is_null(), "{json}");
        assert!(json["p50_latency_ms"].is_null(), "{json}");
        assert!(json["p95_latency_ms"].is_null(), "{json}");
        assert!(json["p99_latency_ms"].is_null(), "{json}");

        let measured = vibe_router_storage::UsageMetricsSummary {
            requests: 3,
            avg_latency_ms: 120,
            p50_latency_ms: 100,
            p95_latency_ms: 200,
            p99_latency_ms: 300,
            ttft_samples: 2,
            avg_ttft_ms: Some(40),
            ..Default::default()
        };
        assert_eq!(
            fmt_costs_latency_line(&measured),
            "avg 120ms | p50: 100ms | p95: 200ms | p99: 300ms"
        );
        // TTFT measured, decode not: the decode half says n/a
        // with its sample count instead of vanishing.
        assert_eq!(
            fmt_costs_ttft_line(&measured),
            "avg 40ms (2 samples) | decode avg n/a (0 samples)"
        );
        let json = costs_metrics_json(&measured);
        assert_eq!(json["avg_latency_ms"], 120);
        assert_eq!(json["p99_latency_ms"], 300);

        // Same class on the cache surface: zero lookups is no
        // evidence, not a measured 0.0% hit rate (the
        // dashboard already stays neutral there).
        assert_eq!(fmt_cache_hit_rate(0, 0, 0.0), "n/a (no cache traffic yet)");
        assert_eq!(fmt_cache_hit_rate(1, 3, 0.25), "25.0%");
    }

    #[test]
    fn tui_providers_reload_on_config_change_and_keep_previous_on_bad_edit() {
        // The dashboard provider list used to be the startup
        // config's forever. It must follow config edits, keep
        // the previous list through a broken edit (editor
        // mid-write), and pick the fix up without a restart.
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-tui-providers-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vibe-router.toml");
        let config = |providers: &str| {
            format!(
                "[storage]\nsqlite_path = {:?}\n{providers}",
                dir.join("usage.db").to_string_lossy()
            )
        };
        let one = "[[providers]]\nid = \"good\"\nbase_url = \"https://example.test/v1\"\n\n\
                   [[providers.models]]\nid = \"m\"\n";
        std::fs::write(&path, config(one)).unwrap();
        let cli = load_cli_config(&path).expect("fixture config loads");
        let mut providers = TuiProviders::new(&cli);
        assert_eq!(providers.refresh(), [("good".to_string(), 1)]);

        let two = format!(
            "{one}\n[[providers]]\nid = \"extra\"\n\
             base_url = \"https://example.test/v1\"\n\n\
             [[providers.models]]\nid = \"m\"\n\n[[providers.models]]\nid = \"n\"\n"
        );
        std::fs::write(&path, config(&two)).unwrap();
        assert_eq!(
            providers.refresh(),
            [("good".to_string(), 1), ("extra".to_string(), 2)],
            "config edit must reach the dashboard without a restart"
        );

        std::fs::write(&path, "this is not toml = = =\n").unwrap();
        assert_eq!(
            providers.refresh(),
            [("good".to_string(), 1), ("extra".to_string(), 2)],
            "broken edit keeps the previous list"
        );

        std::fs::write(&path, config(one)).unwrap();
        assert_eq!(
            providers.refresh(),
            [("good".to_string(), 1)],
            "fixed config is picked up on the next frame"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn catalog_snapshot_replay_url_match_mismatch_and_corrupt() {
        let cfg = AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").expect("fixture");
        let state = AppState::build(&cfg, None).await.expect("state builds");
        let payload = serde_json::json!({
            "url": "https://feed.example/catalog.json",
            "generated_at": 1_700_000_000,
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.50/v1/chat/completions",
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
                    {"id":"catpub","base_url":"https://93.184.216.50/v1/chat/completions",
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
                {"id":"catpub","base_url":"https://93.184.216.50/v1/chat/completions",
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
                 "base_url":"https://93.184.216.50/v1/chat/completions",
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

    #[test]
    fn proxy_id_never_embeds_url_credentials() {
        // Generated id: host/port/path only, never userinfo/query.
        let id = derive_proxy_id("https://user:PASS@host.example:8443/p?token=TOK#frag");
        assert_eq!(id, "host-example-8443-p");
        assert!(!id.contains("PASS") && !id.contains("TOK") && !id.contains("user"));
        assert_eq!(derive_proxy_id("https://93.184.216.34"), "93-184-216-34");
        assert_eq!(derive_proxy_id("http://a:b@h.test/x/y?k=v"), "h-test-x-y");
    }

    #[test]
    fn proxy_add_generated_id_and_list_outputs_hide_credentials() {
        let dir = temp_dir("proxy-creds");
        let db = dir.join("router.db");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!("[storage]\nsqlite_path = {:?}\n", db.to_string_lossy()),
        )
        .unwrap();
        // Public IP literal: SSRF validation needs no DNS.
        cmd_proxy_add(
            "https://user:PASS@93.184.216.34:8443/p?token=TOK".into(),
            Some("direct".into()),
            None,
            CommonArgs {
                config: config.clone(),
                json: false,
            },
        )
        .unwrap();
        let backend = vibe_router_storage::open_readonly(&db).unwrap();
        let proxies = backend.proxies().unwrap();
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].id, "93-184-216-34-8443-p");
        assert!(!proxies[0].id.contains("PASS") && !proxies[0].id.contains("TOK"));
        // JSON list output: neither password nor query token.
        let json = proxies_list_json(&proxies).to_string();
        assert!(!json.contains("PASS"), "{json}");
        assert!(!json.contains("TOK"), "{json}");
        assert!(json.contains("93.184.216.34:8443/p"), "{json}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn url_redaction_strips_query_and_userinfo_everywhere() {
        assert_eq!(
            redact_url_display("https://user:PASS@h.test:8443/v1?api_key=TOK#x"),
            "https://***@h.test:8443/v1"
        );
        assert_eq!(
            redact_url_display("https://h.test/v1?token=TOK"),
            "https://h.test/v1"
        );
        // Provider JSON list.
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://user:PASS@h.test/v1?api_key=TOK\"\n",
        )
        .unwrap();
        let json = providers_list_json(&cfg).to_string();
        assert!(!json.contains("PASS") && !json.contains("TOK"), "{json}");
        // Nested live-payload URL fields.
        let mut body = serde_json::json!({
            "endpoint": "http://user:PASS@h.test:1/?token=TOK",
            "data": [{"base_url": "https://h.test/v1?key=TOK", "id": "m"}],
            "note": "https://h.test/?token=keep-me-not-a-url-field"
        });
        redact_json_urls(&mut body);
        let text = body.to_string();
        assert!(!text.contains("PASS"), "{text}");
        assert_eq!(body["endpoint"], "http://***@h.test:1/");
        assert_eq!(body["data"][0]["base_url"], "https://h.test/v1");
    }

    #[test]
    fn providers_list_marks_passthrough_beside_declared_wave82() {
        // Wave 82 batch C: the MODELS cell mentioned
        // passthrough only when no models were declared,
        // hiding that undeclared models also forward.
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"gw\"\nbase_url = \"https://h.test/v1\"\n\
             passthrough = true\nmodels = [{ id = \"declared\" }]\n\
             [[providers]]\nid = \"closed\"\nbase_url = \"https://h.test/v1\"\n\
             models = [{ id = \"declared\" }]\n\
             [[providers]]\nid = \"open\"\nbase_url = \"https://h.test/v1\"\n\
             passthrough = true\nmodels = []\n",
        )
        .unwrap();
        assert_eq!(
            providers_list_models_str(&cfg.providers[0]),
            "declared, (+ passthrough)"
        );
        assert_eq!(providers_list_models_str(&cfg.providers[1]), "declared");
        assert_eq!(
            providers_list_models_str(&cfg.providers[2]),
            "(all / passthrough)"
        );
    }

    #[test]
    fn providers_list_auth_labels_no_credential_as_none_wave98() {
        // Wave 98 batch C (first-touch audit): a provider
        // with `auth = { secret = "" }` resolves to
        // Auth::None and sends no credential, but
        // `providers list` labelled its AUTH cell `bearer`
        // (the default scheme), telling a stranger a key
        // was configured where none exists. The same held
        // for a custom header name with no secret behind
        // it. Only a stated credential earns the scheme
        // label; empty/whitespace-only secret lists are
        // `none`, exactly as resolution treats them.
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"local\"\nbase_url = \"http://127.0.0.1:11434/api/chat\"\n\
             auth = { secret = \"\" }\n\
             [[providers]]\nid = \"bare-custom\"\nbase_url = \"https://h.test/v1\"\n\
             auth = { scheme = { Custom = { header_name = \"x-api-key\" } }, secret = \"  \" }\n\
             [[providers]]\nid = \"cloud\"\nbase_url = \"https://h.test/v1\"\n\
             auth = { scheme = \"Bearer\", secret = \"env:CLOUD_KEY\" }\n\
             [[providers]]\nid = \"pooled\"\nbase_url = \"https://h.test/v1\"\n\
             auth = { scheme = { Custom = { header_name = \"x-api-key\" } }, \
             secrets = [\"\", \"env:POOLED_KEY\"] }\n",
        )
        .unwrap();
        assert_eq!(providers_list_auth_str(&cfg.providers[0]), "none");
        assert_eq!(providers_list_auth_str(&cfg.providers[1]), "none");
        assert_eq!(providers_list_auth_str(&cfg.providers[2]), "bearer");
        assert_eq!(providers_list_auth_str(&cfg.providers[3]), "x-api-key");
    }

    #[test]
    fn emit_broken_pipe_is_clean_not_panic() {
        struct Failing(std::io::ErrorKind);
        impl std::io::Write for Failing {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(self.0))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // EPIPE: clean (closed=true), which callers turn into exit 0.
        assert!(emit_to(&mut Failing(std::io::ErrorKind::BrokenPipe), "hello\n").unwrap());
        // Other write errors still surface.
        assert!(emit_to(&mut Failing(std::io::ErrorKind::StorageFull), "x").is_err());
        let mut sink: Vec<u8> = Vec::new();
        assert!(!emit_to(&mut sink, "hi\n").unwrap());
        assert_eq!(sink, b"hi\n");
    }

    #[test]
    fn env_claude_code_key_and_model_matrix() {
        let combo = |cfg: &mut AppConfig| {
            cfg.combos.push(vibe_router_config::ComboConfig {
                name: "fast".into(),
                description: None,
                models: vec!["p/m".into()],
                ..Default::default()
            });
        };
        // api_key_env set in config, unset in invoking shell:
        // still emit the $VAR reference, with a warning.
        let mut cfg = AppConfig::minimal();
        cfg.server.api_key_env = vec!["MY_KEY".into()];
        combo(&mut cfg);
        let (out, warnings) =
            render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| None).unwrap();
        assert!(
            out.contains("export ANTHROPIC_API_KEY=\"$MY_KEY\""),
            "{out}"
        );
        assert!(
            out.contains("$env:ANTHROPIC_API_KEY = \"$env:MY_KEY\""),
            "{out}"
        );
        assert!(out.contains("export ANTHROPIC_MODEL=\"fast\""), "{out}");
        assert!(
            warnings.iter().any(|w| w.contains("MY_KEY is not set")),
            "{warnings:?}"
        );
        // Set in shell: same export, no unset warning.
        let (out, warnings) =
            render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| Some("sekrit".into()))
                .unwrap();
        assert!(out.contains("\"$MY_KEY\""), "{out}");
        assert!(!out.contains("sekrit"), "secret never printed: {out}");
        assert!(warnings.is_empty(), "{warnings:?}");

        // Invalid first name must not shadow a later valid one.
        cfg.server.api_key_env = vec!["BAD-NAME".into(), "GOOD_KEY".into()];
        let (out, warnings) =
            render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| Some("v".into())).unwrap();
        assert!(out.contains("\"$GOOD_KEY\""), "{out}");
        assert!(!out.contains("BAD-NAME"), "{out}");
        assert!(
            warnings.iter().any(|w| w.contains("skipped")),
            "{warnings:?}"
        );

        // Literal key only: placeholder, secret never echoed.
        let mut cfg = AppConfig::minimal();
        cfg.server.api_keys = vec!["sk-literal-secret".into()];
        combo(&mut cfg);
        let (out, _) = render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| None).unwrap();
        assert!(out.contains("<your-configured-api-key>"), "{out}");
        assert!(!out.contains("sk-literal-secret"), "{out}");

        // Literal + env reference: the reference wins.
        cfg.server.api_key_env = vec!["MY_KEY".into()];
        let (out, _) =
            render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| Some("v".into())).unwrap();
        assert!(out.contains("\"$MY_KEY\""), "{out}");

        // Open mode.
        let mut cfg = AppConfig::minimal();
        combo(&mut cfg);
        let (out, warnings) =
            render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| None).unwrap();
        assert!(
            out.contains("export ANTHROPIC_API_KEY=\"vibe-router\""),
            "{out}"
        );
        assert!(out.contains("Server is open"), "{out}");
        assert!(warnings.is_empty(), "{warnings:?}");

        // No combo/model: ANTHROPIC_MODEL omitted WITH a warning.
        let cfg = AppConfig::minimal();
        let (out, warnings) =
            render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| None).unwrap();
        assert!(!out.contains("ANTHROPIC_MODEL="), "{out}");
        assert!(
            warnings.iter().any(|w| w.contains("ANTHROPIC_MODEL is")),
            "{warnings:?}"
        );
        assert!(out.contains("# WARNING:"), "{out}");

        // Provider/model fallback.
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"good\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m\"\n",
        )
        .unwrap();
        let (out, _) = render_env_claude_code(&cfg, "http://127.0.0.1:20128", |_| None).unwrap();
        assert!(out.contains("export ANTHROPIC_MODEL=\"good/m\""), "{out}");
    }

    #[test]
    fn env_subcommands_parse_and_render_every_tool() {
        use clap::Parser as _;
        // Every tool parses as `env <tool>` and rejects --json by name.
        for tool in [
            "claude-code",
            "codex",
            "cursor",
            "cline",
            "opencode",
            "openai",
        ] {
            let cli = Cli::try_parse_from(["vibe-router", "env", tool])
                .unwrap_or_else(|e| panic!("env {tool} must parse: {e}"));
            assert!(matches!(cli.command, Some(Commands::Env { .. })), "{tool}");
            let cli = Cli::try_parse_from(["vibe-router", "env", tool, "--json"]).unwrap();
            let err = dispatch(cli).unwrap_err();
            assert!(
                err.to_string().contains("--json is not supported"),
                "{tool}: {err}"
            );
        }
        // Rendering from a literal-key config never prints the key,
        // for any tool.
        let mut cfg = AppConfig::minimal();
        cfg.server.api_keys = vec!["literal-secret".into()];
        cfg.server.admin_keys = vec!["admin-secret".into()];
        for tool in ConnectTool::ALL {
            let (out, _) =
                render_env_tool(tool, &cfg, "http://127.0.0.1:20128", false, |_| None).unwrap();
            assert!(!out.contains("literal-secret"), "{tool:?}: {out}");
            assert!(!out.contains("admin-secret"), "{tool:?}: {out}");
            assert!(out.contains("<your-configured-api-key>"), "{tool:?}: {out}");
        }
    }

    #[test]
    fn positional_help_describes_every_argument() {
        // Wave 99 batch C: `alias set`, `proxy add`, and
        // `providers keys list` printed blank argument
        // descriptions, and `providers keys add` never warned
        // that a literal key on argv is visible in `ps` and
        // shell history (the env: reference is the safe form).
        use clap::CommandFactory as _;
        let mut cmd = Cli::command();
        let help = |cmd: &mut clap::Command, path: &[&str]| -> String {
            let mut cur = cmd;
            for name in path {
                cur = cur
                    .find_subcommand_mut(name)
                    .unwrap_or_else(|| panic!("subcommand {name}"));
            }
            cur.render_help().to_string()
        };
        let alias = help(&mut cmd, &["alias", "set"]);
        assert!(alias.contains("Alias name clients will send"), "{alias}");
        assert!(
            alias.contains("Combo, provider/model, or alias it resolves to"),
            "{alias}"
        );
        let proxy = help(&mut cmd, &["proxy", "add"]);
        assert!(proxy.contains("Proxy endpoint URL"), "{proxy}");
        let keys_list = help(&mut cmd, &["providers", "keys", "list"]);
        assert!(
            keys_list.contains("Provider id (e.g. `groq`)"),
            "{keys_list}"
        );
        let keys_add = help(&mut cmd, &["providers", "keys", "add"]);
        assert!(keys_add.contains("shell history"), "{keys_add}");
    }

    #[test]
    fn terminal_escape_injection_is_sanitized_and_rejected() {
        assert_eq!(sanitize_terminal("a\x1b[31mred\nnext\t"), "a?[31mred?next?");
        assert!(!sanitize_terminal("\x1b]8;;http://evil\x07x").contains('\x1b'));
        // Alias validation rejects control characters at write time.
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"good\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m\"\n",
        )
        .unwrap();
        for bad in ["evil\x1b[2J", "evil\nname"] {
            let err =
                validate_alias_input(&cfg, Ok(std::collections::HashMap::new()), bad, "good/m")
                    .unwrap_err();
            assert!(err.contains("control characters"), "{err}");
            assert!(!err.contains('\x1b'), "{err}");
        }
        // Stored hostile names render inert in tables and the TUI.
        let table = render_models_table(&[serde_json::json!({
            "id": "m\x1b[31m\nfake", "owned_by": "p\x1b[2J", "tier": "t\n"
        })]);
        assert!(!table.contains('\x1b'), "{table:?}");
        let mut state = tui_fixture();
        state.aliases = vec![("a\x1b[31m".into(), "t\ninjected".into())];
        state.providers = vec![("p\x1b]8;;x\x07".into(), 1)];
        let out = render_tui(&state, 60);
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(!out.contains("\ninjected"), "{out}");
        let widths: std::collections::HashSet<usize> = out.lines().map(display_width).collect();
        assert_eq!(widths.len(), 1, "borders still align:\n{out}");
    }

    #[test]
    fn top_level_serve_flags_with_subcommand_error() {
        use clap::Parser as _;
        for argv in [
            vec!["vibe-router", "--port", "1234", "models"],
            vec!["vibe-router", "--host", "0.0.0.0", "status"],
            vec!["vibe-router", "-c", "other.toml", "serve"],
            vec!["vibe-router", "-c", "other.toml", "cache", "stats"],
            vec!["vibe-router", "--port", "1234", "serve"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            let err = dispatch(cli).unwrap_err();
            assert!(
                err.to_string()
                    .contains("cannot be combined with a subcommand"),
                "{argv:?}: {err}"
            );
        }
        // Bogus profile is named in the same error.
        let cli = Cli::try_parse_from(["vibe-router", "--profile", "bogus", "models"]).unwrap();
        let err = dispatch(cli).unwrap_err().to_string();
        assert!(err.contains("--profile"), "{err}");
        assert!(err.contains("bogus"), "{err}");
        // -c is a global arg for CommonArgs subcommands: both
        // positions reach the subcommand and are accepted.
        for argv in [
            vec!["vibe-router", "-c", "other.toml", "models"],
            vec!["vibe-router", "models", "-c", "other.toml"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            check_top_level_serve_flags(&cli).unwrap();
            match &cli.command {
                Some(Commands::Models { args, .. }) => {
                    assert_eq!(args.config, Path::new("other.toml"), "{argv:?}");
                }
                _ => panic!("expected models for {argv:?}"),
            }
        }
        // --json where unsupported errors clearly instead of being ignored.
        for argv in [
            vec!["vibe-router", "env", "claude-code", "--json"],
            vec!["vibe-router", "config", "validate", "--json"],
            vec!["vibe-router", "mcp", "--json"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            let err = dispatch(cli).unwrap_err();
            assert!(
                err.to_string().contains("--json is not supported"),
                "{argv:?}: {err}"
            );
        }
        // cache purge / relay worker-script parse --json only
        // to refuse it by name (wave 83 batch C; the full
        // matrix is json_rejection_matrix_wave83).
        for argv in [
            vec!["vibe-router", "cache", "purge", "--json"],
            vec!["vibe-router", "relay", "worker-script", "--json"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            let err = dispatch(cli).unwrap_err();
            assert!(
                err.to_string().contains("--json is not supported"),
                "{argv:?}: {err}"
            );
        }
    }

    #[test]
    fn json_rejection_matrix_wave83() {
        use clap::Parser as _;
        // Wave 83 batch C: every subcommand without a JSON
        // form refuses --json by name (the exit-1 anyhow
        // path), including serve/cache purge/relay/update,
        // which used to fall to clap's exit-2 usage dump.
        let unsupported: Vec<Vec<&str>> = vec![
            vec!["vibe-router", "--json"],
            vec!["vibe-router", "serve", "--json"],
            vec!["vibe-router", "--json", "serve"],
            vec!["vibe-router", "config", "validate", "--json"],
            vec![
                "vibe-router",
                "providers",
                "keys",
                "add",
                "p",
                "k",
                "--json",
            ],
            vec!["vibe-router", "alias", "set", "a", "b", "--json"],
            vec![
                "vibe-router",
                "proxy",
                "add",
                "https://example.test",
                "--json",
            ],
            vec!["vibe-router", "proxy", "remove", "id", "--json"],
            vec!["vibe-router", "relay", "worker-script", "--json"],
            vec!["vibe-router", "env", "claude-code", "--json"],
            vec!["vibe-router", "env", "codex", "--json"],
            vec!["vibe-router", "env", "cursor", "--json"],
            vec!["vibe-router", "env", "cline", "--json"],
            vec!["vibe-router", "env", "opencode", "--json"],
            vec!["vibe-router", "env", "openai", "--json"],
            vec!["vibe-router", "mcp", "--json"],
            vec!["vibe-router", "cache", "purge", "--json"],
            vec!["vibe-router", "update", "--json"],
            vec!["vibe-router", "update", "--check", "--json"],
            vec!["vibe-router", "--json", "cache", "purge"],
        ];
        for argv in &unsupported {
            let cli = Cli::try_parse_from(argv)
                .unwrap_or_else(|e| panic!("{argv:?} must parse to be refused by name: {e}"));
            let err = dispatch(cli).unwrap_err().to_string();
            assert!(
                err.contains("--json is not supported for"),
                "{argv:?}: {err}"
            );
        }
        // Every subcommand with a JSON form accepts --json
        // (judged at the gate; dispatching them would run
        // the command).
        let supported: Vec<Vec<&str>> = vec![
            vec!["vibe-router", "providers", "list", "--json"],
            vec!["vibe-router", "providers", "keys", "list", "p", "--json"],
            vec!["vibe-router", "models", "--json"],
            vec!["vibe-router", "combos", "--json"],
            vec!["vibe-router", "rates", "list", "--json"],
            vec!["vibe-router", "rates", "set", "m", "1", "2", "--json"],
            vec!["vibe-router", "rates", "unset", "m", "--json"],
            vec!["vibe-router", "status", "--json"],
            vec!["vibe-router", "costs", "--json"],
            vec!["vibe-router", "alias", "list", "--json"],
            vec!["vibe-router", "proxy", "list", "--json"],
            vec!["vibe-router", "tui", "--json"],
            vec!["vibe-router", "cache", "stats", "--json"],
        ];
        for argv in &supported {
            let cli = Cli::try_parse_from(argv).unwrap();
            reject_unsupported_json(&cli)
                .unwrap_or_else(|e| panic!("{argv:?} has a JSON form: {e}"));
        }
        // Top-level --json before a JSON-capable subcommand
        // reaches it through the clap global (honored, not
        // dropped); before a subcommand without its own
        // --json it is refused by name (matrix above).
        let cli = Cli::try_parse_from(["vibe-router", "--json", "models"]).unwrap();
        reject_unsupported_json(&cli).expect("global --json reaches models");
        match &cli.command {
            Some(Commands::Models { args, .. }) => assert!(args.json),
            _ => panic!("expected models"),
        }
    }

    #[test]
    fn admin_key_never_sent_to_remote_plain_http_endpoint() {
        let mut cfg = AppConfig::minimal();
        cfg.server.host = "127.0.0.1".into();
        cfg.server.port = 20128;
        cfg.server.admin_keys = vec!["sk-admin-secret".into()];
        // Explicit remote plain-HTTP, not the config origin: refuse.
        let err = admin_command_target(Some("http://203.0.113.9:8080".into()), &cfg)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("refusing to send the configured admin key"),
            "{err}"
        );
        assert!(!err.contains("sk-admin-secret"), "{err}");
        // HTTPS remote and loopback HTTP may carry the key.
        assert!(
            check_admin_endpoint("https://203.0.113.9:8443", &cfg, true, true)
                .unwrap()
                .1
                .is_none()
        );
        assert!(
            check_admin_endpoint("http://127.0.0.1:20128", &cfg, true, true)
                .unwrap()
                .1
                .is_none()
        );
        assert!(check_admin_endpoint("http://[::1]:20128", &cfg, true, true)
            .unwrap()
            .1
            .is_none());
        assert!(
            check_admin_endpoint("http://localhost:20128", &cfg, true, true)
                .unwrap()
                .1
                .is_none()
        );
        // Matching config origin over plain HTTP: allowed, warned.
        cfg.server.host = "203.0.113.9".into();
        cfg.server.port = 8080;
        let warning = check_admin_endpoint("http://203.0.113.9:8080", &cfg, true, true)
            .unwrap()
            .1
            .expect("plaintext warning");
        assert!(warning.contains("plain HTTP"), "{warning}");
        // No key configured: proceeds with a plaintext warning.
        let warning = check_admin_endpoint("http://198.51.100.7:9000", &cfg, false, true)
            .unwrap()
            .1
            .expect("plaintext warning");
        assert!(warning.contains("no admin key"), "{warning}");
        // Credentials/query in the endpoint are refused and redacted.
        for bad in [
            "http://user:PASS@127.0.0.1:20128",
            "http://127.0.0.1:20128/?token=TOK",
            "ftp://127.0.0.1:20128",
        ] {
            let err = check_admin_endpoint(bad, &cfg, true, true)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("PASS") && !err.contains("TOK"), "{err}");
        }
    }

    #[test]
    fn env_garbage_endpoint_errors_wave83() {
        use clap::Parser as _;
        // Wave 83 batch C: `env --endpoint garbage` exited 0
        // printing a broken snippet; the admin commands
        // refused the same value. One validator now.
        let dir = temp_dir("env-endpoint");
        let config = live_fixture_config(&dir);
        let config_arg = config.to_string_lossy().into_owned();
        for bad in [
            "garbage",
            "127.0.0.1:20128",
            "ftp://127.0.0.1:20128",
            "http://user:SENTINEL@127.0.0.1:20128",
            "http://127.0.0.1:20128/?token=SENTINEL",
            "http://127.0.0.1:20128/#frag",
        ] {
            let cli = Cli::try_parse_from([
                "vibe-router",
                "env",
                "claude-code",
                "--endpoint",
                bad,
                "-c",
                &config_arg,
            ])
            .unwrap();
            let err = dispatch(cli).unwrap_err().to_string();
            assert!(err.contains("--endpoint"), "{bad}: {err}");
            assert!(!err.contains("SENTINEL"), "{bad} echoed secret: {err}");
        }
        // /v1 suffix and path prefix spellings normalize the
        // same way on env and admin surfaces: resolve keeps
        // the explicit spelling, the shared validator strips
        // the one trailing /v1 (wave 110 batch C).
        assert_eq!(
            validate_cli_endpoint(
                &resolve_endpoint(
                    Some("http://127.0.0.1:20128/v1/".into()),
                    &AppConfig::minimal()
                ),
                true,
            )
            .unwrap(),
            "http://127.0.0.1:20128"
        );
        assert_eq!(
            validate_cli_endpoint("https://example.com/router/v1", true).unwrap(),
            "https://example.com/router"
        );
        let cli = Cli::try_parse_from([
            "vibe-router",
            "env",
            "openai",
            "--endpoint",
            "https://example.com/router/v1",
            "-c",
            &config_arg,
        ])
        .unwrap();
        dispatch(cli).expect("prefixed /v1 endpoint renders");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auth_banner_states_both_surfaces_wave83() {
        // All four inference/admin combinations: the old
        // line stated inference only, misstating a distinct
        // admin key in both directions.
        let cases = [
            (
                (true, true),
                "inference API key required",
                "dashboard admin key required",
            ),
            (
                (true, false),
                "inference API key required",
                "dashboard admin accepts the inference keys",
            ),
            (
                (false, true),
                "inference open (no API key required)",
                "dashboard admin key required",
            ),
            (
                (false, false),
                "inference open (no API key required)",
                "dashboard admin open (no key required)",
            ),
        ];
        for (flags, inference, admin) in cases {
            let lines = auth_banner_lines(flags);
            assert!(lines[0].contains(inference), "{flags:?}: {lines:?}");
            assert!(lines[1].contains(admin), "{flags:?}: {lines:?}");
        }
    }

    #[test]
    fn serve_and_tui_failure_exit_decisions() {
        assert!(shutdown_failure_message(&[]).is_none());
        let msg = shutdown_failure_message(&[
            "server drain timed out after 10s".into(),
            "failed to flush queued usage rows".into(),
        ])
        .unwrap();
        assert!(msg.contains("drain timed out"), "{msg}");
        assert!(msg.contains("flush"), "{msg}");
        assert!(!tui_should_exit(0));
        assert!(!tui_should_exit(TUI_MAX_CONSECUTIVE_FAILURES - 1));
        assert!(tui_should_exit(TUI_MAX_CONSECUTIVE_FAILURES));
    }

    #[test]
    fn no_providers_wording_is_honest_about_discovery_wave79() {
        // Wave 79 batch C: with local discovery on (the
        // default) the banner/validate claimed 0 providers /
        // every request will fail, while discovered Vibe
        // Local nodes register as providers. The notice must
        // name discovery and its opt-out config names; with
        // discovery off the old warning stands.
        let none = |_: &str| None;
        let cfg = AppConfig::parse_str("[server]\nhost = \"127.0.0.1\"\n").unwrap();
        assert!(cfg.server.auto_discover_local && cfg.server.auto_discover_proxies);
        let warnings = config_validate_warnings(&cfg, none);
        let joined = warnings.join("\n");
        assert!(
            !joined.contains("every model request will fail"),
            "discovery on must not claim total failure: {joined}"
        );
        assert!(joined.contains("auto_discover_local"), "{joined}");
        assert!(joined.contains("auto_discover_proxies"), "{joined}");
        assert!(joined.contains("discovery"), "{joined}");

        let cfg = AppConfig::parse_str(
            "[server]\nhost = \"127.0.0.1\"\nauto_discover_local = false\n\
             auto_discover_proxies = false\n",
        )
        .unwrap();
        let warnings = config_validate_warnings(&cfg, none);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("no providers configured")
                    && w.contains("every model request will fail")),
            "discovery off keeps the loud warning: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_rejects_sqlite_path_directory_wave79() {
        // Wave 79 batch C: `config validate` passed a
        // sqlite_path that is an existing directory (or
        // whose parent is a file); serve then failed to
        // open it. Validate must fail naming the path and
        // create nothing.
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-validate-sqlite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_dir = dir.join("db-as-dir");
        std::fs::create_dir_all(&db_dir).unwrap();
        let parent_file = dir.join("parent-file");
        std::fs::write(&parent_file, "x").unwrap();

        for sqlite_path in [
            db_dir.display().to_string(),
            parent_file.join("db.sqlite").display().to_string(),
        ] {
            let config = dir.join("vibe-router.toml");
            std::fs::write(
                &config,
                format!(
                    "[storage]\nsqlite_path = \"{}\"\n\
                     [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n",
                    sqlite_path.replace('\\', "\\\\")
                ),
            )
            .unwrap();
            let err = cmd_config_validate(ValidateArgs {
                args: CommonArgs {
                    config: config.clone(),
                    json: false,
                },
                strict: false,
            })
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(&sqlite_path), "names the path: {text}");
            assert!(text.contains("sqlite_path"), "{text}");
        }
        // Nothing was created inside the directory path.
        assert_eq!(std::fs::read_dir(&db_dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signal_drained_server_end_is_a_clean_shutdown() {
        // Wave 75 batch A: the server's own signal handler
        // can drain and finish before the CLI's signal
        // future resolves; that ended-server verdict must
        // be clean (exit 0), while an end with no signal
        // stays the unexpected-exit failure.
        assert_eq!(ended_server_failure(true), None);
        let failure = ended_server_failure(false).expect("no-signal end is a failure");
        assert!(failure.contains("without a shutdown signal"), "{failure}");
    }

    #[test]
    fn unresolvable_provider_secrets_warn_at_serve_start() {
        // Wave 75 batch A: each unresolvable provider
        // secret is named (provider + variable/path, never
        // a value) at serve start; server/alert references
        // and resolvable secrets stay silent.
        let cfg = AppConfig::parse_str(
            "[server]\napi_key_env = [\"VR_TEST_MISSING_SERVER\"]\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:VR_TEST_MISSING_PROVIDER\", \"env:VR_TEST_PRESENT\", \
             \"file:/nonexistent/vr-test-key\"]\n\
             headers = [[\"x-a\", \"env:VR_TEST_EMPTY_HEADER\"]]\n",
        )
        .unwrap();
        let lookup = |name: &str| match name {
            "VR_TEST_PRESENT" => Some("secret".to_string()),
            "VR_TEST_EMPTY_HEADER" => Some("  ".to_string()),
            _ => None,
        };
        let warnings = unresolvable_provider_secret_warnings(&cfg, lookup);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        let joined = warnings.join("\n");
        assert!(joined.contains("provider `p`"), "{joined}");
        assert!(joined.contains("VR_TEST_MISSING_PROVIDER"), "{joined}");
        assert!(joined.contains("VR_TEST_EMPTY_HEADER"), "{joined}");
        assert!(joined.contains("/nonexistent/vr-test-key"), "{joined}");
        assert!(!joined.contains("VR_TEST_MISSING_SERVER"), "{joined}");
        assert!(!joined.contains("VR_TEST_PRESENT"), "{joined}");
        // Wave 82: pooled auth keys with a resolvable sibling are
        // skipped/degraded, not "requests will fail"; the header
        // secret still fails requests.
        for w in &warnings {
            if w.contains("VR_TEST_MISSING_PROVIDER") || w.contains("/nonexistent/vr-test-key") {
                assert!(w.contains("skipped"), "{w}");
                assert!(!w.contains("requests to this provider will fail"), "{w}");
            }
            if w.contains("VR_TEST_EMPTY_HEADER") {
                assert!(w.contains("requests to this provider will fail"), "{w}");
            }
        }
        // Everything resolvable: no warnings. (The file
        // reference still cannot read, so use an env-only
        // config for the silent case.)
        let cfg = AppConfig::parse_str(
            "[[providers]]\nid = \"p\"\nbase_url = \"https://x.test/v1\"\n\
             api_keys = [\"env:VR_TEST_PRESENT\"]\n",
        )
        .unwrap();
        assert!(unresolvable_provider_secret_warnings(&cfg, lookup).is_empty());
    }

    #[tokio::test]
    async fn second_signal_watcher_logs_each_extra_signal_and_rearms() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let logged = Arc::new(AtomicUsize::new(0));
        let counter = logged.clone();
        // Two signals arrive, then the source pends forever:
        // both are logged and the watcher stays armed.
        let mut remaining = 2usize;
        let watcher = tokio::spawn(watch_second_signals(
            move || {
                let ready = remaining > 0;
                remaining = remaining.saturating_sub(1);
                async move {
                    if !ready {
                        std::future::pending::<()>().await;
                    }
                }
            },
            move || {
                counter.fetch_add(1, Ordering::Relaxed);
            },
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            logged.load(Ordering::Relaxed),
            2,
            "each extra signal logged"
        );
        assert!(!watcher.is_finished(), "watcher re-arms, never exits");
        watcher.abort();
    }

    #[tokio::test]
    async fn shutdown_stops_background_producers_before_barriers() {
        // Regression: background producers (catalog, reload,
        // snapshot, ...) were detached spawns that kept
        // writing after the shutdown barriers. Aborted +
        // joined, a producer's writes stop for good.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let writes = Arc::new(AtomicUsize::new(0));
        let counter = writes.clone();
        let producer = tokio::spawn(async move {
            loop {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        producer.abort();
        join_background_tasks(vec![producer], std::time::Duration::from_secs(5))
            .await
            .expect("aborted producer joins");
        let stopped_at = writes.load(Ordering::Relaxed);
        assert!(stopped_at > 0, "producer ran before shutdown");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            writes.load(Ordering::Relaxed),
            stopped_at,
            "no writes after the join barrier"
        );

        // A producer that never ends (not aborted) times the
        // join out as a reported failure instead of hanging
        // shutdown.
        let wedged = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        let err = join_background_tasks(vec![wedged], std::time::Duration::from_millis(50))
            .await
            .expect_err("wedged producer must time out");
        assert!(err.contains("did not stop"), "{err}");
    }

    #[tokio::test]
    async fn shutdown_phase_bounds_sync_and_flush() {
        // Ok phase passes; an error phase and a wedged phase
        // both become shutdown failures naming the phase.
        shutdown_phase(std::time::Duration::from_secs(5), "flush", async {
            Ok::<(), String>(())
        })
        .await
        .expect("ok phase");
        let err = shutdown_phase(std::time::Duration::from_secs(5), "flush", async {
            Err::<(), _>("writer stopped".to_string())
        })
        .await
        .expect_err("error phase");
        assert!(
            err.contains("flush") && err.contains("writer stopped"),
            "{err}"
        );
        let err = shutdown_phase(
            std::time::Duration::from_millis(50),
            "final snapshot sync to disk",
            async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok::<(), String>(())
            },
        )
        .await
        .expect_err("wedged phase times out");
        assert!(err.contains("did not complete"), "{err}");
    }

    #[tokio::test]
    async fn request_gates_idle_wait_is_bounded_and_honest() {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let state = AppState::build(&cfg, None).await.expect("state builds");
        // Idle: returns at once.
        wait_for_request_gates_idle(&state, std::time::Duration::from_millis(50))
            .await
            .expect("idle gates");
        // A held connection permit: bounded Err naming the count.
        let _permit = state.connections.try_acquire().expect("permit");
        let err = wait_for_request_gates_idle(&state, std::time::Duration::from_millis(50))
            .await
            .expect_err("busy gate must time out");
        assert!(err.contains("1 connection(s)"), "{err}");
    }

    #[test]
    fn mcp_null_arguments_null_id_and_jsonrpc_validation() {
        let mut cli = McpSession::new(mcp_cli());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // arguments: null accepted for a no-arg tool.
        let resp = handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                "params": {"name": "vibe_router_health", "arguments": null}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        // arguments: null with required args names the missing one.
        let resp = handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                                "params": {"name": "vibe_router_set_alias", "arguments": null}}),
        )
        .unwrap();
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("missing required argument `alias`"),
            "{resp}"
        );
        // id: null is a notification: no response, and a write
        // tool sent that way must not execute.
        assert!(handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        )
        .is_none());
        assert!(handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": null, "method": "tools/call",
                                "params": {"name": "vibe_router_set_alias",
                                           "arguments": {"alias": "sneaky2", "target": "good/m"}}}),
        )
        .is_none());
        let aliases = rt.block_on(async {
            let backend =
                vibe_router_storage::SqliteAsyncBackend::open(&cli.cfg.storage.sqlite_path)
                    .await
                    .unwrap();
            backend.get_aliases().await.unwrap()
        });
        assert!(!aliases.contains_key("sneaky2"), "{aliases:?}");
        // jsonrpc field validated.
        for bad in [
            serde_json::json!({"id": 3, "method": "ping"}),
            serde_json::json!({"jsonrpc": "1.0", "id": 3, "method": "ping"}),
            serde_json::json!({"jsonrpc": 2.0, "id": 3, "method": "ping"}),
        ] {
            let resp = handle_mcp_message(&mut cli, &rt, &bad).unwrap();
            assert_eq!(resp["error"]["code"], -32600, "{resp}");
            assert_eq!(resp["id"], 3, "{resp}");
        }
        // …but a notification with a bad jsonrpc still gets no response.
        assert!(handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "1.0", "method": "ping"}),
        )
        .is_none());
        // Non-string/number id is an Invalid Request with id null.
        let resp = handle_mcp_message(
            &mut cli,
            &rt,
            &serde_json::json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
        )
        .unwrap();
        assert_eq!(resp["error"]["code"], -32600, "{resp}");
        assert!(resp["id"].is_null(), "{resp}");
    }

    #[test]
    fn duplicate_write_outcomes_are_honest() {
        // Keys: added once, already-exists the second time
        // (including when the key was the lone auth_secret).
        let mut rp = vibe_router_storage::RuntimeProvider {
            id: "p".into(),
            display_name: None,
            base_url: "https://example.test".into(),
            format: None,
            auth_scheme: None,
            auth_secret: Some("sk-one".into()),
            api_keys: Vec::new(),
            key_strategy: None,
            headers: Vec::new(),
            models: Vec::new(),
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(true),
            last_health_check: None,
        };
        assert_eq!(
            merge_provider_key(&mut rp, "sk-one"),
            KeyAddOutcome::AlreadyExists
        );
        assert_eq!(rp.api_keys, vec!["sk-one".to_string()]);
        assert_eq!(merge_provider_key(&mut rp, "sk-two"), KeyAddOutcome::Added);
        assert_eq!(
            merge_provider_key(&mut rp, "sk-two"),
            KeyAddOutcome::AlreadyExists
        );
        assert_eq!(rp.api_keys.len(), 2);

        // Proxies and aliases.
        let record = vibe_router_storage::ProxyRecord {
            id: "x".into(),
            url: "https://h.test".into(),
            tag: "direct".into(),
            enabled: true,
            weight: 1,
        };
        assert_eq!(proxy_write_outcome(None, &record), "Added");
        assert_eq!(
            proxy_write_outcome(Some(&record), &record),
            "Proxy already exists (unchanged):"
        );
        let changed = vibe_router_storage::ProxyRecord {
            url: "https://other.test".into(),
            ..record.clone()
        };
        assert_eq!(proxy_write_outcome(Some(&record), &changed), "Updated");
        // Full-record comparison: a disabled, weighted previous
        // record is not "unchanged" against an enabled weight-1
        // write, and a pure re-enable is named as such.
        let disabled = vibe_router_storage::ProxyRecord {
            enabled: false,
            weight: 5,
            ..record.clone()
        };
        assert_eq!(proxy_write_outcome(Some(&disabled), &record), "Updated");
        let re_enabled = vibe_router_storage::ProxyRecord {
            enabled: true,
            ..disabled.clone()
        };
        assert_eq!(
            proxy_write_outcome(Some(&disabled), &re_enabled),
            "Re-enabled"
        );
        assert_eq!(
            proxy_write_outcome(Some(&disabled), &disabled),
            "Proxy already exists (unchanged):"
        );
        assert_eq!(alias_write_outcome(None, "p/m"), "Saved");
        assert_eq!(
            alias_write_outcome(Some("p/m"), "p/m"),
            "Alias already set (unchanged):"
        );
        assert_eq!(alias_write_outcome(Some("p/m"), "p/n"), "Updated");
    }

    #[test]
    fn banner_version_and_tui_narrow_wide_rendering() {
        assert_eq!(
            banner_title(),
            format!("VIBE ROUTER v{}", env!("CARGO_PKG_VERSION"))
        );
        // Narrow terminal: box fits the requested width.
        let state = tui_fixture();
        let out = render_tui(&state, 30);
        assert!(
            out.lines().all(|l| display_width(l) == 30),
            "narrow box aligns at 30:\n{out}"
        );
        // Wide (CJK) names: borders align in display cells.
        let mut state = tui_fixture();
        state.providers = vec![("模型模型模型".into(), 2)];
        let out = render_tui(&state, 40);
        assert!(
            out.lines().all(|l| display_width(l) == 40),
            "wide-char box aligns at 40:\n{out}"
        );
        assert_eq!(display_width("模型a"), 5);
        assert_eq!(truncate_chars("模型模型", 5), "模型…");
    }

    /// Regression (wave 22B): the MCP process loaded config once
    /// and served the startup snapshot forever — provider list,
    /// alias target scope, SSRF policy, and sqlite_path frozen.
    /// Each tools/call now re-stamps and reloads on change; a
    /// broken edit fails the call instead of serving stale.
    #[test]
    fn mcp_reloads_config_between_tool_calls() {
        let dir = temp_dir("mcp-reload");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("router.db");
        let db2 = dir.join("moved.db");
        let config = dir.join("vibe-router.toml");
        let write_cfg = |db_path: &Path, allow_local: bool, extra_provider: bool| {
            let extra = if extra_provider {
                "\n[[providers]]\nid = \"second\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m2\"\n"
            } else {
                ""
            };
            std::fs::write(
                &config,
                format!(
                    "[server]\nallow_local_upstreams = {allow_local}\n\n[storage]\nsqlite_path = {:?}\n\n[[providers]]\nid = \"good\"\nbase_url = \"https://example.test/v1\"\n\n[[providers.models]]\nid = \"m\"\n{extra}",
                    db_path.to_string_lossy()
                ),
            )
            .unwrap();
        };
        write_cfg(&db, false, false);
        let mut session = McpSession::new(load_cli_config(&config).unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut next_id = 0u64;
        let mut call = |session: &mut McpSession, name: &str, args: serde_json::Value| {
            next_id += 1;
            let resp = handle_mcp_message(
                session,
                &rt,
                &serde_json::json!({"jsonrpc": "2.0", "id": next_id, "method": "tools/call",
                                    "params": {"name": name, "arguments": args}}),
            )
            .unwrap();
            (
                resp["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                resp["result"]["isError"].as_bool().unwrap(),
            )
        };

        let (text, is_error) = call(&mut session, "vibe_router_health", serde_json::json!({}));
        assert!(
            !is_error && text.contains("good") && !text.contains("second"),
            "{text}"
        );
        // Alias to a not-yet-configured provider fails; loopback
        // proxy is SSRF-blocked under the startup policy.
        let (text, is_error) = call(
            &mut session,
            "vibe_router_set_alias",
            serde_json::json!({"alias": "fast", "target": "second/m2"}),
        );
        assert!(is_error, "{text}");
        let (text, is_error) = call(
            &mut session,
            "vibe_router_add_proxy",
            serde_json::json!({"url": "http://127.0.0.1:9999"}),
        );
        assert!(is_error && text.contains("loopback"), "{text}");

        // Edit the config: new provider + local upstreams allowed.
        // No MCP restart — the next calls must see both.
        write_cfg(&db, true, true);
        let (text, is_error) = call(&mut session, "vibe_router_health", serde_json::json!({}));
        assert!(
            !is_error && text.contains("second"),
            "stale providers: {text}"
        );
        let (text, is_error) = call(
            &mut session,
            "vibe_router_set_alias",
            serde_json::json!({"alias": "fast", "target": "second/m2"}),
        );
        assert!(!is_error, "stale alias scope: {text}");
        let (text, is_error) = call(
            &mut session,
            "vibe_router_add_proxy",
            serde_json::json!({"url": "http://127.0.0.1:9999"}),
        );
        assert!(!is_error, "stale SSRF policy: {text}");

        // A broken edit fails the call (never stale silently),
        // and fixing the file recovers without a restart.
        std::fs::write(&config, "[[[broken").unwrap();
        let (text, is_error) = call(&mut session, "vibe_router_health", serde_json::json!({}));
        assert!(is_error && text.contains("failed to reload"), "{text}");
        assert!(text.contains("stale"), "{text}");
        write_cfg(&db, true, true);
        let (text, is_error) = call(&mut session, "vibe_router_health", serde_json::json!({}));
        assert!(!is_error && text.contains("second"), "{text}");

        // sqlite_path move: this process follows the new path,
        // but results warn that a running server keeps its
        // startup database until restarted.
        write_cfg(&db2, true, true);
        let (text, is_error) = call(&mut session, "vibe_router_status", serde_json::json!({}));
        assert!(is_error && text.contains("does not exist"), "{text}");
        assert!(
            text.contains("sqlite_path changed since MCP startup"),
            "{text}"
        );
        assert!(text.contains("restart the server"), "{text}");
        let (text, is_error) = call(
            &mut session,
            "vibe_router_set_alias",
            serde_json::json!({"alias": "fast", "target": "second/m2"}),
        );
        assert!(!is_error, "{text}");
        assert!(
            text.contains("sqlite_path changed since MCP startup"),
            "{text}"
        );
        assert!(db2.exists(), "write landed in the reloaded database");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Regression (wave 22B): MCP add_proxy hardcoded
    /// enabled/weight/tag, silently re-enabling a disabled proxy
    /// and resetting its weight while claiming "unchanged"; a
    /// corrupt stored row was swallowed (.ok()) and overwritten.
    #[tokio::test]
    async fn mcp_add_proxy_preserves_disabled_weight_and_tag() {
        let cli = mcp_cli();
        let backend = vibe_router_storage::SqliteAsyncBackend::open(&cli.cfg.storage.sqlite_path)
            .await
            .unwrap();
        backend
            .save_proxy(&vibe_router_storage::ProxyRecord {
                id: "93-184-216-34".into(),
                url: "https://93.184.216.34".into(),
                tag: "residential".into(),
                enabled: false,
                weight: 5,
            })
            .await
            .unwrap();
        drop(backend);

        // Re-add same URL, no tag: truly unchanged, still disabled.
        let (text, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_add_proxy",
            &serde_json::json!({"url": "https://93.184.216.34"}),
            &[],
        )
        .await;
        assert!(!is_error, "{text}");
        assert!(text.contains("unchanged"), "{text}");
        assert!(text.contains("remains disabled"), "{text}");
        assert!(text.contains("[residential]"), "{text}");

        // Explicit tag updates the tag only.
        let (text, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_add_proxy",
            &serde_json::json!({"url": "https://93.184.216.34", "tag": "direct"}),
            &[],
        )
        .await;
        assert!(!is_error && text.contains("updated"), "{text}");

        let backend = vibe_router_storage::SqliteAsyncBackend::open(&cli.cfg.storage.sqlite_path)
            .await
            .unwrap();
        let proxies = backend.get_proxies().await.unwrap();
        assert_eq!(proxies.len(), 1);
        assert!(!proxies[0].enabled, "must stay disabled: {proxies:?}");
        assert_eq!(proxies[0].weight, 5);
        assert_eq!(proxies[0].tag, "direct");
    }

    #[tokio::test]
    async fn mcp_add_proxy_corrupt_row_errors_and_writes_nothing() {
        let cli = mcp_cli();
        let db_path = cli.cfg.storage.sqlite_path.clone();
        let backend = vibe_router_storage::SqliteAsyncBackend::open(&db_path)
            .await
            .unwrap();
        backend
            .save_proxy(&vibe_router_storage::ProxyRecord {
                id: "corruptme".into(),
                url: "https://93.184.216.34".into(),
                tag: "direct".into(),
                enabled: true,
                weight: 1,
            })
            .await
            .unwrap();
        drop(backend);
        // Wait for the writer thread's connection to close and
        // checkpoint the WAL into the main file, then byte-patch
        // the stored JSON payload into invalid JSON.
        let wal = format!("{db_path}-wal");
        for _ in 0..500 {
            if !Path::new(&wal).exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!Path::new(&wal).exists(), "WAL never checkpointed away");
        let mut bytes = std::fs::read(&db_path).unwrap();
        let needle = b"{\"id\":\"corruptme\"";
        let pos = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("payload in db file");
        bytes[pos] = b'!';
        std::fs::write(&db_path, &bytes).unwrap();
        assert!(
            vibe_router_storage::open_readonly(&db_path)
                .unwrap()
                .proxies()
                .is_err(),
            "precondition: corrupt row must fail to read"
        );

        let (text, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_add_proxy",
            &serde_json::json!({"url": "https://93.184.216.35", "tag": "direct"}),
            &[],
        )
        .await;
        assert!(is_error, "corrupt row must error, not write: {text}");
        // Nothing was written over/around the corrupt row.
        assert!(
            vibe_router_storage::open_readonly(&db_path)
                .unwrap()
                .proxies()
                .is_err(),
            "corrupt row untouched"
        );
        let bytes_after = std::fs::read(&db_path).unwrap();
        assert!(
            !bytes_after
                .windows(b"93.184.216.35".len())
                .any(|w| w == b"93.184.216.35"),
            "no new proxy persisted"
        );
    }

    /// Regression (wave 22B): CLI `proxy add` had the same
    /// hardcoded enabled/weight/tag reset as the MCP tool.
    #[test]
    fn cli_proxy_add_preserves_disabled_weight_and_tag() {
        let dir = temp_dir("proxy-preserve");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("router.db");
        let config = dir.join("vibe-router.toml");
        std::fs::write(
            &config,
            format!("[storage]\nsqlite_path = {:?}\n", db.to_string_lossy()),
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let backend = vibe_router_storage::SqliteAsyncBackend::open(&db)
                .await
                .unwrap();
            backend
                .save_proxy(&vibe_router_storage::ProxyRecord {
                    id: "93-184-216-34".into(),
                    url: "https://93.184.216.34".into(),
                    tag: "residential".into(),
                    enabled: false,
                    weight: 5,
                })
                .await
                .unwrap();
        });
        // Re-add without --tag: nothing changes.
        cmd_proxy_add(
            "https://93.184.216.34".into(),
            None,
            None,
            CommonArgs {
                config: config.clone(),
                json: false,
            },
        )
        .unwrap();
        let proxies = vibe_router_storage::open_readonly(&db)
            .unwrap()
            .proxies()
            .unwrap();
        assert_eq!(proxies.len(), 1);
        assert!(!proxies[0].enabled, "must stay disabled: {proxies:?}");
        assert_eq!(proxies[0].weight, 5);
        assert_eq!(proxies[0].tag, "residential");
        // Explicit --tag updates the tag only.
        cmd_proxy_add(
            "https://93.184.216.34".into(),
            Some("direct".into()),
            None,
            CommonArgs {
                config: config.clone(),
                json: false,
            },
        )
        .unwrap();
        let proxies = vibe_router_storage::open_readonly(&db)
            .unwrap()
            .proxies()
            .unwrap();
        assert!(!proxies[0].enabled && proxies[0].weight == 5);
        assert_eq!(proxies[0].tag, "direct");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Regression (wave 22B): costs on an empty DB printed the
    /// by-construction zero percentiles as measured 0ms.
    #[tokio::test]
    async fn mcp_costs_empty_db_reports_latency_na() {
        let cli = mcp_cli();
        let backend = vibe_router_storage::SqliteAsyncBackend::open(&cli.cfg.storage.sqlite_path)
            .await
            .unwrap();
        drop(backend);
        let (text, is_error) =
            execute_mcp_tool(&cli, "vibe_router_costs", &serde_json::json!({}), &[]).await;
        assert!(!is_error, "{text}");
        assert!(text.contains("n/a (no requests)"), "{text}");
        assert!(!text.contains("0ms"), "{text}");
    }

    /// Regression (wave 22B): write-tool descriptions omitted the
    /// restart-to-apply clause, and the portable RAM-first
    /// warning went to stderr only, invisible to MCP clients.
    #[tokio::test]
    async fn mcp_write_honesty_descriptions_and_portable_warning() {
        for tool in mcp_tools_list().as_array().unwrap() {
            if matches!(
                tool["name"].as_str(),
                Some("vibe_router_set_alias" | "vibe_router_add_proxy")
            ) {
                assert!(
                    tool["description"]
                        .as_str()
                        .unwrap()
                        .contains("restart the server to apply"),
                    "{tool}"
                );
            }
        }
        let mut cli = mcp_cli();
        cli.hardware.memory_first_storage = true;
        let (text, is_error) = execute_mcp_tool(
            &cli,
            "vibe_router_set_alias",
            &serde_json::json!({"alias": "fast", "target": "good/m"}),
            &[],
        )
        .await;
        assert!(!is_error, "{text}");
        assert!(text.contains("portable RAM-first"), "{text}");
    }

    #[test]
    fn non_blocking_log_writer_drops_instead_of_blocking_wave90() {
        // Wave 90 incident batch D: a full log queue drops
        // (and counts) the line; the writing worker never
        // blocks on stderr. Queued lines deliver in order.
        use std::io::Write as _;
        use tracing_subscriber::fmt::MakeWriter as _;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        let writer = NonBlockingLogWriter {
            tx,
            dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        {
            let mut event = writer.make_writer();
            event.write_all(b"first\n").unwrap();
        }
        {
            let mut event = writer.make_writer();
            event.write_all(b"second\n").unwrap();
        }
        assert_eq!(
            writer.dropped.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "full queue drops, never blocks"
        );
        assert_eq!(rx.recv().unwrap(), b"first\n".to_vec());
        {
            let mut event = writer.make_writer();
            event.write_all(b"third\n").unwrap();
        }
        assert_eq!(rx.recv().unwrap(), b"third\n".to_vec());
    }
}
