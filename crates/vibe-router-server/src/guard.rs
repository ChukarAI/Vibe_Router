//! Security boundary for the admin surface and runtime-authored upstreams.
//!
//! * [`admin_auth`] — authentication + CSRF middleware mounted over every
//!   `/api/*` route. The dashboard sends the session key as `Authorization:
//!   Bearer <key>`; state-mutating requests must also carry a JSON content type
//!   or the `X-Vibe-Admin: 1` header so a cross-site simple request cannot
//!   purge the cache or edit providers.
//! * [`validate_upstream_url`] — SSRF guard for runtime-authored provider and
//!   proxy URLs. Non-public targets (loopback, link-local/cloud
//!   metadata, RFC1918, CGNAT, benchmarking, documentation,
//!   reserved, multicast, and IPv4-embedding forms like NAT64
//!   whose embedded address is non-public) are rejected unless
//!   `server.allow_local_upstreams = true`. A literal IP in the
//!   URL gets the full table; a DNS answer exempts only the
//!   fake-IP placeholder ranges (198.18.0.0/15 benchmarking and
//!   the documentation ranges), which Clash-style fake-IP
//!   resolvers hand out for public hostnames and intercept —
//!   they are not routable targets, so blocking them breaks
//!   every public upstream behind such a resolver.
//! * [`is_forbidden_runtime_secret`] — runtime providers may not smuggle
//!   `env:` / `file:` secret references that would exfiltrate host secrets to
//!   an attacker-controlled base URL. Those references are trusted only in the
//!   on-disk config file loaded at startup.
//! * [`cors`] — opt-in exact-origin CORS for the `/v1/*`
//!   inference surface only (`server.cors_allowed_origins`).
//!   Default off; never a wildcard, never credentials, never
//!   on the admin surface or dashboard.
//! * [`host_guard`] — DNS-rebinding defence for the
//!   loopback-bound server, per surface: a rebinding site reaches
//!   an *unauthenticated* surface with its own hostname in
//!   `Host`, so on exactly those surfaces only loopback `Host`
//!   values are served. Admin keys do not exempt open inference,
//!   and open inference does not guard keyed `/api/*`.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::routes::{is_health_probe_path, surface_of, Surface, ADMIN_401_HINT};
use crate::state::AppState;

/// Strict Content-Security-Policy for the embedded dashboard. Scripts load only
/// from self (no inline scripts exist); inline `style` attributes are permitted.
pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; \
base-uri 'self'; frame-ancestors 'none'";

/// Extract a bearer token case-insensitively (`Bearer` / `bearer` / `BEARER`).
pub fn bearer_token(auth: &str) -> Option<&str> {
    let mut parts = auth.splitn(2, ' ');
    let scheme = parts.next()?.trim();
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(parts.next()?.trim())
}

/// Whether a Content-Type value's essence is exactly
/// `application/json`, parameters (`; charset=utf-8`)
/// allowed. Wave 75 batch A: this was a prefix match, so
/// `application/jsonx` passed the CSRF guard as JSON.
fn is_json_content_type(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"))
}

/// The duplicate-auth-header verdict (wave 79 batch C):
/// `Authorization` / `x-api-key` appearing more than once
/// is a loud 400 on every surface, like the `x-vibe-*`
/// headers — first-wins silently discarded a stated
/// credential. A single Bearer plus a single `x-api-key`
/// is not a duplicate: Bearer takes precedence (documented
/// in README/SECURITY), unchanged.
pub(crate) fn duplicate_auth_header(headers: &axum::http::HeaderMap) -> Option<&'static str> {
    ["authorization", "x-api-key"]
        .into_iter()
        .find(|name| headers.get_all(*name).iter().count() > 1)
}

/// Whether a present `Authorization` header is malformed
/// (wave 87 batch A): present means it must state a
/// non-empty Bearer <redacted> — `Basic …`, a bare scheme, an
/// empty value, or non-UTF-8 bytes are a loud 400 on
/// every surface, never a silent fallthrough to
/// `x-api-key` (a stated credential the gateway ignored
/// while authenticating on another). Only an absent
/// `Authorization` falls through to `x-api-key`.
pub(crate) fn malformed_authorization(headers: &axum::http::HeaderMap) -> bool {
    match headers.get(header::AUTHORIZATION) {
        None => false,
        Some(value) => value
            .to_str()
            .ok()
            .and_then(bearer_token)
            .is_none_or(|token| token.is_empty()),
    }
}

/// The 400 message for [`malformed_authorization`],
/// shared by every surface envelope.
pub(crate) fn malformed_authorization_message() -> String {
    "`Authorization` header must state a non-empty Bearer <redacted>".to_string()
}

/// The 400 message for [`duplicate_auth_header`], shared by
/// every surface envelope.
pub(crate) fn duplicate_auth_message(name: &str) -> String {
    format!(
        "`{name}` header must appear exactly once; \
         duplicate or multiple values are not merged"
    )
}

/// Authentication + CSRF middleware for `/api/*`.
pub async fn admin_auth(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if let Some(err) = admin_auth_failure(&state, req.method(), req.headers()) {
        return err;
    }
    next.run(req).await
}

