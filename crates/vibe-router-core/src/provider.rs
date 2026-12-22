//! The provider abstraction.
//!
//! A provider is anything that can serve model requests. Built-in providers are
//! built from config records by `vibe-router-providers`; anything with genuinely custom
//! behaviour implements this trait in its own crate and registers itself.

use crate::{Model, ModelSpec};

/// What a provider serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// Chat completions (text, vision, tool use).
    Chat,
    /// Text embeddings.
    Embedding,
}

/// How a request is authenticated against an upstream.
///
/// Supports multi-key pools for rotation, failover, and rate-limit cooldown.
///
/// `Debug` is manual and redacts secret material (see [`SecretRef`]):
/// derived Debug printed literal keys into logs.
#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    /// `Authorization: Bearer <key>` — the OpenAI-compatible default.
    Bearer { key_pool: KeyPool },
    /// A custom header, e.g. `x-api-key: <key>`.
    Header {
        name: String,
        scheme: HeaderScheme,
        key_pool: KeyPool,
    },
    /// No credential needed (local, free, or anonymous endpoints).
    None,
}

impl Auth {
    pub fn bearer_single(secret_ref: SecretRef) -> Self {
        Auth::Bearer {
            key_pool: KeyPool::single(secret_ref),
        }
    }

    pub fn bearer_pool(keys: Vec<SecretRef>, strategy: KeySelectionStrategy) -> Self {
        Auth::Bearer {
            key_pool: KeyPool::new(keys, strategy),
        }
    }

    pub fn header_single(
        name: impl Into<String>,
        scheme: HeaderScheme,
        secret_ref: SecretRef,
    ) -> Self {
        Auth::Header {
            name: name.into(),
            scheme,
            key_pool: KeyPool::single(secret_ref),
        }
    }

    pub fn header_pool(
        name: impl Into<String>,
        scheme: HeaderScheme,
        keys: Vec<SecretRef>,
        strategy: KeySelectionStrategy,
    ) -> Self {
        Auth::Header {
            name: name.into(),
            scheme,
            key_pool: KeyPool::new(keys, strategy),
        }
    }

    pub fn key_pool(&self) -> Option<&KeyPool> {
        match self {
            Auth::Bearer { key_pool } | Auth::Header { key_pool, .. } => Some(key_pool),
            Auth::None => None,
        }
    }

    pub fn key_count(&self) -> usize {
        self.key_pool().map_or(0, |kp| kp.len())
    }
}

/// Strategy for selecting keys from a provider's key pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeySelectionStrategy {
    #[default]
    RoundRobin,
    LeastLoaded,
    Weighted,
}

impl KeySelectionStrategy {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "least-loaded" | "least_loaded" => KeySelectionStrategy::LeastLoaded,
            "weighted" => KeySelectionStrategy::Weighted,
            _ => KeySelectionStrategy::RoundRobin,
        }
    }
}

/// A pool of secret references configured for a provider.
/// `Debug` redacts literal keys (see [`SecretRef`]).
#[derive(Clone, PartialEq, Eq, Default)]
pub struct KeyPool {
    pub keys: Vec<SecretRef>,
    pub strategy: KeySelectionStrategy,
}

impl KeyPool {
    pub fn empty() -> Self {
        Self {
            keys: Vec::new(),
            strategy: KeySelectionStrategy::RoundRobin,
        }
    }

    pub fn single(secret_ref: SecretRef) -> Self {
        Self {
            keys: vec![secret_ref],
            strategy: KeySelectionStrategy::RoundRobin,
        }
    }

    pub fn new(keys: Vec<SecretRef>, strategy: KeySelectionStrategy) -> Self {
        Self { keys, strategy }
    }

    pub fn first(&self) -> Option<&SecretRef> {
        self.keys.first()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

/// The credential prefix used by an [`Auth`] scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderScheme {
    /// Send the value as-is.
    Raw,
    /// Prefix the value with `Bearer `.
    Bearer,
}

/// A resolvable reference to a secret. The value is looked up at request time
/// so secrets never live in config objects or in the database.
///
/// `Debug` is manual: a literal secret never prints. Env var names
/// and file paths are not secret and still show, so logs stay useful.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum SecretRef {
    /// Read from the process environment.
    Env(String),
    /// Read from a file on disk (mode 0600 on unix).
    File(String),
    /// Direct literal string (e.g. from runtime SQLite store or test config).
    Literal(String),
    /// No credential available.
    Empty,
}

