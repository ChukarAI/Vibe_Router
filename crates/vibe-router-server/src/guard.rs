//! Security boundary for the admin surface and runtime-authored upstreams.
//!
//! * [`admin_auth`] — authentication + CSRF middleware mounted over every
//!   `/api/*` route. The dashboard sends the session key as `Authorization:
//!   Bearer <key>`; state-mutating requests must also carry a JSON content type
//!   or the `X-Vibe-Admin: 1` header so a cross-site simple request cannot
//!   purge the cache or edit providers.
//! * [`validate_upstream_url`] — SSRF guard for runtime-authored provider and
//!   proxy URLs. Loopback, link-local (cloud metadata), and RFC1918 private
//!   targets are rejected unless `server.allow_local_upstreams = true`.
//! * [`is_forbidden_runtime_secret`] — runtime providers may not smuggle
//!   `env:` / `file:` secret references that would exfiltrate host secrets to
//!   an attacker-controlled base URL. Those references are trusted only in the
//!   on-disk config file loaded at startup.
//! * [`host_guard`] — DNS-rebinding defence for the open (no keys
//!   at all), loopback-bound server: a rebinding site reaches the
//!   admin/inference surface with its own hostname in `Host`, so
//!   in exactly that mode only loopback `Host` values are served.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::state::{bind_is_loopback, AppState};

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
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        });

    // Admin keys (`server.admin_keys`) when configured; otherwise the
    // inference keys, so the single-key dashboard keeps working.
    let authorized = match &*state.admin_auth.lock() {
        Some(admin) => admin.verify(presented),
        None => state.auth.lock().verify(presented),
    };
    if !authorized {
        return Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": {
                        "message": "Missing or invalid API key",
                        "type": "authentication_error",
                        "code": "invalid_api_key",
                    }
                })),
            )
                .into_response(),
        );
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
            .map(|c| c.to_ascii_lowercase().starts_with("application/json"))
            .unwrap_or(false);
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

/// DNS-rebinding guard, mounted over the whole router (dashboard,
/// `/api/*`, and `/v1/*` alike: in open mode all three are
/// unauthenticated, so all three are rebinding targets).
///
/// Enforced only in the one configuration where rebinding bites
/// and a loopback `Host` allowlist cannot break legitimate use:
/// no inference keys *and* no admin keys configured (fully open),
/// bound to a loopback address. With any key configured the key
/// itself is the boundary (a rebinding site does not know it),
/// and a non-loopback bind is a deliberate LAN/VPS deployment
/// whose clients legitimately arrive under other hostnames —
/// both pass through untouched. Auth state is read per request,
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
    let open_mode = !state.auth.lock().enabled() && state.admin_auth.lock().is_none();
    if !open_mode || !bind_is_loopback(&state.bind_addr) {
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
                                the open (no API keys) loopback server under another \
                                hostname (DNS-rebinding guard). Configure server.api_keys \
                                or server.admin_keys to serve other hostnames.",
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
pub fn is_forbidden_runtime_secret(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("env:") || t.starts_with("file:")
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
    let u = url::Url::parse(raw).map_err(|e| format!("invalid URL: {e}"))?;
    match u.scheme() {
        "http" | "https" => {}
        s => {
            return Err(format!(
                "unsupported scheme `{s}`; only http:// and https:// are allowed"
            ))
        }
    }
    if allow_local {
        return Ok(());
    }
    let host = u.host_str().ok_or_else(|| "URL has no host".to_string())?;
    if host_is_blocked(host) {
        return Err(format!(
            "host `{host}` is a loopback, link-local, or private address; \
             set server.allow_local_upstreams = true to permit trusted local upstreams"
        ));
    }
    let port = u.port_or_known_default().unwrap_or(443);
    let lookup = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await;
    match lookup {
        Ok(Ok(addrs)) => {
            if addrs.into_iter().any(|a| {
                let ip = a.ip();
                match ip {
                    IpAddr::V4(v4) => is_blocked_v4(v4),
                    IpAddr::V6(v6) => {
                        let seg = v6.segments();
                        v6.is_loopback()
                            || v6.is_unspecified()
                            || (seg[0] & 0xffc0) == 0xfe80
                            || (seg[0] & 0xfe00) == 0xfc00
                            || v6
                                .to_ipv4_mapped()
                                .or_else(|| v6.to_ipv4())
                                .is_some_and(is_blocked_v4)
                    }
                }
            }) {
                return Err(format!(
                    "host `{host}` resolves to a loopback, link-local, or private address; \
                     set server.allow_local_upstreams = true to permit trusted local upstreams"
                ));
            }
        }
        _ => {
            return Err(format!(
                "host `{host}` could not be resolved; refusing to trust an unverifiable upstream"
            ));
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
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => is_blocked_v4(v4),
            IpAddr::V6(v6) => {
                let seg = v6.segments();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                    || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                    // IPv4-mapped (::ffff:127.0.0.1) and IPv4-compatible
                    // (::127.0.0.1) addresses connect to the embedded IPv4
                    // host on any dual-stack resolver; judge the IPv4
                    // inside. (Checked after the v6 loopback test above so
                    // `::1` is still caught by it, not unwrapped to
                    // 0.0.0.1.)
                    || v6
                        .to_ipv4_mapped()
                        .or_else(|| v6.to_ipv4())
                        .is_some_and(is_blocked_v4)
            }
        };
    }
    false
}

fn is_blocked_v4(v4: std::net::Ipv4Addr) -> bool {
    v4.is_loopback()
        || v4.is_link_local()
        || v4.is_private()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.octets()[0] == 0 // 0.0.0.0/8 "this network": not routable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_is_case_insensitive() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("bearer abc"), Some("abc"));
        assert_eq!(bearer_token("BEARER  abc "), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None);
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
        assert!(validate_upstream_url("https://api.openai.com/v1", false)
            .await
            .is_ok());
        assert!(validate_upstream_url("ftp://example.com/x", false)
            .await
            .is_err());
        assert!(validate_upstream_url("not a url", false).await.is_err());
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
    fn runtime_secret_refs_are_forbidden() {
        assert!(is_forbidden_runtime_secret("env:SECRET"));
        assert!(is_forbidden_runtime_secret("file:/etc/passwd"));
        assert!(!is_forbidden_runtime_secret("sk-literal-key"));
    }
}