/// The admin auth + CSRF verdict as a value: `Some(response)` is
/// the rejection to send, `None` means authorized. Shared by the
/// middleware (known routes) and the unknown-`/api/*` fallback,
/// so an unknown admin path is indistinguishable from a known
/// one to an unauthenticated caller (401, not a revealing 404).
pub(crate) fn admin_auth_failure(
    state: &Arc<AppState>,
    method: &Method,
    headers: &axum::http::HeaderMap,
) -> Option<Response> {
    if let Some(name) = duplicate_auth_header(headers) {
        return Some(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": duplicate_auth_message(name),
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                    }
                })),
            )
                .into_response(),
        );
    }
    if malformed_authorization(headers) {
        return Some(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": malformed_authorization_message(),
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                    }
                })),
            )
                .into_response(),
        );
    }
    // Bearer-first precedence over x-api-key (documented);
    // only an absent Authorization falls through.
    let presented = match headers.get(header::AUTHORIZATION) {
        Some(value) => value.to_str().ok().and_then(bearer_token),
        None => headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim),
    };

    // Admin keys (`server.admin_keys`) when configured; otherwise the
    // inference keys, so the single-key dashboard keeps working.
    // One auth-pair snapshot: a reload cannot pair new inference
    // keys with the previous config's absent admin keys here.
    let authorized = state.verify_admin_auth(presented);
    if !authorized {
        // Counted + throttled-warned like every other surface
        // (never the presented key). The CSRF rejection below
        // is not an auth failure and is not counted.
        state.note_failed_auth("admin");
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "message": ADMIN_401_HINT,
                    "type": "authentication_error",
                    "code": "invalid_api_key",
                }
            })),
        )
            .into_response();
        // RFC 7235 §3.1 challenge on every 401 (wave 102
        // batch C, see error::into_response).
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            axum::http::HeaderValue::from_static("Bearer realm=\"vibe-router\""),
        );
        return Some(resp);
    }

    // CSRF: a state-mutating request must be a deliberate JSON call (or carry
    // the custom admin header). A cross-site form/simple request cannot set
    // either, so it is rejected before any mutation runs.
    if matches!(
        method,
        &Method::POST | &Method::PUT | &Method::PATCH | &Method::DELETE
    ) {
        let json_ct = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_json_content_type);
        let admin_header = headers
            .get("x-vibe-admin")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        if !json_ct && !admin_header {
            return Some(
                (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    Json(json!({
                        "error": {
                            "message": "state-mutating /api requests require Content-Type: application/json or X-Vibe-Admin: 1",
                            "type": "invalid_request_error",
                            "code": "csrf_guard",
                        }
                    })),
                )
                    .into_response(),
            );
        }
    }

    None
}

/// Request headers a browser client may send cross-origin.
/// A fixed list, not an echo of
/// `Access-Control-Request-Headers`: echoing would bless
/// headers this server never reads (including future admin
/// headers) for any allowlisted origin.
const CORS_ALLOW_HEADERS: &str = "authorization, content-type, cache-control, \
    x-api-key, anthropic-version, anthropic-beta, openai-beta, \
    openai-organization, openai-project, x-vibe-session, x-vibe-affinity, x-vibe-rtk, \
    x-vibe-caveman, x-vibe-guardrails, x-vibe-role, x-vibe-retry, \
    x-vibe-data-policy, x-vibe-max-price, x-vibe-response-healing, \
    x-vibe-deadline-ms, x-vibe-tags, x-litellm-tags, traceparent, tracestate";

/// Response headers browser JS may read cross-origin: the
/// request correlation id (both spellings, wave 60 batch
/// B — a browser client must be able to read the id it
/// would quote back for lookup), the trace echo
/// (`x-vibe-trace-id` + outbound `traceparent`, wave 71
/// batch B — a browser tracer must read its hop identity;
/// `tracestate` is never echoed, so it is not exposed),
/// the client-deadline echo (`x-vibe-deadline-ms`, wave
/// 72 batch B — a browser client must read the effective
/// cap it was clamped to), the request-tags echo
/// (`x-vibe-router-tags`, wave 74 batch B: a browser
/// client must read the canonical label set recorded
/// for attribution), the gateway-own rate-limit
/// trio in both surface spellings (wave 73 batch B — a
/// browser client paces itself from `remaining` exactly
/// like an SDK client), the
/// router's own transparency headers (long names, the short
/// `x-vr-` aliases, and the guardrails trio) plus
/// `Retry-After` (wave 37 audit: the aliases and guardrails
/// headers were set but unreadable cross-origin).
const CORS_EXPOSE_HEADERS: &str = "retry-after, x-vibe-request-id, \
    x-request-id, x-vibe-trace-id, traceparent, x-vibe-deadline-ms, \
    x-vibe-router-tags, \
    x-ratelimit-limit-requests, x-ratelimit-remaining-requests, \
    x-ratelimit-reset-requests, anthropic-ratelimit-requests-limit, \
    anthropic-ratelimit-requests-remaining, \
    anthropic-ratelimit-requests-reset, \
    x-vibe-router-provider, \
    x-vibe-router-served-model, x-vibe-router-failovers, \
    x-vibe-router-latency-ms, x-vibe-router-cache, \
    x-vibe-router-cost-micros, x-vibe-router-affinity, \
    x-vibe-router-combo-strategy, x-vr-combo-strategy, \
    x-vibe-count-tokens, x-vibe-dropped-fields, \
    x-vibe-finish-reason-normalized, \
    x-vibe-router-caveman, x-vibe-router-rtk-saved-bytes, \
    x-vibe-guardrails-action, x-vibe-guardrails-matches, \
    x-vibe-guardrails-kinds, x-vibe-response-healed, \
    x-vibe-response-healed-kinds, x-vr-provider, x-vr-served-model, \
    x-vr-failovers, x-vr-latency-ms, x-vr-cache, x-vr-cost-micros, \
    x-vr-affinity, x-vr-caveman, x-vr-rtk-saved-bytes, \
    x-vr-guardrails-action, x-vr-guardrails-matches, \
    x-vr-guardrails-kinds";

