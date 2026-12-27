//! Tool connection snippets: one pure renderer shared by the CLI
//! (`vibe-router env <tool>`) and the dashboard (`GET /api/connect`).
//!
//! The renderer lives in this crate because both consumers depend on
//! it and the server must not depend on the CLI. It is pure: callers
//! resolve the endpoint root, the key reference, and the model name,
//! and the renderer only formats text.
//!
//! Secret discipline: a snippet never contains a literal configured
//! key. [`KeyRef::Env`] renders as a `$NAME` reference (or the
//! tool's own env-substitution syntax), [`KeyRef::Placeholder`] as a
//! substitute-me placeholder, and [`KeyRef::Open`] as the documented
//! any-value-works literal `vibe-router`. The admin key is never an
//! input here at all: snippets authenticate inference only.

/// A client tool a snippet can be rendered for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectTool {
    ClaudeCode,
    Codex,
    Cursor,
    Cline,
    OpenCode,
    OpenAi,
}

impl ConnectTool {
    /// Every tool, in dashboard/CLI presentation order.
    pub const ALL: [ConnectTool; 6] = [
        ConnectTool::ClaudeCode,
        ConnectTool::Codex,
        ConnectTool::Cursor,
        ConnectTool::Cline,
        ConnectTool::OpenCode,
        ConnectTool::OpenAi,
    ];

    /// Stable id: the CLI subcommand name and the `/api/connect` key.
    pub fn id(self) -> &'static str {
        match self {
            ConnectTool::ClaudeCode => "claude-code",
            ConnectTool::Codex => "codex",
            ConnectTool::Cursor => "cursor",
            ConnectTool::Cline => "cline",
            ConnectTool::OpenCode => "opencode",
            ConnectTool::OpenAi => "openai",
        }
    }

    /// Human title for headings.
    pub fn title(self) -> &'static str {
        match self {
            ConnectTool::ClaudeCode => "Claude Code",
            ConnectTool::Codex => "Codex",
            ConnectTool::Cursor => "Cursor",
            ConnectTool::Cline => "Cline",
            ConnectTool::OpenCode => "OpenCode",
            ConnectTool::OpenAi => "OpenAI SDK / env",
        }
    }
}

/// How the snippet refers to the inference key. Never a literal
/// configured secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRef {
    /// `server.api_key_env` names this variable: reference it, never
    /// resolve or print its value.
    Env(String),
    /// Literal `server.api_keys` only: the operator substitutes one
    /// configured value; the secret itself is never echoed.
    Placeholder,
    /// Auth is configured but unusable (every `api_key_env` name is
    /// invalid and no literal key exists): the server itself would
    /// refuse to start. Renders like [`KeyRef::Placeholder`] with a
    /// misconfiguration note instead of claiming open mode.
    Misconfigured,
    /// No key required: any value works, `vibe-router` by convention.
    Open,
}

impl KeyRef {
    fn note(&self) -> &'static str {
        match self {
            KeyRef::Env(_) => {
                "Using the configured server.api_key_env reference; the key itself is never printed here."
            }
            KeyRef::Placeholder => {
                "Server requires a key: substitute a configured server.api_keys value (not printed here)."
            }
            KeyRef::Misconfigured => {
                "Server auth is misconfigured (see warning); substitute a key once fixed."
            }
            KeyRef::Open => "Server is open (no API key required); any value works.",
        }
    }

    /// Value for a POSIX shell double-quoted export. The `$NAME`
    /// reference must stay unescaped so the shell expands it; every
    /// other form is a fixed safe literal.
    fn shell_value(&self) -> String {
        match self {
            KeyRef::Env(name) => format!("${name}"),
            KeyRef::Placeholder | KeyRef::Misconfigured => "<your-configured-api-key>".to_string(),
            KeyRef::Open => "vibe-router".to_string(),
        }
    }

    /// Value for a PowerShell double-quoted assignment.
    fn powershell_value(&self) -> String {
        match self {
            KeyRef::Env(name) => format!("$env:{name}"),
            KeyRef::Placeholder | KeyRef::Misconfigured => "<your-configured-api-key>".to_string(),
            KeyRef::Open => "vibe-router".to_string(),
        }
    }

    /// Value to type into a GUI field (Cursor, Cline), where no
    /// shell expansion happens: an env reference becomes an
    /// instruction to paste that variable's value.
    fn gui_value(&self) -> String {
        match self {
            KeyRef::Env(name) => format!("<paste the value of ${name}>"),
            KeyRef::Placeholder | KeyRef::Misconfigured => "<your-configured-api-key>".to_string(),
            KeyRef::Open => "vibe-router".to_string(),
        }
    }

    /// Value inside OpenCode's JSON config, which substitutes
    /// `{env:NAME}` itself.
    fn opencode_value(&self) -> String {
        match self {
            KeyRef::Env(name) => format!("{{env:{name}}}"),
            KeyRef::Placeholder | KeyRef::Misconfigured => "<your-configured-api-key>".to_string(),
            KeyRef::Open => "vibe-router".to_string(),
        }
    }
}

/// Warning for connection snippets rendered from a wildcard
/// bind (wave 81 batch C): `endpoint_url` maps the
/// unspecified address to loopback, so the snippet only
/// reaches the router from this machine — copied elsewhere
/// it silently points at the wrong host. The URL itself is
/// deliberately not derived from a request `Host` header
/// (spoofable); the operator substitutes a reachable
/// address. `None` for loopback/LAN/hostname binds, whose
/// snippet address is already the configured one.
pub fn wildcard_bind_warning(host: &str) -> Option<String> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    let unspecified = host.is_empty()
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified());
    unspecified.then(|| {
        "server.host binds all interfaces, so this snippet uses a loopback \
         address that only reaches the router from this machine; replace it \
         with an address reachable from the machine running the tool"
            .to_string()
    })
}