impl SecretRef {
    /// Parse `env:NAME`, `file:/path`, a literal key, or empty.
    /// The scheme is case-insensitive (`ENV:KEY` is an env
    /// reference, not a literal key spelled that way); a scheme
    /// with nothing after it (`env:`, `file:`) is [`SecretRef::Empty`],
    /// never a reference to an unnamed variable/file.
    pub fn parse(s: &str) -> Self {
        let s = s.trim();
        if s.is_empty() {
            return SecretRef::Empty;
        }
        parse_secret_reference(s).unwrap_or_else(|| SecretRef::Literal(s.to_string()))
    }
}

/// The one secret-reference parser every consumer shares (config
/// validation, the CLI env scan, header resolution in transport):
/// a value that, after trimming, starts with `env:`/`file:`
/// (scheme case-insensitive) is a reference — [`SecretRef::Env`] /
/// [`SecretRef::File`], or [`SecretRef::Empty`] when nothing
/// follows the scheme. Anything else is a literal (`None`), so
/// callers that accept literals (static header values) can tell
/// "send as-is" apart from "resolve, and fail loudly if it cannot
/// resolve". Header values used to be matched exact-case/no-trim
/// in transport while auth secrets parsed this way, so
/// `" env:KEY"`/`"ENV:KEY"` went out literally.
pub fn parse_secret_reference(value: &str) -> Option<SecretRef> {
    let s = value.trim();
    for (scheme, make) in [
        ("env:", SecretRef::Env as fn(String) -> SecretRef),
        ("file:", SecretRef::File as fn(String) -> SecretRef),
    ] {
        if s.get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
        {
            let rest = s[scheme.len()..].trim();
            return Some(if rest.is_empty() {
                SecretRef::Empty
            } else {
                make(rest.to_string())
            });
        }
    }
    None
}

/// A name that can actually name an environment variable
/// (and is safe to interpolate as `$NAME` / `$env:NAME`):
/// a letter or `_`, then letters, digits, and `_`. Anything
/// else (`A=B`, a NUL, `1KEY`, `MY-KEY`, padding) can never
/// resolve — `std::env::var` rejects such keys outright on
/// some platforms — so config load refuses it naming the
/// field (wave 88 batch A) and resolution treats it as no
/// credential instead of looking it up.
pub fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Look up a config-named environment variable, never
/// panicking on the name: an invalid name (see
/// [`valid_env_name`]) is `None`, exactly like an unset
/// variable. The one lookup every dynamic-name consumer
/// shares, so a stored/code-built reference that bypassed
/// config validation still cannot reach `std::env::var`
/// with a name it rejects.
pub fn lookup_env_var(name: &str) -> Option<String> {
    if !valid_env_name(name) {
        return None;
    }
    std::env::var(name).ok()
}

/// The operator's home directory for `~` expansion:
/// `HOME` (and `USERPROFILE` on Windows, where `HOME` is
/// commonly unset). Empty counts as unset.
pub fn home_dir() -> Option<String> {
    let home = std::env::var("HOME").ok();
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var("USERPROFILE").ok());
    home.filter(|h| !h.trim().is_empty())
}

/// Expand a leading `~` / `~/` / `~\` in `raw` against
/// `home` (wave 85 batch B: `file:~/key` secret refs
/// opened a literal `~` path, and `file:~` / `file:~\key`
/// anchored to the config directory). `~user/...` is not
/// expanded (no passwd lookup) and any other value passes
/// through unchanged. A tilde path with no home to expand
/// against is an error naming the path, never a
/// literal-`~` fallback. The remainder joins with the
/// platform separator, so `~\dir\key` is a Windows path
/// there and a backslash-bearing name elsewhere.
pub fn expand_tilde_home(raw: &str, home: Option<&str>) -> Result<String, String> {
    let trimmed = raw.trim();
    let rest = if trimmed == "~" {
        Some("")
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        Some(rest)
    } else {
        trimmed.strip_prefix("~\\")
    };
    let Some(rest) = rest else {
        return Ok(raw.to_string());
    };
    let Some(home) = home.filter(|h| !h.trim().is_empty()) else {
        return Err(format!(
            "path `{trimmed}` starts with `~` but HOME is not set, \
             so it cannot be expanded; set HOME or state an absolute path"
        ));
    };
    if rest.is_empty() {
        Ok(home.to_string())
    } else {
        Ok(std::path::Path::new(home)
            .join(rest)
            .to_string_lossy()
            .into_owned())
    }
}