/// Opt-in CORS for `/v1/*` (`server.cors_allowed_origins`).
///
/// Fail-closed in every dimension: empty allowlist (default)
/// is a pass-through with no `Access-Control-*` headers at
/// all; only an exact normalized origin match is echoed
/// (never `*`); no `Access-Control-Allow-Credentials`, so
/// cookies stay out; the admin surface and dashboard are
/// never covered, so an allowlisted web app cannot read
/// `/api/*` even with a leaked admin key in hand — it still
/// faces auth + CSRF there. Preflight (`OPTIONS` +
/// `Access-Control-Request-Method`) from an allowlisted
/// origin answers `204` before auth, because browsers send
/// preflights without credentials; the actual request still
/// passes host guard and auth unchanged. A preflight from
/// any other origin falls through to the ordinary routing
/// verdict (405), revealing nothing.
///
/// Private Network Access (wave 37 audit): a public origin
/// calling this loopback/LAN server preflights with
/// `Access-Control-Request-Private-Network: true`, and
/// Chrome blocks the request without an
/// `Access-Control-Allow-Private-Network: true` grant. The
/// grant is issued only on a preflight from an allowlisted
/// origin that actually sent that request header — never to
/// an unlisted origin, never unsolicited.
///
/// `Vary: Origin` rides every response to a request that
/// carried an `Origin` while CORS is enabled — grant or no
/// grant (wave 37 audit) — so a shared cache can never serve
/// one origin's grant (or refusal) to another.
pub async fn cors(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let allowed = state.cors_allowed_origins();
    if allowed.is_empty() || surface_of(req.uri().path()) != Surface::OpenAi {
        return next.run(req).await;
    }
    let origin_present = req.headers().contains_key(header::ORIGIN);
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(vibe_router_config::normalize_cors_origin)
        .filter(|origin| allowed.iter().any(|entry| entry == origin));
    let Some(origin) = origin else {
        let mut resp = next.run(req).await;
        if origin_present {
            vary_origin(&mut resp);
        }
        return resp;
    };
    let is_preflight = req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    if is_preflight {
        let private_network_requested = req
            .headers()
            .get("access-control-request-private-network")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        let mut resp = StatusCode::NO_CONTENT.into_response();
        let headers = resp.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            origin.parse().expect("normalized origin is a header value"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "GET, POST, OPTIONS".parse().expect("static header"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            CORS_ALLOW_HEADERS.parse().expect("static header"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            "600".parse().expect("static header"),
        );
        if private_network_requested {
            headers.insert(
                "access-control-allow-private-network",
                "true".parse().expect("static header"),
            );
        }
        headers.insert(
            header::VARY,
            "Origin, Access-Control-Request-Method, \
             Access-Control-Request-Headers, \
             Access-Control-Request-Private-Network"
                .parse()
                .expect("static header"),
        );
        return resp;
    }
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        origin.parse().expect("normalized origin is a header value"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        CORS_EXPOSE_HEADERS.parse().expect("static header"),
    );
    vary_origin(&mut resp);
    resp
}

/// Append `Origin` to the response `Vary`, preserving any
/// existing entries.
fn vary_origin(resp: &mut Response) {
    let headers = resp.headers_mut();
    match headers.get(header::VARY).and_then(|v| v.to_str().ok()) {
        Some(existing)
            if !existing
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("origin")) =>
        {
            let merged = format!("{existing}, Origin");
            if let Ok(value) = merged.parse() {
                headers.insert(header::VARY, value);
            }
        }
        Some(_) => {}
        None => {
            headers.insert(header::VARY, "Origin".parse().expect("static header"));
        }
    }
}

/// DNS-rebinding guard, mounted over the whole router
/// (dashboard, `/api/*`, and `/v1/*`), enforced per surface.
///
/// Rebinding bites exactly where a surface is unauthenticated
/// *and* a loopback `Host` allowlist cannot break legitimate
/// use — a loopback bind. The verdict is per surface, because
/// the two key sets guard different surfaces:
///
/// * `/v1/*` and the dashboard/assets are guarded whenever
///   inference is open (no `server.api_keys`), *regardless of
///   admin keys*: configuring `server.admin_keys` used to
///   disable the guard entirely, leaving open inference
///   reachable by any rebound hostname.
/// * `/api/*` is guarded only when the admin surface itself is
///   unauthenticated (no admin keys and inference open, so the
///   fallback key set is empty too). Keyed `/api/*` is exempt:
///   the key itself is the boundary (a rebinding site does not
///   know it), so API clients may legitimately arrive under
///   another hostname once a key protects the surface. (The
///   dashboard HTML itself stays guarded while inference is
///   open — it is the open surface's front door.)
/// * The health probes (`/health/live`, `/healthz`,
///   `/health/ready`, `/readyz`) are unauthenticated on
///   every configuration, so they are guarded whenever the
///   bind is loopback, keys or not.
/// * A non-loopback bind is a deliberate LAN/VPS deployment
///   whose clients legitimately arrive under other hostnames —
///   untouched on every surface.
///
/// Surface classification shares `routes::surface_of`, so
/// lookalikes (`//api/...`, `/%61pi/...`) get the verdict of
/// the surface they attempt. Auth state is read per request,
/// so a config reload that removes/adds keys takes effect
/// immediately.
pub async fn host_guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if let Some(err) = host_guard_failure(&state, &req) {
        return err;
    }
    next.run(req).await
}