/// A name safe to interpolate as `$NAME` / `$env:NAME`: anything
/// else could smuggle shell syntax through `server.api_key_env`.
/// The shared core predicate (wave 88 batch A), so snippet
/// rendering, config validation, and secret resolution all
/// judge the same names valid.
pub fn valid_env_name(name: &str) -> bool {
    vibe_router_core::valid_env_name(name)
}

/// Escape a value for a POSIX shell double-quoted string. Inside
/// double quotes, `\` escapes exactly `$`, `` ` ``, `"`, `\`, and
/// newline; escaping those four keeps the value literal instead of
/// letting `$(...)` in an endpoint or model name execute when the
/// operator pastes the emitted `export` line.
pub fn sh_dq_escape(value: &str) -> String {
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
pub fn ps_dq_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '`' | '"' | '$') {
            out.push('`');
        }
        out.push(c);
    }
    out
}

/// Escape a value for a TOML basic string / JSON string (the same
/// backslash rules cover both for the characters that can appear
/// here; control characters are refused before rendering).
fn quoted_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out
}

/// Resolve the key reference from config, preserving the CLI's
/// long-standing semantics:
///
/// * the first *valid* `server.api_key_env` name wins (an invalid
///   earlier name is skipped with a warning, not allowed to shadow
///   a usable later one) and is referenced whether or not it is set
///   in the invoking shell — the snippet is pasted where the tool
///   runs, which is where the variable must live. An unset/empty
///   variable earns a warning, not a failure. `env_lookup` is
///   injected so this stays pure and testable; pass a lookup that
///   always answers `Some` to suppress the unset warning (the
///   server, which resolved the variable at startup).
/// * literal keys only: [`KeyRef::Placeholder`].
/// * env names configured but all invalid, no literal key:
///   [`KeyRef::Misconfigured`] plus a warning.
/// * neither: [`KeyRef::Open`].
pub fn resolve_key_ref(
    api_key_env: &[String],
    has_literal_key: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> (KeyRef, Vec<String>) {
    let mut warnings = Vec::new();
    let first_valid = api_key_env.iter().find(|name| valid_env_name(name));
    let invalid_env_names = api_key_env.iter().filter(|n| !valid_env_name(n)).count();
    if invalid_env_names > 0 {
        // Names are config-supplied and may carry control
        // characters: count them, never echo them.
        warnings.push(format!(
            "{invalid_env_names} server.api_key_env name(s) are not valid environment \
             variable names and were skipped"
        ));
    }
    if let Some(envname) = first_valid {
        match env_lookup(envname) {
            Some(v) if !v.trim().is_empty() => {}
            _ => warnings.push(format!(
                "{envname} is not set (or empty) in this shell; the snippet references \
                 ${envname}, so set it in the environment that runs the tool (and the \
                 server) before use"
            )),
        }
        return (KeyRef::Env(envname.clone()), warnings);
    }
    if has_literal_key {
        return (KeyRef::Placeholder, warnings);
    }
    if !api_key_env.is_empty() {
        warnings.push(
            "server.api_key_env names no valid variable and no literal \
             server.api_keys are configured; the server will refuse to start \
             until this is fixed"
                .to_string(),
        );
        return (KeyRef::Misconfigured, warnings);
    }
    (KeyRef::Open, warnings)
}

/// Why a snippet could not be rendered. The message never echoes
/// the offending value (it may carry control characters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError(pub String);

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConnectError {}

/// Validate and normalize a client endpoint root, shared by
/// every `--endpoint` consumer (wave 83 batch C: `env
/// --endpoint <garbage>` used to exit 0 printing a broken
/// snippet, while the admin commands refused the same value
/// — one validator now, so the surfaces cannot drift).
///
/// The endpoint must be an `http(s)` URL with a host and no
/// userinfo, query, or fragment (credentials do not belong
/// in it, and a query/fragment would corrupt the appended
/// API path). A stated path prefix is kept verbatim
/// (`https://example.com/router` roots the API at
/// `/router/v1`, `/router/api/...` — the reverse-proxy
/// spelling), and one trailing `/v1` segment is stripped,
/// so `http://host:port`, `http://host:port/v1`, and
/// `http://host:port/router/v1/` all name the same root the
/// banner's `Endpoint: .../v1` line suggests. Returns the
/// normalized root (no trailing slash, no `/v1` suffix).
/// The error never echoes the offending value.
pub fn validate_endpoint_root(endpoint: &str) -> Result<String, ConnectError> {
    if endpoint.chars().any(char::is_control) {
        return Err(ConnectError(
            "endpoint contains control characters; refusing to use it".to_string(),
        ));
    }
    // The URL parser silently strips tabs/newlines and reads
    // `\` as `/` for http(s): a value needing that repair is
    // not the URL the operator wrote, and the snippet/admin
    // path built from it would name a different endpoint.
    if endpoint.chars().any(char::is_whitespace) || endpoint.contains('\\') {
        return Err(ConnectError(
            "endpoint is not a valid URL; expected e.g. http://127.0.0.1:20128".to_string(),
        ));
    }
    let url = url::Url::parse(endpoint).map_err(|_| {
        ConnectError(
            "endpoint is not a valid URL; expected e.g. http://127.0.0.1:20128".to_string(),
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConnectError(
            "endpoint must use http:// or https://".to_string(),
        ));
    }
    if url.host_str().is_none_or(|host| host.is_empty()) {
        return Err(ConnectError(
            "endpoint is not a valid URL; expected e.g. http://127.0.0.1:20128".to_string(),
        ));
    }
    // Port 0 is the ephemeral-bind spelling, never a
    // listening endpoint (wave 111 batch C): config
    // server.port = 0, serve --port 0, and proof.sh all
    // refuse it by name, but --endpoint accepted it, so
    // snippets printed a base URL nothing can listen on
    // and live commands reported a bare connection
    // refusal for it.
    if url.port() == Some(0) {
        return Err(ConnectError(
            "endpoint port 0 is not a listening port; give the port the router serves on (e.g. http://127.0.0.1:20128)"
                .to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConnectError(
            "endpoint embeds credentials in the URL; remove the userinfo \
             (keys come from the config, never the endpoint)"
                .to_string(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConnectError(
            "endpoint must not carry a query string or fragment".to_string(),
        ));
    }
    let normalized = url.to_string();
    let root = normalized.trim_end_matches('/');
    // Only a `/v1` path segment strips (wave 127 batch
    // C): a host literally named `v1` (`http://v1`,
    // no port, no path) also ends in the suffix
    // spelling, and stripping it left the root
    // `http:` so every snippet printed the nonsense
    // base `http:/v1` (proof.sh guarded its twin in
    // wave 95). A path exists only when a slash
    // follows the authority.
    let has_path = root
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains('/'));
    let root = if has_path {
        root.strip_suffix("/v1").unwrap_or(root)
    } else {
        root
    };
    Ok(root.trim_end_matches('/').to_string())
}

/// Render one tool's connection snippet.
///
/// * `endpoint_root` is the server root, judged by
///   [`validate_endpoint_root`]: an `http(s)` URL, a stated
///   path prefix kept, one trailing `/v1` stripped. Garbage,
///   userinfo, and query/fragment are refused, never emitted
///   into a snippet the operator then pastes somewhere.
/// * `model` is the first combo, else the first declared
///   provider/model, else `None` (the model line is omitted with a
///   warning instead of silently emitting an incomplete snippet).
///
/// Returns the snippet text and its warnings (the warnings are also
/// embedded in the snippet as comment lines, so a copied snippet
/// carries them).
pub fn render_connect_snippet(
    tool: ConnectTool,
    endpoint_root: &str,
    key: &KeyRef,
    model: Option<&str>,
) -> Result<(String, Vec<String>), ConnectError> {
    let root = validate_endpoint_root(endpoint_root)?;
    // The model is interpolated into text the operator pastes
    // into shells and config files: control characters (a newline
    // above all) cannot be escaped in every target syntax, so
    // refuse them outright.
    if model.is_some_and(|m| m.chars().any(char::is_control)) {
        return Err(ConnectError(
            "model name contains control characters; refusing to emit a connection snippet"
                .to_string(),
        ));
    }
    if let KeyRef::Env(name) = key {
        if !valid_env_name(name) {
            return Err(ConnectError(
                "api_key_env name is not a valid environment variable name; \
                 refusing to emit a connection snippet"
                    .to_string(),
            ));
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    if model.is_none() {
        warnings.push(match tool {
            ConnectTool::ClaudeCode => {
                "no combo or declared provider model exists, so ANTHROPIC_MODEL is \
                 omitted: Claude Code's claude-* model names will not resolve until \
                 you configure a provider/combo (or set ANTHROPIC_MODEL yourself)"
                    .to_string()
            }
            _ => "no combo or declared provider model exists, so no model is named \
                 below: configure a provider/combo (or set the model yourself) — \
                 the tool's built-in model names will not resolve"
                .to_string(),
        });
    }
    if tool == ConnectTool::Cursor {
        if let Some(reason) = cursor_endpoint_problem(&root) {
            warnings.push(format!(
                "Cursor sends custom-endpoint requests through Cursor's own \
                 servers, so it cannot reach {reason}: it needs a publicly \
                 reachable HTTPS endpoint. A loopback/LAN/plain-HTTP Router \
                 will not work from Cursor — expose the Router over public \
                 HTTPS (with a real API key) first."
            ));
        }
    }

    let v1 = format!("{root}/v1");
    let body = match tool {
        ConnectTool::ClaudeCode => render_claude_code(&root, key, model),
        ConnectTool::Codex => render_codex(&v1, key, model),
        ConnectTool::Cursor => render_cursor(&v1, key, model),
        ConnectTool::Cline => render_cline(&v1, key, model),
        ConnectTool::OpenCode => render_opencode(&v1, key, model),
        ConnectTool::OpenAi => render_openai(&v1, key, model),
    };

    // GUI-step snippets (Cursor, Cline) are plain text to follow,
    // not a file to paste: their header lines carry no comment
    // marker. Every other snippet is shell/TOML/JSONC text where
    // `#` / `//` comments are valid.
    let comment = match tool {
        ConnectTool::Cursor | ConnectTool::Cline => "",
        ConnectTool::OpenCode => "// ",
        _ => "# ",
    };
    let mut out = String::new();
    out.push_str(&format!(
        "{comment}Vibe Router — connect {}\n",
        tool.title()
    ));
    out.push_str(&format!("{comment}{}\n", key.note()));
    for warning in &warnings {
        out.push_str(&format!("{comment}WARNING: {warning}\n"));
    }
    out.push('\n');
    out.push_str(&body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok((out, warnings))
}

/// Why Cursor cannot reach this endpoint, if it cannot: Cursor
/// proxies custom-endpoint traffic through its own servers, so
/// loopback, private/LAN, and plain-HTTP endpoints are unreachable
/// from there; only public HTTPS works.
fn cursor_endpoint_problem(root: &str) -> Option<String> {
    let (scheme, rest) = match root.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => (String::new(), root),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    // Local names (wave 86 batch C): `*.localhost` and a
    // trailing dot are loopback spellings too — `app.localhost`
    // and `localhost.` used to pass unwarned while `localhost`
    // warned.
    let host_lc = host.to_ascii_lowercase();
    let host_lc = host_lc.trim_end_matches('.');
    // LAN/intranet spellings (wave 127 batch C):
    // `router.lan`, `router.internal`, a single-label
    // intranet name (`https://router`), and the
    // reserved example/test/onion suffixes passed
    // unwarned over HTTPS while their `.local` twin
    // warned; Cursor's servers can resolve or reach
    // none of them. A public IP literal is judged by
    // the classifier below, never by its dots.
    let is_ip = host.parse::<std::net::IpAddr>().is_ok();
    let local_name = host_lc == "localhost"
        || host_lc.ends_with(".localhost")
        || host_lc.ends_with(".local")
        || host_lc.ends_with(".lan")
        || host_lc.ends_with(".internal")
        || host_lc.ends_with(".home.arpa")
        || host_lc.ends_with(".intranet")
        || host_lc.ends_with(".example")
        || host_lc.ends_with(".invalid")
        || host_lc.ends_with(".test")
        || host_lc.ends_with(".onion")
        || (!is_ip && !host_lc.contains('.'));
    // Shared non-public classifier (wave 86 batch C): the
    // hand-rolled table here missed IPv4-mapped forms
    // (`[::ffff:127.0.0.1]`, `[::ffff:192.168.1.5]`) and CGNAT
    // shared space (100.64.0.0/10, private-with-warning: not
    // publicly reachable from Cursor's servers). The alert
    // table unwraps mapped/embedded forms and covers CGNAT,
    // documentation, and reserved ranges — none of which
    // Cursor can reach either.
    let private_ip = host
        .parse::<std::net::IpAddr>()
        .is_ok_and(crate::alert_ip_non_public);
    if local_name || private_ip {
        return Some(format!("a loopback/private address ({host})"));
    }
    if scheme != "https" {
        return Some("a plain-HTTP endpoint".to_string());
    }
    None
}

/// Claude Code: shell exports for both POSIX shells and PowerShell.
/// `ANTHROPIC_DEFAULT_HAIKU_MODEL` rides along with
/// `ANTHROPIC_MODEL`: Claude Code's background/small-model calls ask
/// for a `claude-*haiku*` name that will not resolve here either.
fn render_claude_code(root: &str, key: &KeyRef, model: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("# Run these commands in your shell before starting `claude`:\n\n");
    out.push_str("# Bash / Zsh\n");
    out.push_str(&format!(
        "export ANTHROPIC_BASE_URL=\"{}\"\n",
        sh_dq_escape(root)
    ));
    out.push_str(&format!(
        "export ANTHROPIC_API_KEY=\"{}\"\n",
        key.shell_value()
    ));
    if let Some(model) = model {
        out.push_str(&format!(
            "export ANTHROPIC_MODEL=\"{}\"\n",
            sh_dq_escape(model)
        ));
        out.push_str(&format!(
            "export ANTHROPIC_DEFAULT_HAIKU_MODEL=\"{}\"\n",
            sh_dq_escape(model)
        ));
    }
    out.push('\n');
    out.push_str("# Windows PowerShell\n");
    out.push_str(&format!(
        "$env:ANTHROPIC_BASE_URL = \"{}\"\n",
        ps_dq_escape(root)
    ));
    out.push_str(&format!(
        "$env:ANTHROPIC_API_KEY = \"{}\"\n",
        key.powershell_value()
    ));
    if let Some(model) = model {
        out.push_str(&format!(
            "$env:ANTHROPIC_MODEL = \"{}\"\n",
            ps_dq_escape(model)
        ));
        out.push_str(&format!(
            "$env:ANTHROPIC_DEFAULT_HAIKU_MODEL = \"{}\"\n",
            ps_dq_escape(model)
        ));
    }
    out
}

/// Codex `config.toml` provider block. Codex speaks the OpenAI
/// Responses API; the Router serves it at `/v1/responses`
/// (`wire_api = "responses"`), translating to the canonical chat
/// shape internally.
fn render_codex(v1: &str, key: &KeyRef, model: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("# ~/.codex/config.toml\n");
    out.push_str("# Codex speaks the Responses API; Vibe Router serves it at\n");
    out.push_str("# /v1/responses.\n\n");
    if let Some(model) = model {
        out.push_str(&format!("model = \"{}\"\n", quoted_escape(model)));
    }
    out.push_str("model_provider = \"vibe-router\"\n");
    // Codex's default built-in web_search is a server tool
    // the Router cannot execute (it answers a loud 400);
    // disable it in the snippet instead of letting the first
    // Codex request discover that.
    out.push_str("# The Router cannot execute Codex's built-in web_search server tool:\n");
    out.push_str("web_search = \"disabled\"\n\n");
    out.push_str("[model_providers.vibe-router]\n");
    out.push_str("name = \"Vibe Router\"\n");
    out.push_str(&format!("base_url = \"{}\"\n", quoted_escape(v1)));
    match key {
        KeyRef::Env(name) => {
            out.push_str(&format!("env_key = \"{}\"\n", quoted_escape(name)));
        }
        KeyRef::Placeholder | KeyRef::Misconfigured => {
            out.push_str("# Export your configured key first:\n");
            out.push_str("#   export VIBE_ROUTER_API_KEY=\"<your-configured-api-key>\"\n");
            out.push_str("env_key = \"VIBE_ROUTER_API_KEY\"\n");
        }
        KeyRef::Open => {
            out.push_str("# Open mode: any value works, e.g.\n");
            out.push_str("#   export VIBE_ROUTER_API_KEY=\"vibe-router\"\n");
            out.push_str("env_key = \"VIBE_ROUTER_API_KEY\"\n");
        }
    }
    out.push_str("wire_api = \"responses\"\n");
    out
}

/// Cursor: GUI steps. The endpoint must be public HTTPS (see the
/// warning logic); the model name must be added explicitly because
/// Cursor only sends names it knows.
fn render_cursor(v1: &str, key: &KeyRef, model: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("In Cursor: Settings -> Models -> OpenAI API Key\n");
    out.push_str("  1. Enable \"Override OpenAI Base URL\" and set it to:\n");
    out.push_str(&format!("       {v1}\n"));
    out.push_str("  2. Paste this as the OpenAI API key:\n");
    out.push_str(&format!("       {}\n", key.gui_value()));
    match model {
        Some(model) => {
            out.push_str("  3. Under \"Add or search model\", add this model name\n");
            out.push_str("     (Cursor only sends model names it knows), then enable it:\n");
            out.push_str(&format!("       {model}\n"));
        }
        None => {
            out.push_str("  3. Under \"Add or search model\", add your combo or\n");
            out.push_str("     provider/model name, then enable it.\n");
        }
    }
    out.push_str(
        "Note: Cursor routes custom-endpoint requests through Cursor's servers,\n\
         so the endpoint above must be publicly reachable over HTTPS —\n\
         localhost/LAN/plain-HTTP Routers cannot be reached from Cursor.\n",
    );
    out
}

/// Cline: the OpenAI Compatible provider fields.
fn render_cline(v1: &str, key: &KeyRef, model: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("In Cline: Settings -> API Provider -> \"OpenAI Compatible\"\n");
    out.push_str(&format!("  Base URL: {v1}\n"));
    out.push_str(&format!("  API Key:  {}\n", key.gui_value()));
    match model {
        Some(model) => out.push_str(&format!("  Model ID: {model}\n")),
        None => out.push_str("  Model ID: <your combo or provider/model>\n"),
    }
    out.push_str("Cline runs locally, so a loopback/LAN Router endpoint works here.\n");
    out
}

/// OpenCode: v2 `opencode.jsonc` provider block (primary), with
/// the v1 shape labelled as a fallback for older installs. The v2
/// block is strict JSON apart from the leading comment lines, so
/// it parses as JSON once comments are stripped.
fn render_opencode(v1: &str, key: &KeyRef, model: Option<&str>) -> String {
    let model_id = model.unwrap_or("<your combo or provider/model>");
    let mut out = String::new();
    out.push_str("// opencode.jsonc (OpenCode v2) — merge into your config:\n");
    out.push_str("{\n");
    out.push_str("  \"$schema\": \"https://opencode.ai/config.json\",\n");
    out.push_str("  \"provider\": {\n");
    out.push_str("    \"vibe-router\": {\n");
    out.push_str("      \"npm\": \"@ai-sdk/openai-compatible\",\n");
    out.push_str("      \"name\": \"Vibe Router\",\n");
    out.push_str("      \"options\": {\n");
    out.push_str(&format!(
        "        \"baseURL\": \"{}\",\n",
        quoted_escape(v1)
    ));
    out.push_str(&format!(
        "        \"apiKey\": \"{}\"\n",
        quoted_escape(&key.opencode_value())
    ));
    out.push_str("      },\n");
    out.push_str("      \"models\": {\n");
    out.push_str(&format!(
        "        \"{}\": {{ \"name\": \"{}\" }}\n",
        quoted_escape(model_id),
        quoted_escape(model_id)
    ));
    out.push_str("      }\n");
    out.push_str("    }\n");
    out.push_str("  }\n");
    out.push_str("}\n\n");
    out.push_str("// Then select the model as: vibe-router/");
    out.push_str(model_id);
    out.push_str("\n\n");
    out.push_str("// Fallback for OpenCode v1 (older installs only):\n");
    out.push_str("// {\n");
    out.push_str("//   \"provider\": {\n");
    out.push_str("//     \"vibe-router\": {\n");
    out.push_str("//       \"npm\": \"@ai-sdk/openai-compatible\",\n");
    out.push_str("//       \"options\": {\n");
    out.push_str(&format!(
        "//         \"baseURL\": \"{}\",\n",
        quoted_escape(v1)
    ));
    out.push_str(&format!(
        "//         \"apiKey\": \"{}\"\n",
        quoted_escape(&key.opencode_value())
    ));
    out.push_str("//       },\n");
    out.push_str("//       \"models\": { \"");
    out.push_str(&quoted_escape(model_id));
    out.push_str("\": {} }\n");
    out.push_str("//     }\n");
    out.push_str("//   }\n");
    out.push_str("// }\n");
    out
}

/// Generic OpenAI-compatible env for SDKs and tools that read
/// `OPENAI_BASE_URL` / `OPENAI_API_KEY` / `OPENAI_MODEL`.
fn render_openai(v1: &str, key: &KeyRef, model: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("# Bash / Zsh\n");
    out.push_str(&format!(
        "export OPENAI_BASE_URL=\"{}\"\n",
        sh_dq_escape(v1)
    ));
    out.push_str(&format!(
        "export OPENAI_API_KEY=\"{}\"\n",
        key.shell_value()
    ));
    if let Some(model) = model {
        out.push_str(&format!(
            "export OPENAI_MODEL=\"{}\"\n",
            sh_dq_escape(model)
        ));
    }
    out.push('\n');
    out.push_str("# Windows PowerShell\n");
    out.push_str(&format!(
        "$env:OPENAI_BASE_URL = \"{}\"\n",
        ps_dq_escape(v1)
    ));
    out.push_str(&format!(
        "$env:OPENAI_API_KEY = \"{}\"\n",
        key.powershell_value()
    ));
    if let Some(model) = model {
        out.push_str(&format!(
            "$env:OPENAI_MODEL = \"{}\"\n",
            ps_dq_escape(model)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "http://127.0.0.1:20128";

    fn render(tool: ConnectTool, key: &KeyRef, model: Option<&str>) -> (String, Vec<String>) {
        render_connect_snippet(tool, ROOT, key, model).unwrap()
    }

    #[test]
    fn key_matrix_never_prints_a_secret() {
        // Env reference: $NAME everywhere, value nowhere (the
        // renderer never receives it).
        for tool in ConnectTool::ALL {
            let (out, _) = render(tool, &KeyRef::Env("MY_KEY".into()), Some("fast"));
            assert!(out.contains("MY_KEY"), "{tool:?}: {out}");
            assert!(!out.contains("sekrit"), "{tool:?}: {out}");
        }
        let (out, _) = render(
            ConnectTool::ClaudeCode,
            &KeyRef::Env("MY_KEY".into()),
            Some("fast"),
        );
        assert!(
            out.contains("export ANTHROPIC_API_KEY=\"$MY_KEY\""),
            "{out}"
        );
        assert!(
            out.contains("$env:ANTHROPIC_API_KEY = \"$env:MY_KEY\""),
            "{out}"
        );
        // Placeholder and open forms.
        for tool in ConnectTool::ALL {
            let (out, _) = render(tool, &KeyRef::Placeholder, Some("fast"));
            assert!(out.contains("<your-configured-api-key>"), "{tool:?}: {out}");
            let (out, _) = render(tool, &KeyRef::Open, Some("fast"));
            assert!(out.contains("vibe-router"), "{tool:?}: {out}");
            assert!(out.contains("Server is open"), "{tool:?}: {out}");
        }
        // OpenCode substitutes {env:NAME} itself.
        let (out, _) = render(
            ConnectTool::OpenCode,
            &KeyRef::Env("MY_KEY".into()),
            Some("fast"),
        );
        assert!(out.contains("\"apiKey\": \"{env:MY_KEY}\""), "{out}");
        // GUI fields cannot expand $NAME: instruction, not reference.
        let (out, _) = render(
            ConnectTool::Cline,
            &KeyRef::Env("MY_KEY".into()),
            Some("fast"),
        );
        assert!(out.contains("<paste the value of $MY_KEY>"), "{out}");
    }

    #[test]
    fn resolve_key_ref_semantics() {
        // Unset env var: reference + warning, not a failure.
        let (key, warnings) = resolve_key_ref(&["MY_KEY".into()], false, |_| None);
        assert_eq!(key, KeyRef::Env("MY_KEY".into()));
        assert!(
            warnings.iter().any(|w| w.contains("MY_KEY is not set")),
            "{warnings:?}"
        );
        // Set: no warning.
        let (_, warnings) = resolve_key_ref(&["MY_KEY".into()], false, |_| Some("v".into()));
        assert!(warnings.is_empty(), "{warnings:?}");
        // Invalid first name must not shadow a later valid one, and
        // is counted, never echoed.
        let (key, warnings) =
            resolve_key_ref(&["BAD-NAME".into(), "GOOD_KEY".into()], false, |_| {
                Some("v".into())
            });
        assert_eq!(key, KeyRef::Env("GOOD_KEY".into()));
        assert!(
            warnings.iter().any(|w| w.contains("skipped")),
            "{warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("BAD-NAME")),
            "{warnings:?}"
        );
        // Literal only / misconfigured / open.
        assert_eq!(resolve_key_ref(&[], true, |_| None).0, KeyRef::Placeholder);
        let (key, warnings) = resolve_key_ref(&["BAD-NAME".into()], false, |_| None);
        assert_eq!(key, KeyRef::Misconfigured);
        assert!(
            warnings.iter().any(|w| w.contains("refuse to start")),
            "{warnings:?}"
        );
        assert_eq!(resolve_key_ref(&[], false, |_| None).0, KeyRef::Open);
        // Env reference wins over a literal key.
        assert_eq!(
            resolve_key_ref(&["MY_KEY".into()], true, |_| Some("v".into())).0,
            KeyRef::Env("MY_KEY".into())
        );
    }

    #[test]
    fn claude_code_shape_and_haiku_model() {
        let (out, warnings) = render(ConnectTool::ClaudeCode, &KeyRef::Open, Some("fast"));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            out.contains("export ANTHROPIC_BASE_URL=\"http://127.0.0.1:20128\""),
            "{out}"
        );
        assert!(out.contains("export ANTHROPIC_MODEL=\"fast\""), "{out}");
        assert!(
            out.contains("export ANTHROPIC_DEFAULT_HAIKU_MODEL=\"fast\""),
            "{out}"
        );
        assert!(
            out.contains("$env:ANTHROPIC_DEFAULT_HAIKU_MODEL = \"fast\""),
            "{out}"
        );
        // No model: both model lines omitted, with the warning.
        let (out, warnings) = render(ConnectTool::ClaudeCode, &KeyRef::Open, None);
        assert!(!out.contains("ANTHROPIC_MODEL="), "{out}");
        assert!(!out.contains("HAIKU_MODEL"), "{out}");
        assert!(
            warnings.iter().any(|w| w.contains("ANTHROPIC_MODEL is")),
            "{warnings:?}"
        );
        assert!(out.contains("# WARNING:"), "{out}");
    }

    #[test]
    fn codex_snippet_is_a_working_responses_provider() {
        let (out, warnings) = render(ConnectTool::Codex, &KeyRef::Open, Some("fast"));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!out.contains("BLOCKED"), "{out}");
        assert!(out.contains("/v1/responses"), "{out}");
        assert!(out.contains("[model_providers.vibe-router]"), "{out}");
        assert!(
            out.contains("base_url = \"http://127.0.0.1:20128/v1\""),
            "{out}"
        );
        assert!(out.contains("wire_api = \"responses\""), "{out}");
        // Wave 79 batch C: Codex's default built-in web_search
        // tool is a server tool the Router cannot execute (loud
        // 400); the snippet must disable it up front.
        assert!(out.contains("web_search = \"disabled\""), "{out}");
        // Env key form names the variable, never a value.
        let (out, _) = render(
            ConnectTool::Codex,
            &KeyRef::Env("MY_KEY".into()),
            Some("fast"),
        );
        assert!(out.contains("env_key = \"MY_KEY\""), "{out}");
    }

    #[test]
    fn cursor_loopback_private_and_http_warn_public_https_does_not() {
        for root in [
            "http://127.0.0.1:20128",
            "http://localhost:20128",
            "https://192.168.1.10:20128",
            "https://10.0.0.5:20128",
            "https://[::1]:20128",
            "http://router.example.com:20128",
            // Wave 86 batch C: loopback spellings that used to
            // pass unwarned.
            "https://app.localhost:20128",
            "https://localhost.:20128",
            "https://app.localhost.:20128",
            "https://[::ffff:127.0.0.1]:20128",
            "https://[::ffff:192.168.1.5]:20128",
            // CGNAT shared space: private-with-warning, not
            // publicly reachable.
            "https://100.64.1.1:20128",
            "https://[::ffff:100.64.1.1]:20128",
        ] {
            let (_, warnings) =
                render_connect_snippet(ConnectTool::Cursor, root, &KeyRef::Open, Some("fast"))
                    .unwrap();
            assert!(
                warnings.iter().any(|w| w.contains("Cursor")),
                "{root}: {warnings:?}"
            );
        }
        let (out, warnings) = render_connect_snippet(
            ConnectTool::Cursor,
            "https://router.example.com",
            &KeyRef::Placeholder,
            Some("fast"),
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(out.contains("https://router.example.com/v1"), "{out}");
        assert!(out.contains("fast"), "{out}");
        // Public HTTPS stays warning-free in its other
        // spellings: trailing dot, IPv4-mapped public address.
        for root in [
            "https://router.example.com.",
            "https://[::ffff:8.8.8.8]:20128",
            "https://8.8.8.8:20128",
        ] {
            let (_, warnings) =
                render_connect_snippet(ConnectTool::Cursor, root, &KeyRef::Open, Some("fast"))
                    .unwrap();
            assert!(warnings.is_empty(), "{root}: {warnings:?}");
        }
    }

    #[test]
    fn opencode_v2_block_parses_as_json() {
        let (out, _) = render(
            ConnectTool::OpenCode,
            &KeyRef::Env("MY_KEY".into()),
            Some("groq/llama"),
        );
        // Strip comment lines; the v2 block must be valid JSON.
        let json_text: String = out
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let value: serde_json::Value = serde_json::from_str(&json_text)
            .unwrap_or_else(|e| panic!("opencode v2 block must parse: {e}\n{json_text}"));
        let provider = &value["provider"]["vibe-router"];
        assert_eq!(provider["options"]["baseURL"], "http://127.0.0.1:20128/v1");
        assert_eq!(provider["options"]["apiKey"], "{env:MY_KEY}");
        assert!(provider["models"].get("groq/llama").is_some(), "{value}");
        // v1 fallback is present and labelled.
        assert!(out.contains("Fallback for OpenCode v1"), "{out}");
        assert!(out.contains("vibe-router/groq/llama"), "{out}");
    }

    #[test]
    fn escaping_and_control_char_refusal() {
        // Hostile endpoint/model cannot break out of shell quotes.
        let (out, _) = render_connect_snippet(
            ConnectTool::OpenAi,
            "https://x.test/$(touch-pwned)`id`\"",
            &KeyRef::Open,
            Some("m\"; rm -rf ~ #"),
        )
        .unwrap();
        assert!(!out.contains("/$(\""), "{out}");
        assert!(out.contains("\\$(touch"), "{out}");
        assert!(out.contains("\\\"; rm"), "{out}");
        // JSON/TOML quoting escapes the quote too.
        let (out, _) =
            render_connect_snippet(ConnectTool::Codex, ROOT, &KeyRef::Open, Some("m\"x\\y"))
                .unwrap();
        assert!(out.contains("model = \"m\\\"x\\\\y\""), "{out}");
        // Control characters are refused, never echoed.
        for (root, model) in [
            ("http://127.0.0.1:20128\nrm -rf ~", Some("fast")),
            (ROOT, Some("fast\nrm -rf ~")),
            (ROOT, Some("fast\x1b[2J")),
        ] {
            let err = render_connect_snippet(ConnectTool::ClaudeCode, root, &KeyRef::Open, model)
                .unwrap_err();
            assert!(err.0.contains("control characters"), "{err}");
            assert!(!err.0.contains('\x1b'), "{err}");
        }
        // An invalid env name is refused rather than interpolated.
        assert!(render_connect_snippet(
            ConnectTool::ClaudeCode,
            ROOT,
            &KeyRef::Env("X; rm -rf ~".into()),
            Some("fast"),
        )
        .is_err());
    }

    #[test]
    fn endpoint_v1_suffix_normalizes() {
        let (a, _) = render(ConnectTool::OpenAi, &KeyRef::Open, Some("fast"));
        let (b, _) = render_connect_snippet(
            ConnectTool::OpenAi,
            "http://127.0.0.1:20128/v1/",
            &KeyRef::Open,
            Some("fast"),
        )
        .unwrap();
        assert_eq!(a, b);
        assert!(
            a.contains("OPENAI_BASE_URL=\"http://127.0.0.1:20128/v1\""),
            "{a}"
        );
    }

    #[test]
    fn endpoint_host_named_v1_and_cursor_lan_names_wave127() {
        // Wave 127 batch C: a host literally named `v1`
        // (`http://v1`, no port or path) ends in the
        // `/v1` suffix spelling, and stripping it left
        // the root `http:` so snippets printed the
        // nonsense base `http:/v1`. Only a path segment
        // strips. Cursor's LAN warning likewise missed
        // `router.lan` / `router.internal` and
        // single-label intranet names over HTTPS, which
        // Cursor's servers can neither resolve nor
        // reach, while their `.local` twin warned.
        assert_eq!(validate_endpoint_root("http://v1").unwrap(), "http://v1");
        assert_eq!(validate_endpoint_root("https://v1").unwrap(), "https://v1");
        assert_eq!(validate_endpoint_root("http://v1/v1").unwrap(), "http://v1");
        let (out, _) = render_connect_snippet(
            ConnectTool::OpenAi,
            "http://v1",
            &KeyRef::Open,
            Some("fast"),
        )
        .unwrap();
        assert!(out.contains("OPENAI_BASE_URL=\"http://v1/v1\""), "{out}");
        for endpoint in [
            "https://router.lan",
            "https://router.internal",
            "https://router.home.arpa",
            "https://router",
            "https://router.example",
            "https://router.onion",
        ] {
            let (_, warnings) =
                render_connect_snippet(ConnectTool::Cursor, endpoint, &KeyRef::Open, Some("fast"))
                    .unwrap();
            assert!(
                warnings.iter().any(|w| w.contains("Cursor")),
                "{endpoint} must warn: {warnings:?}"
            );
        }
        // A public HTTPS hostname and a public IP
        // literal earn no LAN warning.
        for endpoint in ["https://router.example.com", "https://93.184.216.34"] {
            let (_, warnings) =
                render_connect_snippet(ConnectTool::Cursor, endpoint, &KeyRef::Open, Some("fast"))
                    .unwrap();
            assert!(
                !warnings.iter().any(|w| w.contains("Cursor sends")),
                "{endpoint} must not warn: {warnings:?}"
            );
        }
    }

    #[test]
    fn garbage_endpoints_are_refused_wave83() {
        // Wave 83 batch C: `env --endpoint <garbage>` exited
        // 0 with a broken snippet. Every non-URL / wrong-
        // scheme / credentialed / query-carrying endpoint is
        // refused by the renderer itself, value never echoed.
        for bad in [
            "",
            "garbage",
            "127.0.0.1:20128",
            "localhost:20128",
            "//127.0.0.1:20128",
            "ftp://127.0.0.1:20128",
            "http://",
            "http://:20128",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:0",
            "https://example.com:0/router",
            "http://user:SENTINEL_PASS@127.0.0.1:20128",
            "http://127.0.0.1:20128/?token=SENTINEL_TOK",
            "http://127.0.0.1:20128/#frag",
            "http://127.0.0.1:20128/router?x=1",
            "http://127.0.0.1:20128/a b",
            "http:\\\\127.0.0.1:20128",
        ] {
            let err = render_connect_snippet(ConnectTool::OpenAi, bad, &KeyRef::Open, Some("fast"))
                .unwrap_err();
            assert!(
                !err.0.contains("SENTINEL"),
                "{bad:?} echoed a secret: {err}"
            );
            assert!(validate_endpoint_root(bad).is_err(), "{bad:?} must refuse");
        }
        // Stated path prefix is kept; one trailing /v1 is
        // stripped in every position, so all spellings of the
        // same root render the same snippet.
        for (input, root) in [
            ("http://127.0.0.1:20128", "http://127.0.0.1:20128"),
            ("http://127.0.0.1:20128/", "http://127.0.0.1:20128"),
            ("http://127.0.0.1:20128/v1", "http://127.0.0.1:20128"),
            ("http://127.0.0.1:20128/v1/", "http://127.0.0.1:20128"),
            ("https://example.com/router", "https://example.com/router"),
            (
                "https://example.com/router/v1",
                "https://example.com/router",
            ),
            (
                "https://example.com/router/v1/",
                "https://example.com/router",
            ),
        ] {
            assert_eq!(validate_endpoint_root(input).unwrap(), root, "{input}");
        }
        let (prefixed, _) = render_connect_snippet(
            ConnectTool::OpenAi,
            "https://example.com/router/v1",
            &KeyRef::Open,
            Some("fast"),
        )
        .unwrap();
        assert!(
            prefixed.contains("OPENAI_BASE_URL=\"https://example.com/router/v1\""),
            "{prefixed}"
        );
    }

    #[test]
    fn cline_fields() {
        let (out, warnings) = render(ConnectTool::Cline, &KeyRef::Open, Some("fast"));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(out.contains("OpenAI Compatible"), "{out}");
        assert!(out.contains("Base URL: http://127.0.0.1:20128/v1"), "{out}");
        assert!(out.contains("Model ID: fast"), "{out}");
    }
}