/// Open `path` only if it is a regular file, without ever
/// blocking on a FIFO/device/socket (wave 87 batch C).
///
/// The old shape everywhere was metadata-check-then-open:
/// a path swapped for a FIFO between the check and the
/// open blocked forever in `open(2)` (a FIFO open for
/// reading waits for a writer), hanging config load,
/// secret reads, the hot-reload watcher, and validate.
/// On Unix the open itself is `O_NONBLOCK`, so a FIFO
/// opens instantly and the handle re-check then refuses
/// it; for a regular file `O_NONBLOCK` is inert. The
/// metadata judged is the opened handle's, so the file
/// checked is the file read — no TOCTOU window remains.
/// Symlinks to a regular file are fine. A non-regular
/// file is `ErrorKind::InvalidData`; other failures keep
/// their OS kind. Callers add their own path/field
/// wording. Shared by config load, secret reads, the
/// watcher stamp, sqlite-header validate, and the
/// instance-lock read so no surface reintroduces the hang.
pub fn open_regular_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK, spelled per platform (std exposes
        // custom_flags but no constant, and this crate
        // takes no libc dependency for one flag). Unknown
        // Unixes fall back to a plain open plus the handle
        // re-check below.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(any(target_os = "solaris", target_os = "illumos"))]
        const O_NONBLOCK: i32 = 0o200;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "solaris",
            target_os = "illumos"
        )))]
        const O_NONBLOCK: i32 = 0;
        options.custom_flags(O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Largest `file:` secret [`read_secret_file`] will read.
/// Real keys are well under 1 KiB; the cap keeps a stray
/// huge file at a secret path from being slurped whole on
/// a request/startup path.
pub const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

/// Read a `file:` secret: regular files only, capped at
/// [`MAX_SECRET_FILE_BYTES`], UTF-8, returned untrimmed
/// (callers trim). The open goes through
/// [`open_regular_file`] (wave 87 batch C): the previous
/// metadata-check-then-open left a TOCTOU window where a
/// path swapped for a FIFO blocked forever on open.
/// Symlinks to a regular file are fine. Every secret-file
/// reader shares this helper so no surface can reintroduce
/// the hang. Errors name the path, never the contents.
pub fn read_secret_file(path: &str) -> std::io::Result<String> {
    use std::io::Read;
    // `file:~/key` expands against home here, in the one
    // shared reader, so runtime-registered providers and
    // inline configs behave like file-loaded ones (wave
    // 85 batch B). Errors below name the expanded path.
    let expanded = expand_tilde_home(path, home_dir().as_deref())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let path = expanded.as_str();
    let file = open_regular_file(std::path::Path::new(path)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            std::io::Error::new(
                e.kind(),
                format!(
                    "secret file `{path}` is not a regular file; a regular file is \
                     required (a FIFO, device, or directory cannot be read as a secret)"
                ),
            )
        } else {
            std::io::Error::new(e.kind(), format!("cannot read secret file `{path}`: {e}"))
        }
    })?;
    // Length from the opened handle: the file judged is
    // the file read, even if the path was swapped since.
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > MAX_SECRET_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("secret file `{path}` is {len} bytes, over the 64 KiB cap"),
        ));
    }
    let mut raw = String::new();
    file.take(MAX_SECRET_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|e| {
            std::io::Error::new(e.kind(), format!("cannot read secret file `{path}`: {e}"))
        })?;
    if raw.len() as u64 > MAX_SECRET_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("secret file `{path}` is over the 64 KiB cap"),
        ));
    }
    Ok(raw)
}

impl std::fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretRef::Env(name) => f.debug_tuple("Env").field(name).finish(),
            SecretRef::File(path) => f.debug_tuple("File").field(path).finish(),
            SecretRef::Literal(_) => f.write_str("Literal(<redacted>)"),
            SecretRef::Empty => f.write_str("Empty"),
        }
    }
}

impl std::fmt::Debug for KeyPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPool")
            .field("keys", &self.keys)
            .field("strategy", &self.strategy)
            .finish()
    }
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::Bearer { key_pool } => f
                .debug_struct("Bearer")
                .field("key_pool", key_pool)
                .finish(),
            Auth::Header {
                name,
                scheme,
                key_pool,
            } => f
                .debug_struct("Header")
                .field("name", name)
                .field("scheme", scheme)
                .field("key_pool", key_pool)
                .finish(),
            Auth::None => f.write_str("None"),
        }
    }
}