/// The rebinding verdict as a value, mirroring
/// [`admin_auth_failure`]: `Some(response)` rejects with 403.
fn host_guard_failure(state: &Arc<AppState>, req: &Request) -> Option<Response> {
    // Judge the recorded listeners, not the configured
    // spelling (wave 81 batch B): `myhost` resolving only
    // to loopback is a loopback server however it is
    // spelled, and the rebinding guard must stay on.
    // Before serve records the listeners,
    // `bound_beyond_loopback` falls back to the spelling.
    if state.bound_beyond_loopback() {
        return None;
    }
    let (inference_keyed, admin_keyed) = state.auth_flags();
    if inference_keyed && !is_health_probe_path(req.uri().path()) {
        // Inference keyed: /v1/* and the dashboard are behind
        // the key, and /api/* falls back to it when no admin
        // keys are set. Nothing unauthenticated to rebind to
        // — except the health probes, which answer without a
        // key by design and so keep the loopback Host
        // allowlist even on a keyed server.
        return None;
    }
    if surface_of(req.uri().path()) == Surface::Admin && admin_keyed {
        // Keyed admin surface: the admin key is the boundary.
        return None;
    }
    // Every authority the request carries must be loopback: the
    // `Host` header (HTTP/1.1) and the URI authority
    // (`:authority` / absolute-form). A rebinding browser sends
    // its own hostname in both; checking only one would let a
    // mismatch smuggle the other past. No authority at all fails
    // closed — a browser always sends one.
    let header_host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
    let uri_host = req.uri().authority().map(|a| a.as_str());
    let authorities: Vec<&str> = [header_host, uri_host].into_iter().flatten().collect();
    if !authorities.is_empty() && authorities.iter().all(|h| host_is_loopback(h)) {
        return None;
    }
    Some(
        (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "message": "Host header is not a loopback address; refusing to serve \
                                this unauthenticated surface of the loopback server under \
                                another hostname (DNS-rebinding guard). Configure \
                                server.api_keys to serve other hostnames, or use a \
                                loopback Host.",
                    "type": "invalid_request_error",
                    "code": "host_not_allowed",
                    "param": null,
                }
            })),
        )
            .into_response(),
    )
}

/// True when a `Host`/authority value names this machine:
/// `localhost` (or a `.localhost` subdomain, which resolvers map
/// to loopback), a 127.0.0.0/8 address, or `::1` (including the
/// IPv4-mapped form), each with an optional `:port`. Everything
/// else — other hostnames, LAN/public addresses, userinfo,
/// garbage ports, non-canonical IP spellings a browser would
/// have canonicalized before sending — is not loopback here.
fn host_is_loopback(authority: &str) -> bool {
    let authority = authority.trim();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    // Split host and optional port. Bracketed IPv6 keeps its
    // brackets through the split; a bare `::1` (no port) is the
    // one unbracketed IPv6 form accepted.
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !valid_port_suffix(after) {
            return false;
        }
        inside
    } else if authority.eq_ignore_ascii_case("::1") {
        authority
    } else {
        match authority.split_once(':') {
            Some((h, port)) => {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                h
            }
            None => authority,
        }
    };
    // A trailing dot is insignificant in DNS: `localhost.` and
    // `127.0.0.1.` still name this machine.
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .or_else(|| v6.to_ipv4())
                    .is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

fn valid_port_suffix(after: &str) -> bool {
    match after.strip_prefix(':') {
        Some(port) => !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// True when a runtime secret reference would resolve host environment/files.
/// The shared parser, so the spellings transport resolves
/// (`ENV:KEY`, ` env:KEY `) are forbidden here too — exact-case
/// matching let them smuggle host secrets past this guard.
pub fn is_forbidden_runtime_secret(s: &str) -> bool {
    vibe_router_core::parse_secret_reference(s).is_some()
}

/// Why upstream-URL validation refused (wave 156
/// batch B): a permanent verdict on the URL itself,
/// or a resolution that ran out of budget (gate
/// saturated, wedged resolver, or the caller's shared
/// deadline already spent). The timeout arm used to
/// flatten into the terminal "could not be resolved"
/// 400, telling the operator a transient saturation
/// was a bad host; callers answer it retryable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamUrlError {
    Invalid(String),
    TimedOut(String),
}

impl UpstreamUrlError {
    pub fn into_message(self) -> String {
        match self {
            Self::Invalid(message) | Self::TimedOut(message) => message,
        }
    }
}

/// Validate a runtime-authored upstream/proxy URL against the SSRF policy.
///
/// Async: after the literal check, the hostname is resolved and every
/// resolved address is checked too. The literal check alone cannot see DNS
/// rebinding — a hostname that resolves publicly today may resolve to a
/// private address tomorrow — so creation-time validation resolves it now
/// (the transport re-checks on every request, immediately before connect).
/// An unresolvable host or a slow resolver fails closed.
pub async fn validate_upstream_url(raw: &str, allow_local: bool) -> Result<(), String> {
    validate_upstream_url_by(
        raw,
        allow_local,
        std::time::Instant::now() + std::time::Duration::from_secs(3),
    )
    .await
    .map_err(UpstreamUrlError::into_message)
}

/// [`validate_upstream_url`] spending only the budget
/// remaining to `deadline` (wave 156 batch B): the
/// admin mutations validate DNS between their
/// preservation read and their write under one shared
/// deadline (wave 154), but validation took a fresh
/// 3s of its own, so a read landing past the deadline
/// stacked a second bound behind it holding
/// `admin_mutations` and every mutation queued behind
/// it. The lookup budget is the lesser of the usual
/// 3s and the remaining budget; a literal IP still
/// answers itself with no lookup, whatever remains.
pub async fn validate_upstream_url_by(
    raw: &str,
    allow_local: bool,
    deadline: std::time::Instant,
) -> Result<(), UpstreamUrlError> {
    let invalid = |message: String| UpstreamUrlError::Invalid(message);
    let u = url::Url::parse(raw).map_err(|e| invalid(format!("invalid URL: {e}")))?;
    match u.scheme() {
        "http" | "https" => {}
        s => {
            return Err(invalid(format!(
                "unsupported scheme `{s}`; only http:// and https:// are allowed"
            )))
        }
    }
    if allow_local {
        return Ok(());
    }
    let host = u
        .host_str()
        .ok_or_else(|| invalid("URL has no host".to_string()))?;
    if host_is_blocked(host) {
        return Err(invalid(format!(
            "host `{host}` is a loopback, link-local, or private address; \
             set server.allow_local_upstreams = true to permit trusted local upstreams"
        )));
    }
    let port = u.port_or_known_default().unwrap_or(443);
    // Gated resolution (wave 108 batch B): bare
    // `lookup_host` queued one abandoned blocking
    // getaddrinfo per serial admin mutation against a
    // wedged resolver, starving storage scans of the
    // same pool — the wave-106 herd class. Same 3s
    // budget, capped at the caller's remaining budget
    // (wave 156 batch B), same fail-closed verdicts.
    let budget = std::time::Duration::from_secs(3)
        .min(deadline.saturating_duration_since(std::time::Instant::now()));
    // No budget left and a hostname to resolve: the
    // timeout verdict without starting a lookup at
    // all (a literal still answers itself below).
    if budget.is_zero()
        && host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_err()
    {
        return Err(UpstreamUrlError::TimedOut(format!(
            "host `{host}` could not be resolved within the remaining \
             budget; refusing to trust an unverifiable upstream — retry shortly"
        )));
    }
    let lookup = vibe_router_providers::resolve_host_bounded_detailed(host, port, budget).await;
    match lookup {
        Ok(addrs) => {
            // Resolved answers: fake-IP placeholders allowed,
            // reachable non-public ranges blocked (module docs).
            // The literal check above already applied the full
            // table to an IP written in the URL.
            if addrs.into_iter().any(|a| is_blocked_resolved_ip(a.ip())) {
                return Err(invalid(format!(
                    "host `{host}` resolves to a loopback, link-local, or private address; \
                     set server.allow_local_upstreams = true to permit trusted local upstreams"
                )));
            }
        }
        Err(vibe_router_providers::DnsResolveError::Timeout) => {
            return Err(UpstreamUrlError::TimedOut(format!(
                "host `{host}` could not be resolved within the remaining \
                 budget; refusing to trust an unverifiable upstream — retry shortly"
            )));
        }
        Err(_) => {
            return Err(invalid(format!(
                "host `{host}` could not be resolved; refusing to trust an unverifiable upstream"
            )));
        }
    }
    Ok(())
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
    match h.parse::<IpAddr>() {
        Ok(ip) => is_blocked_ip(ip),
        Err(_) => false,
    }
}

/// Blocked-address policy for a literal IP written in the URL:
/// the full table, no exemptions.
fn is_blocked_ip(ip: IpAddr) -> bool {
    is_blocked(ip, false)
}

/// Blocked-address policy for a DNS answer: identical except
/// the fake-IP placeholder ranges (198.18.0.0/15 and the
/// documentation ranges) are allowed — see module docs.
fn is_blocked_resolved_ip(ip: IpAddr) -> bool {
    is_blocked(ip, true)
}

fn is_blocked(ip: IpAddr, resolved: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4, resolved),
        IpAddr::V6(v6) => is_blocked_v6(v6, resolved),
    }
}

fn is_blocked_v4(v4: std::net::Ipv4Addr, resolved: bool) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_link_local()
        || v4.is_private()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast() // 224.0.0.0/4
        // Fake-IP placeholders: blocked as literals, allowed
        // as DNS answers (module docs).
        || (!resolved && v4.is_documentation()) // TEST-NET-1/2/3
        || o[0] == 0 // 0.0.0.0/8 "this network": not routable
        || (o[0] == 100 && (64..=127).contains(&o[1])) // 100.64.0.0/10 CGNAT shared space
        || (!resolved && o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 benchmarking
        || o[0] >= 240 // 240.0.0.0/4 reserved (incl. limited broadcast)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF special registry
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 192.88.99.0/24 deprecated 6to4 relay
}