/// How requests reach an upstream.
///
/// `Debug` is manual: static header values (a pinned
/// `Authorization` header is a secret) and any userinfo/query
/// credential in `base_url` are redacted; header names and the
/// host still show.
#[derive(Clone, PartialEq, Eq)]
pub struct Transport {
    /// Fully-qualified endpoint, e.g.
    /// `https://api.openrouter.ai/api/v1/chat/completions`.
    pub base_url: String,
    /// Wire format the upstream speaks natively.
    pub format: crate::WireFormat,
    /// Additional static headers (fingerprinting, beta flags, …).
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("Transport")
            .field("base_url", &redact_url_for_log(&self.base_url))
            .field("format", &self.format)
            .field("headers", &header_names)
            .finish()
    }
}

/// Redact a URL for a log line or `Debug` output: userinfo
/// (`https://user:pass@host/v1` → `https://***@host/v1`) plus the
/// whole query string and fragment, either of which can carry a
/// credential (`?api_key=…`, signed-URL tokens). Operator-configured
/// URLs are routinely credentialed; a log or debug dump must never
/// echo the secret back. Anything not recognizably
/// `scheme://userinfo@host...` keeps its non-query part unchanged;
/// a string with an `@` before any `/` after the scheme always has
/// its userinfo replaced, parseable or not (fail closed).
///
/// Lives in core (the lowest crate) so config/providers/server
/// `Debug` impls share one redactor; storage duplicates it because
/// that crate deliberately depends on no workspace crate.
pub fn redact_url_for_log(url: &str) -> String {
    let redacted = match url.find("://") {
        Some(scheme_end) => {
            let rest = &url[scheme_end + 3..];
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = &rest[..authority_end];
            match authority.rfind('@') {
                Some(at) => format!("{}://***@{}", &url[..scheme_end], &rest[at + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    };
    let end = redacted.find(['?', '#']).unwrap_or(redacted.len());
    redacted[..end].to_string()
}

/// The core abstraction. Implementations must be cheap to clone: they are held
/// behind an `Arc` and shared across the request path.
pub trait Provider: Send + Sync {
    /// Stable, unique, kebab-case identifier (`openrouter`).
    fn id(&self) -> &str;

    fn kind(&self) -> ProviderKind;

    /// Human-readable name for the UI.
    fn display_name(&self) -> &str;

    /// Where requests go.
    fn transport(&self) -> &Transport;

    /// How requests are authenticated.
    fn auth(&self) -> &Auth;

    /// Models this provider declares statically.
    fn models(&self) -> &[ModelSpec];

    /// Convenience: find a declared [`Model`] by id.
    fn find_model(&self, id: &str) -> Option<Model> {
        self.models()
            .iter()
            .find(|m| m.id == id)
            .map(|spec| Model::new(self.id(), spec))
    }
}

impl PartialEq for dyn Provider {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}
impl Eq for dyn Provider {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_literal_secrets() {
        let auth = Auth::bearer_single(SecretRef::Literal("sk-live-secret".into()));
        let dbg = format!("{auth:?}");
        assert!(!dbg.contains("sk-live-secret"), "{dbg}");
        let pool = KeyPool::new(
            vec![
                SecretRef::Literal("sk-pool-secret".into()),
                SecretRef::Env("MY_KEY".into()),
            ],
            KeySelectionStrategy::RoundRobin,
        );
        let dbg = format!("{pool:?}");
        assert!(!dbg.contains("sk-pool-secret"), "{dbg}");
        let header_auth = Auth::header_single(
            "x-api-key",
            HeaderScheme::Raw,
            SecretRef::Literal("sk-header-secret".into()),
        );
        assert!(!format!("{header_auth:?}").contains("sk-header-secret"));
        assert!(!format!("{:?}", SecretRef::Literal("sk-x".into())).contains("sk-x"));
    }

    #[test]
    fn debug_redacts_transport_headers_and_userinfo() {
        let transport = Transport {
            base_url: "https://user:hunter2@api.example/v1".into(),
            format: crate::WireFormat::OpenAi,
            headers: vec![
                ("Authorization".into(), "Bearer sk-static".into()),
                ("x-beta".into(), "on".into()),
            ],
        };
        let dbg = format!("{transport:?}");
        assert!(!dbg.contains("hunter2"), "{dbg}");
        assert!(!dbg.contains("sk-static"), "{dbg}");
        assert!(dbg.contains("api.example"), "{dbg}");
    }

    #[cfg(unix)]
    #[test]
    fn read_secret_file_expands_home_tilde_wave85() {
        // Wave 85 batch B: runtime `file:~/...` secrets
        // (dashboard-registered providers, parse_str configs)
        // opened a literal `~` path. The shared reader
        // expands `~`, `~/`, and `~\` against home.
        let home = std::env::var("HOME").expect("HOME set in test environment");
        let name = format!(".vr-secret-wave85-{}", std::process::id());
        let path = std::path::Path::new(&home).join(&name);
        std::fs::write(&path, "sk-home\n").unwrap();
        for raw in [format!("~/{name}"), format!("~\\{name}")] {
            assert_eq!(read_secret_file(&raw).unwrap(), "sk-home\n", "{raw}");
        }
        // Bare `~` is the home directory: refused as
        // not-a-regular-file naming the expanded path, not
        // opened as a literal `~` file.
        let err = read_secret_file("~").expect_err("home dir is not a secret file");
        assert!(err.to_string().contains(&home), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_file_refuses_fifo_fast_wave87() {
        // Wave 87 batch C: metadata-check-then-open hung
        // forever when the path was swapped for a FIFO
        // between check and open. The shared opener is
        // O_NONBLOCK + handle re-check: a FIFO is a fast
        // InvalidData, never a hang (thread + timeout so a
        // regression fails instead of wedging the suite).
        let dir = std::env::temp_dir().join(format!("vr-core-fifo-wave87-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("secret.fifo");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_thread = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(
                open_regular_file(&fifo_thread)
                    .map(|_| ())
                    .map_err(|e| e.kind()),
            );
            let _ = tx.send(
                read_secret_file(&fifo_thread.to_string_lossy())
                    .map(|_| ())
                    .map_err(|e| e.kind()),
            );
        });
        for _ in 0..2 {
            let verdict = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("FIFO open must return fast, not hang");
            assert_eq!(verdict, Err(std::io::ErrorKind::InvalidData));
        }
        // A regular file (and a symlink to one) still opens.
        let real = dir.join("real.key");
        std::fs::write(&real, "sk-x").unwrap();
        assert!(open_regular_file(&real).is_ok());
        let link = dir.join("link.key");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(open_regular_file(&link).is_ok());
        assert!(open_regular_file(&dir).is_err(), "directory refused");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_ref_parse_schemes() {
        assert_eq!(SecretRef::parse("env:"), SecretRef::Empty);
        assert_eq!(SecretRef::parse("file:"), SecretRef::Empty);
        assert_eq!(SecretRef::parse("env:  "), SecretRef::Empty);
        assert_eq!(
            SecretRef::parse("ENV:MY_KEY"),
            SecretRef::Env("MY_KEY".into())
        );
        assert_eq!(
            SecretRef::parse("File:/tmp/k"),
            SecretRef::File("/tmp/k".into())
        );
        assert_eq!(
            SecretRef::parse("env: MY_KEY "),
            SecretRef::Env("MY_KEY".into())
        );
        assert_eq!(
            SecretRef::parse("sk-literal"),
            SecretRef::Literal("sk-literal".into())
        );
        // The shared reference parser: literals (incl. empty) are
        // None, references resolve trimmed/case-insensitive, and an
        // empty remainder is Some(Empty) so validators can reject
        // it instead of treating it as a literal or as keyless.
        assert_eq!(parse_secret_reference("sk-literal"), None);
        assert_eq!(parse_secret_reference(""), None);
        assert_eq!(
            parse_secret_reference(" env:MY_KEY "),
            Some(SecretRef::Env("MY_KEY".into()))
        );
        assert_eq!(
            parse_secret_reference("ENV:MY_KEY"),
            Some(SecretRef::Env("MY_KEY".into()))
        );
        assert_eq!(parse_secret_reference("env:"), Some(SecretRef::Empty));
        assert_eq!(parse_secret_reference(" FILE: "), Some(SecretRef::Empty));
    }

    #[test]
    fn env_name_validity_and_safe_lookup_wave88() {
        for name in ["MY_KEY", "_MY_KEY1", "A", "_"] {
            assert!(valid_env_name(name), "{name}");
        }
        for name in ["", "A=B", "A\0B", "1KEY", "MY-KEY", " MY_KEY ", "MY KEY"] {
            assert!(!valid_env_name(name), "{name:?}");
            assert_eq!(lookup_env_var(name), None, "{name:?}");
        }
    }
}