fn is_blocked_v6(v6: std::net::Ipv6Addr, resolved: bool) -> bool {
    let seg = v6.segments();
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return true;
    }
    // Forms that embed an IPv4 host a dual-stack resolver /
    // translator actually connects to: judge the IPv4 inside.
    // (After the loopback test, so `::1` is caught by it, not
    // unwrapped to 0.0.0.1.)
    // IPv4-mapped (::ffff:127.0.0.1) and IPv4-compatible
    // (::127.0.0.1).
    if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        return is_blocked_v4(v4, resolved);
    }
    // NAT64 well-known prefix 64:ff9b::/96: embedded IPv4 in
    // the last 32 bits. The local-use prefix 64:ff9b:1::/48
    // falls through to the non-global check below and is
    // blocked whole — its embedding is operator-defined.
    if seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        return is_blocked_v4(embedded_v4(seg[6], seg[7]), resolved);
    }
    // 6to4 2002::/16: embedded IPv4 in segments 1-2.
    if seg[0] == 0x2002 {
        return is_blocked_v4(embedded_v4(seg[1], seg[2]), resolved);
    }
    // Special ranges inside global unicast space.
    // 2001:db8::/32 documentation is a fake-IP placeholder
    // when resolved, so it only blocks as a literal.
    let special_global = (!resolved && seg[0] == 0x2001 && seg[1] == 0x0db8)
        || (seg[0] == 0x2001 && seg[1] == 0) // 2001::/32 Teredo
        || (seg[0] == 0x2001 && seg[1] == 2 && seg[2] == 0) // 2001:2::/48 benchmarking
        || (seg[0] == 0x2001 && (seg[1] & 0xfff0) == 0x0020) // 2001:20::/28 ORCHIDv2
        || (seg[0] == 0x3fff && (seg[1] & 0xf000) == 0); // 3fff::/20 documentation
    if special_global {
        return true;
    }
    // Everything outside global unicast 2000::/3 that was not
    // unwrapped above is not a public upstream: link-local
    // fe80::/10, unique-local fc00::/7, site-local fec0::/10
    // (deprecated), discard 100::/64, SRv6 5f00::/16, the
    // IPv4-translated ::ffff:0:0/96 form, and reserved space.
    (seg[0] & 0xe000) != 0x2000
}

fn embedded_v4(hi: u16, lo: u16) -> std::net::Ipv4Addr {
    std::net::Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::bind_is_loopback;

    #[test]
    fn cors_allow_headers_cover_every_supported_vibe_request_header() {
        // Every `x-vibe-*` request header the /v1 surface reads
        // must survive a CORS preflight, or browser clients
        // silently lose the feature cross-origin (wave 40 audit
        // A2: `x-vibe-data-policy` was read but not allowlisted,
        // so a browser could never tighten data policy). Adding
        // a new supported header means adding it here AND to
        // CORS_ALLOW_HEADERS. `x-vibe-admin` is deliberately
        // absent: CORS covers /v1 only, never the admin surface.
        let supported = [
            "x-vibe-session",
            "x-vibe-affinity",
            "x-vibe-rtk",
            "x-vibe-caveman",
            "x-vibe-guardrails",
            "x-vibe-role",
            "x-vibe-retry",
            "x-vibe-data-policy",
            "x-vibe-max-price",
            // Client deadline (wave 72 batch B): a browser
            // client stating its wait bound must survive
            // preflight, and read the effective echo back.
            "x-vibe-deadline-ms",
            // Request tags (wave 74 batch B): both
            // spellings must survive preflight, and the
            // canonical echo must be readable back.
            "x-vibe-tags",
            "x-litellm-tags",
            // W3C trace context (wave 71 batch B): a
            // browser tracer's propagation headers must
            // survive preflight or tracing silently stops
            // at the browser boundary.
            "traceparent",
            "tracestate",
            // OpenAI organization/project headers are
            // accepted and ignored (wave 79 batch C); both
            // must survive preflight so SDK clients that
            // always send them work cross-origin.
            "openai-organization",
            "openai-project",
        ];
        let allowed: Vec<&str> = CORS_ALLOW_HEADERS.split(',').map(|h| h.trim()).collect();
        for header in supported {
            assert!(
                allowed.contains(&header),
                "{header} is read by the server but missing from CORS_ALLOW_HEADERS"
            );
        }
        let exposed: Vec<&str> = CORS_EXPOSE_HEADERS.split(',').map(|h| h.trim()).collect();
        for header in [
            "x-vibe-trace-id",
            "traceparent",
            "x-vibe-deadline-ms",
            "x-vibe-router-tags",
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
        ] {
            assert!(
                exposed.contains(&header),
                "{header} must be readable cross-origin"
            );
        }
        assert!(
            !exposed.contains(&"tracestate"),
            "tracestate is never echoed, so never exposed"
        );
        assert!(
            !allowed.contains(&"baggage"),
            "baggage is a deliberate non-goal, never blessed"
        );
    }

    #[test]
    fn bearer_is_case_insensitive() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("bearer abc"), Some("abc"));
        assert_eq!(bearer_token("BEARER  abc "), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None);
    }

    #[test]
    fn malformed_authorization_matrix_wave87() {
        // Wave 87 batch A: present-but-malformed is loud;
        // absent falls through; a stated token passes.
        let headers = |value: Option<&str>| {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(value) = value {
                headers.insert(
                    header::AUTHORIZATION,
                    axum::http::HeaderValue::from_str(value).unwrap(),
                );
            }
            headers
        };
        assert!(!malformed_authorization(&headers(None)));
        assert!(!malformed_authorization(&headers(Some("Bearer abc"))));
        assert!(!malformed_authorization(&headers(Some("bearer abc"))));
        for bad in ["Basic abc", "Bearer", "Bearer ", "", "Token abc"] {
            assert!(malformed_authorization(&headers(Some(bad))), "{bad:?}");
        }
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        assert!(malformed_authorization(&headers), "non-UTF-8 is malformed");
    }

    #[tokio::test]
    async fn ssrf_blocks_local_and_private_targets() {
        for bad in [
            "http://127.0.0.1:11434/v1",
            "http://localhost/v1",
            // A trailing dot is insignificant in DNS: still localhost.
            "http://localhost./v1",
            "http://LOCALHOST./v1",
            "http://foo.localhost./v1",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.5/v1",
            "http://192.168.1.10/v1",
            "http://172.16.0.1/v1",
            "http://[::1]/v1",
            "http://[fe80::1]/v1",
            // IPv4-mapped / IPv4-compatible IPv6: the embedded IPv4 host
            // is what a dual-stack resolver connects to.
            "http://[::ffff:127.0.0.1]/v1",
            "http://[::ffff:7f00:1]/v1",
            "http://[0:0:0:0:0:ffff:10.0.0.5]/v1",
            "http://[::127.0.0.1]/v1",
            "http://[::ffff:0a00:0001]/v1",
            // Integer / hex / octal / short IPv4 forms: the `url` crate
            // normalizes these to dotted-quad before the check runs.
            "http://2130706433/v1",
            "http://0x7f000001/v1",
            "http://0177.0.0.1/v1",
            "http://127.1/v1",
            "http://3232235521/v1",
        ] {
            assert!(
                validate_upstream_url(bad, false).await.is_err(),
                "{bad} must be blocked"
            );
            assert!(
                validate_upstream_url(bad, true).await.is_ok(),
                "{bad} allowed with flag"
            );
        }
    }

    #[tokio::test]
    async fn ssrf_allows_public_targets_and_rejects_bad_schemes() {
        // Public IP literal, not a real hostname: the test must
        // not depend on external DNS. (A fake-IP resolver
        // answering a public name from 198.18.0.0/15 is allowed
        // by the resolved predicate; a literal 198.18.x URL is
        // still blocked — see the table test below.)
        assert!(validate_upstream_url("https://93.184.216.34/v1", false)
            .await
            .is_ok());
        assert!(validate_upstream_url("ftp://example.com/x", false)
            .await
            .is_err());
        assert!(validate_upstream_url("not a url", false).await.is_err());
    }

    /// Wave 156 batch B: DNS validation spends only
    /// the caller's remaining budget, and running out
    /// of it is the typed timeout verdict (retryable
    /// at the admin surface), never the terminal
    /// could-not-resolve verdict. A past deadline
    /// starts no lookup for a hostname; a public
    /// literal still answers itself, and a blocked
    /// literal stays the permanent verdict.
    #[tokio::test]
    async fn ssrf_dns_deadline_verdict_wave156() {
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        assert!(matches!(
            validate_upstream_url_by("https://example.com/v1", false, past).await,
            Err(UpstreamUrlError::TimedOut(_))
        ));
        assert!(
            validate_upstream_url_by("https://93.184.216.34/v1", false, past)
                .await
                .is_ok()
        );
        assert!(matches!(
            validate_upstream_url_by("https://127.0.0.1/v1", false, past).await,
            Err(UpstreamUrlError::Invalid(_))
        ));
    }

    #[test]
    fn host_loopback_allowlist() {
        for good in [
            "localhost",
            "localhost:20140",
            "LOCALHOST.",
            "app.localhost:20140",
            "127.0.0.1",
            "127.0.0.1:20140",
            "127.1.2.3:8080",
            "127.0.0.1.",
            "[::1]",
            "[::1]:20140",
            "::1",
            "[::ffff:127.0.0.1]:20140",
            "[0:0:0:0:0:0:0:1]",
        ] {
            assert!(host_is_loopback(good), "{good} is loopback");
        }
        for bad in [
            "evil.example",
            "evil.example:20140",
            "localhost.evil.example",
            "notlocalhost",
            "192.168.1.10:20140",
            "10.0.0.5",
            "0.0.0.0:20140",
            "[::]:20140",
            "[fe80::1]",
            "[::ffff:192.168.1.1]",
            "user@127.0.0.1",
            "127.0.0.1:evil",
            "127.0.0.1:",
            "[::1]evil",
            "[::1]:",
            "",
            "127.1",
            "2130706433",
        ] {
            assert!(!host_is_loopback(bad), "{bad} is not loopback");
        }
    }

    #[test]
    fn bind_loopback_mirrors_host_spellings() {
        // Wave 63 audit: the bind side missed spellings the
        // request side already treats as loopback, turning
        // the DNS-rebinding host guard fully off on a
        // loopback-only bind.
        for good in [
            "localhost:20128",
            "localhost.:20128",
            "LOCALHOST.:20128",
            "app.localhost:20128",
            "127.0.0.1:20128",
            "127.0.0.1.:20128",
            "::1:20128",
            "[::1]:20128",
            "::ffff:127.0.0.1:20128",
            "[::ffff:127.0.0.1]:20128",
        ] {
            assert!(bind_is_loopback(good), "{good} is loopback");
        }
        for bad in [
            "0.0.0.0:20128",
            "[::]:20128",
            "192.168.1.10:20128",
            "::ffff:192.168.1.1:20128",
            "[::ffff:192.168.1.1]:20128",
            "localhost.evil.example:20128",
            "evil.example:20128",
        ] {
            assert!(!bind_is_loopback(bad), "{bad} is not loopback");
        }
    }

    #[tokio::test]
    async fn host_guard_judges_recorded_listeners_not_bind_spelling() {
        // Wave 81 batch B: `myhost` resolving only to
        // loopback served open with the guard off because
        // the configured spelling is not loopback. The
        // recorded listeners decide; before serve records
        // them the spelling is the fallback.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nhost = \"myhost\"\nport = 20128\n\
             allow_open_non_loopback = true\nauto_discover_proxies = false\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let req = |host: &str| {
            axum::http::Request::builder()
                .uri("/v1/models")
                .header(header::HOST, host)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        // No recorded listeners yet: spelling fallback
        // (myhost is not a loopback spelling) leaves the
        // guard off, exactly as before serve.
        assert!(host_guard_failure(&state, &req("evil.example")).is_none());
        // Recorded loopback only: guard on despite spelling.
        state.record_bound_addrs(&["127.0.0.1:20128".parse().unwrap()]);
        let failure = host_guard_failure(&state, &req("evil.example"))
            .expect("rebinding host refused on loopback listeners");
        assert_eq!(failure.status(), StatusCode::FORBIDDEN);
        assert!(host_guard_failure(&state, &req("localhost:20128")).is_none());
        // Recorded LAN listener: deliberate exposure, guard off.
        state.record_bound_addrs(&["192.168.1.10:20128".parse().unwrap()]);
        assert!(host_guard_failure(&state, &req("evil.example")).is_none());
        // Mixed listeners: any beyond loopback is exposure.
        state.record_bound_addrs(&[
            "127.0.0.1:20128".parse().unwrap(),
            "[::1]:20128".parse().unwrap(),
        ]);
        assert!(host_guard_failure(&state, &req("evil.example")).is_some());
    }

    #[test]
    fn ssrf_blocked_ranges_table() {
        // Second-pass audit: ranges beyond loopback/private/link-local
        // that must never be runtime-authored upstream targets, and
        // the public neighbours that must stay allowed.
        for bad in [
            // CGNAT shared address space 100.64.0.0/10.
            "100.64.0.1",
            "100.100.0.1",
            "100.127.255.255",
            // Benchmarking 198.18.0.0/15.
            "198.18.0.1",
            "198.19.255.255",
            // Documentation TEST-NET-1/2/3.
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            // Reserved 240.0.0.0/4 and multicast 224.0.0.0/4.
            "240.0.0.1",
            "250.1.2.3",
            "224.0.0.1",
            "239.255.255.255",
            // IETF special / deprecated blocks.
            "192.0.0.1",
            "192.88.99.1",
            // NAT64 well-known prefix embedding a blocked IPv4.
            "64:ff9b::127.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b::6440:1", // 100.64.0.1
            // NAT64 local-use prefix: never a public upstream.
            "64:ff9b:1::1",
            // Site-local fec0::/10 (deprecated), ULA, link-local.
            "fec0::1",
            "feff::1",
            "fd00::1",
            "fe80::1",
            // IPv6 multicast / documentation / Teredo / benchmarking /
            // ORCHID / discard / reserved (non-global-unicast).
            "ff02::1",
            "2001:db8::1",
            "2001::1",
            "2001:2::1",
            "2001:20::1",
            "100::1",
            "5f00::1",
            "3fff::1",
            // Mapped / compatible / 6to4 forms embedding blocked IPv4.
            "::ffff:100.64.0.1",
            "::ffff:198.18.0.1",
            "::100.64.0.1",
            "2002:7f00:1::1", // 6to4 embedding 127.0.0.1
            "2002:a00:1::1",  // 6to4 embedding 10.0.0.1
            // IPv4-translated form.
            "::ffff:0:7f00:1",
        ] {
            assert!(host_is_blocked(bad), "{bad} must be blocked");
        }
        for good in [
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255", // just below CGNAT
            "100.128.0.1",    // just above CGNAT
            "198.17.0.1",
            "198.20.0.1",
            "223.255.255.255", // just below multicast
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            // NAT64 / mapped / 6to4 embedding a public IPv4: the
            // embedded host is what gets connected to, and it is public.
            "64:ff9b::8.8.8.8",
            "::ffff:8.8.8.8",
            "2002:808:808::1",
        ] {
            assert!(!host_is_blocked(good), "{good} must stay allowed");
        }
    }

    #[test]
    fn ssrf_resolved_fake_ip_placeholders_allowed() {
        let resolved = |s: &str| is_blocked_resolved_ip(s.parse::<IpAddr>().unwrap());
        // Fake-IP DNS placeholders: allowed as DNS answers…
        for good in [
            "198.18.0.1",
            "198.18.12.34",
            "198.19.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            "::ffff:198.18.0.1",
            "64:ff9b::198.18.0.1", // NAT64 embedding a placeholder
            "8.8.8.8",
        ] {
            assert!(!resolved(good), "resolved {good} must be allowed");
        }
        // …but blocked written literally in the URL.
        for bad in [
            "198.18.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            "::ffff:198.18.0.1",
        ] {
            assert!(host_is_blocked(bad), "literal {bad} must be blocked");
        }
        // Reachable non-public ranges stay blocked resolved.
        for bad in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "fec0::1",
            "ff02::1",
            "2001::1", // Teredo, blocked whole
            "::ffff:169.254.169.254",
            "64:ff9b::169.254.169.254", // NAT64 embedding metadata
            "64:ff9b:1::1",
            "2002:a9fe:a9fe::1", // 6to4 embedding metadata
        ] {
            assert!(resolved(bad), "resolved {bad} must be blocked");
        }
    }

    #[test]
    fn runtime_secret_refs_are_forbidden() {
        assert!(is_forbidden_runtime_secret("env:SECRET"));
        assert!(is_forbidden_runtime_secret("file:/etc/passwd"));
        // Every spelling the shared parser resolves is forbidden.
        assert!(is_forbidden_runtime_secret("ENV:SECRET"));
        assert!(is_forbidden_runtime_secret(" File:/etc/passwd "));
        assert!(!is_forbidden_runtime_secret("sk-literal-key"));
    }
}
