//! HTTP routes: the OpenAI-compatible `/v1/*` surface, the `/api/*` admin
//! surface the dashboard consumes, and the embedded UI.
//!
//! Handlers stay thin: parse, call into the wired stack, shape the response.
//! Every policy decision — failover, cooldowns, rate limits — happens in the
//! layers below; nothing here re-implements any of it.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{FromRequest, FromRequestParts, OriginalUri, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{middleware, Json, Router};
use serde_json::{json, Value};
use vibe_router_core::{
    capped_echo, Candidate, ModelInfo, ModelRegistry, PriceMicros, RouterError, UpstreamResponse,
};

use crate::assignment::get_assignment;
use crate::guard::{
    self, admin_auth_failure, bearer_token, duplicate_auth_header, duplicate_auth_message,
    is_forbidden_runtime_secret, validate_upstream_url, CSP,
};
use crate::sse;
use crate::sse::inject_usage_cost;
use crate::state::{
    declared_body_weight_units, purge_around_publish, AppState, InferenceIdentity, PerKeyGate,
    RequestPermit, MAX_REQUEST_BODY_BYTES,
};

/// Extract the bearer token from an Authorization header value (case-insensitive).
fn bearer(auth: &str) -> Option<&str> {
    bearer_token(auth)
}

/// Capture the cache purge generation BEFORE the router
/// snapshot (wave 38 audit). The old order — snapshot, then
/// generation, with transforms/affinity work in between — let
/// a reload+purge landing in that window pair the OLD router
/// with the NEW generation: the request routed under the old
/// identity and its answer was put into the post-purge cache.
/// Capturing first makes any purge after the snapshot
/// invalidate the put (a purge between the two captures only
/// costs a discarded put, never a polluted entry). Factored
/// over closures so the ordering itself is unit-testable.
fn snapshot_router_with_cache_generation<R>(
    generation: impl FnOnce() -> u64,
    router: impl FnOnce() -> R,
) -> (u64, R) {
    let generation = generation();
    (generation, router())
}

/// OpenAI-shaped error body.
fn openai_error(status: StatusCode, message: &str) -> Response {
    openai_error_code(status, message, "invalid_request")
}

fn openai_error_code(status: StatusCode, message: &str, code: &str) -> Response {
    // Same envelope as the RouterError path (`error.rs`), `param`
    // included: clients keying on the full OpenAI shape must not
    // see it appear and disappear by which layer failed. The
    // `type` follows the status — a 500 is a `server_error`, not
    // an `invalid_request_error` the client could fix.
    let err_type = if status.is_server_error() {
        "server_error"
    } else {
        "invalid_request_error"
    };
    (
        status,
        Json(json!({"error": {"message": message, "type": err_type, "code": code, "param": null}})),
    )
        .into_response()
}

/// Admin (`/api/*`) error envelope: same `error.message` / `type` /
/// `code` shape everywhere on the admin surface, so dashboard and CLI
/// clients parse one shape.
fn admin_error(status: StatusCode, message: &str, err_type: &str, code: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": err_type, "code": code}})),
    )
        .into_response()
}

/// Wave 76 batch B: a GET endpoint that takes no query
/// parameters must not silently swallow them —
/// `/api/costs?limit=5` answered 200 as if the limit had
/// been honoured, and `/api/status?bogus=1` as if `bogus`
/// meant something. The first stated parameter is a loud
/// 400 naming it, in the surface envelope, exactly like
/// the usage endpoints' unknown-parameter rule. Callers
/// check after auth, so an unauthenticated caller still
/// gets 401 first. Deliberately tolerant surfaces (health
/// probes, the dashboard document, static assets) do not
/// call this: orchestrator and cache-busting queries
/// there change no meaning. An empty query (`?`) states
/// no parameter and passes.
fn unknown_query_message(uri: &Uri) -> Option<String> {
    let query = uri.query()?;
    let segment = query.split('&').find(|segment| !segment.is_empty())?;
    let raw_key = segment.split('=').next().unwrap_or_default();
    let decoded = percent_decode_segment(raw_key);
    let name = String::from_utf8_lossy(&decoded).into_owned();
    // The name echoes back to its sender only; cap it so a
    // giant key cannot mint a giant error body.
    Some(format!(
        "unknown query parameter: `{}` (this endpoint takes no query parameters)",
        capped_echo(&name)
    ))
}

pub(crate) fn reject_unknown_query(uri: &Uri, admin_surface: bool) -> Option<Response> {
    let message = unknown_query_message(uri)?;
    Some(if admin_surface {
        admin_error(
            StatusCode::BAD_REQUEST,
            &message,
            "invalid_request_error",
            "invalid_request",
        )
    } else {
        openai_error(StatusCode::BAD_REQUEST, &message)
    })
}

/// The Anthropic-envelope spelling of
/// [`reject_unknown_query`] for `/v1/messages` and
/// `/v1/messages/count_tokens` (wave 77 batch B: the POST
/// inference surfaces take no query parameters either,
/// and a garbage one routed as if it meant something).
fn reject_unknown_query_anthropic(uri: &Uri) -> Option<Response> {
    let message = unknown_query_message(uri)?;
    Some(anthropic_error(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        &message,
    ))
}

/// Anthropic-shaped error body: Claude Code parses `error.type` /
/// `error.message`, not the OpenAI envelope.
fn anthropic_error(status: StatusCode, err_type: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"type": "error", "error": {"type": err_type, "message": message}})),
    )
        .into_response()
}

/// Anthropic error `type` for a router error, coherent with its
/// status: the same RouterError the OpenAI surface maps to
/// 429/401/403/404 must not arrive here as a generic `api_error`
/// (clients branch on the type), and a known reopen must carry
/// `Retry-After` on both surfaces.
fn anthropic_error_type(status: u16) -> &'static str {
    match status {
        // 408/415 are local body rejections (slow trickle, wrong
        // content type): client-fixable, like a 400.
        400 | 408 | 415 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        // Anthropic's own overload signal; an upstream 529 passes
        // through with its status, so name it what Anthropic clients
        // branch on instead of a generic api_error.
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Anthropic error `type` for a router error, shared by the
/// uncommitted error response and the early-committed
/// in-stream error event (wave 76 audit: the committed
/// frame flattened every failure to `api_error`, hiding
/// rate-limit/auth retryability the status already knew).
fn anthropic_error_type_for(err: &RouterError) -> &'static str {
    // Local saturation is Anthropic's `overloaded_error` (the
    // type clients branch on for backoff), at our 503 — not the
    // generic `api_error` other 503s carry.
    if matches!(
        err,
        RouterError::Overloaded { .. } | RouterError::ClientConcurrencyLimit { .. }
    ) {
        "overloaded_error"
    } else {
        anthropic_error_type(err.status())
    }
}

fn anthropic_error_for(err: &RouterError) -> Response {
    let err_type = anthropic_error_type_for(err);
    let mut resp = anthropic_error(
        StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        err_type,
        &err.message(),
    );
    if let Some(secs) = err.retry_after_secs() {
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    resp
}

/// Why a strict-JSON body was rejected, before envelope shaping.
enum StrictJsonError {
    MissingContentType,
    TooLarge,
    /// Body collection outlived `server.body_read_timeout_ms`
    /// (slow-loris trickle / unfinished Content-Length).
    Timeout(std::time::Duration),
    Parse(serde_json::Error),
    /// A duplicate object key at some nesting level: serde
    /// keeps the last value silently, so
    /// `{"provider":{"only":["a"]},"provider":{}}` erased the
    /// restriction it stated (wave 77 batch C).
    DuplicateKey(String),
    /// Duplicate `Content-Type` header lines: first-wins
    /// silently served the first stated type while a
    /// second line stated another (wave 78 batch B; the
    /// wave-77 duplicate-header discipline is loud even
    /// when the duplicates agree).
    DuplicateContentType,
}

impl StrictJsonError {
    /// Status, message, and machine code for the rejection.
    /// `data_is_422` preserves the admin surface's split: syntax
    /// errors are 400 everywhere, but a well-formed body that
    /// does not fit the target type is 422 there (the status
    /// axum's rejection carried) while the inference surfaces
    /// parse into `Value`, where that case cannot arise.
    fn into_parts(self, data_is_422: bool) -> (StatusCode, String, &'static str) {
        match self {
            StrictJsonError::MissingContentType => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "requests must carry Content-Type: application/json".to_string(),
                "invalid_request",
            ),
            StrictJsonError::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds the 32 MiB limit".to_string(),
                "invalid_request",
            ),
            StrictJsonError::Timeout(deadline) => (
                StatusCode::REQUEST_TIMEOUT,
                format!(
                    "request body was not fully received within {} ms",
                    deadline.as_millis()
                ),
                "request_timeout",
            ),
            StrictJsonError::Parse(e) if data_is_422 && e.is_data() => (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "invalid JSON body: Failed to deserialize the JSON body \
                     into the target type: {e}"
                ),
                "invalid_request",
            ),
            StrictJsonError::Parse(e) => (
                StatusCode::BAD_REQUEST,
                format!("invalid JSON body: Failed to parse the request body as JSON: {e}"),
                "invalid_request",
            ),
            StrictJsonError::DuplicateContentType => (
                StatusCode::BAD_REQUEST,
                "`Content-Type` header must appear exactly once; \
                 duplicate or multiple values are not merged"
                    .to_string(),
                "invalid_request",
            ),
            StrictJsonError::DuplicateKey(key) => (
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid JSON body: duplicate key {} (send each key once)",
                    serde_json::to_string(&key).unwrap_or_else(|_| "\"\"".to_string())
                ),
                "invalid_request",
            ),
        }
    }
}

/// `application/json` or `application/*+json`, parameters allowed —
/// the same rule axum's `Json` extractor applies.
fn has_json_content_type(headers: &axum::http::HeaderMap) -> bool {
    // A duplicate is never a JSON content type the caller
    // may first-win (`strict_json` answers the loud 400).
    if headers.get_all(header::CONTENT_TYPE).iter().count() > 1 {
        return false;
    }
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let mut parts = raw.split(';');
    let essence = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let essence_ok = essence == "application/json"
        || essence
            .strip_prefix("application/")
            .and_then(|sub| sub.strip_suffix("+json"))
            .is_some_and(|sub| {
                !sub.is_empty()
                    && sub
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "!#$&^_.+-".contains(c))
            });
    // Parameters must be `name=value`; a malformed parameter list is
    // not a JSON content type (axum's mime parse rejects it too).
    essence_ok
        && parts.all(|param| {
            let param = param.trim();
            param
                .split_once('=')
                .is_some_and(|(name, value)| !name.trim().is_empty() && !value.trim().is_empty())
        })
}

/// Read and parse a JSON body strictly. Axum's `Json` extractor
/// deserializes from a stream and never checks for end-of-input, so
/// `{"model": ...} garbage` — or a whole second JSON value — used
/// to be silently accepted and routed. `serde_json::from_slice`
/// rejects trailing non-whitespace. The body still flows through
/// the `Bytes` extractor, so the 32 MiB `DefaultBodyLimit` applies
/// exactly as before.
///
/// Collection — and only collection — runs under the
/// `server.body_read_timeout_ms` deadline: a client trickling a
/// body, or declaring a `Content-Length` it never finishes,
/// answers 408 instead of holding the connection and handler
/// task indefinitely. The deadline ends when the body is fully
/// read; it never touches response streaming, so a long SSE
/// answer is unaffected (a whole-request timeout layer would
/// kill exactly those).
async fn strict_json<T>(req: Request, state: &Arc<AppState>) -> Result<T, StrictJsonError>
where
    T: serde::de::DeserializeOwned,
{
    if req.headers().get_all(header::CONTENT_TYPE).iter().count() > 1 {
        return Err(StrictJsonError::DuplicateContentType);
    }
    if !has_json_content_type(req.headers()) {
        return Err(StrictJsonError::MissingContentType);
    }
    let deadline = state.body_read_timeout();
    let bytes = tokio::time::timeout(deadline, axum::body::Bytes::from_request(req, state))
        .await
        .map_err(|_| StrictJsonError::Timeout(deadline))?
        .map_err(|_| StrictJsonError::TooLarge)?;
    // Parse first: syntax errors and trailing garbage keep
    // serde's exact verdict. Only a body serde accepted is
    // scanned for duplicate keys, so the scanner may assume
    // well-formed JSON and every other Value semantic is
    // unchanged.
    let value: T = serde_json::from_slice(&bytes).map_err(StrictJsonError::Parse)?;
    if let Some(key) = duplicate_json_key(&bytes) {
        return Err(StrictJsonError::DuplicateKey(key));
    }
    Ok(value)
}

/// The first duplicate object key in a well-formed JSON
/// document, at any nesting level, or `None`. Keys compare
/// after string decoding, so `"provider"` and
/// `"provid\u0065r"` collide as they should. The scan is a
/// plain recursive descent over bytes serde already
/// accepted (its recursion limit bounds the depth); any
/// unexpected byte simply ends the scan with `None` rather
/// than inventing a verdict serde did not give.
fn duplicate_json_key(bytes: &[u8]) -> Option<String> {
    struct Scanner<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl Scanner<'_> {
        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }
        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.pos += 1;
            }
        }
        /// Decode one JSON string (cursor on the opening
        /// quote), returning its value.
        fn string(&mut self) -> Option<String> {
            if self.peek() != Some(b'"') {
                return None;
            }
            self.pos += 1;
            let mut out = String::new();
            loop {
                let byte = self.peek()?;
                self.pos += 1;
                match byte {
                    b'"' => return Some(out),
                    b'\\' => {
                        let esc = self.peek()?;
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{0008}'),
                            b'f' => out.push('\u{000c}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let first = self.hex4()?;
                                if (0xd800..0xdc00).contains(&first) {
                                    // High surrogate: a low
                                    // surrogate escape follows in
                                    // well-formed input.
                                    if self.peek() == Some(b'\\') {
                                        self.pos += 1;
                                        if self.peek() == Some(b'u') {
                                            self.pos += 1;
                                            let second = self.hex4()?;
                                            let combined = 0x10000
                                                + ((first - 0xd800) << 10)
                                                + second.wrapping_sub(0xdc00);
                                            out.push(char::from_u32(combined)?);
                                            continue;
                                        }
                                        return None;
                                    }
                                    return None;
                                }
                                out.push(char::from_u32(first)?);
                            }
                            _ => return None,
                        }
                    }
                    _ if byte.is_ascii() => out.push(byte as char),
                    _ => {
                        // Copy the whole UTF-8 scalar: the
                        // input parsed as JSON, so it is valid
                        // UTF-8. Bounded by the scalar length
                        // from the leading byte — validating the
                        // whole remaining body per char would be
                        // quadratic on a long prompt string.
                        let start = self.pos - 1;
                        let len = if byte >= 0xf0 {
                            4
                        } else if byte >= 0xe0 {
                            3
                        } else {
                            2
                        };
                        let slice = self.bytes.get(start..start + len)?;
                        let ch = std::str::from_utf8(slice).ok()?.chars().next()?;
                        out.push(ch);
                        self.pos = start + ch.len_utf8();
                    }
                }
            }
        }
        /// Skip one JSON string without decoding it (values
        /// need no allocation; only keys compare).
        fn skip_string(&mut self) -> Option<()> {
            if self.peek() != Some(b'"') {
                return None;
            }
            self.pos += 1;
            loop {
                match self.peek()? {
                    b'"' => {
                        self.pos += 1;
                        return Some(());
                    }
                    b'\\' => self.pos += 2,
                    _ => self.pos += 1,
                }
            }
        }
        fn hex4(&mut self) -> Option<u32> {
            let mut value = 0u32;
            for _ in 0..4 {
                let byte = self.peek()?;
                self.pos += 1;
                value = value * 16 + (byte as char).to_digit(16)?;
            }
            Some(value)
        }
        /// Scan one value; `Some(key)` on the first duplicate.
        fn value(&mut self) -> Option<String> {
            self.skip_ws();
            match self.peek()? {
                b'{' => {
                    self.pos += 1;
                    let mut seen = std::collections::HashSet::new();
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        return None;
                    }
                    loop {
                        self.skip_ws();
                        let key = self.string()?;
                        if !seen.insert(key.clone()) {
                            return Some(key);
                        }
                        self.skip_ws();
                        if self.peek() == Some(b':') {
                            self.pos += 1;
                        }
                        if let Some(dup) = self.value() {
                            return Some(dup);
                        }
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => self.pos += 1,
                            Some(b'}') => {
                                self.pos += 1;
                                return None;
                            }
                            _ => return None,
                        }
                    }
                }
                b'[' => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return None;
                    }
                    loop {
                        if let Some(dup) = self.value() {
                            return Some(dup);
                        }
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => self.pos += 1,
                            Some(b']') => {
                                self.pos += 1;
                                return None;
                            }
                            _ => return None,
                        }
                    }
                }
                b'"' => {
                    self.skip_string()?;
                    None
                }
                _ => {
                    // Number / true / false / null: run to the
                    // next structural delimiter.
                    while matches!(self.peek(), Some(b) if !matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'))
                    {
                        self.pos += 1;
                    }
                    None
                }
            }
        }
    }
    Scanner { bytes, pos: 0 }.value()
}

/// Map a strict-JSON rejection onto the client's envelope: a body
/// that is not JSON, has the wrong content type, exceeds the
/// 32 MiB limit, or arrives too slowly gets a proper status
/// (400/415/413/408) in the envelope the client parses, instead
/// of axum's default plain-text 400.
fn json_rejection_response(rej: StrictJsonError, anthropic: bool) -> Response {
    let (status, message, code) = rej.into_parts(false);
    if anthropic {
        anthropic_error(status, anthropic_error_type(status.as_u16()), &message)
    } else {
        openai_error_code(status, &message, code)
    }
}

/// JSON body extractor for `/v1/chat/completions` (OpenAI envelope on
/// parse failure).
pub struct OpenAiJson(pub Value);

#[async_trait]
impl FromRequest<Arc<AppState>> for OpenAiJson {
    type Rejection = Response;

    async fn from_request(req: Request, state: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        strict_json(req, state)
            .await
            .map(OpenAiJson)
            .map_err(|rej| json_rejection_response(rej, false))
    }
}

/// JSON body extractor for `/v1/messages` (Anthropic envelope on parse
/// failure).
pub struct AnthropicJson(pub Value);

#[async_trait]
impl FromRequest<Arc<AppState>> for AnthropicJson {
    type Rejection = Response;

    async fn from_request(req: Request, state: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        strict_json(req, state)
            .await
            .map(AnthropicJson)
            .map_err(|rej| json_rejection_response(rej, true))
    }
}

/// JSON body extractor for `/api/*` admin handlers: rejections return
/// the admin JSON envelope, not axum's plain-text default.
pub struct AdminJson<T>(pub T);

#[async_trait]
impl<T> FromRequest<Arc<AppState>> for AdminJson<T>
where
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        match strict_json(req, state).await {
            Ok(v) => Ok(AdminJson(v)),
            Err(rej) => {
                let (status, message, code) = rej.into_parts(true);
                Err(admin_error(status, &message, "invalid_request_error", code))
            }
        }
    }
}

/// Path-parameter extractor whose rejection stays inside the
/// surface envelope. Axum's `Path<String>` answers invalid UTF-8
/// in a percent-encoded parameter with a plain-text 400 that no
/// API client can parse; this maps it to the envelope of the
/// surface the path belongs to (`/v1/*` OpenAI, else admin).
pub struct EnvelopePath(pub String);

#[async_trait]
impl<S> FromRequestParts<S> for EnvelopePath
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<String>::from_request_parts(parts, state).await {
            Ok(Path(value)) => Ok(EnvelopePath(value)),
            Err(_) => {
                let message = "invalid path parameter (not valid UTF-8)";
                if surface_of(parts.uri.path()) == Surface::OpenAi {
                    Err(openai_error(StatusCode::BAD_REQUEST, message))
                } else {
                    Err(admin_error(
                        StatusCode::BAD_REQUEST,
                        message,
                        "invalid_request_error",
                        "invalid_request",
                    ))
                }
            }
        }
    }
}

/// Query-string extractor whose rejection stays inside the
/// surface envelope, like [`EnvelopePath`]. Axum's `Query`
/// answers a deserialization failure with plain text no API
/// client can parse; this maps it to the envelope of the
/// surface the path belongs to (`/v1/*` OpenAI, else admin).
/// The message is deliberately generic: the raw query string
/// may carry a credential and must not echo back.
pub struct EnvelopeQuery<T>(pub T);

#[async_trait]
impl<S, T> FromRequestParts<S> for EnvelopeQuery<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(EnvelopeQuery(value)),
            Err(_) => {
                let message = "invalid query string";
                if surface_of(parts.uri.path()) == Surface::OpenAi {
                    Err(openai_error(StatusCode::BAD_REQUEST, message))
                } else {
                    Err(admin_error(
                        StatusCode::BAD_REQUEST,
                        message,
                        "invalid_request_error",
                        "invalid_request",
                    ))
                }
            }
        }
    }
}

/// The presenting client key's slot, inserted as a request
/// extension by the auth extractors: `Some(idx)` is the
/// first matching configured key's slot index (duplicate
/// configured keys share one slot), `None` is open mode.
/// The permit extractors read it to apply
/// `limits.per_api_key` caps to the right slot. The index
/// is all that travels here — never the key value (the
/// affinity salt rides the auth extractor's identity).
#[derive(Debug, Clone, Copy)]
pub struct ClientKeyId(pub Option<usize>);

/// The per-key gate of the same config generation that
/// identified the key, carried as an extension so a hot
/// reload between auth and permit extraction cannot pair an
/// index with another generation's slots.
#[derive(Clone)]
struct PerKeyGateHandle(Arc<PerKeyGate>);

/// Inference auth as a parts extractor: it runs before the JSON
/// body extractor, so an unauthenticated request is rejected 401
/// without the server first reading/parsing up to 32 MiB of body
/// (which used to answer 413/400 to a caller with no key at all).
/// Open-auth (no keys configured) passes exactly as before.
/// On success it carries the key identity
/// ([`InferenceIdentity`]: slot + affinity salt) and records
/// [`ClientKeyId`] + the per-key gate as request extensions
/// for the permit extractor.
pub struct InferenceAuth(pub InferenceIdentity);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for InferenceAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        match check_auth(state, &parts.headers) {
            Ok((identity, gate)) => {
                parts.extensions.insert(ClientKeyId(identity.slot));
                parts.extensions.insert(PerKeyGateHandle(gate));
                // Counter scope (wave 74 audit): this
                // request is an authenticated inference
                // outcome for the ingress counters.
                if let Some(marker) = parts
                    .extensions
                    .get::<crate::request_id::AuthenticatedInference>()
                {
                    marker.mark();
                }
                Ok(InferenceAuth(identity))
            }
            Err(err) => Err(*err),
        }
    }
}

/// [`InferenceAuth`] with the Anthropic envelope, for
/// `/v1/messages`.
pub struct AnthropicAuth(pub InferenceIdentity);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for AnthropicAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        match check_auth_anthropic(state, &parts.headers) {
            Ok((identity, gate)) => {
                parts.extensions.insert(ClientKeyId(identity.slot));
                parts.extensions.insert(PerKeyGateHandle(gate));
                if let Some(marker) = parts
                    .extensions
                    .get::<crate::request_id::AuthenticatedInference>()
                {
                    marker.mark();
                }
                Ok(AnthropicAuth(identity))
            }
            Err(err) => Err(*err),
        }
    }
}

/// Concurrent-request permits as a parts extractor: runs
/// after [`InferenceAuth`] (an unauthenticated request must not
/// consume a slot, and saturation must not mask a 401) and
/// before the JSON body extractor (a rejected request's body —
/// up to 32 MiB — is never read).
///
/// Acquisition order is load-bearing: per-key concurrency
/// (`limits.per_api_key`, when configured) first, then the
/// global gate, then per-key RPM. A concurrency rejection at
/// either gate therefore never burns the key's RPM budget,
/// and an RPM rejection releases both concurrency permits by
/// dropping them. RPM is booked here, at the extractor, so
/// cache hits count too — the cap bounds client request
/// rate, not upstream spend (documented in the example TOML).
///
/// Both concurrency dimensions charge the declared
/// `Content-Length` (see [`declared_body_weight_units`]).
/// Saturation answers `503` + `Retry-After: 1` immediately
/// (`overloaded` globally, `client_concurrency_limit` per
/// key); RPM exhaustion answers `429`
/// (`client_rate_limit_exceeded`) + `Retry-After` to the
/// window reset. Requests are never queued. Every
/// outcome from here records the key's RPM window into
/// the ingress `RateLimitReport` cell for the
/// gateway-own rate-limit headers (wave 73 batch B). The handler
/// holds the permits until the response finishes — moved
/// into the stream relay/outcome task for streaming, dropped
/// at return otherwise (cache hits included), and dropped
/// with the handler task on client disconnect. Only the
/// inference routes take permits; dashboard, models, and
/// admin routes are exempt.
pub struct InferencePermit(pub RequestPermit);

fn acquire_request_permit(
    parts: &Parts,
    state: &Arc<AppState>,
) -> Result<RequestPermit, RouterError> {
    let weight = declared_body_weight_units(
        parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
    );
    let key = parts.extensions.get::<ClientKeyId>().and_then(|id| id.0);
    let gate = parts.extensions.get::<PerKeyGateHandle>();
    // Gateway-own rate-limit headers (wave 73 batch B):
    // record the presenting key's RPM window identity
    // into the ingress cell on every outcome from here
    // on — after booking on success, as-is on a
    // pre-booking concurrency rejection (nothing was
    // burned, and the figures say so), `remaining` 0 on
    // the RPM 429. The middleware re-reads the window
    // and stamps the figures at response-header time
    // (wave 74 audit); an absent cell (direct handler
    // calls in tests) or no RPM cap records nothing and
    // no headers ride.
    let report = parts
        .extensions
        .get::<crate::request_id::RateLimitReport>()
        .cloned();
    let record = |gate: Option<&PerKeyGateHandle>| {
        if let Some(report) = &report {
            report.record(gate.map(|handle| handle.0.clone()), key);
        }
    };
    // 1. Per-key concurrency (no-op in open mode / no caps
    //    still tracks the slot for reload preservation).
    let per_key = match gate {
        Some(handle) => match handle.0.try_acquire_concurrency(key, weight) {
            Ok(permit) => permit,
            Err(err) => {
                record(gate);
                return Err(err);
            }
        },
        None => None,
    };
    // 2. Global gate. On rejection `per_key` drops here.
    let global = match state.concurrency.try_acquire_weighted(weight) {
        Ok(permit) => permit,
        Err(err) => {
            record(gate);
            return Err(err);
        }
    };
    // 3. Per-key RPM, only once admitted by both gates. On
    //    rejection both permits drop here.
    if let Some(handle) = gate {
        if let Err(err) = handle.0.check_rpm(key) {
            record(gate);
            return Err(err);
        }
    }
    record(gate);
    Ok(RequestPermit::new(global, per_key))
}

#[async_trait]
impl FromRequestParts<Arc<AppState>> for InferencePermit {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        acquire_request_permit(parts, state)
            .map(InferencePermit)
            .map_err(|err| error_response(&err))
    }
}

/// [`InferencePermit`] with the Anthropic envelope
/// (`overloaded_error` / `rate_limit_error`), for
/// `/v1/messages`.
pub struct AnthropicPermit(pub RequestPermit);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for AnthropicPermit {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        acquire_request_permit(parts, state)
            .map(AnthropicPermit)
            .map_err(|err| anthropic_error_for(&err))
    }
}

/// The server-minted correlation id for this inference
/// request (wave 60 batch B), read from the extension the
/// request-id middleware inserted at ingress — before
/// auth, permits, and body parsing, so the id the handler
/// threads into the usage row is the id on the response
/// headers whatever the outcome. The fallback mint covers
/// direct handler calls outside the production layer
/// stack (tests); in production the middleware always ran
/// first. An inbound `x-request-id` is never read here:
/// the middleware stripped it, and this extractor only
/// ever sees the server's own value.
pub struct InferenceRequestId(pub String);

#[async_trait]
impl<S> FromRequestParts<S> for InferenceRequestId
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(InferenceRequestId(
            parts
                .extensions
                .get::<crate::request_id::RequestId>()
                .map(|id| id.0.clone())
                .unwrap_or_else(crate::request_id::generate),
        ))
    }
}

/// The validated W3C trace context for this inference
/// request (wave 71 batch B), read from the extension the
/// ingress middleware inserted when the client sent a
/// valid `traceparent` and `[trace_context]` is enabled.
/// `None` — absent, invalid, or disabled — means no
/// forwarding, no echo (the middleware already decided
/// that), and a NULL `usage.trace_id`; handlers thread the
/// `Some` value to the routing driver and stamp its trace
/// id on the usage row. The raw headers were stripped at
/// ingress, so this extension is the only trace state a
/// handler can see.
pub struct InferenceTraceContext(pub Option<vibe_router_core::TraceContext>);

#[async_trait]
impl<S> FromRequestParts<S> for InferenceTraceContext
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(InferenceTraceContext(
            parts
                .extensions
                .get::<crate::request_id::InferenceTrace>()
                .map(|trace| trace.0.clone()),
        ))
    }
}

/// The resolved client deadline for this inference
/// request (`x-vibe-deadline-ms`, wave 72 batch B), read
/// from the extension the ingress middleware inserted
/// when the client presented the header: `Ok(Some(_))`
/// is an accepted, already-clamped bound to thread to
/// the routing driver; `Err(message)` is a loud 400 in
/// the caller's surface envelope (malformed, duplicate,
/// or the operator switch off) with zero upstream
/// contact; `Ok(None)` — header absent — routes under
/// the operator budget alone. The raw header was
/// stripped at ingress and the effective echo is the
/// middleware's, on every outcome; handlers only enforce
/// the `Err` and thread the `Some`.
pub struct InferenceDeadline(pub Result<Option<vibe_router_core::ClientDeadline>, String>);

#[async_trait]
impl<S> FromRequestParts<S> for InferenceDeadline
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(InferenceDeadline(
            parts
                .extensions
                .get::<crate::request_id::InferenceDeadline>()
                .map(|deadline| deadline.0.clone())
                .unwrap_or(Ok(None)),
        ))
    }
}

/// The client-stated request tags for one inference
/// request (wave 74 batch B), read from the extension the
/// ingress middleware inserted on every inference
/// request: validated header spelling, the ingress
/// snapshot of `usage.record_request_tags`, and the echo
/// report cell. Handlers resolve header/body spellings
/// through it before any cache lookup or upstream
/// contact; the canonical set threads to the usage row
/// beside the trace id, and the middleware stamps the
/// `x-vibe-router-tags` echo from the same resolution.
/// The raw headers were stripped at ingress. The
/// fallback covers direct handler calls outside the
/// production layer stack (tests): no header tags,
/// recording enabled, no echo stamped.
pub struct InferenceTags(pub crate::request_id::InferenceTags);

#[async_trait]
impl<S> FromRequestParts<S> for InferenceTags
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(InferenceTags(
            parts
                .extensions
                .get::<crate::request_id::InferenceTags>()
                .cloned()
                .unwrap_or_else(crate::request_id::InferenceTags::absent),
        ))
    }
}

/// Book the client-deadline-exhausted counter when a
/// routed walk ended terminally because the client bound
/// ran out (the explanation's `deadline_exhausted`).
/// Called once per request by whoever owns the terminal
/// booking: the handler on the direct paths, the
/// early-commit route task on the race paths (the handler
/// then skips its own booking via `deadline_counted`, so
/// an in-grace resolution is never counted twice).
fn note_deadline_exhausted(
    state: &Arc<AppState>,
    routed: &vibe_router_core::RouterResult<vibe_router_routing::Routed>,
    explain: &Option<vibe_router_routing::RouteExplanation>,
) {
    if routed.is_err() && explain.as_ref().is_some_and(|e| e.deadline_exhausted) {
        state.record_client_deadline_exhausted();
    }
}

/// Unix seconds, for synthesizing the `created` field OpenAI clients expect
/// on chat completions, chunks, and model-list entries when the upstream
/// omitted it. Never overwrites an upstream-provided value.
fn now_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fill in `created` on an OpenAI-shaped object that lacks it.
fn ensure_created(body: &mut Value) {
    if body.is_object() && body.get("created").is_none() {
        body["created"] = Value::from(now_unix_seconds());
    }
}

// ---------------------------------------------------------------- /v1

/// Ingress caps on client-controlled strings that become map keys
/// downstream (health entries/circuits keyed by the requested
/// `provider/model`, usage aggregates and cost lines keyed by
/// model and role). Without a length cap, one request could mint
/// a multi-megabyte key that every retained map then copies. The
/// caps are generous: the longest catalog model id in tree is
/// 44 bytes (`openrouter/meta-llama/llama-3.3-70b-instruct`), so
/// 512 leaves >10x headroom for nested vendor ids, and roles are
/// short labels (`boss`, `code`, `chat`).
const MAX_MODEL_NAME_BYTES: usize = 512;
const MAX_ROLE_BYTES: usize = 128;

/// The `x-vibe-role` header, length-capped: `Ok(None)`
/// when absent, `Err(message)` on a duplicate, a
/// non-UTF-8 or whitespace-only value, or a value over
/// [`MAX_ROLE_BYTES`] — the caller answers its surface's
/// 400 envelope instead of silently truncating a key,
/// first-winning a duplicate, or recording a role named
/// "" (wave 77 batch B).
fn capped_role(headers: &axum::http::HeaderMap) -> Result<Option<String>, String> {
    let Some(value) = single_header_value(headers, "x-vibe-role")? else {
        return Ok(None);
    };
    let role = value
        .to_str()
        .map_err(|_| "`x-vibe-role` header must be valid UTF-8".to_string())?;
    if role.trim().is_empty() {
        return Err("`x-vibe-role` header must not be empty".to_string());
    }
    if role.len() > MAX_ROLE_BYTES {
        return Err(format!(
            "`x-vibe-role` header exceeds {MAX_ROLE_BYTES} bytes"
        ));
    }
    Ok(Some(role.to_string()))
}

/// Duplicate affinity/session headers are loud even on
/// surfaces where affinity never engages (side endpoints,
/// count_tokens — wave 78 batch B: first-wins silently
/// dropped the second stated value there, while the
/// generating surfaces already rejected it via
/// [`resolve_affinity_marker`]). A single valid (or even
/// garbage) affinity value stays inert on those surfaces,
/// exactly as on a generating request where affinity
/// cannot engage.
fn check_affinity_duplicates(headers: &axum::http::HeaderMap) -> Result<(), String> {
    single_header_value(headers, "x-vibe-affinity")?;
    single_header_value(headers, "x-vibe-session")?;
    Ok(())
}

/// Judge-retry ordinal from `x-vibe-retry`: `"1"`/`"true"`
/// mean rotate by one (the original boolean form); a
/// larger number rotates by that many, so successive
/// judge retries advance past candidate 2 instead of
/// re-trying it. Absent, `"0"`, or `"false"` means no
/// rotation. Garbage, a negative or overflowing number,
/// or a duplicate header is `Err(message)` for the
/// caller's surface 400 (wave 77 batch B: each silently
/// meant no rotation, so a judge retry re-tried the
/// candidate it asked to skip).
fn retry_ordinal(headers: &axum::http::HeaderMap) -> Result<Option<usize>, String> {
    let Some(value) = single_header_value(headers, "x-vibe-retry")? else {
        return Ok(None);
    };
    let invalid =
        || "`x-vibe-retry` header must be `true`, `false`, or a non-negative integer".to_string();
    let raw = value.to_str().map_err(|_| invalid())?.trim();
    let ordinal = match raw {
        "true" => 1,
        "false" => 0,
        other => other.parse::<usize>().map_err(|_| invalid())?,
    };
    Ok((ordinal > 0).then_some(ordinal))
}

/// Cache key for one request, or `None` when this request must
/// not touch the cache. Caller partition (wave 57 batch C,
/// `[cache] partition_by_client_key`, opt-in default off):
/// while on, the key carries the presenting client key's
/// affinity salt (truncated hash of the key material; the raw
/// key never travels), so each caller gets its own entries on
/// every caching surface (chat JSON, chat stream, Anthropic,
/// Responses — the four call sites of this helper; side
/// endpoints do not cache). While off, `caller` is `None` and
/// the key is byte-identical to the shared cache. Open mode
/// has no salt and stays shared even while on. The
/// self-asserted `x-vibe-role` is not a partition axis (any
/// caller can claim any role). Combo resolutions key on the ordered
/// member list (the serving member is part of the answer's
/// identity; a reorder — auto-combo regeneration does this
/// without a purge — must miss, not replay the old first
/// member's answer). While latency ordering is on, the driver
/// reorders candidates per request from measured stats, beyond
/// any key's reach, so combo answers skip get AND put entirely;
/// concrete models cache as usual. The latency-exempt ladders
/// (`auto/cheap`, `auto/tiered`) keep their generated order
/// under latency ordering, so they cache like any combo. A
/// multi-member round-robin combo likewise reorders per
/// request (wave 80 audit), so it never keys either; the
/// surfaces also bypass explicitly for the direct-request
/// case, where rotation actually applies.
fn request_cache_key(
    state: &AppState,
    combo_latency_ordering: bool,
    has_model_list: bool,
    effective_model: &str,
    requested_model: &str,
    body: &Value,
    identity: &InferenceIdentity,
) -> Option<String> {
    let caller = if state.cache_partition_by_client_key() {
        identity.affinity_salt.as_ref()
    } else {
        None
    };
    match state.registry.combo(effective_model) {
        Some(combo) => {
            if (combo_latency_ordering && !matches!(effective_model, "auto/cheap" | "auto/tiered"))
                || (!has_model_list
                    && combo.strategy.sticky_limit().is_some()
                    && combo.models.len() > 1)
            {
                None
            } else {
                Some(vibe_router_cache::compute_combo_request_cache_key(
                    effective_model,
                    requested_model,
                    body,
                    &combo.models,
                    caller,
                ))
            }
        }
        None => Some(vibe_router_cache::compute_request_cache_key(
            effective_model,
            requested_model,
            body,
            caller,
        )),
    }
}

/// The single value of a header that must appear at most
/// once: `Ok(None)` absent, `Err(message)` on duplicate or
/// multiple values (wave 75 batch A: caveman/RTK/guardrails
/// were first-wins, so a second stated value silently lost;
/// healing already rejected any duplicate, identical or
/// not, and these now match).
fn single_header_value<'a>(
    headers: &'a axum::http::HeaderMap,
    name: &'static str,
) -> Result<Option<&'a axum::http::HeaderValue>, String> {
    let mut values = headers.get_all(name).iter();
    match values.next() {
        Some(_) if values.next().is_some() => Err(format!(
            "`{name}` header must appear exactly once; \
             duplicate or multiple values are not merged"
        )),
        value => Ok(value),
    }
}

/// Resolve Caveman mode for one request: the `x-vibe-caveman`
/// header (`off|light|medium|full`) overrides `[caveman]` either
/// way; absent, the config decides. An unrecognized or
/// duplicate value is `Err(message)` — the caller answers its
/// surface's 400 rather than silently serving a style the
/// client did not ask for.
fn resolve_caveman(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<Option<vibe_router_config::CavemanLevel>, String> {
    match single_header_value(headers, "x-vibe-caveman")? {
        None => {
            let (enabled, level) = state.caveman_snapshot();
            Ok(enabled.then_some(level))
        }
        Some(value) => {
            let invalid =
                || "`x-vibe-caveman` header must be one of off|light|medium|full".to_string();
            let raw = value.to_str().map_err(|_| invalid())?;
            if raw.trim().eq_ignore_ascii_case("off") {
                Ok(None)
            } else {
                vibe_router_config::CavemanLevel::parse(raw)
                    .map(Some)
                    .ok_or_else(invalid)
            }
        }
    }
}

/// Apply the Caveman directive for `level` to a canonical body.
/// Called before the cache key on every surface, so caveman and
/// non-caveman answers never share a cache entry. Logs the level
/// only — never the directive text.
fn apply_caveman_level(
    state: &AppState,
    body: &mut Value,
    level: Option<vibe_router_config::CavemanLevel>,
) {
    if let Some(level) = level {
        let directive = state.caveman_directive(level);
        vibe_router_translate::apply_caveman(body, &directive);
        tracing::info!(caveman = level.as_str(), "caveman directive applied");
    }
}

/// Transparency headers for an applied Caveman level, on success,
/// stream, and cache-hit responses of every surface (with the
/// short `x-vr-` alias, like the other telemetry headers). Absent
/// when Caveman did not apply.
fn attach_caveman_headers(resp: &mut Response, level: Option<vibe_router_config::CavemanLevel>) {
    if let Some(level) = level {
        let value = HeaderValue::from_static(level.as_str());
        resp.headers_mut()
            .insert("x-vibe-router-caveman", value.clone());
        resp.headers_mut().insert("x-vr-caveman", value);
    }
}

/// Resolve RTK compression for one request: the `x-vibe-rtk`
/// header (`off|on`) overrides `[rtk]` either way; absent, the
/// config decides. An unrecognized or duplicate value is
/// `Err(message)` — the caller answers its surface's 400
/// rather than silently serving an uncompressed (or
/// compressed) body the client did not ask for. Returns the
/// effective config when RTK applies.
fn resolve_rtk(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<Option<vibe_router_config::RtkConfig>, String> {
    let cfg = state.rtk_snapshot();
    match single_header_value(headers, "x-vibe-rtk")? {
        None => Ok(cfg.enabled.then_some(cfg)),
        Some(value) => {
            let invalid = || "`x-vibe-rtk` header must be one of off|on".to_string();
            let raw = value.to_str().map_err(|_| invalid())?;
            match raw.trim().to_ascii_lowercase().as_str() {
                "off" => Ok(None),
                "on" => Ok(Some(cfg)),
                _ => Err(invalid()),
            }
        }
    }
}

/// Apply RTK compression to a canonical body. Called before the
/// cache key on every surface (after Caveman), so compressed
/// and uncompressed answers never share a cache entry — and a
/// cache hit still reports the saved bytes this request's
/// application removed. Logs counts only, once per request
/// that actually saved bytes; books the cumulative total.
fn apply_rtk_config(
    state: &AppState,
    body: &mut Value,
    cfg: Option<&vibe_router_config::RtkConfig>,
) -> vibe_router_translate::RtkStats {
    let Some(cfg) = cfg else {
        return vibe_router_translate::RtkStats::default();
    };
    let params = rtk_params(cfg);
    let stats = vibe_router_translate::apply_rtk(body, &params);
    if stats.saved_bytes > 0 {
        tracing::info!(
            rtk_tool_results = stats.tool_results,
            rtk_original_bytes = stats.original_bytes,
            rtk_saved_bytes = stats.saved_bytes,
            "rtk compression applied"
        );
        state.record_rtk_saved(stats.saved_bytes as u64);
    }
    stats
}

/// Map the operator `[rtk]` config onto the translator's
/// parameter shape (one definition for the canonical and
/// Anthropic-shaped applications).
fn rtk_params(cfg: &vibe_router_config::RtkConfig) -> vibe_router_translate::RtkConfig {
    vibe_router_translate::RtkConfig {
        min_bytes: cfg.min_bytes,
        head_bytes: cfg.head_bytes,
        tail_bytes: cfg.tail_bytes,
        dedupe_repeated_lines: cfg.dedupe_repeated_lines,
        keep_latest: cfg.keep_latest,
    }
}

/// Transparency headers for exact RTK saved bytes, on success,
/// stream, committed-stream, and cache-hit responses of every
/// surface (with the short `x-vr-` alias, like the other
/// telemetry headers). Absent when nothing was saved. Bytes
/// only — never a token or dollar figure.
fn attach_rtk_headers(resp: &mut Response, saved_bytes: usize) {
    if saved_bytes > 0 {
        if let Ok(value) = HeaderValue::from_str(&saved_bytes.to_string()) {
            resp.headers_mut()
                .insert("x-vibe-router-rtk-saved-bytes", value.clone());
            resp.headers_mut().insert("x-vr-rtk-saved-bytes", value);
        }
    }
}

/// Whether this config enforces anything a client could
/// bypass: a `block`/`redact` action on an enabled scanner.
/// Warn-only configs enforce nothing.
fn guardrails_enforcing(cfg: &vibe_router_config::GuardrailsConfig) -> bool {
    (cfg.scan_pii && cfg.pii_action != vibe_router_config::GuardrailsPiiAction::Warn)
        || (cfg.scan_injection
            && cfg.injection_action != vibe_router_config::GuardrailsInjectionAction::Warn)
}

/// Resolve guardrails for one request. Absent header: the
/// config decides. `on` always opts in (stricter). `off`
/// disables scanning only when the operator set
/// `allow_header_override`, or when nothing is enforced
/// (warn-only: disabling costs reporting only) — otherwise
/// an inference client could switch off operator
/// block/redact with one header (wave 31 H1), so the
/// enabled config applies as if the header were absent.
/// An unrecognized or duplicate value is `Err(message)` —
/// the caller answers its surface's 400. Returns the
/// effective config when guardrails apply.
fn resolve_guardrails(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<Option<vibe_router_config::GuardrailsConfig>, String> {
    let cfg = state.guardrails_snapshot();
    match single_header_value(headers, "x-vibe-guardrails")? {
        None => Ok(cfg.enabled.then_some(cfg)),
        Some(value) => {
            let invalid = || "`x-vibe-guardrails` header must be one of off|on".to_string();
            let raw = value.to_str().map_err(|_| invalid())?;
            match raw.trim().to_ascii_lowercase().as_str() {
                "off" => {
                    if cfg.allow_header_override || !guardrails_enforcing(&cfg) {
                        Ok(None)
                    } else {
                        Ok(cfg.enabled.then_some(cfg))
                    }
                }
                "on" => Ok(Some(cfg)),
                _ => Err(invalid()),
            }
        }
    }
}

/// Apply guardrails to a canonical body. Called before the
/// cache key on every surface (after Caveman and RTK, so what
/// is scanned is exactly what would go upstream — and, under
/// `redact`, the redacted form is what is cached). Books the
/// cumulative counters and logs counts/kinds only, once per
/// scanned request that matched; a matched value is never
/// logged. `None` when guardrails do not apply to this
/// request (no scan, no headers, no counter).
fn guardrails_params(
    cfg: &vibe_router_config::GuardrailsConfig,
) -> vibe_router_translate::GuardrailsConfig {
    vibe_router_translate::GuardrailsConfig {
        scan_pii: cfg.scan_pii,
        pii_action: match cfg.pii_action {
            vibe_router_config::GuardrailsPiiAction::Warn => vibe_router_translate::PiiAction::Warn,
            vibe_router_config::GuardrailsPiiAction::Redact => {
                vibe_router_translate::PiiAction::Redact
            }
            vibe_router_config::GuardrailsPiiAction::Block => {
                vibe_router_translate::PiiAction::Block
            }
        },
        scan_injection: cfg.scan_injection,
        injection_action: match cfg.injection_action {
            vibe_router_config::GuardrailsInjectionAction::Warn => {
                vibe_router_translate::InjectionAction::Warn
            }
            vibe_router_config::GuardrailsInjectionAction::Block => {
                vibe_router_translate::InjectionAction::Block
            }
        },
    }
}

/// Book + log one guardrails scan (counts/kinds only).
fn record_guardrails_stats(state: &AppState, stats: &vibe_router_translate::GuardrailsStats) {
    state.record_guardrails(stats);
    if stats.total() > 0 {
        tracing::info!(
            guardrails_action = stats.outcome(),
            guardrails_matches = stats.total(),
            guardrails_kinds = %stats.kinds_summary(),
            "guardrails matched"
        );
    }
}

/// Whether an `anthropic-beta` header value is a beta flag
/// list: comma-separated tokens of `[A-Za-z0-9._-]`, each
/// starting alphanumeric, 1024 bytes at most (wave 34 audit
/// M6). Anything else — an email, a phrase, a `+phone` — is
/// not a beta flag and never forwards; a key-shaped token
/// passes the charset and is left to guardrails scanning.
fn valid_anthropic_beta(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value.split(',').all(|token| {
            let token = token.trim();
            token
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

/// The client's `anthropic-beta` flags, merged across
/// every header line (wave 77 batch B: it is a list
/// header, and first-wins silently dropped the flags a
/// second line stated). Each line must pass
/// [`valid_anthropic_beta`] on its own — an invalid line
/// drops exactly as an invalid single header did — flags
/// dedupe in first-stated order, and the merged list
/// still respects the same length cap.
fn merged_anthropic_beta(headers: &axum::http::HeaderMap) -> Option<String> {
    let mut flags: Vec<&str> = Vec::new();
    for value in headers.get_all("anthropic-beta") {
        let Ok(raw) = value.to_str() else { continue };
        let raw = raw.trim();
        if !valid_anthropic_beta(raw) {
            continue;
        }
        for flag in raw.split(',') {
            let flag = flag.trim();
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
    }
    if flags.is_empty() {
        return None;
    }
    let merged = flags.join(",");
    valid_anthropic_beta(&merged).then_some(merged)
}

fn apply_guardrails_config(
    state: &AppState,
    body: &mut Value,
    cfg: Option<&vibe_router_config::GuardrailsConfig>,
) -> Option<vibe_router_translate::GuardrailsStats> {
    let cfg = cfg?;
    let stats = vibe_router_translate::apply_guardrails(body, &guardrails_params(cfg));
    record_guardrails_stats(state, &stats);
    Some(stats)
}

/// Fold one part's scan into the request totals.
fn merge_guardrails_stats(
    into: &mut vibe_router_translate::GuardrailsStats,
    part: vibe_router_translate::GuardrailsStats,
) {
    into.email += part.email;
    into.phone += part.phone;
    into.credit_card += part.credit_card;
    into.api_key += part.api_key;
    into.iban += part.iban;
    into.injection += part.injection;
    into.redacted += part.redacted;
    into.blocked |= part.blocked;
}

/// Side-endpoint guardrails (wave 32 audit M1, widened waves
/// 33/34): PII only, over the whole forwarded body —
/// `side_route` forwards every field but `_vibe_*` and the
/// routing fields (`provider` / `models`), so
/// `metadata` and unknown fields are outbound exactly like
/// each operation's named input — plus every multipart
/// carrier (transcriptions, translations, image edits): part name, filename, and content-type
/// (re-emitted upstream), and the data of every part but the
/// `model` field (its value scans once as the body's
/// `model`, PII-only — wave 39 audit L5), the audio
/// operations' `file` bytes, and the edits `image`/`image[]`/`mask`
/// image bytes (the edits `prompt` scans). A text part carrying a
/// filename is still a text part, and non-UTF-8 data scans
/// by ASCII projection (wave 34 audit M4). The injection
/// scanner never runs here: side inputs are data to
/// embed/rank/speak/draw/classify, and a moderations input
/// carrying an override phrase is the subject matter being
/// judged — it must reach the classifier. `None` when
/// guardrails do not apply.
fn apply_side_guardrails(
    state: &AppState,
    body: &mut Value,
    operation: UpstreamOperation,
    multipart: Option<&mut Vec<MultipartPart>>,

    cfg: Option<&vibe_router_config::GuardrailsConfig>,
) -> Option<vibe_router_translate::GuardrailsStats> {
    let cfg = cfg?;
    let params = guardrails_params(cfg);
    let mut stats = vibe_router_translate::apply_guardrails_side(body, &params);
    if matches!(
        operation,
        UpstreamOperation::AudioTranscriptions
            | UpstreamOperation::AudioTranslations
            | UpstreamOperation::ImagesEdits
    ) {
        if let Some(parts) = multipart {
            let mut seen_model = false;
            let mut seen_file = false;
            for part in parts.iter_mut() {
                // Classify on the original name/filename: a
                // redaction below must not reclassify the part.
                let is_model_field = part.name == "model" && part.filename.is_none() && !seen_model;
                if part.name == "model" && part.filename.is_none() {
                    seen_model = true;
                }
                // Only the first `file` part is audio bytes,
                // and only on the audio operations: ingress
                // rejects duplicates outright (wave 37 audit),
                // and a duplicate reaching here scans like any
                // other text part. On image edits a `file` part
                // is undefined-but-forwarded, so it scans like
                // any other text part (wave 56 audit — the
                // exemption was operation-blind and let PII
                // ride it unscanned). Image-edit parts
                // (`image`, `image[]`, `mask`) are image bytes
                // — every one of them, since edits legitimately
                // carry several — while the edits `prompt` part
                // is outbound text and scans like any other
                // field (wave 55 batch B).
                let is_file = matches!(
                    operation,
                    UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations
                ) && part.name == "file"
                    && !seen_file;
                if part.name == "file" {
                    seen_file = true;
                }
                let is_image_bytes = operation == UpstreamOperation::ImagesEdits
                    && matches!(part.name.as_str(), "image" | "image[]" | "mask");
                // Name, filename, and content-type ride the
                // part headers upstream: scan all three.
                merge_guardrails_stats(
                    &mut stats,
                    vibe_router_translate::apply_guardrails_text(&mut part.name, &params),
                );
                if let Some(filename) = part.filename.as_mut() {
                    merge_guardrails_stats(
                        &mut stats,
                        vibe_router_translate::apply_guardrails_text(filename, &params),
                    );
                }
                if let Some(content_type) = part.content_type.as_mut() {
                    merge_guardrails_stats(
                        &mut stats,
                        vibe_router_translate::apply_guardrails_text(content_type, &params),
                    );
                }
                // The model part's value already scanned as
                // the body's `model` (PII-only, wave 39 audit
                // L5 — scanning the part too would double-count
                // the same id); the file part is audio bytes,
                // not text. Every other part's data is a
                // forwarded text field — filename or not,
                // UTF-8 or not.
                if is_model_field || is_file || is_image_bytes {
                    continue;
                }
                merge_guardrails_stats(
                    &mut stats,
                    vibe_router_translate::apply_guardrails_bytes(&mut part.data, &params),
                );
            }
        }
    }
    record_guardrails_stats(state, &stats);
    Some(stats)
}

/// Local 400 message for a guardrails-blocked request: counts
/// and kinds only, never a matched value. The `off` header
/// is mentioned only when the operator allows the override —
/// otherwise the message would teach the bypass it refuses
/// (wave 31 H1).
fn guardrails_blocked_message(
    stats: &vibe_router_translate::GuardrailsStats,
    allow_header_override: bool,
) -> String {
    if allow_header_override {
        format!(
            "guardrails blocked this request locally ({}); no upstream was contacted. Remove the flagged content or send `x-vibe-guardrails: off` if your deployment allows it",
            stats.kinds_summary()
        )
    } else {
        format!(
            "guardrails blocked this request locally ({}); no upstream was contacted. Remove the flagged content",
            stats.kinds_summary()
        )
    }
}

/// Transparency headers for a scanned request, on success,
/// stream, committed-stream, cache-hit, routed-error, and
/// blocked responses of every surface (with the short `x-vr-`
/// aliases, like the other telemetry headers). Present
/// whenever guardrails applied — a clean scan reports
/// `matches: 0` / `kinds: none` / `action: none`, so "scanned
/// clean" never reads as "not scanned". Counts and kinds
/// only; a matched value never appears in a header.
fn attach_guardrails_headers(
    resp: &mut Response,
    stats: Option<vibe_router_translate::GuardrailsStats>,
) {
    let Some(stats) = stats else {
        return;
    };
    let headers = resp.headers_mut();
    let action = HeaderValue::from_static(stats.outcome());
    headers.insert("x-vibe-guardrails-action", action.clone());
    headers.insert("x-vr-guardrails-action", action);
    if let Ok(matches) = HeaderValue::from_str(&stats.total().to_string()) {
        headers.insert("x-vibe-guardrails-matches", matches.clone());
        headers.insert("x-vr-guardrails-matches", matches);
    }
    if let Ok(kinds) = HeaderValue::from_str(&stats.kinds_summary()) {
        headers.insert("x-vibe-guardrails-kinds", kinds.clone());
        headers.insert("x-vr-guardrails-kinds", kinds);
    }
}

/// Resolved response healing for one request (wave 70
/// batch B): whether it applies, how JSON content was
/// requested (message-content eligibility), and which
/// surface stated it (for the streaming refusal's param).
struct HealingRequest {
    enabled: bool,
    content_mode: Option<vibe_router_translate::HealingContentMode>,
    source: &'static str,
}

/// Parse and consume the OpenRouter-compatible body
/// `plugins` field: the Router owns this field on every
/// surface (wave 71 audit: only chat/Responses consumed
/// it, so on Anthropic it rode the unknown-field bag —
/// restricting routing and forwarding verbatim with
/// healing never running — and on count_tokens / side
/// surfaces it forwarded verbatim), so it is stripped
/// here — before the cache key, before guardrails, and
/// before any upstream send, never forwarded verbatim.
/// `{"id": "response-healing"}` (the `response_healing`
/// spelling also accepted) requests healing where healing
/// can run (chat / Anthropic / Responses) and is inert
/// where it cannot (count_tokens, side endpoints: parsed
/// loud and stripped, the price-ceiling precedent); there
/// is no body "off" spelling, so an absent field, an
/// empty array, or `null` states nothing (`Ok(None)`) and
/// the config decides. An unknown plugin id is a loud 400
/// naming the id — silently ignoring a plugin the client
/// believes is running would be lossy — an entry carrying
/// keys beside `id` states config this router does not
/// run and is likewise loud, and a malformed field is a
/// 400. Zero upstream contact either way: this runs at
/// ingress.
fn parse_plugins(body: &mut Value) -> Result<Option<bool>, String> {
    let Some(obj) = body.as_object_mut() else {
        return Ok(None);
    };
    let Some(plugins) = obj.remove("plugins") else {
        return Ok(None);
    };
    if plugins.is_null() {
        return Ok(None);
    }
    let Some(entries) = plugins.as_array() else {
        return Err(
            "`plugins` must be an array of plugin objects, e.g. [{\"id\": \"response-healing\"}]`"
                .into(),
        );
    };
    let mut requested = None;
    for (index, entry) in entries.iter().enumerate() {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            return Err(format!(
                "`plugins[{index}]` must be an object with a string `id`"
            ));
        };
        // Keys beside `id` state plugin config this router
        // does not run (`enabled: false` must not heal):
        // loud, never silently ignored (wave 71 audit).
        if let Some(obj) = entry.as_object() {
            for key in obj.keys() {
                if key != "id" {
                    let shown: String = key
                        .chars()
                        .take(64)
                        .map(|c| if c.is_control() { '?' } else { c })
                        .collect();
                    return Err(format!(
                        "`plugins[{index}]` key `{shown}` is not supported: a plugin entry carries only `id`"
                    ));
                }
            }
        }
        match id {
            "response-healing" | "response_healing" => requested = Some(true),
            other => {
                // Name the id, bounded and control-free: it
                // is client text headed for an error body.
                let shown: String = other
                    .chars()
                    .take(64)
                    .map(|c| if c.is_control() { '?' } else { c })
                    .collect();
                return Err(format!(
                    "unknown plugin `{shown}` in `plugins`: the only plugin                      this router runs is `response-healing`"
                ));
            }
        }
    }
    Ok(requested)
}

/// Resolve response healing for one request, in precedence
/// order: the `x-vibe-response-healing: on|off` header
/// (every surface), then body `plugins` (chat / Anthropic
/// / Responses), then the `[response_healing]
/// enabled` operator default. An
/// unrecognized header value, or duplicate/multiple
/// header values (wave 74 audit: first-wins silently
/// served the opposite of a later stated value), is
/// `Err(message)` — the caller answers its surface's 400
/// rather than silently serving healed or unhealed text
/// the client did not ask for.
fn resolve_response_healing(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    body_plugins: Option<bool>,
    content_mode: Option<vibe_router_translate::HealingContentMode>,
) -> Result<HealingRequest, String> {
    let mut healing_values = headers.get_all("x-vibe-response-healing").iter();
    let (enabled, source) = match (healing_values.next(), healing_values.next()) {
        (Some(_), Some(_)) => {
            return Err(
                "`x-vibe-response-healing` header must appear exactly once; \
                 duplicate or multiple values are not merged"
                    .into(),
            );
        }
        (Some(value), None) => {
            let raw = value.to_str().map_err(|_| {
                "`x-vibe-response-healing` header must be one of off|on".to_string()
            })?;
            match raw.trim().to_ascii_lowercase().as_str() {
                "on" => (true, "x-vibe-response-healing"),
                "off" => (false, "x-vibe-response-healing"),
                _ => return Err("`x-vibe-response-healing` header must be one of off|on".into()),
            }
        }
        (None, _) => match body_plugins {
            Some(requested) => (requested, "plugins"),
            None => (state.response_healing_enabled(), "response_healing"),
        },
    };
    Ok(HealingRequest {
        enabled,
        content_mode,
        source,
    })
}

/// Local 400 message for healing combined with
/// `stream: true`: healing is non-streaming only, and the
/// refusal names the stating surface (`plugins`, the
/// header, or the operator config) instead of silently
/// no-oping on a stream the client believes is healed.
fn healing_stream_message(healing: &HealingRequest) -> String {
    match healing.source {
        "plugins" => "response healing (`plugins` `response-healing`) is                       non-streaming only: `stream: true` cannot be combined                       with healing; remove `stream` or drop the plugin"
            .into(),
        "x-vibe-response-healing" => "response healing                       (`x-vibe-response-healing: on`) is non-streaming only:                       `stream: true` cannot be combined with healing; remove                       `stream` or send `x-vibe-response-healing: off`"
            .into(),
        _ => "response healing (`[response_healing] enabled`) is               non-streaming only: `stream: true` cannot be combined with               healing; remove `stream` or send               `x-vibe-response-healing: off`"
            .into(),
    }
}

/// Message-content healing eligibility from the chat
/// `response_format` spelling.
fn chat_healing_content_mode(body: &Value) -> Option<vibe_router_translate::HealingContentMode> {
    match body
        .get("response_format")
        .and_then(|format| format.get("type"))
        .and_then(Value::as_str)
    {
        Some("json_object") => Some(vibe_router_translate::HealingContentMode::JsonObject),
        Some("json_schema") => Some(vibe_router_translate::HealingContentMode::JsonAny),
        _ => None,
    }
}

/// Message-content healing eligibility from the Responses
/// `text.format` spelling.
fn responses_healing_content_mode(
    body: &Value,
) -> Option<vibe_router_translate::HealingContentMode> {
    match body
        .get("text")
        .and_then(|text| text.get("format"))
        .and_then(|format| format.get("type"))
        .and_then(Value::as_str)
    {
        Some("json_object") => Some(vibe_router_translate::HealingContentMode::JsonObject),
        Some("json_schema") => Some(vibe_router_translate::HealingContentMode::JsonAny),
        _ => None,
    }
}

/// Message-content healing eligibility on the Anthropic
/// surface: a stated `output_config.format` is a structured
/// -output request, so its text content is JSON the client
/// will parse. Any top-level shape the format admits may
/// heal (syntax only; the schema is never judged here).
fn anthropic_healing_content_mode(
    body: &Value,
) -> Option<vibe_router_translate::HealingContentMode> {
    body.get("output_config")
        .and_then(|config| config.get("format"))
        .filter(|format| !format.is_null())
        .map(|_| vibe_router_translate::HealingContentMode::JsonAny)
}

/// Apply response healing to a canonical non-streaming
/// egress body — after finish-reason normalization, before
/// cost injection and surface conversion, so every surface
/// serves the same healed text — and book the cumulative
/// counters. Usage/cost/health/affinity/budget accounting
/// is untouched, and content is never logged: counts and
/// kinds only. `None` stats when healing is off.
fn apply_response_healing(
    state: &AppState,
    body: &mut Value,
    healing: &HealingRequest,
) -> Option<vibe_router_translate::HealingStats> {
    if !healing.enabled {
        return None;
    }
    let stats = vibe_router_translate::heal_canonical_response(body, healing.content_mode);
    state.record_response_healing(&stats);
    if stats.attempted > 0 {
        tracing::info!(
            healing_attempted = stats.attempted,
            healing_healed = stats.healed,
            healing_unrepairable = stats.unrepairable,
            healing_kinds = %stats.kinds_summary(),
            "response healing applied"
        );
    }
    Some(stats)
}

/// Transparency headers for an opted-in non-streaming
/// answer: `x-vibe-response-healed: true|false` always
/// (so "checked, nothing to repair" never reads as "not
/// opted in"), plus the closed-vocabulary
/// `x-vibe-response-healed-kinds` when something healed.
/// `None` (healing off, or a stream) attaches nothing.
fn attach_healing_headers(
    resp: &mut Response,
    stats: Option<&vibe_router_translate::HealingStats>,
) {
    let Some(stats) = stats else {
        return;
    };
    resp.headers_mut().insert(
        "x-vibe-response-healed",
        HeaderValue::from_static(if stats.healed_any() { "true" } else { "false" }),
    );
    if stats.healed_any() {
        if let Ok(kinds) = HeaderValue::from_str(&stats.kinds_summary()) {
            resp.headers_mut()
                .insert("x-vibe-response-healed-kinds", kinds);
        }
    }
}

/// The `healed: false` stats for an opted-in answer that
/// never reached egress healing (guardrails block, routed
/// error): the header still states healing ran and
/// repaired nothing, and no counter moves.
fn healing_not_attempted(healing: &HealingRequest) -> Option<vibe_router_translate::HealingStats> {
    healing
        .enabled
        .then(vibe_router_translate::HealingStats::default)
}

/// Resolve cache-aware session affinity for one chat
/// request and derive its internal transport marker, or
/// `None` when affinity does not engage. The
/// `x-vibe-affinity: off` header always opts one request
/// out; `on` opts one in only when `[strategy.affinity]
/// enabled` is on or the operator set
/// `allow_header_override` — otherwise it is ignored, so an
/// inference client cannot switch on an operator-off
/// routing behaviour (and its combo-cache skip) with one
/// header (the guardrails gating pattern). An unrecognized
/// value is `Err(message)` for the caller's surface 400
/// only when affinity would engage: with the feature off
/// and not overridable (the default), or on an exempt
/// request, a stray header value from an existing client
/// must not start failing. A judge retry, the cost
/// ladders `auto/cheap` / `auto/tiered`, and a directly
/// requested round-robin combo (the caller folds both
/// into `exempt`; wave 53 audit — the driver already
/// exempted rotation
/// from pins, but the server still derived the marker,
/// skipping the prompt cache and 400ing on stray headers
/// for a request affinity could never engage on) never
/// engage (affinity must not spend past a cheaper tier, a
/// judge retry asked for a different candidate, and a pin
/// would hold a session on one rotation member past its
/// sticky batch). The caller states the round-robin
/// exemption only with no client `models[]` list:
/// affinity promotion inside a list entry is real, so a
/// list request keeps the marker and the loud 400. The
/// `x-vibe-session` header is length-capped only when
/// affinity would engage, for the same reason. Identity
/// derivation itself (header > `prompt_cache_key` > prompt
/// prefix, salting, hashing) lives in `vibe-router-cache`;
/// the identity value is never stored or logged here.
fn resolve_affinity_marker(
    config_enabled: bool,
    allow_header_override: bool,
    headers: &axum::http::HeaderMap,
    body: &Value,
    effective_model: &str,
    client_salt: Option<&[u8; 16]>,
    exempt: bool,
) -> Result<Option<String>, String> {
    // Duplicate affinity/session headers are loud even
    // when affinity cannot engage on this request (wave
    // 77 batch B: first-wins silently dropped the second
    // stated value). A single garbage affinity *value*
    // stays inert while the feature is off, as before.
    single_header_value(headers, "x-vibe-affinity")?;
    single_header_value(headers, "x-vibe-session")?;
    let exempt = exempt || matches!(effective_model, "auto/cheap" | "auto/tiered");
    // Affinity could engage on this request at all: the
    // operator enabled it, or permits the header to.
    let could_engage = (config_enabled || allow_header_override) && !exempt;
    let enabled = match headers.get("x-vibe-affinity") {
        None => config_enabled,
        Some(value) => {
            let parsed = value
                .to_str()
                .ok()
                .map(|raw| raw.trim().to_ascii_lowercase());
            match parsed.as_deref() {
                Some("on") => config_enabled || allow_header_override,
                Some("off") => false,
                _ if could_engage => {
                    return Err("`x-vibe-affinity` header must be one of off|on".to_string())
                }
                // Cannot engage anyway: the value is inert,
                // not a 400.
                _ => false,
            }
        }
    };
    if !enabled || exempt {
        return Ok(None);
    }
    let session = match headers.get("x-vibe-session") {
        None => None,
        Some(value) => {
            let raw = value
                .to_str()
                .map_err(|_| "`x-vibe-session` header must be valid UTF-8".to_string())?;
            if raw.trim().len() > vibe_router_cache::AFFINITY_SESSION_MAX_BYTES {
                return Err(format!(
                    "`x-vibe-session` header exceeds {} bytes",
                    vibe_router_cache::AFFINITY_SESSION_MAX_BYTES
                ));
            }
            Some(raw)
        }
    };
    Ok(
        vibe_router_cache::affinity_fingerprint(body, session, effective_model, client_salt)
            .map(|fingerprint| fingerprint.marker(effective_model)),
    )
}

/// Whether this request must skip the combo prompt cache for
/// affinity: affinity active on a multi-member combo (a
/// directly requested round-robin combo never carries a
/// marker; it skips the cache for rotation instead, see
/// `round_robin_skips_cache`). The
/// serving member is part of the answer's identity and
/// affinity reorders members per session, beyond any cache
/// key's reach — the same reason latency-ordered combos skip
/// the cache. Direct/single requests cache as usual (no
/// reorder happens there).
fn affinity_skips_combo_cache(
    state: &AppState,
    effective_model: &str,
    marker: &Option<String>,
) -> bool {
    marker.is_some()
        && state
            .registry
            .combo(effective_model)
            .is_some_and(|combo| combo.models.len() > 1)
}

/// Whether this request directly names a round-robin
/// combo (alias-resolved) with no client `models[]` list —
/// the server-side affinity exemption (wave 53 audit).
/// With a list, rotation never applies and affinity
/// promotion inside an entry is real, so no exemption.
fn affinity_exempt_round_robin(
    state: &AppState,
    effective_model: &str,
    has_model_list: bool,
) -> bool {
    !has_model_list
        && state
            .registry
            .combo(effective_model)
            .is_some_and(|combo| combo.strategy.sticky_limit().is_some())
}

/// Whether this request must skip the prompt cache
/// because a directly requested round-robin combo
/// reorders its members per request (wave 80 audit):
/// the serving member is part of the answer's identity
/// and rotation is beyond any cache key's reach, like
/// latency ordering and measured sort, so a cached
/// answer would pin the first member and rotation
/// would never happen. A client `models[]` list never
/// rotates (list order is the client's ranking), and a
/// single-member combo has no order to lose.
fn round_robin_skips_cache(state: &AppState, effective_model: &str, has_model_list: bool) -> bool {
    !has_model_list
        && state
            .registry
            .combo(effective_model)
            .is_some_and(|combo| combo.strategy.sticky_limit().is_some() && combo.models.len() > 1)
}

/// Whether a `models[]` list must skip the prompt cache
/// because a *fallback* entry's serving member is not in
/// the cache key (wave 49 audit): the key hashes the
/// primary combo's members only, so a generated auto-combo
/// fallback (members regenerate with measured stats, no
/// identity purge) or a latency-ordered multi-member
/// fallback chain (measured-latency reorder inside the
/// entry, no `provider.sort` replacing it) could replay an
/// answer produced under a different member. A generated
/// fallback skips regardless of member count (wave 50
/// audit M2: a single-member generated combo can
/// regenerate to a *different* member, which is the same
/// unseen identity change); a latency-ordered chain needs
/// more than one member to have an order to lose. A
/// file/runtime combo fallback without latency ordering
/// caches as usual: its reorder purges the cache by
/// routing identity, like the primary's.
fn model_list_skips_cache(
    state: &AppState,
    list: &Option<vibe_router_core::ModelList>,
    combo_latency_ordering: bool,
    has_provider_sort: bool,
) -> bool {
    let Some(list) = list else { return false };
    list.entries()[1..].iter().any(|entry| {
        let resolved = state.registry.resolve_alias(entry);
        let generated = resolved == "auto" || resolved.starts_with("auto/");
        generated
            || (combo_latency_ordering
                && !has_provider_sort
                && state
                    .registry
                    .combo(&resolved)
                    .is_some_and(|combo| combo.models.len() > 1))
    })
}

/// Inject (or remove) the internal `_vibe_affinity` marker
/// beside `_vibe_retry`: set only from the server-derived
/// fingerprint, so a client-supplied body field can never
/// pin a session to a member it did not earn. The driver
/// strips it before any upstream send.
fn inject_affinity_marker(routed_body: &mut Value, marker: &Option<String>) {
    match marker {
        Some(marker) => routed_body["_vibe_affinity"] = Value::String(marker.clone()),
        None => {
            if let Some(obj) = routed_body.as_object_mut() {
                obj.remove("_vibe_affinity");
            }
        }
    }
}

/// Resolve the effective data-policy requirement for one
/// request and return its internal transport marker
/// (`_vibe_data_policy`, canonical form), or `None` when
/// unrestricted. The operator floor (`[strategy.data_policy]`,
/// read from the same router snapshot the request routes
/// through) is tightened by the per-request
/// `x-vibe-data-policy: no-train,zdr` header — tightening is
/// always allowed (a client asking for *more* protection
/// needs no operator permission, unlike guardrails/affinity
/// opt-ins), and loosening is impossible by construction:
/// the header grammar has no token that relaxes anything.
/// An unknown token is a loud `Err(message)` for the
/// caller's surface 400 — never silently served without the
/// guarantee the client asked for. The marker rides the
/// body into the cache key (it is deliberately not a
/// non-shaping field: a cached answer from an ineligible
/// provider must not serve a constrained request) and the
/// driver strips it before any upstream send. Client-supplied
/// `_vibe_data_policy` body fields are stripped at ingress
/// with every other `_vibe_*` marker, so only this
/// server-derived value can tighten (or key) a request.
fn resolve_data_policy_marker(
    operator_requirement: &vibe_router_core::DataPolicyRequirement,
    headers: &axum::http::HeaderMap,
) -> Result<Option<String>, String> {
    // Merge EVERY `x-vibe-data-policy` value (wave 40 audit
    // A2): honouring only the first silently dropped the
    // protections named in later header lines — a client (or
    // an intermediary splitting tokens across lines) asking
    // for no-train AND zdr got only the first. tightened()
    // only ever strengthens, so merging cannot weaken the
    // operator floor, and an unknown token in any value is
    // still the loud 400.
    let mut header_requirement = vibe_router_core::DataPolicyRequirement::default();
    for value in headers.get_all("x-vibe-data-policy") {
        let raw = value
            .to_str()
            .map_err(|_| "`x-vibe-data-policy` header must be valid UTF-8".to_string())?;
        let parsed = vibe_router_core::DataPolicyRequirement::parse_header(raw)?;
        header_requirement = header_requirement.tightened(&parsed);
    }
    let effective = operator_requirement.tightened(&header_requirement);
    Ok((!effective.is_empty()).then(|| effective.canonical()))
}

/// Inject (or remove) the internal `_vibe_data_policy`
/// marker; see [`resolve_data_policy_marker`].
fn inject_data_policy_marker(body: &mut Value, marker: &Option<String>) {
    match marker {
        Some(marker) => body["_vibe_data_policy"] = Value::String(marker.clone()),
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("_vibe_data_policy");
            }
        }
    }
}

/// Parse the client's per-request price ceiling from the
/// `x-vibe-max-price` header (every value merged — the
/// data-policy duplicate-header discipline: honouring only
/// the first would silently drop a cap named in a later
/// line; tightening merges cannot loosen anything) and the
/// OpenRouter-compatible `provider.max_price` body field,
/// tightened together. `source_body` is the body as the
/// client sent it (the Anthropic/Responses translators drop
/// `provider`, so those surfaces parse the original; chat
/// and side surfaces pass the canonical body itself).
/// Malformed values are a loud `Err(message)` for the
/// caller's surface 400 — never silently served without the
/// cap the client asked for. The operator floor is applied
/// later, at injection, against the router snapshot the
/// request actually routes through.
fn parse_client_price_ceiling(
    headers: &axum::http::HeaderMap,
    source_body: &Value,
) -> Result<vibe_router_core::PriceCeiling, String> {
    let mut ceiling = vibe_router_core::PriceCeiling::default();
    for value in headers.get_all("x-vibe-max-price") {
        let raw = value
            .to_str()
            .map_err(|_| "`x-vibe-max-price` header must be valid UTF-8".to_string())?;
        let parsed = vibe_router_core::PriceCeiling::parse_header(raw)?;
        ceiling = ceiling.tightened(&parsed);
    }
    if let Some(body_ceiling) = vibe_router_core::PriceCeiling::parse_body_field(source_body)? {
        ceiling = ceiling.tightened(&body_ceiling);
    }
    Ok(ceiling)
}

/// Inject the effective price ceiling (operator floor
/// tightened by the client's) into the canonical body as
/// the internal `_vibe_max_price` marker (canonical form),
/// or remove it when unrestricted. The marker rides the
/// body into the cache key (deliberately not a non-shaping
/// field: a cached answer from an over-ceiling provider
/// must not serve a capped request) and the driver strips
/// it before any upstream send. The client's
/// `provider.max_price` is stripped from the canonical body
/// here too: the router enforces the ceiling itself, and
/// forwarding it would let an upstream apply its own
/// (different) reading — other `provider` keys pass through
/// untouched, and an emptied `provider` object is removed.
/// Client-supplied `_vibe_max_price` fields are stripped at
/// ingress with every other `_vibe_*` marker, so only this
/// server-derived value can cap (or key) a request.
/// Remove `provider.max_price` from a body (and an emptied
/// `provider` object), leaving other `provider` keys
/// untouched. The Anthropic/Responses surfaces strip it
/// from the *original* body before translation: the
/// Anthropic translator preserves unknown top-level fields
/// as Anthropic-only features, so a leftover `provider`
/// would refuse every non-Anthropic candidate.
fn strip_provider_max_price(body: &mut Value) {
    if let Some(provider) = body.get_mut("provider").and_then(Value::as_object_mut) {
        // Every supported `provider.*` routing key is enforced
        // by the router itself (price ceiling, provider
        // preference); none is forwarded for an upstream to
        // reinterpret. Unsupported keys already 400ed at parse.
        for key in [
            "max_price",
            "order",
            "only",
            "ignore",
            "allow_fallbacks",
            // Wave 48 audit: wave 47's keys leaked upstream /
            // into the Anthropic unknown-field bag because this
            // list predated them.
            "sort",
            "require_parameters",
            // Wave 49 batch B compat fields, same discipline
            // (`quantizations` only reaches here as null/[],
            // the unset spellings; a non-empty list 400s at
            // parse).
            "data_collection",
            "zdr",
            "quantizations",
            // Wave 61 batch B performance preferences, same
            // discipline (`preferred_min_throughput` only
            // reaches here as null/{}, the unset spellings; a
            // stated threshold 400s at parse).
            "preferred_max_latency",
            "preferred_min_throughput",
        ] {
            provider.remove(key);
        }
    }
    if body.get("provider").is_some_and(Value::is_null)
        || body
            .get("provider")
            .and_then(Value::as_object)
            .is_some_and(|provider| provider.is_empty())
    {
        // `provider: null` spells "unset" and is stripped
        // like an emptied object (wave 49 audit: it forwarded
        // upstream verbatim, and on the Anthropic surface was
        // bagged as an Anthropic-only field).
        if let Some(obj) = body.as_object_mut() {
            obj.remove("provider");
        }
    }
}

/// Inject (or remove) the internal `_vibe_provider_pref`
/// marker carrying the client's provider preference
/// (canonical form; part of the cache key, stripped before
/// any upstream send), and strip the client's `provider.*`
/// routing keys from the canonical body.
fn inject_provider_pref_marker(
    body: &mut Value,
    pref: &Option<vibe_router_core::ProviderPreference>,
) {
    strip_provider_max_price(body);
    match pref {
        Some(pref) => body["_vibe_provider_pref"] = Value::String(pref.canonical()),
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("_vibe_provider_pref");
            }
        }
    }
}

/// Parse the client's `models[]` fallback list (wave 48
/// batch B) at ingress, beside provider preference, and
/// derive the requested model string: `model` when sent,
/// else `models[0]`, else empty (the surface's existing
/// missing-model check then answers in its envelope).
/// Malformed lists and a `model` that disagrees with
/// `models[0]` are loud `Err(message)` for the caller's
/// surface 400 — never silently ignored, forwarded, or
/// merged. Whether the list is honoured at all is the
/// operator opt-in (`strategy.allow_client_model_lists`,
/// default off), checked against the routing snapshot
/// before the prompt cache on caching surfaces and again in
/// the driver.
fn parse_model_list_ingress(
    body: &Value,
) -> Result<(String, Option<vibe_router_core::ModelList>), String> {
    // `fallbacks` is a router routing field on every JSON
    // surface (wave 68 audit: it was parsed only on the
    // Anthropic surfaces and forwarded verbatim on chat /
    // Responses / JSON side endpoints, bypassing the
    // opt-in). It parses to exactly the `models[]` list it
    // ranks — `[model, ...fallbacks]` — so it is enforced
    // under the same opt-in, gates, and cache marker here,
    // and stripped by `apply_model_list_ingress`; malformed
    // shapes and the two-rankings conflict are loud errors
    // in the caller's surface envelope, never forwarded or
    // silently dropped. Unset (`null`/`[]`/absent) falls
    // through to the `models[]` parse.
    if let Some(list) = vibe_router_core::ModelList::parse_anthropic_fallbacks(body)? {
        return Ok((list.primary().to_string(), Some(list)));
    }
    let list = vibe_router_core::ModelList::parse_body_field(body)?;
    let requested = match body.get("model").and_then(Value::as_str) {
        // Trimmed like list entries and the multipart model
        // field (wave 49 audit).
        Some(model) if !model.trim().is_empty() => model.trim().to_string(),
        _ => list
            .as_ref()
            .map(|list| list.primary().to_string())
            .unwrap_or_default(),
    };
    // Wave 75 batch A: `models[]`/`fallbacks` entries reject
    // control characters; the plain `model` string did not,
    // on any surface sharing this ingress. Same verdict.
    if requested.chars().any(char::is_control) {
        return Err("`model` is not a model string".to_string());
    }
    Ok((requested, list))
}

/// Anthropic-surface ingress: the same list parse as every
/// JSON surface ([`parse_model_list_ingress`] handles both
/// the `models[]` and `fallbacks` spellings since the wave
/// 68 audit); kept as the named entry the Anthropic
/// handlers call.
fn parse_anthropic_model_ingress(
    body: &Value,
) -> Result<(String, Option<vibe_router_core::ModelList>), String> {
    parse_model_list_ingress(body)
}

/// Apply a parsed Anthropic-surface list to the ingress
/// body: exactly [`apply_model_list_ingress`] (which strips
/// both `models` and `fallbacks` since wave 68).
fn apply_anthropic_model_ingress(body: &mut Value, list: &Option<vibe_router_core::ModelList>) {
    apply_model_list_ingress(body, list);
}

/// Apply a parsed `models[]` list to the ingress body:
/// remove the client's `models` field (the router enforces
/// the list itself; forwarding it would let an upstream
/// apply its own reading, and toward native shapes it would
/// surface as a dropped field) and materialise `model` as
/// `models[0]` when the client sent only the list, so
/// translators, the cache key, and echo all see the primary
/// exactly as if it had been sent directly. With no list, a
/// whitespace `model` still normalizes to its trimmed form
/// in the body (wave 50 audit L1).
fn apply_model_list_ingress(body: &mut Value, list: &Option<vibe_router_core::ModelList>) {
    if let Some(obj) = body.as_object_mut() {
        obj.remove("models");
        // `fallbacks` likewise (wave 68 audit): router-
        // enforced on every JSON surface, so the client's
        // field (including an unset `null`/`[]` spelling,
        // which asked for nothing) never forwards for an
        // upstream to reinterpret.
        obj.remove("fallbacks");
        // A client-supplied internal marker never survives
        // ingress either (the `_vibe_*` strip covers chat;
        // the translated surfaces rebuild the body, and side
        // surfaces retain-strip — this is the belt to those
        // braces, before the server injects its own).
        obj.remove("_vibe_models");
    }
    if let Some(list) = list {
        // Materialise (or normalize a whitespace spelling of)
        // the primary, so translators/cache/echo see exactly
        // `models[0]`.
        body["model"] = Value::String(list.primary().to_string());
    } else if let Some(model) = body.get("model").and_then(Value::as_str) {
        // A plain whitespace `model` with no list normalizes
        // to the trimmed id in the body itself (wave 50
        // audit L1): the requested string was already
        // trimmed, but the untrimmed body routed, keyed the
        // cache, and forwarded upstream.
        let trimmed = model.trim();
        if trimmed != model {
            body["model"] = Value::String(trimmed.to_string());
        }
    }
}

/// Inject (or remove) the internal `_vibe_models` marker
/// carrying the client's fallback list (canonical form;
/// part of the cache key — a different list is a different
/// routing request — stripped before any upstream send).
fn inject_model_list_marker(body: &mut Value, list: &Option<vibe_router_core::ModelList>) {
    match list {
        Some(list) => body["_vibe_models"] = Value::String(list.canonical()),
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("_vibe_models");
            }
        }
    }
}

/// The pre-cache opt-in check: a `models[]` list while
/// `strategy.allow_client_model_lists` is off is a loud 400
/// naming the switch, answered before any cache lookup so a
/// cached list answer cannot outlive the opt-in being
/// turned off. The driver re-checks against the snapshot it
/// routes through.
fn model_list_disabled(
    list: &Option<vibe_router_core::ModelList>,
    policy: &vibe_router_routing::Policy,
) -> bool {
    list.is_some() && !policy.allow_client_model_lists
}

/// Apply a `:nitro` / `:floor` model suffix (wave 66 batch
/// B) at ingress, after `apply_model_list_ingress` has
/// materialised `body["model"]` and the provider
/// preference has been parsed. Returns the model string
/// routing resolves (the base model when a suffix applied,
/// the requested string otherwise), the preference with
/// the suffix's sort merged in, and the `models[]` list
/// with a suffixed primary swapped for its base. The
/// caller keeps the originally requested string for echo,
/// usage, and the cache key's requested-name component, so
/// a suffixed request never shares a cache entry or an
/// echo with the base spelling, while `body["model"]`, the
/// canonical preference marker, and the list marker all
/// carry the base + sort the driver enforces — every hard
/// gate downstream applies exactly as for the spelled-out
/// `provider.sort`.
///
/// Semantics, defined here once for every surface:
/// - An exact addressable name wins over the suffix
///   reading: a declared `provider/model:nitro`, a combo
///   or alias literally named `x:floor`, and a passthrough
///   provider's upstream id keep their literal meaning
///   (and a passthrough `:nitro` reaches the upstream that
///   defines it). Only a suffixed string that names
///   nothing exactly is read as base + sort.
/// - The base must itself be an exact addressable name
///   (combo, alias, `auto` ladder, same-model group, or
///   concrete `provider/model`): an unknown base is a
///   loud 404 naming the suffixed request and the base,
///   answered before any cache lookup or upstream contact
///   — never a silent route to a near match. The suffix
///   sorts only the base's own resolved chain; it never
///   widens to other providers of the same model (address
///   the same-model combo for that), and on a concrete
///   single candidate it is inert, exactly like
///   `provider.sort` on one candidate.
/// - Suffixes do not chain: `x:nitro:floor` whose base
///   `x:nitro` names nothing exactly is a loud 400 (when
///   `x:nitro` is a literal combo, the outer suffix sorts
///   that combo, like any base).
/// - A conflicting spelled-out `provider.sort` is a loud
///   400; the identical sort is redundant and accepted
///   (see `ProviderPreference::with_model_sort_suffix`).
///   `order`/`only`/`ignore`, the soft latency/throughput
///   preferences, data policy, and price ceiling compose
///   exactly as they compose with `provider.sort`.
/// - `models[]`: the suffix may ride `model`/`models[0]`
///   (they must still match exactly) and then sorts inside
///   each entry's segment, like `provider.sort` — list
///   order still bounds it. A suffix on a fallback entry
///   (`models[1..]`) that names nothing exactly is a loud
///   400: there is no per-entry sort, and silently
///   applying or dropping it would misstate the ranking
///   the client wrote.
fn apply_model_suffix_ingress(
    state: &AppState,
    body: &mut Value,
    requested_model: &str,
    provider_pref: Option<vibe_router_core::ProviderPreference>,
    model_list: Option<vibe_router_core::ModelList>,
) -> Result<
    (
        String,
        Option<vibe_router_core::ProviderPreference>,
        Option<vibe_router_core::ModelList>,
    ),
    RouterError,
> {
    if let Some(list) = &model_list {
        for (rank, entry) in list.entries().iter().enumerate().skip(1) {
            if vibe_router_core::ModelSortSuffix::parse(entry).is_some()
                && !state.registry.has_exact_model_name(entry)
            {
                return Err(RouterError::BadRequest(format!(
                    "fallback entry `{entry}` (list position {rank}) carries a \
                     `:nitro`/`:floor` suffix: a sort suffix may only ride \
                     `model`/`models[0]` (it then sorts inside each entry's \
                     chain, like `provider.sort`); drop the suffix from the \
                     fallback entry"
                )));
            }
        }
    }
    let Some((base, suffix)) = vibe_router_core::ModelSortSuffix::parse(requested_model) else {
        return Ok((requested_model.to_string(), provider_pref, model_list));
    };
    if state.registry.has_exact_model_name(requested_model) {
        // Literal declared name: not a sort instruction.
        return Ok((requested_model.to_string(), provider_pref, model_list));
    }
    if vibe_router_core::ModelSortSuffix::parse(base).is_some()
        && !state.registry.has_exact_model_name(base)
    {
        return Err(RouterError::BadRequest(format!(
            "`model` `{requested_model}` chains sort suffixes: `:nitro` and \
             `:floor` do not compose; send one suffix on the base model"
        )));
    }
    if !state.registry.has_exact_model_name(base) {
        return Err(RouterError::ModelNotFound {
            requested: requested_model.to_string(),
            detail: format!(
                "base model `{base}` (before the `:{}` sort suffix) is not a \
                 configured combo, alias, or `provider/model`; the suffix \
                 sorts the base model's own chain and cannot create one",
                suffix.as_str()
            ),
        });
    }
    let provider_pref = vibe_router_core::ProviderPreference::with_model_sort_suffix(
        provider_pref,
        suffix,
        requested_model,
    )
    .map_err(RouterError::BadRequest)?;
    let model_list = model_list.map(|list| list.with_primary(base));
    body["model"] = Value::String(base.to_string());
    Ok((base.to_string(), Some(provider_pref), model_list))
}

fn inject_price_ceiling_marker(
    body: &mut Value,
    operator_ceiling: &vibe_router_core::PriceCeiling,
    client_ceiling: &vibe_router_core::PriceCeiling,
) {
    strip_provider_max_price(body);
    let effective = operator_ceiling.tightened(client_ceiling);
    match (!effective.is_empty()).then(|| effective.canonical()) {
        Some(marker) => body["_vibe_max_price"] = Value::String(marker),
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("_vibe_max_price");
            }
        }
    }
}

/// Transparency headers for an affinity-active routed
/// response (with the short `x-vr-` alias, like the other
/// telemetry headers): what affinity did — `hit`, `promoted`,
/// `failed`, `miss`, or `blocked`. Absent when affinity did not
/// engage, on cache hits (no routing happened), and on
/// early-committed streams (the outcome is unknown when
/// headers are sent; the usage row's explanation still
/// carries it).
fn attach_affinity_headers(
    resp: &mut Response,
    explain: &Option<vibe_router_routing::RouteExplanation>,
) {
    if let Some(affinity) = explain.as_ref().and_then(|e| e.affinity) {
        let value = HeaderValue::from_static(affinity.outcome.as_str());
        resp.headers_mut()
            .insert("x-vibe-router-affinity", value.clone());
        resp.headers_mut().insert("x-vr-affinity", value);
    }
}

/// `Cache-Control: no-cache` / `no-store` bypasses the prompt
/// cache. Directive names are case-insensitive (wave 39
/// audit L6: `No-Store` used to read as a cache hit). It is
/// NOT a judge retry: it must not rotate candidates past the
/// primary.
fn cache_bypass_requested(headers: &axum::http::HeaderMap) -> bool {
    // Cache-Control is a list header: every line counts
    // (wave 77 batch B — first-wins meant a `no-store`
    // in a second line never bypassed).
    headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().is_ok_and(|s| {
            s.split(',').any(|directive| {
                let directive = directive.trim();
                directive.eq_ignore_ascii_case("no-cache")
                    || directive.eq_ignore_ascii_case("no-store")
            })
        })
    })
}

/// Range verdict for one stated sampling field (wave 78
/// batch B): the ingress validators were type-only, so a
/// value invalid in the source dialect (`temperature:
/// -5`, `top_p: 7`) clamped silently toward Anthropic or
/// forwarded raw to burn attempts on OpenAI/Gemini/Ollama
/// candidates. `None` when absent/null (unset) or inside
/// `lo..=hi`; the documented cross-dialect clamp (chat
/// temperature 1..=2 toward Anthropic's 1.0) stays.
fn sampling_range_error(body: &Value, field: &str, lo: f64, hi: f64) -> Option<String> {
    let value = body.get(field).filter(|v| !v.is_null())?;
    let Some(number) = value.as_f64() else {
        return Some(format!("`{field}` must be a number"));
    };
    if !(lo..=hi).contains(&number) {
        let bound = |b: f64| {
            if b.fract() == 0.0 {
                format!("{}", b as i64)
            } else {
                format!("{b}")
            }
        };
        return Some(format!(
            "`{field}` must be a number between {} and {}",
            bound(lo),
            bound(hi)
        ));
    }
    None
}

/// Local shape check for an OpenAI chat body, before routing: the
/// fields the router itself interprets (`messages`, `stream`) must
/// have the types every dialect agrees on. Anything else used to be
/// forwarded to an upstream to reject in its own words — burning an
/// attempt and surfacing upstream phrasing for a client error — or,
/// for `stream: "yes"`, silently reinterpreted as non-streaming.
/// Wave 75 batch A: the known consumed sampling/tool fields are
/// checked too — the native converters read them with
/// `as_u64`/`as_f64`/`as_bool`, so a wrong-typed value vanished
/// toward Anthropic/Gemini/Ollama upstreams (`max_tokens: "10"`
/// became a fabricated 4096 or uncapped, `tools: "bogus"`
/// dropped) instead of the loud 400 an OpenAI upstream would
/// have given. `null` means unset for these fields, as the
/// converters already read it. Wave 77 batch A extends the
/// same rule to the role allowlist, known content parts,
/// the legacy `function_call`, `stop`, `response_format`,
/// and tool-call `arguments` shapes. Unknown fields/parts
/// stay forwarded verbatim: this is a passthrough gateway.
/// An empty `messages` array is accepted, as before;
/// some upstreams serve it.
fn validate_chat_shape(body: &Value) -> Option<String> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Some("`messages` is required and must be an array".into());
    };
    if let Some(i) = messages.iter().position(|m| !m.is_object()) {
        return Some(format!("`messages[{i}]` must be an object"));
    }
    // `stream: null` spells unset (wave 78 batch B, the
    // Responses reading on every surface; the driver
    // reads it as false).
    if body
        .get("stream")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Some("`stream` must be a boolean".into());
    }
    // Wrong-typed consumed fields: loud, naming the field.
    let present = |field: &str| body.get(field).filter(|v| !v.is_null());
    for field in ["max_tokens", "max_completion_tokens", "top_k"] {
        if present(field).is_some_and(|v| v.as_u64().is_none()) {
            return Some(format!("`{field}` must be a non-negative integer"));
        }
    }
    // Source-dialect ranges (wave 78 batch B): OpenAI
    // chat temperature 0..=2, top_p 0..=1, penalties
    // -2..=2. `repetition_penalty` has no single
    // source-dialect range, so it stays type-only.
    for (field, lo, hi) in [
        ("temperature", 0.0, 2.0),
        ("top_p", 0.0, 1.0),
        ("frequency_penalty", -2.0, 2.0),
        ("presence_penalty", -2.0, 2.0),
    ] {
        if let Some(message) = sampling_range_error(body, field, lo, hi) {
            return Some(message);
        }
    }
    if present("repetition_penalty").is_some_and(|v| !v.is_number()) {
        return Some("`repetition_penalty` must be a number".into());
    }
    // Chat `n` was unvalidated (wave 78 batch B): `n: 0`,
    // `n: -1`, and `n: "2"` forwarded for an upstream to
    // reject or reinterpret.
    if present("n").is_some_and(|v| v.as_u64().is_none_or(|n| n == 0)) {
        return Some("`n` must be a positive integer".into());
    }
    if present("parallel_tool_calls").is_some_and(|v| !v.is_boolean()) {
        return Some("`parallel_tool_calls` must be a boolean".into());
    }
    if present("seed").is_some_and(|v| v.as_i64().is_none() && v.as_u64().is_none()) {
        return Some("`seed` must be an integer".into());
    }
    if present("tools").is_some_and(|v| !v.is_array()) {
        return Some("`tools` must be an array".into());
    }
    // Wave 77 batch A: `stop: 42` and a non-string member
    // dropped toward Anthropic (the converter filtered
    // members), and a malformed `response_format`
    // (`type: 42`, `{}`, a json_schema name/strict of the
    // wrong type) vanished toward native upstreams, which
    // read only the schema. Loud, naming the entry; valid
    // shapes (including an unknown future type spelling,
    // which native converters already refuse loudly and
    // an OpenAI upstream judges itself) are unchanged.
    if let Some(stop) = present("stop") {
        match stop {
            Value::String(_) => {}
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    if !item.is_string() {
                        return Some(format!("`stop[{i}]` must be a string"));
                    }
                }
            }
            _ => return Some("`stop` must be a string or an array of strings".into()),
        }
    }
    if let Some(format) = present("response_format") {
        if !format.is_object() {
            return Some("`response_format` must be an object".into());
        }
        match format.get("type").and_then(Value::as_str) {
            None => return Some("`response_format.type` must be a string".into()),
            Some("json_schema") => {
                let Some(schema) = format.get("json_schema").filter(|v| !v.is_null()) else {
                    return Some("`response_format.json_schema` must be an object".into());
                };
                if !schema.is_object() {
                    return Some("`response_format.json_schema` must be an object".into());
                }
                for field in ["name", "description"] {
                    if schema
                        .get(field)
                        .filter(|v| !v.is_null())
                        .is_some_and(|v| !v.is_string())
                    {
                        return Some(format!(
                            "`response_format.json_schema.{field}` must be a string"
                        ));
                    }
                }
                if schema
                    .get("strict")
                    .filter(|v| !v.is_null())
                    .is_some_and(|v| !v.is_boolean())
                {
                    return Some("`response_format.json_schema.strict` must be a boolean".into());
                }
                if schema
                    .get("schema")
                    .filter(|v| !v.is_null())
                    .is_some_and(|v| !v.is_object())
                {
                    return Some("`response_format.json_schema.schema` must be an object".into());
                }
            }
            Some(_) => {}
        }
    }
    // Wave 76 batch B (hostile hunt): nested known fields
    // defaulted silently toward Anthropic/Gemini/Ollama
    // upstreams — `content: 42` became an empty turn, a
    // tool `description: 42` became empty, `strict: "yes"`
    // dropped. Wrong types are loud, naming the entry;
    // unknown fields/parts stay forwarded verbatim.
    for (i, message) in messages.iter().enumerate() {
        // Wave 77 batch A: an unknown, padded, or
        // case-variant role demoted to `user` toward
        // Anthropic. Allowlist exactly the roles every
        // converter (Anthropic/Gemini/Ollama) and the
        // OpenAI shape support.
        match message.get("role").and_then(Value::as_str) {
            Some("system" | "developer" | "user" | "assistant" | "tool" | "function") => {}
            _ => {
                return Some(format!(
                    "`messages[{i}].role` must be one of \
                     `system`/`developer`/`user`/`assistant`/`tool`/`function`"
                ));
            }
        }
        match message.get("content") {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(Value::Array(parts)) => {
                for (j, part) in parts.iter().enumerate() {
                    if !part.is_object() {
                        return Some(format!("`messages[{i}].content[{j}]` must be an object"));
                    }
                    // Wave 77 batch A: the same silent drop
                    // for `input_text`/`output_text` text and
                    // `refusal` parts, and an `input_audio`
                    // format/data of the wrong type (Gemini
                    // fabricated a `wav` default).
                    match part.get("type").and_then(Value::as_str) {
                        Some("text" | "input_text" | "output_text")
                            if !part.get("text").is_some_and(Value::is_string) =>
                        {
                            return Some(format!(
                                "`messages[{i}].content[{j}].text` must be a string"
                            ));
                        }
                        Some("refusal") if !part.get("refusal").is_some_and(Value::is_string) => {
                            return Some(format!(
                                "`messages[{i}].content[{j}].refusal` must be a string"
                            ));
                        }
                        Some("input_audio") => {
                            let label = format!("messages[{i}].content[{j}]");
                            let Some(audio) = part.get("input_audio").filter(|v| !v.is_null())
                            else {
                                return Some(format!("`{label}.input_audio` must be an object"));
                            };
                            if !audio.is_object() {
                                return Some(format!("`{label}.input_audio` must be an object"));
                            }
                            for field in ["data", "format"] {
                                if !audio.get(field).is_some_and(Value::is_string) {
                                    return Some(format!(
                                        "`{label}.input_audio.{field}` must be a string"
                                    ));
                                }
                                // The flat Responses spelling
                                // beside a nested object is a
                                // known field too: a wrong type
                                // must not vanish.
                                if part
                                    .get(field)
                                    .filter(|v| !v.is_null())
                                    .is_some_and(|v| !v.is_string())
                                {
                                    return Some(format!("`{label}.{field}` must be a string"));
                                }
                            }
                        }
                        _ => {}
                    }
                    if part.get("type").and_then(Value::as_str) == Some("image_url")
                        && part
                            .get("image_url")
                            .is_some_and(|v| !v.is_object() && !v.is_string() && !v.is_null())
                    {
                        return Some(format!(
                            "`messages[{i}].content[{j}].image_url` must be an object"
                        ));
                    }
                }
            }
            Some(_) => {
                return Some(format!(
                    "`messages[{i}].content` must be a string or an array of content parts"
                ));
            }
        }
        if message
            .get("reasoning_content")
            .filter(|v| !v.is_null())
            .is_some_and(|v| !v.is_string())
        {
            return Some(format!(
                "`messages[{i}].reasoning_content` must be a string"
            ));
        }
        if message
            .get("refusal")
            .filter(|v| !v.is_null())
            .is_some_and(|v| !v.is_string())
        {
            return Some(format!("`messages[{i}].refusal` must be a string"));
        }
        // Wave 77 batch A: the legacy `function_call` of
        // the wrong type (or with a wrong-typed name)
        // vanished toward native upstreams, and a scalar/
        // array/bool `arguments` was wrapped as a
        // fabricated `{"value": …}` input. String and
        // object arguments stay accepted (object tolerance
        // is by design).
        if let Some(call) = message.get("function_call").filter(|v| !v.is_null()) {
            if !call.is_object() {
                return Some(format!("`messages[{i}].function_call` must be an object"));
            }
            if !call
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
            {
                return Some(format!(
                    "`messages[{i}].function_call.name` must be a non-empty string"
                ));
            }
            if call
                .get("arguments")
                .filter(|v| !v.is_null())
                .is_some_and(|v| !v.is_string() && !v.is_object())
            {
                return Some(format!(
                    "`messages[{i}].function_call.arguments` must be a string or an object"
                ));
            }
        }
        if let Some(tool_calls) = message.get("tool_calls").filter(|v| !v.is_null()) {
            let Some(tool_calls) = tool_calls.as_array() else {
                return Some(format!("`messages[{i}].tool_calls` must be an array"));
            };
            for (j, call) in tool_calls.iter().enumerate() {
                if !call.is_object() {
                    return Some(format!("`messages[{i}].tool_calls[{j}]` must be an object"));
                }
                if call
                    .get("id")
                    .filter(|v| !v.is_null())
                    .is_some_and(|v| !v.is_string())
                {
                    return Some(format!(
                        "`messages[{i}].tool_calls[{j}].id` must be a string"
                    ));
                }
                if let Some(function) = call.get("function").filter(|v| !v.is_null()) {
                    if !function.is_object() {
                        return Some(format!(
                            "`messages[{i}].tool_calls[{j}].function` must be an object"
                        ));
                    }
                    if function
                        .get("name")
                        .filter(|v| !v.is_null())
                        .is_some_and(|v| !v.is_string())
                    {
                        return Some(format!(
                            "`messages[{i}].tool_calls[{j}].function.name` must be a string"
                        ));
                    }
                    // Wave 77 batch A: scalar/array/bool
                    // arguments fabricated a `{"value": …}`
                    // input toward native upstreams.
                    if function
                        .get("arguments")
                        .filter(|v| !v.is_null())
                        .is_some_and(|v| !v.is_string() && !v.is_object())
                    {
                        return Some(format!(
                            "`messages[{i}].tool_calls[{j}].function.arguments` \
                             must be a string or an object"
                        ));
                    }
                }
            }
        }
    }
    if let Some(tools) = present("tools").and_then(Value::as_array) {
        for (i, tool) in tools.iter().enumerate() {
            if !tool.is_object() {
                return Some(format!("`tools[{i}]` must be an object"));
            }
            if tool
                .get("type")
                .filter(|v| !v.is_null())
                .is_some_and(|v| !v.is_string())
            {
                return Some(format!("`tools[{i}].type` must be a string"));
            }
            if let Some(function) = tool.get("function").filter(|v| !v.is_null()) {
                if !function.is_object() {
                    return Some(format!("`tools[{i}].function` must be an object"));
                }
                for field in ["name", "description"] {
                    if function
                        .get(field)
                        .filter(|v| !v.is_null())
                        .is_some_and(|v| !v.is_string())
                    {
                        return Some(format!("`tools[{i}].function.{field}` must be a string"));
                    }
                }
                if function
                    .get("parameters")
                    .filter(|v| !v.is_null())
                    .is_some_and(|v| !v.is_object())
                {
                    return Some(format!(
                        "`tools[{i}].function.parameters` must be an object"
                    ));
                }
                if function
                    .get("strict")
                    .filter(|v| !v.is_null())
                    .is_some_and(|v| !v.is_boolean())
                {
                    return Some(format!("`tools[{i}].function.strict` must be a boolean"));
                }
            }
        }
    }
    // Shared tool_choice validation: required/any/named with no
    // declared tools (or an undeclared named tool) is a local
    // 400 on this surface too, never a silent `auto` upstream.
    if let Err(message) = vibe_router_translate::validate_canonical_tool_choice(body) {
        return Some(message);
    }
    None
}

/// Local shape check for an Anthropic messages body: the known
/// fields the translator interprets, when present. The translator
/// reads them with `as_bool`/`as_u64`/`as_f64`/`as_array`, so a
/// wrong-typed value used to vanish silently — a capped request
/// served uncapped, a stream served whole, `system: 42` dropping
/// the entire system prompt, an unknown `tool_choice.type`
/// dropping the constraint to auto, sampling knobs ignored.
/// Unknown top-level fields stay allowed (forward compatibility:
/// a newer Anthropic field must not 400 here). (`messages` itself
/// is validated by the translator, and a missing `max_tokens`
/// stays allowed: OpenAI-format upstreams do not need one.)
/// `max_tokens: 0` is the one zero allowed — Anthropic's cache
/// pre-warm spelling, on this surface only (an OpenAI chat or
/// Responses zero keeps its existing handling) — and only in a
/// compatible combination: stream/thinking/structured-output/
/// forced-tool-choice pre-warms refuse locally here, before any
/// candidate is contacted.
fn validate_anthropic_shape(body: &Value) -> Option<String> {
    // Null spells unset for the known fields below (wave
    // 78 batch B: `max_tokens` / sampling /
    // `stop_sequences` / `tool_choice` nulls were 400s
    // while missing was allowed and the translator reads
    // them as absent; `stream: null` likewise).
    if body
        .get("stream")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Some("`stream` must be a boolean".into());
    }
    if let Some(max_tokens) = body.get("max_tokens").filter(|v| !v.is_null()) {
        match max_tokens.as_u64() {
            None => return Some("`max_tokens` must be a positive integer".into()),
            Some(0) => {
                if let Some(message) = vibe_router_translate::anthropic_prewarm_error(body) {
                    return Some(message);
                }
            }
            Some(_) => {}
        }
    }
    // `system: null` spells unset, like `tools: null`
    // (wave 77 batch B: the two surfaces disagreed, and
    // this one rejected the null the translator reads
    // as absent).
    if let Some(system) = body.get("system").filter(|v| !v.is_null()) {
        if !system.is_string() && !system.is_array() {
            return Some("`system` must be a string or an array of content blocks".into());
        }
    }
    if let Some(choice) = body.get("tool_choice").filter(|v| !v.is_null()) {
        // The translator also accepts the string spellings
        // (`auto`/`any`/`required`/`none`); anything else it would
        // drop to auto, so reject it here instead.
        let valid = match choice.as_str() {
            Some(kind) => matches!(kind, "auto" | "any" | "required" | "none"),
            None => match choice.get("type").and_then(Value::as_str) {
                Some("auto" | "any" | "none") => true,
                Some("tool") => choice
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty()),
                _ => false,
            },
        };
        if !valid {
            return Some(
                "`tool_choice` must be an object with `type` one of \
                 `auto`/`any`/`tool`/`none` (`tool` requires a `name`)"
                    .into(),
            );
        }
    }
    // Anthropic ranges are 0..=1 for both (wave 78 batch
    // B); a chat temperature of 1..=2 still clamps toward
    // Anthropic in the converter, but a value stated in
    // Anthropic dialect outside 0..=1 is loud here.
    for field in ["temperature", "top_p"] {
        if let Some(message) = sampling_range_error(body, field, 0.0, 1.0) {
            return Some(message);
        }
    }
    if body
        .get("top_k")
        .filter(|v| !v.is_null())
        .is_some_and(|v| v.as_u64().is_none())
    {
        return Some("`top_k` must be a non-negative integer".into());
    }
    if let Some(stop) = body.get("stop_sequences").filter(|v| !v.is_null()) {
        let valid = stop
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
        if !valid {
            return Some("`stop_sequences` must be an array of strings".into());
        }
    }
    validate_anthropic_nested(body)
}

/// Nested Anthropic shape (wave 75 batch A): the entries the
/// translator interprets inside `system[]` / `messages[]`.
/// Malformed entries used to drop silently — a system text
/// block with `text: 42` vanished, `messages: [42]` became
/// an empty user turn, a bogus role forwarded, one bad text
/// block in a mixed turn dropped — so each is a loud 400
/// naming its entry. Wave 77 batch A extends this to
/// image/document `source` shapes (a `data: 42` became an
/// empty file, a missing media_type a fabricated
/// `image/png`), recursing into `tool_result.content`, a
/// content-source document's nested blocks, and `system[]`.
/// Valid shapes keep working, including verbatim-preserved
/// unknown blocks and future source types with a sane shape
/// (a source object with a string `type`); a wrong-typed
/// known field is loud even on a future source type.
/// Shared by `/v1/messages` (via
/// [`validate_anthropic_shape`]) and `count_tokens`.
fn validate_anthropic_nested(body: &Value) -> Option<String> {
    fn validate_media_block(block: &Value, label: &str) -> Option<String> {
        for field in ["title", "context"] {
            if block
                .get(field)
                .is_some_and(|v| !v.is_string() && !v.is_null())
            {
                return Some(format!("`{label}.{field}` must be a string"));
            }
        }
        let Some(source) = block.get("source").filter(|v| !v.is_null()) else {
            return Some(format!("`{label}.source` must be an object"));
        };
        if !source.is_object() {
            return Some(format!("`{label}.source` must be an object"));
        }
        let Some(kind) = source.get("type").and_then(Value::as_str) else {
            return Some(format!("`{label}.source.type` must be a string"));
        };
        // Known fields of the wrong type are loud on every
        // source type, future ones included: the translator
        // reads them with `as_str` and would drop them.
        for field in ["media_type", "data", "url", "file_id", "text"] {
            if source
                .get(field)
                .is_some_and(|v| !v.is_string() && !v.is_null())
            {
                return Some(format!("`{label}.source.{field}` must be a string"));
            }
        }
        if source
            .get("content")
            .is_some_and(|v| !v.is_array() && !v.is_null())
        {
            return Some(format!(
                "`{label}.source.content` must be an array of content blocks"
            ));
        }
        // Required fields per known source type. A `text`
        // document source carries its text in `data`
        // (Anthropic's spelling); `media_type` there is
        // optional and defaults in translation, unlike
        // `base64`, where a missing media type fabricated
        // one. An unknown future type requires nothing
        // beyond the sane shape checked above.
        let required: &[&str] = match kind {
            "base64" => &["media_type", "data"],
            "url" => &["url"],
            "text" => &["data"],
            "file" => &["file_id"],
            "content" => &["content"],
            _ => &[],
        };
        for field in required {
            let valid = if *field == "content" {
                source.get(field).is_some_and(Value::is_array)
            } else {
                source.get(field).is_some_and(Value::is_string)
            };
            if !valid {
                let shape = if *field == "content" {
                    "an array of content blocks"
                } else {
                    "a string"
                };
                return Some(format!("`{label}.source.{field}` must be {shape}"));
            }
        }
        if kind == "content" {
            if let Some(blocks) = source.get("content").and_then(Value::as_array) {
                return validate_blocks(blocks, &format!("{label}.source.content"));
            }
        }
        None
    }
    fn validate_blocks(blocks: &[Value], label: &str) -> Option<String> {
        for (i, block) in blocks.iter().enumerate() {
            let label = format!("{label}[{i}]");
            let bad = match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if !block.get("text").is_some_and(Value::is_string) {
                        Some(format!("`{label}.text` must be a string"))
                    } else {
                        None
                    }
                }
                Some("image" | "document") => validate_media_block(block, &label),
                Some("thinking") => {
                    if !block.get("thinking").is_some_and(Value::is_string) {
                        Some(format!("`{label}.thinking` must be a string"))
                    } else if block
                        .get("signature")
                        .is_some_and(|v| !v.is_string() && !v.is_null())
                    {
                        Some(format!("`{label}.signature` must be a string"))
                    } else {
                        None
                    }
                }
                Some("tool_use") => {
                    if !block
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty())
                    {
                        Some(format!("`{label}.id` must be a non-empty string"))
                    } else if !block
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty())
                    {
                        Some(format!("`{label}.name` must be a non-empty string"))
                    } else if block
                        .get("input")
                        .is_some_and(|v| !v.is_object() && !v.is_null())
                    {
                        Some(format!("`{label}.input` must be an object"))
                    } else {
                        None
                    }
                }
                Some("tool_result") => {
                    if !block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty())
                    {
                        Some(format!("`{label}.tool_use_id` must be a non-empty string"))
                    } else if block
                        .get("is_error")
                        .is_some_and(|v| !v.is_boolean() && !v.is_null())
                    {
                        Some(format!("`{label}.is_error` must be a boolean"))
                    } else if block
                        .get("content")
                        .is_some_and(|v| !v.is_string() && !v.is_array() && !v.is_null())
                    {
                        Some(format!(
                            "`{label}.content` must be a string or an array \
                             of content blocks"
                        ))
                    } else if let Some(nested) = block.get("content").and_then(Value::as_array) {
                        validate_blocks(nested, &format!("{label}.content"))
                    } else {
                        None
                    }
                }
                Some("search_result") => block
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|nested| validate_blocks(nested, &format!("{label}.content"))),
                _ => None,
            };
            if let Some(message) = bad {
                return Some(message);
            }
        }
        None
    }
    if let Some(system) = body.get("system").and_then(Value::as_array) {
        if let Some(message) = validate_blocks(system, "system") {
            return Some(message);
        }
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for (i, message) in messages.iter().enumerate() {
            if !message.is_object() {
                return Some(format!("`messages[{i}]` must be an object"));
            }
            match message.get("role").and_then(Value::as_str) {
                Some("user" | "assistant") => {}
                _ => {
                    return Some(format!(
                        "`messages[{i}].role` must be `user` or `assistant`"
                    ));
                }
            }
            // Wave 76 batch B: a wrong-typed `content`
            // became an empty turn; known blocks with
            // wrong-typed known fields defaulted (a
            // tool_use without a string name, a tool_result
            // `is_error: "yes"` read as not-an-error).
            // Unknown block types stay verbatim.
            match message.get("content") {
                Some(Value::String(_)) | None => {}
                Some(Value::Array(blocks)) => {
                    if let Some(message) =
                        validate_blocks(blocks, &format!("messages[{i}].content"))
                    {
                        return Some(message);
                    }
                }
                Some(_) => {
                    return Some(format!(
                        "`messages[{i}].content` must be a string or an array of \
                         content blocks"
                    ));
                }
            }
        }
    }
    // Wave 76 batch B: `thinking` / `output_config` / tool
    // definitions — wrong-typed known nested fields
    // vanished toward OpenAI-shaped upstreams (a string
    // `budget_tokens` mapped no effort, `effort: 42`
    // dropped, a tool `description: 42` became empty,
    // `strict: "yes"` dropped). Unknown spellings of
    // string fields (a future thinking type or effort
    // level) are not wrong types: they stay verbatim and
    // the translator requires Anthropic format for them.
    fn present(value: Option<&Value>) -> Option<&Value> {
        value.filter(|v| !v.is_null())
    }
    if let Some(thinking) = present(body.get("thinking")) {
        if !thinking.is_object() {
            return Some("`thinking` must be an object".into());
        }
        if present(thinking.get("type")).is_some_and(|v| !v.is_string()) {
            return Some("`thinking.type` must be a string".into());
        }
        if present(thinking.get("budget_tokens")).is_some_and(|v| v.as_u64().is_none_or(|n| n == 0))
        {
            return Some("`thinking.budget_tokens` must be a positive integer".into());
        }
        if present(thinking.get("display")).is_some_and(|v| !v.is_string()) {
            return Some("`thinking.display` must be a string".into());
        }
        // Anthropic requires the budget for enabled thinking
        // (wave 77 batch C); absent, it degraded silently.
        if thinking.get("type").and_then(Value::as_str) == Some("enabled")
            && present(thinking.get("budget_tokens")).is_none()
        {
            return Some(
                "`thinking.budget_tokens` is required when `thinking.type` is `enabled`".into(),
            );
        }
    }
    if let Some(tier) = present(body.get("service_tier")) {
        if tier.as_str().is_none_or(|t| t.trim().is_empty()) {
            return Some("`service_tier` must be a non-empty string".into());
        }
    }
    if let Some(output_config) = present(body.get("output_config")) {
        if !output_config.is_object() {
            return Some("`output_config` must be an object".into());
        }
        if present(output_config.get("effort")).is_some_and(|v| !v.is_string()) {
            return Some("`output_config.effort` must be a string".into());
        }
        if let Some(format) = present(output_config.get("format")) {
            if !format.is_object() {
                return Some("`output_config.format` must be an object".into());
            }
            if present(format.get("type")).is_some_and(|v| !v.is_string()) {
                return Some("`output_config.format.type` must be a string".into());
            }
            if format.get("type").and_then(Value::as_str) == Some("json_schema")
                && !format.get("schema").is_some_and(Value::is_object)
            {
                return Some(
                    "`output_config.format.schema` must be an object for \
                     json_schema format"
                        .into(),
                );
            }
        }
    }
    if let Some(tools) = present(body.get("tools")) {
        let Some(tools) = tools.as_array() else {
            return Some("`tools` must be an array".into());
        };
        for (i, tool) in tools.iter().enumerate() {
            if !tool.is_object() {
                return Some(format!("`tools[{i}]` must be an object"));
            }
            if present(tool.get("type")).is_some_and(|v| !v.is_string()) {
                return Some(format!("`tools[{i}].type` must be a string"));
            }
            if present(tool.get("description")).is_some_and(|v| !v.is_string()) {
                return Some(format!("`tools[{i}].description` must be a string"));
            }
            if present(tool.get("strict")).is_some_and(|v| !v.is_boolean()) {
                return Some(format!("`tools[{i}].strict` must be a boolean"));
            }
            if present(tool.get("input_schema")).is_some_and(|v| !v.is_object()) {
                return Some(format!("`tools[{i}].input_schema` must be an object"));
            }
            if present(tool.get("cache_control")).is_some_and(|v| !v.is_object()) {
                return Some(format!("`tools[{i}].cache_control` must be an object"));
            }
            if present(tool.get("defer_loading")).is_some_and(|v| !v.is_boolean()) {
                return Some(format!("`tools[{i}].defer_loading` must be a boolean"));
            }
            if present(tool.get("allowed_callers")).is_some_and(|v| {
                v.as_array()
                    .is_none_or(|items| !items.iter().all(Value::is_string))
            }) {
                return Some(format!(
                    "`tools[{i}].allowed_callers` must be an array of strings"
                ));
            }
        }
    }
    if let Some(choice) = present(body.get("tool_choice")) {
        if present(choice.get("disable_parallel_tool_use")).is_some_and(|v| !v.is_boolean()) {
            return Some("`tool_choice.disable_parallel_tool_use` must be a boolean".into());
        }
        // Unknown keys vanish toward every upstream; loud
        // instead (wave 77 batch C).
        if let Some(obj) = choice.as_object() {
            for key in obj.keys() {
                if !matches!(key.as_str(), "type" | "name" | "disable_parallel_tool_use") {
                    return Some(format!("unknown `tool_choice` field `{key}`"));
                }
            }
            if present(obj.get("name")).is_some()
                && obj.get("type").and_then(Value::as_str) != Some("tool")
            {
                return Some(
                    "`tool_choice.name` is only valid when `tool_choice.type` is `tool`".into(),
                );
            }
        }
    }
    None
}

/// Local shape check for a Responses body: the known fields the
/// translator interprets, when present. The translator rejects
/// wrong-typed values with a `param` too; this pre-check keeps the
/// handler's contract identical to the other surfaces (shape
/// first, translation second) and catches the fields whose
/// wrong type would otherwise be read as absent. Unknown
/// top-level fields reject in the translator (allowlist,
/// wave 31 M4). Returns `(message, param)`.
fn validate_responses_shape(body: &Value) -> Option<(String, &'static str)> {
    if !body.is_object() {
        return Some(("request body must be a JSON object".into(), ""));
    }
    if body
        .get("stream")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Some(("`stream` must be a boolean".into(), "stream"));
    }
    if body
        .get("instructions")
        .is_some_and(|v| !v.is_string() && !v.is_null())
    {
        return Some(("`instructions` must be a string".into(), "instructions"));
    }
    if let Some(input) = body.get("input").filter(|v| !v.is_null()) {
        if !input.is_string() && !input.is_array() {
            return Some((
                "`input` must be a string or an array of items".into(),
                "input",
            ));
        }
        if let Some(items) = input.as_array() {
            // `input: []` routed zero messages (wave 75
            // batch A): the same loud 400 as absent input.
            if items.is_empty() {
                return Some((
                    "`input` is required and must be a string or an array of items".into(),
                    "input",
                ));
            }
            if let Some(i) = items.iter().position(|item| !item.is_object()) {
                return Some((format!("`input[{i}]` must be an object"), "input"));
            }
        }
    }
    if body
        .get("tools")
        .is_some_and(|v| !v.is_array() && !v.is_null())
    {
        return Some(("`tools` must be an array".into(), "tools"));
    }
    if body
        .get("parallel_tool_calls")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Some((
            "`parallel_tool_calls` must be a boolean".into(),
            "parallel_tool_calls",
        ));
    }
    if let Some(max) = body.get("max_output_tokens").filter(|v| !v.is_null()) {
        if max.as_u64().is_none_or(|n| n == 0) {
            return Some((
                "`max_output_tokens` must be a positive integer".into(),
                "max_output_tokens",
            ));
        }
    }
    for (field, lo, hi) in [("temperature", 0.0, 2.0), ("top_p", 0.0, 1.0)] {
        if let Some(message) = sampling_range_error(body, field, lo, hi) {
            return Some((message, field));
        }
    }
    if body
        .get("store")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Some(("`store` must be a boolean".into(), "store"));
    }
    if body
        .get("background")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Some(("`background` must be a boolean".into(), "background"));
    }
    if let Some(include) = body.get("include").filter(|v| !v.is_null()) {
        let valid = include
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
        if !valid {
            return Some(("`include` must be an array of strings".into(), "include"));
        }
    }
    for field in ["reasoning", "text", "metadata"] {
        if body
            .get(field)
            .is_some_and(|v| !v.is_object() && !v.is_null())
        {
            return Some((format!("`{field}` must be an object"), field));
        }
    }
    None
}

/// OpenAI-shaped 400 for a rejected Responses request, carrying
/// the translator's `param`/`code` (the fields Responses clients
/// branch on) instead of the generic envelope's null param.
fn responses_error(err: &vibe_router_translate::ResponsesError) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": {
            "message": err.message,
            "type": "invalid_request_error",
            "code": err.code,
            "param": err.param
        }})),
    )
        .into_response()
}

/// `POST /v1/chat/completions` — the entire product, one endpoint.
#[allow(clippy::too_many_arguments)]
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    // No query parameters on this POST (wave 77 batch
    // B); auth already ran in the extractor.
    if let Some(err) = reject_unknown_query(&uri, false) {
        return err;
    }
    let trace_id: Option<String> = trace.as_ref().map(|t| t.trace_id().to_string());
    let started = Instant::now();
    // Client-stated request tags (wave 74 batch B):
    // header spelling wins over body `metadata.tags`
    // (validated either way, body forwarded exactly as
    // it arrived); malformed tags, a differing alias
    // pair, or tags while recording is off are a loud
    // 400 here, before any cache lookup or upstream
    // contact. Resolved before the deadline verdict so
    // body tags echo on every later outcome exactly like
    // header tags.
    let tags = match tags.resolve(&body) {
        Ok(tags) => tags,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    // Client deadline (wave 72 batch B): resolved at
    // ingress; a malformed/duplicate header or the
    // operator switch off is a loud 400 here, before any
    // cache lookup or upstream contact.
    let deadline = match deadline {
        Ok(deadline) => deadline,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    // `models[]` fallback list (wave 48): parsed loud at
    // ingress; `models[0]` is the requested model when
    // `model` is absent.
    let (requested_model, model_list) = match parse_model_list_ingress(&body) {
        Ok(pair) => pair,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };

    // Auth already ran in the InferenceAuth extractor, before the
    // body was read. Supports Bearer and X-API-Key.
    if requested_model.trim().is_empty() {
        return error_response(&RouterError::BadRequest(
            "`model` is required and must be a string".into(),
        ));
    }
    if requested_model.len() > MAX_MODEL_NAME_BYTES {
        return error_response(&RouterError::BadRequest(format!(
            "`model` exceeds {MAX_MODEL_NAME_BYTES} bytes"
        )));
    }
    if let Some(message) = validate_chat_shape(&body) {
        return error_response(&RouterError::BadRequest(message));
    }
    // `_vibe_*` fields are router-internal canonical extensions,
    // set only by this server (from headers) or by the Anthropic
    // translator. Strip every client-supplied one at ingress —
    // top level, messages, content parts, tool calls, tool
    // definitions — or a forged `_vibe_anthropic_blocks` /
    // `_vibe_thinking` / `_vibe_anthropic_tool` would be honoured
    // verbatim by an Anthropic-shaped upstream. Before the cache
    // key, so forged markers cannot mint distinct entries either.
    let mut body = body;
    vibe_router_translate::strip_canonical_extensions(&mut body);
    apply_model_list_ingress(&mut body, &model_list);
    // Response healing body plugin: consumed and stripped
    // here, before the cache key and any upstream send; an
    // unknown plugin id or malformed field is a loud 400
    // with zero upstream contact.
    let body_plugins = match parse_plugins(&mut body) {
        Ok(requested) => requested,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };

    // Price ceiling: parse the client's cap (body
    // `provider.max_price` / `x-vibe-max-price` header) at
    // ingress, before transforms; a malformed cap is a loud
    // 400, never silently dropped. Injected as the internal
    // marker beside the data-policy marker below, before
    // the cache key, tightened against the operator floor
    // of the router snapshot this request routes through.
    let client_price_ceiling = match parse_client_price_ceiling(&headers, &body) {
        Ok(ceiling) => ceiling,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    let provider_pref = match vibe_router_core::ProviderPreference::parse_body_field(&body) {
        Ok(pref) => pref,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    // `:nitro` / `:floor` model suffix (wave 66 batch B):
    // base model + merged sort, before transforms/cache.
    // `requested_model` stays the suffixed spelling for
    // echo/usage/cache identity.
    let (routing_model, provider_pref, model_list) = match apply_model_suffix_ingress(
        &state,
        &mut body,
        &requested_model,
        provider_pref,
        model_list,
    ) {
        Ok(triple) => triple,
        Err(err) => return error_response(&err),
    };

    // Caveman mode: resolve (header overrides `[caveman]`) and
    // inject BEFORE the cache key below, so the directive is part
    // of the cached request identity.
    let caveman = match resolve_caveman(&state, &headers) {
        Ok(level) => level,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    apply_caveman_level(&state, &mut body, caveman);

    // RTK compression: resolve (header overrides `[rtk]`) and
    // compress BEFORE the cache key below, after Caveman.
    let rtk = match resolve_rtk(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    let rtk_stats = apply_rtk_config(&state, &mut body, rtk.as_ref());

    // Guardrails: resolve (header `on` opts in; `off` only
    // where the operator allows it — see resolve_guardrails)
    // and scan BEFORE the cache key below, after RTK. A block
    // refuses locally — no cache lookup, no upstream contact,
    // no usage row (like an invalid header value).
    let guardrails = match resolve_guardrails(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    // Response healing: header > body plugin > config.
    // Non-streaming only — healing with `stream: true` is a
    // loud 400 naming the stating surface, never a silent
    // no-op. Resolved before the guardrails scan so the
    // blocked answer below can carry the healed header.
    let healing = match resolve_response_healing(
        &state,
        &headers,
        body_plugins,
        chat_healing_content_mode(&body),
    ) {
        Ok(healing) => healing,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    if healing.enabled && body.get("stream").and_then(Value::as_bool) == Some(true) {
        return error_response(&RouterError::BadRequest(healing_stream_message(&healing)));
    }
    let guardrails_stats = apply_guardrails_config(&state, &mut body, guardrails.as_ref());
    if let Some(stats) = guardrails_stats.filter(|stats| stats.blocked) {
        let mut resp = error_response(&RouterError::BadRequest(guardrails_blocked_message(
            &stats,
            guardrails.as_ref().is_some_and(|c| c.allow_header_override),
        )));
        attach_guardrails_headers(&mut resp, guardrails_stats);
        attach_healing_headers(&mut resp, healing_not_attempted(&healing).as_ref());
        return resp;
    }

    // Cache purge generation BEFORE the router snapshot (see
    // `snapshot_router_with_cache_generation`).
    let (cache_generation, router) =
        snapshot_router_with_cache_generation(|| state.cache.generation(), || state.router());

    // Vibe-Link context headers
    let role = match capped_role(&headers) {
        Ok(role) => role,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    // Judge retry (rotate candidates) and cache bypass are
    // separate signals: a retry also bypasses the cache, but
    // Cache-Control alone never rotates.
    let retry_ordinal = match retry_ordinal(&headers) {
        Ok(ordinal) => ordinal,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };

    // Transparent virtual model alias resolution:
    // e.g. "gpt-4o" resolves to "openai/gpt-4o-mini" or a combo chain.
    let effective_model = state.registry.resolve_alias(&routing_model);

    // Session affinity: fingerprint the body as transformed
    // (after Caveman/RTK/guardrails, so the prefix matches
    // what the provider caches) and derive the internal
    // marker. Active affinity on a multi-member combo skips
    // the combo cache get+put for this request.
    let affinity_marker = match resolve_affinity_marker(
        router.policy().affinity_enabled,
        router.policy().affinity_allow_header_override,
        &headers,
        &body,
        &effective_model,
        auth.0.affinity_salt.as_ref(),
        retry_ordinal.is_some()
            || affinity_exempt_round_robin(&state, &effective_model, model_list.is_some()),
    ) {
        Ok(marker) => marker,
        Err(message) => return error_response(&RouterError::BadRequest(message)),
    };
    // Data-policy requirement: resolve + inject BEFORE the
    // cache key below, so the effective requirement keys the
    // entry (see resolve_data_policy_marker).
    let data_policy_marker =
        match resolve_data_policy_marker(&router.policy().data_policy_requirement, &headers) {
            Ok(marker) => marker,
            Err(message) => return error_response(&RouterError::BadRequest(message)),
        };
    inject_data_policy_marker(&mut body, &data_policy_marker);
    inject_price_ceiling_marker(
        &mut body,
        &router.policy().price_ceiling,
        &client_price_ceiling,
    );
    inject_provider_pref_marker(&mut body, &provider_pref);
    inject_model_list_marker(&mut body, &model_list);
    if model_list_disabled(&model_list, router.policy()) {
        return error_response(&RouterError::BadRequest(
            vibe_router_routing::MODEL_LIST_DISABLED_MESSAGE.into(),
        ));
    }
    // Healing bypasses the prompt cache get AND put (the
    // pre-warm precedent): a healed answer must never be
    // replayed as if the model produced it, and an
    // unhealed cached answer must never serve a healing
    // request. The cache header states MISS.
    let bypass_cache = healing.enabled
        || retry_ordinal.is_some()
        || cache_bypass_requested(&headers)
        || affinity_skips_combo_cache(&state, &effective_model, &affinity_marker)
        || round_robin_skips_cache(&state, &effective_model, model_list.is_some())
        // Affinity promotion inside a later list entry's
        // chain reorders candidates beyond the cache key's
        // reach, like a multi-member combo: skip get+put.
        || (model_list
            .as_ref()
            .is_some_and(|list| list.entries().len() > 1)
            && affinity_marker.is_some())
        // Measured-judged ordering (sort throughput / :nitro
        // / preferred_min_throughput) reorders from stats
        // beyond the cache key's reach, like combo latency
        // ordering: skip get AND put (wave 79 batch C).
        || provider_pref
            .as_ref()
            .is_some_and(|pref| pref.measured_ordering())
        || model_list_skips_cache(
            &state,
            &model_list,
            router.combo_latency_ordering(),
            provider_pref
                .as_ref()
                .is_some_and(|pref| pref.sort.is_some()),
        );

    // Cache lookup keyed by the full response-shaping surface of the request.
    // Bypassed on a judge retry or Cache-Control: no-cache/no-store.
    // The keys are computed on the PRISTINE body, before the
    // alias/retry/beta mutations below: the key hashes the body's
    // own `model` field (the requested name, so two aliases onto
    // one target keep separate entries). Computing after mutation would
    // silently change every key. Doing it first also lets the
    // body be mutated in place and moved into routing instead of
    // cloned, so no second full Value tree lives through the send.
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    // Terminal usage chunk held for recorded-cost injection,
    // unless the client opted out of usage entirely.
    let hold_usage_chunk = hold_usage_chunk_for_cost(&body);

    // Keyed on the effective model, not the requested name:
    // retargeting an alias must not replay the old target's answer.
    // (`cache_generation` was captured before the router
    // snapshot above: the completion put is discarded if a
    // purge lands while routing.)
    let cache_key = if !streaming && state.cache_enabled() && !bypass_cache {
        request_cache_key(
            &state,
            router.combo_latency_ordering(),
            model_list.is_some(),
            &effective_model,
            &requested_model,
            &body,
            &auth.0,
        )
    } else {
        None
    };

    let stream_cache_key =
        if streaming && state.cache_enabled() && state.stream_cache_enabled() && !bypass_cache {
            request_cache_key(
                &state,
                router.combo_latency_ordering(),
                model_list.is_some(),
                &effective_model,
                &requested_model,
                &body,
                &auth.0,
            )
        } else {
            None
        };

    if let Some(key) = &cache_key {
        if let Some(hit) = state.cache.get(key) {
            tracing::info!(model = %requested_model, "cache HIT");
            let hit_combo = cache_hit_combo(&state, &effective_model, model_list.is_some());
            let hit_strategy = hit_combo.as_ref().and_then(|c| c.strategy.map(|(s, _)| s));
            record_cache_hit(
                &state,
                &requested_model,
                false,
                hit.usage,
                role.clone(),
                started.elapsed(),
                hit_combo,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            // Cached bodies are stored serialized with no router
            // cost (the put precedes recording/injection on a
            // miss; any upstream-sent cost is overwritten here);
            // a hit's true cost is 0, injected into the replayed
            // copy only. Unparseable stored bytes serve raw.
            let mut finish_normalized = hit.finish_reason_normalized;
            let hit_body = match serde_json::from_str::<Value>(&hit.body) {
                Ok(mut parsed) => {
                    // Entries stored before wave 57 batch B may
                    // carry `stop` beside a complete tool call:
                    // replay normalized. Wave 60 audit: reapply
                    // the entry's finish-lock metadata first, so
                    // a locked turn replays `stop`, never
                    // re-promoted to callable `tool_calls`.
                    vibe_router_translate::apply_finish_locked_markers(
                        &mut parsed,
                        &hit.finish_locked_choices,
                    );
                    finish_normalized |=
                        vibe_router_translate::normalize_tool_finish_reason(&mut parsed);
                    inject_usage_cost(&mut parsed, Some(0));
                    parsed.to_string()
                }
                Err(_) => hit.body,
            };
            let mut resp = Response::new(Body::from(hit_body));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            attach_dropped_fields_header(&mut resp, &hit.dropped_fields);
            attach_finish_normalized_header(&mut resp, finish_normalized);
            attach_route_headers(&mut resp, 0, Some("cache"), hit_strategy);
            attach_caveman_headers(&mut resp, caveman);
            attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    }

    if let Some(key) = &stream_cache_key {
        if let Some(hit) = state.cache.get_stream(key) {
            tracing::info!(model = %requested_model, "stream cache HIT");
            let hit_combo = cache_hit_combo(&state, &effective_model, model_list.is_some());
            let hit_strategy = hit_combo.as_ref().and_then(|c| c.strategy.map(|(s, _)| s));
            record_cache_hit(
                &state,
                &requested_model,
                true,
                hit.usage,
                role.clone(),
                started.elapsed(),
                hit_combo,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            // Recorded frames are pre-injection; the replay
            // states the hit's true 0 in the terminal usage
            // frame (never the miss's cost).
            let (replay_frames, replay_normalized) =
                replay_stream_frames(hit.frames, hold_usage_chunk, &hit.finish_locked_choices);
            let finish_normalized = hit.finish_reason_normalized || replay_normalized;
            let stream = futures_util::stream::iter(
                replay_frames
                    .into_iter()
                    .map(Ok::<_, std::convert::Infallible>),
            );
            let mut resp = Response::new(Body::from_stream(stream));
            attach_sse_headers(&mut resp, "text/event-stream");
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            attach_dropped_fields_header(&mut resp, &hit.dropped_fields);
            attach_finish_normalized_header(&mut resp, finish_normalized);
            attach_route_headers(&mut resp, 0, Some("cache"), hit_strategy);
            attach_caveman_headers(&mut resp, caveman);
            attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    }

    // Cache miss: mutate the body in place for routing (the keys
    // above already hashed it pristine).
    let mut routed_body = body;
    if effective_model != requested_model {
        routed_body["model"] = Value::String(effective_model);
    }
    // `_vibe_retry` is a router-internal marker set only from
    // the retry headers. A client-supplied body field must not
    // rotate candidates: the rotated fallback's answer would
    // then be cached under the normal key (fell_back_past == 0
    // for the rotated-first candidate).
    if let Some(ordinal) = retry_ordinal {
        routed_body["_vibe_retry"] = Value::from(ordinal);
    } else if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_retry");
    }
    inject_affinity_marker(&mut routed_body, &affinity_marker);
    // `_vibe_anthropic_beta` is set only by the Anthropic route from
    // the client's header; an OpenAI-route body field must not
    // inject beta flags into an Anthropic upstream.
    if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_anthropic_beta");
    }

    // Armed from here (cache hits above book their own row) to
    // the terminal booking below: a client disconnect cancelling
    // this handler at any await in between books one 499 row
    // instead of none. The early-commit race has its own guard,
    // so this one disarms for the race and re-arms if routing
    // resolved inside the grace.
    let mut disconnect_guard = HandlerDisconnectGuard::armed(DisconnectBooking {
        state: state.clone(),
        requested_model: requested_model.clone(),
        role: role.clone(),
        started,
        streamed: streaming,
        operation: "chat",
        request_id: request_id.clone(),
        trace_id: trace_id.clone(),
        tags: tags.clone(),
    });
    // Refresh the cached daily-spend total (throttled) so the
    // budget gate answers from current recorded spend.
    state.refresh_budget().await;
    // Opt-in early commit: a streaming request whose routing
    // outlives the grace period commits to 200 SSE + keep-alive
    // while failover continues (see openai_committed_stream).
    // Absent the config, this is exactly the old await.
    let mut explain = None;
    // The early-commit race task books the
    // deadline-exhausted counter itself; the direct paths
    // book it below. Exactly one of them, per request.
    let mut deadline_counted = false;
    let routed = if streaming {
        match state.stream_early_commit() {
            Some(grace) => {
                disconnect_guard.disarm();
                match race_route(
                    router,
                    routed_body,
                    grace,
                    DisconnectBooking {
                        state: state.clone(),
                        requested_model: requested_model.clone(),
                        role: role.clone(),
                        started,
                        streamed: true,
                        operation: "chat",
                        request_id: request_id.clone(),
                        trace_id: trace_id.clone(),
                        tags: tags.clone(),
                    },
                    trace.clone(),
                    deadline,
                )
                .await
                {
                    Ok((routed, filled)) => {
                        deadline_counted = true;
                        disconnect_guard.rearm(DisconnectBooking {
                            state: state.clone(),
                            requested_model: requested_model.clone(),
                            role: role.clone(),
                            started,
                            streamed: true,
                            operation: "chat",
                            request_id: request_id.clone(),
                            trace_id: trace_id.clone(),
                            tags: tags.clone(),
                        });
                        explain = filled;
                        routed
                    }
                    Err(task) => {
                        return openai_committed_stream(
                            state,
                            task,
                            requested_model,
                            role,
                            started,
                            stream_cache_key,
                            cache_generation,
                            permit,
                            caveman,
                            rtk_stats.saved_bytes,
                            guardrails_stats,
                            hold_usage_chunk,
                            request_id,
                            trace_id,
                            tags,
                        )
                    }
                }
            }
            None => {
                router
                    .route_operation_traced(
                        routed_body,
                        vibe_router_core::UpstreamOperation::Chat,
                        None,
                        &mut explain,
                        trace.clone(),
                        deadline,
                    )
                    .await
            }
        }
    } else {
        router
            .route_operation_traced(
                routed_body,
                vibe_router_core::UpstreamOperation::Chat,
                None,
                &mut explain,
                trace.clone(),
                deadline,
            )
            .await
    };
    if !deadline_counted {
        note_deadline_exhausted(&state, &routed, &explain);
    }
    let route_failovers = explanation_failovers(&explain);
    let served_model_header = explain.as_ref().and_then(|e| e.served.clone());
    let combo_strategy_header = explain
        .as_ref()
        .and_then(|e| e.combo_strategy)
        .map(|strategy| strategy.as_str());

    match routed {
        Ok(routed) => {
            let candidate = routed.candidate;
            let provider = routed.provider;
            let dropped_fields = routed.dropped_fields;
            let mut resp_body = match &routed.response {
                UpstreamResponse::Json { body, .. } => body.clone(),
                UpstreamResponse::Stream { .. } => Value::Null, // handled below
                UpstreamResponse::Binary(_) => {
                    // Chat never produces Binary (side endpoints
                    // only); same invariant break as Transport.
                    tracing::error!("router returned Ok(Binary) for chat");
                    disconnect_guard.disarm();
                    return error_response(&RouterError::Internal(
                        "upstream binary response escaped the router".into(),
                    ));
                }
                UpstreamResponse::Transport(e) => {
                    // The router never returns Ok with a transport failure;
                    // reaching here is an internal invariant break.
                    tracing::error!("router returned Ok(Transport): {e:?}");
                    disconnect_guard.disarm();
                    return error_response(&RouterError::Internal(
                        "upstream transport failure escaped the router".into(),
                    ));
                }
            };
            if !resp_body.is_null() {
                // Plain-JSON answer: echo the client's model
                // string back and record usage with the
                // reported/estimated flag intact. A streaming
                // request answered this way replays the
                // completion as SSE below (wave 75 batch A:
                // it used to return JSON, booked non-streamed,
                // on the non-early-commit path).
                if resp_body.is_object() {
                    resp_body["model"] = Value::String(requested_model.clone());
                }
                ensure_created(&mut resp_body);
                // Wave 57 batch B: a complete tool call ending
                // `stop` is served (and cached, below) as
                // `tool_calls`; only the terminal label moves.
                // Wave 60 audit: a finish-locked choice keeps
                // `stop`; its lock rides the cache entry as
                // metadata, never in the stored/served body.
                let finish_report =
                    vibe_router_translate::normalize_tool_finish_reason_report(&mut resp_body);
                let finish_normalized = finish_report.promoted;
                // Response healing on the egress body, after
                // finish-reason normalization and before cost
                // injection. The cache put below cannot store
                // a healed body: healing bypassed the cache,
                // so `cache_key` is `None`.
                let healing_stats = apply_response_healing(&state, &mut resp_body, &healing);
                // No usage from the upstream is an *estimated* zero, not a
                // reported zero: the old default recorded it as reported
                // 0/0, understating cost and hiding the gap.
                let usage = routed
                    .usage
                    .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                // Store in cache before returning (post model-echo, so a hit
                // replays exactly what the first caller saw). A
                // fallback-served answer is never stored: replaying
                // it under the combo/primary name would keep serving
                // the fallback after the primary recovers.
                if routed.fell_back_past == 0 {
                    if let Some(key) = &cache_key {
                        let mut cached_body = resp_body.clone();
                        vibe_router_translate::strip_finish_locked_markers(&mut cached_body);
                        state.cache.put_if_generation(
                            cache_generation,
                            key.clone(),
                            cached_body,
                            Some(usage),
                            finish_normalized,
                            finish_report.locked_choices.clone(),
                            dropped_fields.clone(),
                        );
                    }
                }
                let mut rec = record_for(
                    &requested_model,
                    &candidate,
                    &provider,
                    StatusCode::OK.as_u16(),
                    streaming,
                    &usage,
                    started,
                    routed.fell_back_past as u32,
                    role,
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                );
                rec.route_explanation = explanation_json(&explain);
                let cost = state.record_usage(rec).await;
                // Terminal row booked: a disconnect from here
                // must not add a 499 beside it. (Cancellation
                // during the record await itself leaves the row
                // unsent — the writer-queue send is the await
                // point — so the guard's 499 stays exactly-once.)
                disconnect_guard.disarm();
                state
                    .health
                    .record_provider_latency(&provider, started.elapsed().as_millis() as u64);

                tracing::info!(
                    model = %requested_model,
                    served_by = %candidate.model,
                    fallbacks = routed.fell_back_past,
                    streamed = streaming,
                    "completion served"
                );
                // After recording (and after the cache put
                // above, so the stored body carries no router cost):
                // the body's usage.cost mirrors the header.
                // The finish lock never reaches the client.
                vibe_router_translate::strip_finish_locked_markers(&mut resp_body);
                let latency_ms = started.elapsed().as_millis() as u64;
                let mut resp = if streaming {
                    // Replay as one data frame + [DONE], like
                    // the early-commit path; an include_usage
                    // opt-out strips the recorded cost instead
                    // of injecting it.
                    inject_usage_cost(&mut resp_body, hold_usage_chunk.then_some(cost).flatten());
                    let frame = format!("data: {resp_body}\n\ndata: [DONE]\n\n");
                    let mut resp = Response::new(Body::from(frame));
                    attach_sse_headers(&mut resp, "text/event-stream");
                    resp
                } else {
                    inject_usage_cost(&mut resp_body, cost);
                    (StatusCode::OK, Json(resp_body)).into_response()
                };
                attach_telemetry_headers(&mut resp, cost, latency_ms, false, &provider);
                attach_dropped_fields_header(&mut resp, &dropped_fields);
                attach_finish_normalized_header(&mut resp, finish_normalized);
                attach_route_headers(
                    &mut resp,
                    route_failovers,
                    served_model_header.as_deref(),
                    combo_strategy_header,
                );
                attach_caveman_headers(&mut resp, caveman);
                attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
                attach_guardrails_headers(&mut resp, guardrails_stats);
                attach_healing_headers(&mut resp, healing_stats.as_ref());
                attach_affinity_headers(&mut resp, &explain);
                return resp;
            }

            // Streaming: pump upstream chunks into the client connection.
            let combo = candidate.combo.clone();
            let served_model = candidate.model.clone();
            let record_cap = stream_cache_key
                .is_some()
                .then(|| state.cache.stream_partition_bytes());
            let provider_echo = provider.clone();
            let state2 = state.clone();
            let started2 = started;
            let failovers = routed.fell_back_past as u32;
            let ttft = routed.ttft.clone();
            let request_model = requested_model.clone();
            let role_clone = role.clone();
            let explanation = explanation_json(&explain);
            // The resolver books the row during the terminal
            // hold so the held usage chunk can carry the
            // recorded cost; the outcome task below then skips
            // its own record. Without a held chunk (no usage
            // reported, or include_usage opted out) the outcome
            // task records exactly as before.
            let mut candidate_rec = Candidate::direct(&served_model);
            candidate_rec.combo = combo.clone();
            let options = sse::RelayOptions {
                record_cap,
                hold_usage_chunk,
                cost_resolver: hold_usage_chunk.then(|| {
                    stream_cost_resolver(
                        state.clone(),
                        requested_model.clone(),
                        candidate_rec,
                        provider.clone(),
                        failovers,
                        role_clone.clone(),
                        explanation.clone(),
                        started,
                        request_id.clone(),
                        trace_id.clone(),
                        tags.clone(),
                        ttft.clone(),
                    )
                }),
            };
            let (body, outcome_rx) =
                stream_body(routed.response, candidate, &requested_model, options);
            // Fallback-served streams are not cached either (see the
            // non-streaming put): the primary must be retried next
            // time, not replayed past.
            let s_cache_key = if routed.fell_back_past == 0 {
                stream_cache_key.clone()
            } else {
                None
            };
            let dropped_fields_cache = dropped_fields.clone();
            tokio::spawn(async move {
                // Hold the concurrency slot until the stream
                // outcome lands (stream end), not just until
                // headers were sent.
                let _permit = permit;
                let outcome = outcome_rx.await.unwrap_or(sse::StreamOutcome {
                    usage: vibe_router_core::Usage::default(),
                    completed: false,
                    client_disconnected: false,
                    events_sent: 0,
                    recorded_frames: Vec::new(),
                    recording_truncated: false,
                    terminal_marker_seen: false,
                    truncated: false,
                    usage_recorded: false,
                    recorded_cost_micros: None,
                    finish_reason_normalized: false,
                    finish_locked_choices: Vec::new(),
                    error_status: None,
                });
                if let Some(key) = s_cache_key {
                    // Never cache a truncated recording: it would
                    // replay without its tail or [DONE].
                    // Content-then-EOF without [DONE]/finish_reason
                    // completes for health but may be truncated:
                    // only a real terminal marker is cacheable.
                    if outcome.completed
                        && outcome.terminal_marker_seen
                        && !outcome.recording_truncated
                        && !outcome.recorded_frames.is_empty()
                    {
                        state2.cache.put_stream_if_generation(
                            cache_generation,
                            key,
                            outcome.recorded_frames,
                            Some(outcome.usage),
                            outcome.finish_reason_normalized,
                            outcome.finish_locked_choices,
                            dropped_fields_cache,
                        );
                    }
                }
                if !outcome.usage_recorded {
                    let mut candidate_rec = Candidate::direct(&served_model);
                    candidate_rec.combo = combo;
                    // Client hang-up is 499/client_disconnected, not a
                    // 502 upstream fault (see StreamOutcome).
                    let mut rec = record_for(
                        &request_model,
                        &candidate_rec,
                        &provider_echo,
                        stream_status(
                            outcome.completed,
                            outcome.client_disconnected,
                            outcome.error_status,
                        ),
                        true,
                        &outcome.usage,
                        started2,
                        failovers,
                        role_clone,
                        &request_id,
                        trace_id.as_deref(),
                        tags.as_deref(),
                    );
                    if outcome.client_disconnected && !outcome.completed {
                        rec.error_code = Some("client_disconnected".to_string());
                    } else if outcome.truncated && !outcome.completed {
                        rec.error_code = Some("stream_truncated".to_string());
                    }
                    rec.ttft_ms = ttft.get_ms();
                    rec.route_explanation = explanation;
                    let _ = state2.record_usage(rec).await;
                }
                state2
                    .health
                    .record_provider_latency(&provider_echo, started2.elapsed().as_millis() as u64);
            });
            // The stream task owns the terminal booking now
            // (499 on hang-up included).
            disconnect_guard.disarm();
            let latency_ms = started.elapsed().as_millis() as u64;
            let mut resp = Response::new(body);
            attach_sse_headers(&mut resp, "text/event-stream");
            attach_telemetry_headers(&mut resp, None, latency_ms, false, &provider);
            attach_dropped_fields_header(&mut resp, &dropped_fields);
            attach_route_headers(
                &mut resp,
                route_failovers,
                served_model_header.as_deref(),
                combo_strategy_header,
            );
            attach_caveman_headers(&mut resp, caveman);
            attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            attach_affinity_headers(&mut resp, &explain);
            resp
        }
        Err(err) => {
            let status = err.status();
            let mut rec = record_for(
                &requested_model,
                &Candidate::direct(&requested_model),
                "",
                status,
                streaming,
                &vibe_router_core::Usage::default(),
                started,
                route_failovers,
                role,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            // Tag the row with the router error code so measured
            // aggregates can exclude non-upstream evidence
            // (daily-budget 429s) instead of demoting the model.
            rec.error_code = Some(err.code().to_string());
            rec.route_explanation = explanation_json(&explain);
            // Deferred: the error response carries no priced cost
            // header, so it must not wait on storage.
            state.record_usage_deferred(rec);
            disconnect_guard.disarm();
            let mut resp = error_response(&err);
            attach_route_headers(
                &mut resp,
                route_failovers,
                served_model_header.as_deref(),
                combo_strategy_header,
            );
            attach_guardrails_headers(&mut resp, guardrails_stats);
            attach_healing_headers(&mut resp, healing_not_attempted(&healing).as_ref());
            attach_affinity_headers(&mut resp, &explain);
            resp
        }
    }
}

/// `POST /v1/messages` — Anthropic Claude Code compatible messages endpoint.
#[allow(clippy::too_many_arguments)]
pub async fn anthropic_messages(
    State(state): State<Arc<AppState>>,
    auth: AnthropicAuth,
    AnthropicPermit(permit): AnthropicPermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    AnthropicJson(mut body): AnthropicJson,
) -> Response {
    if let Some(err) = reject_unknown_query_anthropic(&uri) {
        return err;
    }
    let trace_id: Option<String> = trace.as_ref().map(|t| t.trace_id().to_string());
    let started = Instant::now();
    // Client-stated request tags (wave 74 batch B): loud
    // 400 in the Anthropic envelope, before
    // translation/cache/upstream. Header wins over body
    // `metadata.tags`; the body is forwarded exactly as
    // it arrived.
    let tags = match tags.resolve(&body) {
        Ok(tags) => tags,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // Client deadline (wave 72 batch B): loud 400 in the
    // Anthropic envelope, before translation/cache/upstream.
    let deadline = match deadline {
        Ok(deadline) => deadline,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };

    // Auth already ran in the AnthropicAuth extractor (Anthropic
    // envelope on failure), before the body was read.

    // `models[]` fallback list (wave 48), as on chat, or
    // the Anthropic-surface `fallbacks` spelling of the
    // same list (wave 67 batch B; never both).
    let (requested_model, model_list) = match parse_anthropic_model_ingress(&body) {
        Ok(pair) => pair,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    if requested_model.trim().is_empty() {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing `model` field",
        );
    }
    if requested_model.len() > MAX_MODEL_NAME_BYTES {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!("`model` exceeds {MAX_MODEL_NAME_BYTES} bytes"),
        );
    }
    let role = match capped_role(&headers) {
        Ok(role) => role,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    if let Some(message) = validate_anthropic_shape(&body) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    // Price ceiling from the original body (the translator
    // drops `provider`) and/or the header; malformed is a
    // loud 400 in the Anthropic envelope. Injected beside
    // the data-policy marker below (pre-warms included: a
    // pre-warm is a routed request under the same ceiling).
    let client_price_ceiling = match parse_client_price_ceiling(&headers, &body) {
        Ok(ceiling) => ceiling,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    let provider_pref = match vibe_router_core::ProviderPreference::parse_body_field(&body) {
        Ok(pref) => pref,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    strip_provider_max_price(&mut body);
    // The translator preserves unknown top-level fields as
    // Anthropic-only features; `models`/`fallbacks` are
    // router-enforced, so they leave the original body here
    // (and `model` materialises as `models[0]` when only
    // the list was sent).
    apply_anthropic_model_ingress(&mut body, &model_list);
    // Response healing body plugin (wave 71 audit):
    // consumed and stripped here, before translation —
    // left in, the translator bagged it as an
    // Anthropic-only field, restricting routing and
    // forwarding it verbatim with healing never running.
    let body_plugins = match parse_plugins(&mut body) {
        Ok(requested) => requested,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // `:nitro` / `:floor` model suffix (wave 66 batch B),
    // before translation so the canonical body carries the
    // base model; errors in the Anthropic envelope.
    let (routing_model, provider_pref, model_list) = match apply_model_suffix_ingress(
        &state,
        &mut body,
        &requested_model,
        provider_pref,
        model_list,
    ) {
        Ok(triple) => triple,
        Err(err) => return anthropic_error_for(&err),
    };

    let caveman = match resolve_caveman(&state, &headers) {
        Ok(level) => level,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    let rtk = match resolve_rtk(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    let guardrails = match resolve_guardrails(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // Response healing: header > body plugin > config.
    // Content eligibility is read from the Anthropic-shaped
    // original before translation drops it. Non-streaming
    // only, loud 400 in the Anthropic envelope.
    let healing = match resolve_response_healing(
        &state,
        &headers,
        body_plugins,
        anthropic_healing_content_mode(&body),
    ) {
        Ok(healing) => healing,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    if healing.enabled && body.get("stream").and_then(Value::as_bool) == Some(true) {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &healing_stream_message(&healing),
        );
    }

    let openai_body = match vibe_router_translate::anthropic_to_openai_request(&body) {
        Ok(v) => v,
        Err(e) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &e);
        }
    };

    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    // The Anthropic-shaped original has been translated and its
    // last field read; free it now instead of holding a second
    // full Value tree through routing.
    drop(body);

    // Cache purge generation BEFORE the router snapshot (see
    // `snapshot_router_with_cache_generation`).
    let (cache_generation, router) =
        snapshot_router_with_cache_generation(|| state.cache.generation(), || state.router());
    let effective_model = state.registry.resolve_alias(&routing_model);
    // Mutate the translated body in place. Unlike the OpenAI
    // route, this route's cache key is computed on the MUTATED
    // body below (effective model in the body, header beta marker
    // included) — that order is load-bearing for key identity,
    // so only the clone goes, not the sequencing.
    let mut routed_body = openai_body;
    // Caveman injection on the canonical body (verbatim system
    // blocks included), before the cache key below.
    apply_caveman_level(&state, &mut routed_body, caveman);
    // RTK compression on the canonical body (verbatim
    // tool_result blocks dual-written), before the cache key.
    let rtk_stats = apply_rtk_config(&state, &mut routed_body, rtk.as_ref());
    // Forward the client's `anthropic-beta` header to Anthropic
    // upstreams (beta features are opt-in per request through
    // it). It rides the canonical body as an internal marker —
    // the driver extracts it into the upstream request and
    // strips it from the body — and it is set only from the
    // header, never from a client-supplied body field. It is
    // set BEFORE guardrails so the value scans like every
    // other forwarded carrier (wave 34 audit M6), and it
    // stays in the cache key: beta flags shape the response.
    // A value outside the beta token charset (comma-separated
    // `[A-Za-z0-9._-]` tokens) is not a beta flag list and
    // drops silently, as an overlong/non-printable value did.
    if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_anthropic_beta");
    }
    if let Some(beta) = merged_anthropic_beta(&headers) {
        routed_body["_vibe_anthropic_beta"] = Value::String(beta);
    }
    // Guardrails on the canonical body (verbatim blocks
    // dual-redacted), before the cache key. A block refuses
    // locally in the Anthropic envelope.
    let guardrails_stats = apply_guardrails_config(&state, &mut routed_body, guardrails.as_ref());
    if let Some(stats) = guardrails_stats.filter(|stats| stats.blocked) {
        let mut resp = anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &guardrails_blocked_message(
                &stats,
                guardrails.as_ref().is_some_and(|c| c.allow_header_override),
            ),
        );
        attach_guardrails_headers(&mut resp, guardrails_stats);
        attach_healing_headers(&mut resp, healing_not_attempted(&healing).as_ref());
        return resp;
    }
    // A beta value guardrails redacted is no longer a beta
    // flag list: drop it rather than forwarding the marker.
    if routed_body
        .get("_vibe_anthropic_beta")
        .and_then(Value::as_str)
        .is_some_and(|beta| !valid_anthropic_beta(beta))
    {
        if let Some(obj) = routed_body.as_object_mut() {
            obj.remove("_vibe_anthropic_beta");
        }
    }
    if effective_model != requested_model {
        routed_body["model"] = Value::String(effective_model.clone());
    }
    // Cache pre-warm (`max_tokens: 0`, marker set only by the
    // translator): guardrails/transforms above applied exactly
    // as for a generating request. Below, a pre-warm disables
    // judge retry (rotating would warm the wrong candidate's
    // cache; affinity therefore still engages and its pin is
    // honoured/recorded as usual), bypasses the prompt cache
    // get AND put (a replayed empty answer warms nothing, and
    // the empty answer must never be replayed as one), and
    // still passes the budget gate before routing.
    let prewarm = routed_body.get("_vibe_prewarm").and_then(Value::as_bool) == Some(true);
    // Judge retry (rotate) vs cache bypass: separate signals,
    // as on the OpenAI route.
    // A garbage retry header is loud even on a pre-warm
    // (which then ignores a valid ordinal, as before).
    let retry_ordinal = match retry_ordinal(&headers) {
        Ok(ordinal) if !prewarm => ordinal,
        Ok(_) => None,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // Session affinity on the canonical body (after
    // Caveman/RTK/guardrails), as on the OpenAI route.
    let affinity_marker = match resolve_affinity_marker(
        router.policy().affinity_enabled,
        router.policy().affinity_allow_header_override,
        &headers,
        &routed_body,
        &effective_model,
        auth.0.affinity_salt.as_ref(),
        retry_ordinal.is_some()
            || affinity_exempt_round_robin(&state, &effective_model, model_list.is_some()),
    ) {
        Ok(marker) => marker,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // Healing bypasses the prompt cache get AND put, like
    // the pre-warm beside it; the cache header states MISS.
    let bypass_cache = healing.enabled
        || prewarm
        || retry_ordinal.is_some()
        || cache_bypass_requested(&headers)
        || affinity_skips_combo_cache(&state, &effective_model, &affinity_marker)
        || round_robin_skips_cache(&state, &effective_model, model_list.is_some())
        || (model_list
            .as_ref()
            .is_some_and(|list| list.entries().len() > 1)
            && affinity_marker.is_some())
        // Measured-judged ordering (sort throughput / :nitro
        // / preferred_min_throughput) reorders from stats
        // beyond the cache key's reach, like combo latency
        // ordering: skip get AND put (wave 79 batch C).
        || provider_pref
            .as_ref()
            .is_some_and(|pref| pref.measured_ordering())
        || model_list_skips_cache(
            &state,
            &model_list,
            router.combo_latency_ordering(),
            provider_pref
                .as_ref()
                .is_some_and(|pref| pref.sort.is_some()),
        );

    // `_vibe_retry` is a router-internal marker set only from
    // the retry headers. A client-supplied body field must not
    // rotate candidates: the rotated fallback's answer would
    // then be cached under the normal key (fell_back_past == 0
    // for the rotated-first candidate).
    if let Some(ordinal) = retry_ordinal {
        routed_body["_vibe_retry"] = Value::from(ordinal);
    } else if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_retry");
    }
    inject_affinity_marker(&mut routed_body, &affinity_marker);
    // Data-policy marker before the cache key below, as on
    // the OpenAI route.
    let data_policy_marker =
        match resolve_data_policy_marker(&router.policy().data_policy_requirement, &headers) {
            Ok(marker) => marker,
            Err(message) => {
                return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
            }
        };
    inject_data_policy_marker(&mut routed_body, &data_policy_marker);
    inject_price_ceiling_marker(
        &mut routed_body,
        &router.policy().price_ceiling,
        &client_price_ceiling,
    );
    inject_provider_pref_marker(&mut routed_body, &provider_pref);
    inject_model_list_marker(&mut routed_body, &model_list);
    if model_list_disabled(&model_list, router.policy()) {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            vibe_router_routing::MODEL_LIST_DISABLED_MESSAGE,
        );
    }

    // Requested stop strings, for reporting a matched
    // stop_sequence back to Anthropic clients.
    let requested_stops: Vec<String> = match routed_body.get("stop") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(many)) => many
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };

    let cache_key = if !streaming && state.cache_enabled() && !bypass_cache {
        request_cache_key(
            &state,
            router.combo_latency_ordering(),
            model_list.is_some(),
            &effective_model,
            &requested_model,
            &routed_body,
            &auth.0,
        )
    } else {
        None
    };

    if let Some(key) = &cache_key {
        if let Some(hit) = state.cache.get(key) {
            tracing::info!(model = %requested_model, "Anthropic cache HIT");
            let hit_combo = cache_hit_combo(&state, &effective_model, model_list.is_some());
            let hit_strategy = hit_combo.as_ref().and_then(|c| c.strategy.map(|(s, _)| s));
            record_cache_hit(
                &state,
                &requested_model,
                false,
                hit.usage,
                role.clone(),
                started.elapsed(),
                hit_combo,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            // Cached bodies are stored serialized; parse for translation.
            // Wave 60 audit: reapply the entry's finish-lock
            // metadata and keep the marker through the
            // converter, which honors it (`end_turn` /
            // `incomplete`) instead of re-promoting on tool
            // presence.
            let mut hit_body: serde_json::Value =
                serde_json::from_str(&hit.body).unwrap_or(serde_json::Value::Null);
            vibe_router_translate::apply_finish_locked_markers(
                &mut hit_body,
                &hit.finish_locked_choices,
            );
            let finish_normalized = hit.finish_reason_normalized
                | vibe_router_translate::normalize_tool_finish_reason_report(&mut hit_body)
                    .promoted;
            let mut anthropic_resp = vibe_router_translate::openai_to_anthropic_response_with_stops(
                &hit_body,
                &requested_model,
                &requested_stops,
            );
            inject_usage_cost(&mut anthropic_resp, Some(0));
            let mut resp = (StatusCode::OK, Json(anthropic_resp)).into_response();
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            attach_dropped_fields_header(&mut resp, &hit.dropped_fields);
            attach_finish_normalized_header(&mut resp, finish_normalized);
            attach_route_headers(&mut resp, 0, Some("cache"), hit_strategy);
            attach_caveman_headers(&mut resp, caveman);
            attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    }

    // Same disconnect accounting as the OpenAI surface: armed
    // after the cache lookup, disarmed on every terminal exit,
    // handed to the early-commit race's own guard in between.
    let mut disconnect_guard = HandlerDisconnectGuard::armed(DisconnectBooking {
        state: state.clone(),
        requested_model: requested_model.clone(),
        role: role.clone(),
        started,
        streamed: streaming,
        operation: "chat",
        request_id: request_id.clone(),
        trace_id: trace_id.clone(),
        tags: tags.clone(),
    });
    // Refresh the cached daily-spend total (throttled) so the
    // budget gate answers from current recorded spend.
    state.refresh_budget().await;
    let mut explain = None;
    // The early-commit race task books the
    // deadline-exhausted counter itself; the direct paths
    // book it below. Exactly one of them, per request.
    let mut deadline_counted = false;
    let routed = if streaming {
        match state.stream_early_commit() {
            Some(grace) => {
                disconnect_guard.disarm();
                match race_route(
                    router,
                    routed_body,
                    grace,
                    DisconnectBooking {
                        state: state.clone(),
                        requested_model: requested_model.clone(),
                        role: role.clone(),
                        started,
                        streamed: true,
                        operation: "chat",
                        request_id: request_id.clone(),
                        trace_id: trace_id.clone(),
                        tags: tags.clone(),
                    },
                    trace.clone(),
                    deadline,
                )
                .await
                {
                    Ok((routed, filled)) => {
                        deadline_counted = true;
                        disconnect_guard.rearm(DisconnectBooking {
                            state: state.clone(),
                            requested_model: requested_model.clone(),
                            role: role.clone(),
                            started,
                            streamed: true,
                            operation: "chat",
                            request_id: request_id.clone(),
                            trace_id: trace_id.clone(),
                            tags: tags.clone(),
                        });
                        explain = filled;
                        routed
                    }
                    Err(task) => {
                        return anthropic_committed_stream(
                            state,
                            task,
                            requested_model,
                            requested_stops,
                            role,
                            started,
                            permit,
                            caveman,
                            rtk_stats.saved_bytes,
                            guardrails_stats,
                            request_id,
                            trace_id,
                            tags,
                        )
                    }
                }
            }
            None => {
                router
                    .route_operation_traced(
                        routed_body,
                        vibe_router_core::UpstreamOperation::Chat,
                        None,
                        &mut explain,
                        trace.clone(),
                        deadline,
                    )
                    .await
            }
        }
    } else {
        router
            .route_operation_traced(
                routed_body,
                vibe_router_core::UpstreamOperation::Chat,
                None,
                &mut explain,
                trace.clone(),
                deadline,
            )
            .await
    };
    if !deadline_counted {
        note_deadline_exhausted(&state, &routed, &explain);
    }
    let route_failovers = explanation_failovers(&explain);
    let served_model_header = explain.as_ref().and_then(|e| e.served.clone());
    let combo_strategy_header = explain
        .as_ref()
        .and_then(|e| e.combo_strategy)
        .map(|strategy| strategy.as_str());

    match routed {
        Ok(routed) => {
            let candidate = routed.candidate;
            let provider = routed.provider;
            let dropped_fields = routed.dropped_fields;

            match routed.response {
                UpstreamResponse::Json {
                    body: openai_resp_body,
                    ..
                } => {
                    let mut final_openai = openai_resp_body;
                    if final_openai.is_object() {
                        final_openai["model"] = Value::String(requested_model.clone());
                    }
                    // Wave 57 batch B: normalize the canonical
                    // terminal label before the cache put and
                    // the Anthropic conversion. Wave 60 audit:
                    // keep any finish lock on the body for the
                    // converter to honor (`end_turn`); the
                    // cache clone strips it and carries the
                    // locked identities as entry metadata.
                    let finish_report = vibe_router_translate::normalize_tool_finish_reason_report(
                        &mut final_openai,
                    );
                    let finish_normalized = finish_report.promoted;
                    // Response healing on the canonical egress
                    // body, after finish-reason normalization
                    // and before conversion / cost injection:
                    // Anthropic text blocks and `tool_use.input`
                    // derive from the healed canonical text.
                    // Healing bypassed the cache, so the put
                    // below cannot store a healed body.
                    let healing_stats = apply_response_healing(&state, &mut final_openai, &healing);
                    // Absent usage stays unknown (estimated
                    // flag), never reported zeros — for a
                    // pre-warm that is the difference between
                    // "free" and "cache write unpriced".
                    let usage_reported = routed.usage.is_some();
                    let usage = routed
                        .usage
                        .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                    // Fallback-served answers are not cached (see
                    // the OpenAI path).
                    if routed.fell_back_past == 0 {
                        if let Some(key) = &cache_key {
                            let mut cached_body = final_openai.clone();
                            vibe_router_translate::strip_finish_locked_markers(&mut cached_body);
                            state.cache.put_if_generation(
                                cache_generation,
                                key.clone(),
                                cached_body,
                                Some(usage),
                                finish_normalized,
                                finish_report.locked_choices.clone(),
                                dropped_fields.clone(),
                            );
                        }
                    }
                    let mut rec = record_for(
                        &requested_model,
                        &candidate,
                        &provider,
                        StatusCode::OK.as_u16(),
                        streaming,
                        &usage,
                        started,
                        routed.fell_back_past as u32,
                        role,
                        &request_id,
                        trace_id.as_deref(),
                        tags.as_deref(),
                    );
                    rec.route_explanation = explanation_json(&explain);
                    let cost = state.record_usage(rec).await;
                    // Terminal row booked (see the OpenAI path).
                    disconnect_guard.disarm();
                    state
                        .health
                        .record_provider_latency(&provider, started.elapsed().as_millis() as u64);

                    let mut anthropic_resp =
                        vibe_router_translate::openai_to_anthropic_response_with_stops(
                            &final_openai,
                            &requested_model,
                            &requested_stops,
                        );
                    if prewarm {
                        // The expected pre-warm answer is empty
                        // content stopped by `max_tokens`: report
                        // exactly that, not the synthesized empty
                        // text block a generating answer gets.
                        // A non-empty answer (a non-compliant
                        // upstream generated anyway) is preserved
                        // as served.
                        if anthropic_resp.get("content")
                            == Some(&serde_json::json!([{"type": "text", "text": ""}]))
                        {
                            anthropic_resp["content"] = serde_json::json!([]);
                        }
                        if !usage_reported {
                            if let Some(obj) = anthropic_resp.as_object_mut() {
                                obj.remove("usage");
                            }
                        }
                    }
                    // After the pre-warm fixups: a pre-warm
                    // without reported usage has no usage object
                    // to carry cost (never synthesized); with
                    // usage it carries the recorded cost.
                    inject_usage_cost(&mut anthropic_resp, cost);
                    let latency_ms = started.elapsed().as_millis() as u64;
                    // A streaming request answered with plain
                    // JSON replays the synthesized event
                    // sequence (wave 75 batch A), exactly as
                    // the early-commit path does.
                    let mut resp = if streaming {
                        let frames = vibe_router_translate::anthropic_response_to_stream_events(
                            &anthropic_resp,
                        )
                        .concat();
                        let mut resp = Response::new(Body::from(frames));
                        attach_sse_headers(&mut resp, "text/event-stream; charset=utf-8");
                        resp
                    } else {
                        (StatusCode::OK, Json(anthropic_resp)).into_response()
                    };
                    attach_telemetry_headers(&mut resp, cost, latency_ms, false, &provider);
                    attach_dropped_fields_header(&mut resp, &dropped_fields);
                    attach_finish_normalized_header(&mut resp, finish_normalized);
                    attach_route_headers(
                        &mut resp,
                        route_failovers,
                        served_model_header.as_deref(),
                        combo_strategy_header,
                    );
                    attach_caveman_headers(&mut resp, caveman);
                    attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
                    attach_guardrails_headers(&mut resp, guardrails_stats);
                    attach_healing_headers(&mut resp, healing_stats.as_ref());
                    attach_affinity_headers(&mut resp, &explain);
                    resp
                }
                UpstreamResponse::Stream { events, .. } => {
                    let combo = candidate.combo.clone();
                    let served_model = candidate.model.clone();
                    let provider_echo = provider.clone();
                    let state2 = state.clone();
                    let started2 = started;
                    let failovers = routed.fell_back_past as u32;
                    let ttft = routed.ttft.clone();
                    let request_model = requested_model.clone();
                    let request_stops = requested_stops.clone();
                    let role_clone = role.clone();
                    let explanation = explanation_json(&explain);

                    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
                    let mut candidate_rec = Candidate::direct(&served_model);
                    candidate_rec.combo = combo.clone();
                    let resolver = stream_cost_resolver(
                        state.clone(),
                        requested_model.clone(),
                        candidate_rec,
                        provider.clone(),
                        failovers,
                        role_clone.clone(),
                        explanation.clone(),
                        started,
                        request_id.clone(),
                        trace_id.clone(),
                        tags.clone(),
                        ttft.clone(),
                    );
                    tokio::spawn(async move {
                        // Hold the concurrency slot until the
                        // stream task finishes (stream end).
                        let _permit = permit;
                        let (
                            completed,
                            client_disconnected,
                            final_usage,
                            usage_recorded,
                            truncated,
                            error_status,
                        ) = anthropic_stream_task(
                            events,
                            &request_model,
                            request_stops,
                            tx,
                            sse::HEARTBEAT_INTERVAL,
                            Some(resolver),
                        )
                        .await;
                        if !usage_recorded {
                            let mut cand_rec = Candidate::direct(&served_model);
                            cand_rec.combo = combo;
                            let mut rec = record_for(
                                &request_model,
                                &cand_rec,
                                &provider_echo,
                                stream_status(completed, client_disconnected, error_status),
                                true,
                                &final_usage,
                                started2,
                                failovers,
                                role_clone,
                                &request_id,
                                trace_id.as_deref(),
                                tags.as_deref(),
                            );
                            if client_disconnected && !completed {
                                rec.error_code = Some("client_disconnected".to_string());
                            } else if truncated && !completed {
                                rec.error_code = Some("stream_truncated".to_string());
                            }
                            rec.ttft_ms = ttft.get_ms();
                            rec.route_explanation = explanation;
                            let _ = state2.record_usage(rec).await;
                        }
                        state2.health.record_provider_latency(
                            &provider_echo,
                            started2.elapsed().as_millis() as u64,
                        );
                    });
                    // The stream task owns the terminal booking.
                    disconnect_guard.disarm();

                    let stream = tokio_stream_from_receiver(rx);
                    let latency_ms = started.elapsed().as_millis() as u64;
                    let mut resp = Response::new(Body::from_stream(stream));
                    attach_sse_headers(&mut resp, "text/event-stream; charset=utf-8");
                    attach_telemetry_headers(&mut resp, None, latency_ms, false, &provider);
                    attach_dropped_fields_header(&mut resp, &dropped_fields);
                    attach_route_headers(
                        &mut resp,
                        route_failovers,
                        served_model_header.as_deref(),
                        combo_strategy_header,
                    );
                    attach_caveman_headers(&mut resp, caveman);
                    attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
                    attach_guardrails_headers(&mut resp, guardrails_stats);
                    attach_affinity_headers(&mut resp, &explain);
                    resp
                }
                // Binary is side-endpoint-only; on chat it is
                // the same invariant break as Transport.
                UpstreamResponse::Transport(e) => {
                    disconnect_guard.disarm();
                    anthropic_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "api_error",
                        &format!("upstream transport error: {}", e.message),
                    )
                }
                UpstreamResponse::Binary(_) => {
                    disconnect_guard.disarm();
                    anthropic_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "api_error",
                        "upstream binary response escaped the router",
                    )
                }
            }
        }
        Err(err) => {
            // Record identically to the OpenAI error path: a routed
            // failure is a usage row (status, requested model, zero
            // usage, role) on both surfaces, or dashboards and
            // aggregates silently undercount Anthropic traffic.
            let mut rec = record_for(
                &requested_model,
                &Candidate::direct(&requested_model),
                "",
                err.status(),
                streaming,
                &vibe_router_core::Usage::default(),
                started,
                route_failovers,
                role,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            rec.error_code = Some(err.code().to_string());
            rec.route_explanation = explanation_json(&explain);
            state.record_usage_deferred(rec);
            disconnect_guard.disarm();
            let mut resp = anthropic_error_for(&err);
            attach_healing_headers(&mut resp, healing_not_attempted(&healing).as_ref());
            attach_route_headers(
                &mut resp,
                route_failovers,
                served_model_header.as_deref(),
                combo_strategy_header,
            );
            attach_guardrails_headers(&mut resp, guardrails_stats);
            attach_affinity_headers(&mut resp, &explain);
            resp
        }
    }
}

/// `POST /v1/messages/count_tokens` — Anthropic token counting
/// (wave 44). Same auth and Anthropic error envelope as
/// `/v1/messages`. The head of the model's existing candidate
/// chain is selected without recording usage/cost, cooldowns,
/// or budgets: an Anthropic-dialect candidate counts natively
/// (body forwarded verbatim, model id rewritten), any other
/// dialect answers a local estimate over
/// `system` + `messages` + `tools` (the context estimator,
/// media allowance included). The response shape is
/// Anthropic's `{"input_tokens": N}` either way;
/// `x-vibe-count-tokens: native|estimate` says which, and
/// `x-vibe-router-served-model` names the selected candidate.
/// Guardrails applying forces the local estimate — a native
/// forward must never send an unscanned prompt upstream.
/// Caveman/RTK resolve and apply as on `/v1/messages`
/// (wave 76 batch B), so the count matches the generating
/// request; the transparency headers ride the response.
#[allow(clippy::too_many_arguments)]
pub async fn anthropic_count_tokens(
    State(state): State<Arc<AppState>>,
    _auth: AnthropicAuth,
    AnthropicPermit(_permit): AnthropicPermit,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    AnthropicJson(mut body): AnthropicJson,
) -> Response {
    if let Some(err) = reject_unknown_query_anthropic(&uri) {
        return err;
    }
    // Client-stated request tags (wave 74 batch B):
    // validated and echoed exactly like a generating
    // request, but a count books no usage row and stores
    // nothing, so the resolved set is deliberately
    // dropped here.
    if let Err(message) = tags.resolve(&body) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    // Client deadline (wave 72 batch B): loud 400 in the
    // Anthropic envelope; an accepted bound caps the
    // native count forward (a cut count estimates locally).
    let deadline = match deadline {
        Ok(deadline) => deadline,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // Judge-retry ordinal (wave 78 batch B): resolved loud
    // here and threaded into head selection, so the count
    // describes the candidate a generating retry call
    // would try first; garbage/duplicate is the same 400
    // as on `/v1/messages`. Duplicate affinity/session
    // headers are loud too; a valid affinity value stays
    // inert on a count by design.
    let retry_ordinal = match retry_ordinal(&headers) {
        Ok(ordinal) => ordinal,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    if let Err(message) = check_affinity_duplicates(&headers) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    // `models[]` fallback list (wave 48), as on chat, or
    // the `fallbacks` spelling (wave 67 batch B): the
    // count selects from the concatenated chain either way.
    let (requested_model, model_list) = match parse_anthropic_model_ingress(&body) {
        Ok(pair) => pair,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    if requested_model.trim().is_empty() {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing `model` field",
        );
    }
    if requested_model.len() > MAX_MODEL_NAME_BYTES {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!("`model` exceeds {MAX_MODEL_NAME_BYTES} bytes"),
        );
    }
    if !body.is_object()
        || body
            .get("messages")
            .is_none_or(|messages| !messages.is_array())
    {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing or invalid `messages` in Anthropic request",
        );
    }
    if body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| messages.is_empty())
    {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`messages` in Anthropic request must not be empty",
        );
    }
    // The same shape validation as a generating request
    // (wave 77 batch B, widening wave 75 batch A's nested
    // parity): a string `stream` / `max_tokens` /
    // `temperature`, a bogus `tool_choice`, or a bad
    // `stop_sequences` counted here described a request
    // `/v1/messages` would reject, so the count lied
    // about a request that can never be sent.
    // `tools: null` / `system: null` spell unset on both
    // surfaces and leave the body here, so a native count
    // forward never carries a null the generating
    // translation would have dropped.
    if let Some(message) = validate_anthropic_shape(&body) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    if let Some(obj) = body.as_object_mut() {
        // Wave 78 batch B extends the null strip to every
        // known field whose null now spells unset, so a
        // native count forward never carries a null the
        // generating translation would have dropped.
        for field in [
            "tools",
            "system",
            "stream",
            "max_tokens",
            "temperature",
            "top_p",
            "top_k",
            "stop_sequences",
            "tool_choice",
        ] {
            if obj.get(field).is_some_and(Value::is_null) {
                obj.remove(field);
            }
        }
    }
    // Provider preference binds selection here as on every
    // other surface (wave 46 audit): parse it loud before
    // stripping — a native count sends the prompt upstream,
    // so `only`/`ignore` must never be silently dropped.
    // The price ceiling stays inert (a count spends
    // nothing), but its carrier is still parsed loud
    // (wave 62 audit): a malformed `provider.max_price` or
    // `x-vibe-max-price` header is the same 400 every
    // other surface gives, never silently swallowed.
    if let Err(message) = parse_client_price_ceiling(&headers, &body) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    let provider_pref = match vibe_router_core::ProviderPreference::parse_body_field(&body) {
        Ok(pref) => pref,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    // Router-internal markers and the client price-ceiling
    // carrier are not Anthropic fields: never forward them
    // verbatim, never count them. `fallbacks` is
    // router-enforced and leaves with `models`.
    apply_anthropic_model_ingress(&mut body, &model_list);
    // `plugins` likewise (wave 71 audit): a count has no
    // generated content to heal, so a valid response-
    // healing plugin is inert here — but its carrier is
    // parsed loud and stripped, never forwarded verbatim
    // for an upstream to reinterpret, and an unknown id
    // is the same 400 every other surface gives (the
    // price-ceiling precedent above). The healing header
    // is validated loud for the same reason; its value is
    // inert on a count.
    if let Err(message) = parse_plugins(&mut body) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    if let Err(message) = resolve_response_healing(&state, &headers, None, None) {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
    }
    // `:nitro` / `:floor` model suffix (wave 66 batch B):
    // the count head follows the suffix sort exactly as a
    // generating request's head would.
    let (routing_model, provider_pref, model_list) = match apply_model_suffix_ingress(
        &state,
        &mut body,
        &requested_model,
        provider_pref,
        model_list,
    ) {
        Ok(triple) => triple,
        Err(err) => return anthropic_error_for(&err),
    };
    if let Some(obj) = body.as_object_mut() {
        obj.retain(|key, _| !key.starts_with("_vibe_") && key != "provider");
    }
    // Caveman/RTK resolve and apply exactly as on
    // `/v1/messages` (wave 76 batch B): the count must
    // describe the request a generating call would send,
    // directive and compression included — previously the
    // headers (even invalid values) and the operator
    // config were silently ignored here. Applied on the
    // Anthropic shape itself; a count books no usage, so
    // the RTK saving is reported on the response header
    // only, never into the cumulative total.
    let caveman = match resolve_caveman(&state, &headers) {
        Ok(level) => level,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    let rtk = match resolve_rtk(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    if let Some(level) = caveman {
        let directive = state.caveman_directive(level);
        vibe_router_translate::apply_caveman_anthropic(&mut body, &directive);
    }
    let rtk_stats = match rtk.as_ref() {
        Some(cfg) => vibe_router_translate::apply_rtk_anthropic(&mut body, &rtk_params(cfg)),
        None => vibe_router_translate::RtkStats::default(),
    };
    let guardrails = match resolve_guardrails(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
        }
    };
    let router = state.router();
    let data_policy_marker =
        match resolve_data_policy_marker(&router.policy().data_policy_requirement, &headers) {
            Ok(marker) => marker,
            Err(message) => {
                return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message)
            }
        };
    let data_policy_requirement = data_policy_marker
        .as_deref()
        .and_then(vibe_router_core::DataPolicyRequirement::parse_canonical)
        .unwrap_or_default();
    let anthropic_beta = merged_anthropic_beta(&headers);
    // Combo strategy header (wave 53 audit): a direct
    // round-robin combo count follows the rotation cursor,
    // so it states the strategy like a routed serve / cache
    // hit; a client list never rotates, so it states none.
    let count_combo_strategy = if model_list.is_none() {
        cache_hit_combo_strategy(&state, &state.registry.resolve_alias(&routing_model))
    } else {
        None
    };
    match router
        .count_tokens_traced(
            body,
            anthropic_beta,
            data_policy_requirement,
            guardrails.is_none(),
            provider_pref,
            model_list,
            trace,
            deadline,
            retry_ordinal.unwrap_or(0),
        )
        .await
    {
        Ok(vibe_router_routing::CountTokensOutcome::Counted {
            input_tokens,
            native,
            candidate,
        }) => {
            let mut resp =
                (StatusCode::OK, Json(json!({"input_tokens": input_tokens}))).into_response();
            resp.headers_mut().insert(
                "x-vibe-count-tokens",
                HeaderValue::from_static(if native { "native" } else { "estimate" }),
            );
            attach_caveman_headers(&mut resp, caveman);
            attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
            attach_route_headers(&mut resp, 0, Some(&candidate), count_combo_strategy);
            resp
        }
        Ok(vibe_router_routing::CountTokensOutcome::UpstreamError { status, body }) => {
            // The upstream's own Anthropic error, verbatim when
            // it carries that shape; otherwise the envelope
            // around its message.
            if body.get("type").and_then(Value::as_str) == Some("error")
                && body.get("error").is_some_and(Value::is_object)
            {
                (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
                    Json(body),
                )
                    .into_response()
            } else {
                let message = body
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream count_tokens request failed");
                anthropic_error(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
                    anthropic_error_type(status),
                    message,
                )
            }
        }
        Err(err) => anthropic_error_for(&err),
    }
}

/// `POST /v1/responses` — the OpenAI Responses surface (Codex).
/// Mirrors [`anthropic_messages`]: translate to the canonical
/// chat shape at ingress, route, translate back. The echo context
/// stays server-side; the canonical body carries no extensions.
/// Non-streaming answers cache on the canonical key (shared with
/// the chat surface — same canonical request, same answer);
/// streaming responses are not cached on this surface in v1.
#[allow(clippy::too_many_arguments)]
pub async fn responses(
    State(state): State<Arc<AppState>>,
    auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(mut body): OpenAiJson,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, false) {
        return err;
    }
    let trace_id: Option<String> = trace.as_ref().map(|t| t.trace_id().to_string());
    let started = Instant::now();
    // Client-stated request tags (wave 74 batch B): loud
    // 400 before translation/cache/upstream. Header wins
    // over body `metadata.tags`; the body is forwarded
    // exactly as it arrived.
    let tags = match tags.resolve(&body) {
        Ok(tags) => tags,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    // Client deadline (wave 72 batch B): loud 400 before
    // translation/cache/upstream.
    let deadline = match deadline {
        Ok(deadline) => deadline,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };

    // Auth already ran in the InferenceAuth extractor, before the
    // body was read. Supports Bearer and X-API-Key.
    // `models[]` fallback list (wave 48), as on chat.
    let (requested_model, model_list) = match parse_model_list_ingress(&body) {
        Ok(pair) => pair,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    if requested_model.trim().is_empty() {
        return responses_error(&vibe_router_translate::ResponsesError {
            message: "`model` is required and must be a string".into(),
            param: Some("model".into()),
            code: Some("invalid_request".into()),
        });
    }
    if requested_model.len() > MAX_MODEL_NAME_BYTES {
        return responses_error(&vibe_router_translate::ResponsesError {
            message: format!("`model` exceeds {MAX_MODEL_NAME_BYTES} bytes"),
            param: Some("model".into()),
            code: Some("invalid_request".into()),
        });
    }
    let role = match capped_role(&headers) {
        Ok(role) => role,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    // Price ceiling from the original body (the translator
    // drops `provider`) and/or the header; malformed is a
    // loud 400. Injected beside the data-policy marker
    // below, before the cache key.
    let client_price_ceiling = match parse_client_price_ceiling(&headers, &body) {
        Ok(ceiling) => ceiling,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    let provider_pref = match vibe_router_core::ProviderPreference::parse_body_field(&body) {
        Ok(pref) => pref,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    strip_provider_max_price(&mut body);
    // The translator allowlists top-level fields; `models`
    // is router-enforced and leaves here (`model`
    // materialises as `models[0]` when only the list was
    // sent).
    apply_model_list_ingress(&mut body, &model_list);
    // Response healing body plugin: consumed and stripped
    // here, before translation (whose allowlist would
    // reject it), the cache key, and any upstream send; an
    // unknown plugin id or malformed field is a loud 400
    // naming `plugins`, with zero upstream contact.
    let body_plugins = match parse_plugins(&mut body) {
        Ok(requested) => requested,
        Err(message) => {
            return responses_error(&vibe_router_translate::ResponsesError {
                message,
                param: Some("plugins".into()),
                code: Some("invalid_request".into()),
            })
        }
    };
    // `:nitro` / `:floor` model suffix (wave 66 batch B),
    // before translation so the canonical body carries the
    // base model.
    let (routing_model, provider_pref, model_list) = match apply_model_suffix_ingress(
        &state,
        &mut body,
        &requested_model,
        provider_pref,
        model_list,
    ) {
        Ok(triple) => triple,
        Err(err) => return error_response(&err),
    };
    if let Some((message, param)) = validate_responses_shape(&body) {
        return responses_error(&vibe_router_translate::ResponsesError {
            message,
            param: (!param.is_empty()).then(|| param.to_string()),
            code: Some("invalid_request".into()),
        });
    }
    let caveman = match resolve_caveman(&state, &headers) {
        Ok(level) => level,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    let rtk = match resolve_rtk(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    let guardrails = match resolve_guardrails(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    // Response healing: header > body plugin > config.
    // Content eligibility is read from the Responses-shaped
    // original before translation. Non-streaming only: the
    // loud 400 names the stating surface as its `param`.
    let healing = match resolve_response_healing(
        &state,
        &headers,
        body_plugins,
        responses_healing_content_mode(&body),
    ) {
        Ok(healing) => healing,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    if healing.enabled && body.get("stream").and_then(Value::as_bool) == Some(true) {
        return responses_error(&vibe_router_translate::ResponsesError {
            message: healing_stream_message(&healing),
            param: Some(
                match healing.source {
                    "plugins" => "plugins",
                    "x-vibe-response-healing" => "x-vibe-response-healing",
                    _ => "stream",
                }
                .into(),
            ),
            code: Some("invalid_request".into()),
        });
    }

    let (openai_body, ctx) = match vibe_router_translate::responses_to_openai_request(&body) {
        Ok(pair) => pair,
        Err(e) => return responses_error(&e),
    };

    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    // The Responses-shaped original has been translated and its
    // last field read; free it now instead of holding a second
    // full Value tree through routing.
    drop(body);

    // Cache purge generation BEFORE the router snapshot (see
    // `snapshot_router_with_cache_generation`).
    let (cache_generation, router) =
        snapshot_router_with_cache_generation(|| state.cache.generation(), || state.router());
    let effective_model = state.registry.resolve_alias(&routing_model);
    let mut routed_body = openai_body;
    // Caveman injection on the canonical body, before the cache
    // key below, as on the other surfaces.
    apply_caveman_level(&state, &mut routed_body, caveman);
    // RTK compression, before the cache key, as on the other
    // surfaces.
    let rtk_stats = apply_rtk_config(&state, &mut routed_body, rtk.as_ref());
    // Guardrails, before the cache key, as on the other
    // surfaces. A block refuses locally.
    let guardrails_stats = apply_guardrails_config(&state, &mut routed_body, guardrails.as_ref());
    if let Some(stats) = guardrails_stats.filter(|stats| stats.blocked) {
        let mut resp = responses_error(&vibe_router_translate::ResponsesError {
            message: guardrails_blocked_message(
                &stats,
                guardrails.as_ref().is_some_and(|c| c.allow_header_override),
            ),
            param: None,
            code: Some("guardrails_blocked".into()),
        });
        attach_guardrails_headers(&mut resp, guardrails_stats);
        attach_healing_headers(&mut resp, healing_not_attempted(&healing).as_ref());
        return resp;
    }
    if effective_model != requested_model {
        routed_body["model"] = Value::String(effective_model.clone());
    }
    // Judge retry (rotate) vs cache bypass: separate signals,
    // as on the OpenAI route.
    let retry_ordinal = match retry_ordinal(&headers) {
        Ok(ordinal) => ordinal,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    // Session affinity on the canonical body (after
    // Caveman/RTK/guardrails), as on the other surfaces.
    // `prompt_cache_key` rides the canonical body from the
    // Responses request, so it identities the session here
    // exactly as on the chat surface.
    let affinity_marker = match resolve_affinity_marker(
        router.policy().affinity_enabled,
        router.policy().affinity_allow_header_override,
        &headers,
        &routed_body,
        &effective_model,
        auth.0.affinity_salt.as_ref(),
        retry_ordinal.is_some()
            || affinity_exempt_round_robin(&state, &effective_model, model_list.is_some()),
    ) {
        Ok(marker) => marker,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    // Healing bypasses the prompt cache get AND put (the
    // pre-warm precedent); the cache header states MISS.
    let bypass_cache = healing.enabled
        || retry_ordinal.is_some()
        || cache_bypass_requested(&headers)
        || affinity_skips_combo_cache(&state, &effective_model, &affinity_marker)
        || round_robin_skips_cache(&state, &effective_model, model_list.is_some())
        || (model_list
            .as_ref()
            .is_some_and(|list| list.entries().len() > 1)
            && affinity_marker.is_some())
        // Measured-judged ordering (sort throughput / :nitro
        // / preferred_min_throughput) reorders from stats
        // beyond the cache key's reach, like combo latency
        // ordering: skip get AND put (wave 79 batch C).
        || provider_pref
            .as_ref()
            .is_some_and(|pref| pref.measured_ordering())
        || model_list_skips_cache(
            &state,
            &model_list,
            router.combo_latency_ordering(),
            provider_pref
                .as_ref()
                .is_some_and(|pref| pref.sort.is_some()),
        );

    // `_vibe_retry` is a router-internal marker set only from
    // the retry headers (the translated body never carries one).
    if let Some(ordinal) = retry_ordinal {
        routed_body["_vibe_retry"] = Value::from(ordinal);
    } else if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_retry");
    }
    inject_affinity_marker(&mut routed_body, &affinity_marker);
    // Data-policy marker before the cache key below, as on
    // the other surfaces.
    let data_policy_marker =
        match resolve_data_policy_marker(&router.policy().data_policy_requirement, &headers) {
            Ok(marker) => marker,
            Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
        };
    inject_data_policy_marker(&mut routed_body, &data_policy_marker);
    inject_price_ceiling_marker(
        &mut routed_body,
        &router.policy().price_ceiling,
        &client_price_ceiling,
    );
    inject_provider_pref_marker(&mut routed_body, &provider_pref);
    inject_model_list_marker(&mut routed_body, &model_list);
    if model_list_disabled(&model_list, router.policy()) {
        return openai_error(
            StatusCode::BAD_REQUEST,
            vibe_router_routing::MODEL_LIST_DISABLED_MESSAGE,
        );
    }

    // Non-stream cache only: a Responses stream is not replayed
    // from the stream cache in v1 (the canonical recording is
    // chat-shaped; replaying it through the translator is future
    // work, and a wrong replay is worse than a miss).
    let cache_key = if !streaming && state.cache_enabled() && !bypass_cache {
        request_cache_key(
            &state,
            router.combo_latency_ordering(),
            model_list.is_some(),
            &effective_model,
            &requested_model,
            &routed_body,
            &auth.0,
        )
    } else {
        None
    };

    if let Some(key) = &cache_key {
        if let Some(hit) = state.cache.get(key) {
            tracing::info!(model = %requested_model, "Responses cache HIT");
            let hit_combo = cache_hit_combo(&state, &effective_model, model_list.is_some());
            let hit_strategy = hit_combo.as_ref().and_then(|c| c.strategy.map(|(s, _)| s));
            record_cache_hit(
                &state,
                &requested_model,
                false,
                hit.usage,
                role.clone(),
                started.elapsed(),
                hit_combo,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            // Cached bodies are stored serialized; parse for translation.
            // Wave 60 audit: reapply the entry's finish-lock
            // metadata and keep the marker through the
            // converter, which honors it (`end_turn` /
            // `incomplete`) instead of re-promoting on tool
            // presence.
            let mut hit_body: serde_json::Value =
                serde_json::from_str(&hit.body).unwrap_or(serde_json::Value::Null);
            vibe_router_translate::apply_finish_locked_markers(
                &mut hit_body,
                &hit.finish_locked_choices,
            );
            let finish_normalized = hit.finish_reason_normalized
                | vibe_router_translate::normalize_tool_finish_reason_report(&mut hit_body)
                    .promoted;
            let mut responses_resp =
                vibe_router_translate::openai_to_responses_response(&hit_body, &ctx);
            inject_usage_cost(&mut responses_resp, Some(0));
            let mut resp = (StatusCode::OK, Json(responses_resp)).into_response();
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            attach_dropped_fields_header(&mut resp, &hit.dropped_fields);
            attach_finish_normalized_header(&mut resp, finish_normalized);
            attach_route_headers(&mut resp, 0, Some("cache"), hit_strategy);
            attach_caveman_headers(&mut resp, caveman);
            attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    }

    // Same disconnect accounting as the other surfaces: armed
    // after the cache lookup, disarmed on every terminal exit,
    // handed to the early-commit race's own guard in between.
    let mut disconnect_guard = HandlerDisconnectGuard::armed(DisconnectBooking {
        state: state.clone(),
        requested_model: requested_model.clone(),
        role: role.clone(),
        started,
        streamed: streaming,
        operation: "chat",
        request_id: request_id.clone(),
        trace_id: trace_id.clone(),
        tags: tags.clone(),
    });
    // Refresh the cached daily-spend total (throttled) so the
    // budget gate answers from current recorded spend.
    state.refresh_budget().await;
    let mut explain = None;
    // The early-commit race task books the
    // deadline-exhausted counter itself; the direct paths
    // book it below. Exactly one of them, per request.
    let mut deadline_counted = false;
    let routed = if streaming {
        match state.stream_early_commit() {
            Some(grace) => {
                disconnect_guard.disarm();
                match race_route(
                    router,
                    routed_body,
                    grace,
                    DisconnectBooking {
                        state: state.clone(),
                        requested_model: requested_model.clone(),
                        role: role.clone(),
                        started,
                        streamed: true,
                        operation: "chat",
                        request_id: request_id.clone(),
                        trace_id: trace_id.clone(),
                        tags: tags.clone(),
                    },
                    trace.clone(),
                    deadline,
                )
                .await
                {
                    Ok((routed, filled)) => {
                        deadline_counted = true;
                        disconnect_guard.rearm(DisconnectBooking {
                            state: state.clone(),
                            requested_model: requested_model.clone(),
                            role: role.clone(),
                            started,
                            streamed: true,
                            operation: "chat",
                            request_id: request_id.clone(),
                            trace_id: trace_id.clone(),
                            tags: tags.clone(),
                        });
                        explain = filled;
                        routed
                    }
                    Err(task) => {
                        return responses_committed_stream(
                            state,
                            task,
                            requested_model,
                            ctx,
                            role,
                            started,
                            permit,
                            caveman,
                            rtk_stats.saved_bytes,
                            guardrails_stats,
                            request_id,
                            trace_id,
                            tags,
                        )
                    }
                }
            }
            None => {
                router
                    .route_operation_traced(
                        routed_body,
                        vibe_router_core::UpstreamOperation::Chat,
                        None,
                        &mut explain,
                        trace.clone(),
                        deadline,
                    )
                    .await
            }
        }
    } else {
        router
            .route_operation_traced(
                routed_body,
                vibe_router_core::UpstreamOperation::Chat,
                None,
                &mut explain,
                trace.clone(),
                deadline,
            )
            .await
    };
    if !deadline_counted {
        note_deadline_exhausted(&state, &routed, &explain);
    }
    let route_failovers = explanation_failovers(&explain);
    let served_model_header = explain.as_ref().and_then(|e| e.served.clone());
    let combo_strategy_header = explain
        .as_ref()
        .and_then(|e| e.combo_strategy)
        .map(|strategy| strategy.as_str());

    match routed {
        Ok(routed) => {
            let candidate = routed.candidate;
            let provider = routed.provider;
            let dropped_fields = routed.dropped_fields;

            match routed.response {
                UpstreamResponse::Json {
                    body: openai_resp_body,
                    ..
                } => {
                    let mut final_openai = openai_resp_body;
                    if final_openai.is_object() {
                        final_openai["model"] = Value::String(requested_model.clone());
                    }
                    // Wave 57 batch B: normalize the canonical
                    // terminal label before the cache put.
                    // Wave 60 audit: keep any finish lock on
                    // the body for the converter to honor
                    // (`incomplete`, never a completed callable
                    // item); the cache clone strips it and
                    // carries the locked identities as metadata.
                    let finish_report = vibe_router_translate::normalize_tool_finish_reason_report(
                        &mut final_openai,
                    );
                    let finish_normalized = finish_report.promoted;
                    // Response healing on the canonical egress
                    // body, after finish-reason normalization
                    // and before conversion / cost injection:
                    // message text and `function_call.arguments`
                    // derive from the healed canonical text.
                    // Healing bypassed the cache, so the put
                    // below cannot store a healed body.
                    let healing_stats = apply_response_healing(&state, &mut final_openai, &healing);
                    let usage = routed
                        .usage
                        .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                    // Fallback-served answers are not cached (see
                    // the OpenAI path).
                    if routed.fell_back_past == 0 {
                        if let Some(key) = &cache_key {
                            let mut cached_body = final_openai.clone();
                            vibe_router_translate::strip_finish_locked_markers(&mut cached_body);
                            state.cache.put_if_generation(
                                cache_generation,
                                key.clone(),
                                cached_body,
                                Some(usage),
                                finish_normalized,
                                finish_report.locked_choices.clone(),
                                dropped_fields.clone(),
                            );
                        }
                    }
                    let mut rec = record_for(
                        &requested_model,
                        &candidate,
                        &provider,
                        StatusCode::OK.as_u16(),
                        streaming,
                        &usage,
                        started,
                        routed.fell_back_past as u32,
                        role,
                        &request_id,
                        trace_id.as_deref(),
                        tags.as_deref(),
                    );
                    rec.route_explanation = explanation_json(&explain);
                    let cost = state.record_usage(rec).await;
                    // Terminal row booked (see the OpenAI path).
                    disconnect_guard.disarm();
                    state
                        .health
                        .record_provider_latency(&provider, started.elapsed().as_millis() as u64);

                    let mut responses_resp =
                        vibe_router_translate::openai_to_responses_response(&final_openai, &ctx);
                    inject_usage_cost(&mut responses_resp, cost);
                    let latency_ms = started.elapsed().as_millis() as u64;
                    // Streaming answered with plain JSON:
                    // replay the synthesized event sequence
                    // (wave 75 batch A), as early commit does.
                    let mut resp = if streaming {
                        let frames = vibe_router_translate::responses_response_to_stream_events(
                            &responses_resp,
                        )
                        .concat();
                        let mut resp = Response::new(Body::from(frames));
                        attach_sse_headers(&mut resp, "text/event-stream; charset=utf-8");
                        resp
                    } else {
                        (StatusCode::OK, Json(responses_resp)).into_response()
                    };
                    attach_telemetry_headers(&mut resp, cost, latency_ms, false, &provider);
                    attach_dropped_fields_header(&mut resp, &dropped_fields);
                    attach_finish_normalized_header(&mut resp, finish_normalized);
                    attach_route_headers(
                        &mut resp,
                        route_failovers,
                        served_model_header.as_deref(),
                        combo_strategy_header,
                    );
                    attach_caveman_headers(&mut resp, caveman);
                    attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
                    attach_guardrails_headers(&mut resp, guardrails_stats);
                    attach_healing_headers(&mut resp, healing_stats.as_ref());
                    attach_affinity_headers(&mut resp, &explain);
                    resp
                }
                UpstreamResponse::Stream { events, .. } => {
                    let combo = candidate.combo.clone();
                    let served_model = candidate.model.clone();
                    let provider_echo = provider.clone();
                    let state2 = state.clone();
                    let started2 = started;
                    let failovers = routed.fell_back_past as u32;
                    let ttft = routed.ttft.clone();
                    let request_model = requested_model.clone();
                    let role_clone = role.clone();
                    let explanation = explanation_json(&explain);

                    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
                    let mut candidate_rec = Candidate::direct(&served_model);
                    candidate_rec.combo = combo.clone();
                    let resolver = stream_cost_resolver(
                        state.clone(),
                        requested_model.clone(),
                        candidate_rec,
                        provider.clone(),
                        failovers,
                        role_clone.clone(),
                        explanation.clone(),
                        started,
                        request_id.clone(),
                        trace_id.clone(),
                        tags.clone(),
                        ttft.clone(),
                    );
                    tokio::spawn(async move {
                        // Hold the concurrency slot until the
                        // stream task finishes (stream end).
                        let _permit = permit;
                        let (
                            completed,
                            client_disconnected,
                            final_usage,
                            usage_recorded,
                            truncated,
                            error_status,
                        ) = responses_stream_task(
                            events,
                            ctx,
                            tx,
                            sse::HEARTBEAT_INTERVAL,
                            Some(resolver),
                        )
                        .await;
                        if !usage_recorded {
                            let mut cand_rec = Candidate::direct(&served_model);
                            cand_rec.combo = combo;
                            let mut rec = record_for(
                                &request_model,
                                &cand_rec,
                                &provider_echo,
                                stream_status(completed, client_disconnected, error_status),
                                true,
                                &final_usage,
                                started2,
                                failovers,
                                role_clone,
                                &request_id,
                                trace_id.as_deref(),
                                tags.as_deref(),
                            );
                            if client_disconnected && !completed {
                                rec.error_code = Some("client_disconnected".to_string());
                            } else if truncated && !completed {
                                rec.error_code = Some("stream_truncated".to_string());
                            }
                            rec.ttft_ms = ttft.get_ms();
                            rec.route_explanation = explanation;
                            let _ = state2.record_usage(rec).await;
                        }
                        state2.health.record_provider_latency(
                            &provider_echo,
                            started2.elapsed().as_millis() as u64,
                        );
                    });
                    // The stream task owns the terminal booking.
                    disconnect_guard.disarm();

                    let stream = tokio_stream_from_receiver(rx);
                    let latency_ms = started.elapsed().as_millis() as u64;
                    let mut resp = Response::new(Body::from_stream(stream));
                    attach_sse_headers(&mut resp, "text/event-stream; charset=utf-8");
                    attach_telemetry_headers(&mut resp, None, latency_ms, false, &provider);
                    attach_dropped_fields_header(&mut resp, &dropped_fields);
                    attach_route_headers(
                        &mut resp,
                        route_failovers,
                        served_model_header.as_deref(),
                        combo_strategy_header,
                    );
                    attach_caveman_headers(&mut resp, caveman);
                    attach_rtk_headers(&mut resp, rtk_stats.saved_bytes);
                    attach_guardrails_headers(&mut resp, guardrails_stats);
                    attach_affinity_headers(&mut resp, &explain);
                    resp
                }
                UpstreamResponse::Transport(e) => {
                    disconnect_guard.disarm();
                    error_response(&RouterError::Internal(format!(
                        "upstream transport error: {}",
                        e.message
                    )))
                }
                UpstreamResponse::Binary(_) => {
                    disconnect_guard.disarm();
                    error_response(&RouterError::Internal(
                        "upstream binary response escaped the router".into(),
                    ))
                }
            }
        }
        Err(err) => {
            // Record identically to the OpenAI error path: a routed
            // failure is a usage row (status, requested model, zero
            // usage, role) on every surface, or dashboards and
            // aggregates silently undercount Responses traffic.
            let mut rec = record_for(
                &requested_model,
                &Candidate::direct(&requested_model),
                "",
                err.status(),
                streaming,
                &vibe_router_core::Usage::default(),
                started,
                route_failovers,
                role,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            rec.error_code = Some(err.code().to_string());
            rec.route_explanation = explanation_json(&explain);
            state.record_usage_deferred(rec);
            disconnect_guard.disarm();
            let mut resp = error_response(&err);
            attach_route_headers(
                &mut resp,
                route_failovers,
                served_model_header.as_deref(),
                combo_strategy_header,
            );
            attach_guardrails_headers(&mut resp, guardrails_stats);
            attach_healing_headers(&mut resp, healing_not_attempted(&healing).as_ref());
            attach_affinity_headers(&mut resp, &explain);
            resp
        }
    }
}

// ------------------------------------------------- side endpoints
//
// OpenAI-compatible side surfaces (`/v1/embeddings`, `/v1/rerank`,
// `/v1/moderations`, `/v1/audio/speech`, `/v1/audio/transcriptions`,
// `/v1/audio/translations`, `/v1/images/generations`,
// `/v1/images/edits`), routed through the same failover
// engine as chat with one stricter rule: a candidate may serve a
// side endpoint only when its declaration *states* the matching
// capability (`capabilities = ["embeddings"]` in config, a
// `capabilities` array in the catalog/discovery feed). Unknown is
// not capable here — a chat-only model never receives an
// embeddings request, and when nothing states the capability the
// answer is an honest 404 before any upstream contact, never a
// fabricated success. Bodies forward verbatim (model id rewritten
// per candidate) to OpenAI-format upstreams; there is no
// translation layer for these shapes. Rerank is `/v1/rerank` (the
// Cohere/Jina shape OpenAI-compatible rerank upstreams state;
// OpenAI itself has no rerank endpoint).

use vibe_router_core::{MultipartPart, UpstreamOperation};

/// Total input characters accepted on embeddings/moderations/
/// rerank: generous for batch inputs, bounded so one request
/// cannot mint unbounded upstream work or memory. The 32 MiB
/// body limit still applies underneath.
const MAX_SIDE_INPUT_CHARS: usize = 1_000_000;
/// Speech input cap (OpenAI states 4096; other upstreams allow
/// more — 16k is the router's bound, the provider's own limit
/// still answers honestly below it).
const MAX_SPEECH_INPUT_CHARS: usize = 16_384;
/// Image prompt cap.
const MAX_IMAGE_PROMPT_CHARS: usize = 32_000;
/// Multipart upload cap (transcriptions, translations, image
/// edits): 25 MiB of payload (the stated OpenAI audio limit,
/// mirrored for edits) plus form overhead.
const MAX_MULTIPART_UPLOAD_BYTES: usize = 26 * 1024 * 1024;

fn side_bad_request(message: String) -> Response {
    error_response(&RouterError::BadRequest(message))
}

/// Minimal shape validation per operation. Extra fields pass
/// through verbatim — the upstream owns its full schema — but
/// the fields the router itself relies on (`model`, the primary
/// input) must be present and bounded, and `stream: true` is
/// rejected rather than silently ignored (these surfaces do not
/// stream through the router). A non-boolean `stream` is
/// rejected too (wave 37 audit): `"stream": "true"` used to
/// pass validation and forward a shape neither side agreed on.
fn validate_side_shape(operation: UpstreamOperation, body: &Value) -> Option<String> {
    if !body.is_object() {
        return Some("request body must be a JSON object".into());
    }
    match body.get("stream") {
        // `stream: null` spells unset (wave 78 batch B).
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            return Some(format!(
                "streaming is not supported on POST /v1/{}",
                operation.name()
            ));
        }
        Some(_) => return Some("`stream` must be a boolean".into()),
    }
    // Recursive (wave 37 audit): a nested array used to count
    // as its length, so `[[<2M-char string>]]` defeated the
    // char cap. Strings count chars and numbers count one
    // (token-id arrays, nested or not) at any depth; any
    // other element shape rejects. Saturating: the cap check
    // only needs "over", never an exact overflowed total.
    fn text_len(value: &Value) -> Option<usize> {
        match value {
            Value::String(s) => Some(s.chars().count()),
            Value::Number(_) => Some(1),
            Value::Array(items) => {
                let mut total = 0usize;
                for item in items {
                    total = total.saturating_add(text_len(item)?);
                }
                Some(total)
            }
            _ => None,
        }
    }
    match operation {
        UpstreamOperation::Embeddings => {
            let Some(input) = body.get("input") else {
                return Some("`input` is required".into());
            };
            // Token ids are non-negative integers (wave 77
            // batch B): a float or negative id forwarded
            // for an upstream to reject in its own words,
            // or worse, reinterpret.
            fn bad_token_id(value: &Value) -> bool {
                match value {
                    Value::Number(_) => value.as_u64().is_none(),
                    Value::Array(items) => items.iter().any(bad_token_id),
                    _ => false,
                }
            }
            if bad_token_id(input) {
                return Some("`input` token ids must be non-negative integers".into());
            }
            // Top level is a string or an array (of strings /
            // token ids); a bare number is not an input.
            let counted = match input {
                Value::String(_) | Value::Array(_) => text_len(input),
                _ => None,
            };
            match counted {
                Some(0) | None => {
                    Some("`input` must be a non-empty string or array of strings".into())
                }
                Some(n) if n > MAX_SIDE_INPUT_CHARS => {
                    Some(format!("`input` exceeds {MAX_SIDE_INPUT_CHARS} characters"))
                }
                Some(_) => None,
            }
        }
        UpstreamOperation::Moderations => {
            let Some(input) = body.get("input") else {
                return Some("`input` is required".into());
            };
            // The multimodal shape (wave 77 batch B): an
            // array of parts — `{"type": "text", "text":
            // …}` / `{"type": "image_url", "image_url":
            // {"url": …}}` — is a valid OpenAI moderations
            // input and routes verbatim (the capability
            // gate still decides who may serve it). A
            // known part with a wrong-typed known field,
            // or an unknown part type, is loud instead of
            // forwarded for an upstream to reinterpret.
            // Text and URL characters count toward the
            // same cap as a plain string input.
            fn moderations_len(input: &Value) -> Result<usize, String> {
                match input {
                    Value::String(text) => Ok(text.chars().count()),
                    Value::Array(items) => {
                        let mut total = 0usize;
                        for (i, item) in items.iter().enumerate() {
                            let counted = match item {
                                Value::String(text) => text.chars().count(),
                                // A bare number is not a
                                // moderations input (wave 78
                                // batch B: `[123]` was accepted
                                // and forwarded while `123`
                                // was rejected); it falls to
                                // the loud arm below.
                                Value::Object(_) => {
                                    match item.get("type").and_then(Value::as_str) {
                                        Some("text") => item
                                            .get("text")
                                            .and_then(Value::as_str)
                                            .map(|text| text.chars().count())
                                            .ok_or_else(|| {
                                                format!("`input[{i}].text` must be a string")
                                            })?,
                                        Some("image_url") => item
                                            .get("image_url")
                                            .and_then(|image| image.get("url"))
                                            .and_then(Value::as_str)
                                            .filter(|url| !url.is_empty())
                                            .map(|url| url.chars().count())
                                            .ok_or_else(|| {
                                                format!(
                                                    "`input[{i}].image_url.url` must be \
                                                     a non-empty string"
                                                )
                                            })?,
                                        other => {
                                            return Err(format!(
                                                "`input[{i}].type` value `{}` is not \
                                                 supported: moderations parts are \
                                                 `text` or `image_url`",
                                                capped_echo(other.unwrap_or_default())
                                            ));
                                        }
                                    }
                                }
                                _ => {
                                    return Err("`input` must be a non-empty string or array \
                                         of strings or text/image_url parts"
                                        .into());
                                }
                            };
                            total = total.saturating_add(counted);
                        }
                        Ok(total)
                    }
                    _ => Err("`input` must be a non-empty string or array of strings \
                         or text/image_url parts"
                        .into()),
                }
            }
            match moderations_len(input) {
                Err(message) => Some(message),
                Ok(0) => Some(
                    "`input` must be a non-empty string or array of strings \
                     or text/image_url parts"
                        .into(),
                ),
                Ok(n) if n > MAX_SIDE_INPUT_CHARS => {
                    Some(format!("`input` exceeds {MAX_SIDE_INPUT_CHARS} characters"))
                }
                Ok(_) => None,
            }
        }
        UpstreamOperation::Rerank => {
            let Some(query) = body
                .get("query")
                .and_then(Value::as_str)
                .filter(|q| !q.is_empty())
            else {
                return Some("`query` is required and must be a non-empty string".into());
            };
            // One coherent cap (wave 37 audit): query +
            // documents together, like every other side
            // input — not 1M of query plus 1M of documents.
            let mut total = query.chars().count();
            let Some(documents) = body.get("documents").and_then(Value::as_array) else {
                return Some("`documents` is required and must be an array".into());
            };
            if documents.is_empty() || documents.len() > 1000 {
                return Some("`documents` must contain between 1 and 1000 entries".into());
            }
            // Documents are strings, or objects carrying `text`
            // (the Cohere shape); either way the text is bounded.
            for doc in documents {
                let text = match doc {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(_) => doc.get("text").and_then(Value::as_str),
                    _ => None,
                };
                match text {
                    Some(t) => total = total.saturating_add(t.chars().count()),
                    None => {
                        return Some(
                            "each document must be a string or an object with a `text` string"
                                .into(),
                        )
                    }
                }
            }
            if total > MAX_SIDE_INPUT_CHARS {
                return Some(format!(
                    "`query` and `documents` exceed {MAX_SIDE_INPUT_CHARS} characters in total"
                ));
            }
            None
        }
        UpstreamOperation::AudioSpeech => match body.get("input").and_then(Value::as_str) {
            Some(input) if !input.is_empty() => {
                if input.chars().count() > MAX_SPEECH_INPUT_CHARS {
                    Some(format!(
                        "`input` exceeds {MAX_SPEECH_INPUT_CHARS} characters"
                    ))
                } else {
                    None
                }
            }
            _ => Some("`input` is required and must be a non-empty string".into()),
        },
        UpstreamOperation::ImagesGenerations => {
            match body.get("prompt").and_then(Value::as_str) {
                Some(prompt) if !prompt.is_empty() => {
                    if prompt.chars().count() > MAX_IMAGE_PROMPT_CHARS {
                        return Some(format!(
                            "`prompt` exceeds {MAX_IMAGE_PROMPT_CHARS} characters"
                        ));
                    }
                }
                _ => return Some("`prompt` is required and must be a non-empty string".into()),
            }
            // `n: null` spells unset (wave 78 batch B).
            if let Some(n) = body.get("n").filter(|v| !v.is_null()) {
                match n.as_u64() {
                    Some(n) if (1..=10).contains(&n) => {}
                    _ => return Some("`n` must be an integer between 1 and 10".into()),
                }
            }
            None
        }
        // Multipart surfaces validate their parts in the
        // multipart handler, not here.
        UpstreamOperation::Chat
        | UpstreamOperation::AudioTranscriptions
        | UpstreamOperation::AudioTranslations
        | UpstreamOperation::ImagesEdits
        | UpstreamOperation::CountTokens => None,
    }
}

/// Allowlisted `Content-Type` for a binary side response
/// (wave 32 audit M6). The upstream's declared type is
/// client-visible on our origin, so it is never echoed
/// blindly: speech may declare `audio/*` or
/// `application/octet-stream`; transcription may declare
/// `text/plain`, `text/vtt`, an SRT type, or
/// `application/octet-stream`. Anything else — including a
/// missing or malformed type, and binary bodies on other
/// operations — is served as `application/octet-stream`.
/// Parameters (`; charset=…`) ride along on an allowed base.
fn side_binary_content_type(operation: UpstreamOperation, upstream: Option<&str>) -> HeaderValue {
    let octet = || HeaderValue::from_static("application/octet-stream");
    let Some(raw) = upstream else {
        return octet();
    };
    let base = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let allowed = match operation {
        UpstreamOperation::AudioSpeech => {
            base == "application/octet-stream"
                || base.strip_prefix("audio/").is_some_and(|subtype| {
                    !subtype.is_empty()
                        && subtype.bytes().all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(
                                    b,
                                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                                )
                        })
                })
        }
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations => {
            matches!(
                base.as_str(),
                "text/plain"
                    | "text/vtt"
                    | "application/x-subrip"
                    | "text/srt"
                    | "application/octet-stream"
            )
        }
        _ => false,
    };
    if allowed {
        HeaderValue::from_str(raw.trim()).unwrap_or_else(|_| octet())
    } else {
        octet()
    }
}

/// Shared side-endpoint routing + accounting: alias resolution,
/// budget refresh, disconnect booking, usage record, telemetry
/// headers — the chat surface's discipline, minus cache and
/// Caveman/RTK (message-text transforms with no meaning on
/// these shapes). Guardrails apply PII-only over each
/// operation's outbound text (see `apply_side_guardrails`).
#[allow(clippy::too_many_arguments)]
async fn side_route(
    state: Arc<AppState>,
    permit: RequestPermit,
    headers: &axum::http::HeaderMap,
    requested_model: String,
    mut body: Value,
    operation: UpstreamOperation,
    mut multipart: Option<Vec<MultipartPart>>,
    guardrails: Option<vibe_router_config::GuardrailsConfig>,
    model_list: Option<vibe_router_core::ModelList>,
    request_id: String,
    trace: Option<vibe_router_core::TraceContext>,
    deadline: Option<vibe_router_core::ClientDeadline>,
    tags: Option<Vec<String>>,
) -> Response {
    let trace_id: Option<String> = trace.as_ref().map(|t| t.trace_id().to_string());
    // Held until the response is built, exactly like chat.
    let _permit = permit;
    let started = Instant::now();
    // `plugins` is router-owned on side surfaces too
    // (wave 71 audit): these endpoints return no JSON
    // answer text to heal, so a valid response-healing
    // plugin is inert — but parsed loud and stripped,
    // never forwarded verbatim, and an unknown id is a
    // loud 400 with zero upstream contact. The healing
    // header is validated loud likewise (its value is
    // inert here); multipart bodies carry no JSON field
    // (a `plugins` part is refused at multipart ingress),
    // so only the header check bites there.
    if let Err(message) = parse_plugins(&mut body) {
        return side_bad_request(message);
    }
    if let Err(message) = resolve_response_healing(&state, headers, None, None) {
        return side_bad_request(message);
    }
    // Carrier discipline (wave 78 batch B): the
    // judge-retry ordinal resolves loud here and rotates
    // the side chain through the driver exactly as on a
    // generating surface (it was inert, garbage and
    // duplicates included); caveman/RTK headers validate
    // loud like the healing header above (their effect
    // stays inert: side inputs carry no chat prompt to
    // style or compress); duplicate affinity/session
    // headers are loud while a valid affinity value
    // stays inert by design.
    let retry_ordinal = match retry_ordinal(headers) {
        Ok(ordinal) => ordinal,
        Err(message) => return side_bad_request(message),
    };
    if let Err(message) = resolve_caveman(&state, headers) {
        return side_bad_request(message);
    }
    if let Err(message) = resolve_rtk(&state, headers) {
        return side_bad_request(message);
    }
    if let Err(message) = check_affinity_duplicates(headers) {
        return side_bad_request(message);
    }
    // PII-only guardrails over the outbound text, before
    // routing: a block refuses locally, no upstream contact.
    let guardrails_stats = apply_side_guardrails(
        &state,
        &mut body,
        operation,
        multipart.as_mut(),
        guardrails.as_ref(),
    );
    if let Some(stats) = guardrails_stats.filter(|stats| stats.blocked) {
        let mut resp = side_bad_request(guardrails_blocked_message(
            &stats,
            guardrails.as_ref().is_some_and(|c| c.allow_header_override),
        ));
        attach_guardrails_headers(&mut resp, guardrails_stats);
        return resp;
    }
    // Speech bills by input character: the known quantity is
    // the Unicode-scalar count of the input actually sent
    // upstream (post-guardrail, so a redaction prices what
    // the provider received). Captured before routing; the
    // answer is binary audio with no usage of its own.
    let speech_input_chars = (operation == UpstreamOperation::AudioSpeech)
        .then(|| {
            body.get("input")
                .and_then(Value::as_str)
                .map(|input| u32::try_from(input.chars().count()).unwrap_or(u32::MAX))
        })
        .flatten();
    let role = match capped_role(headers) {
        Ok(role) => role,
        Err(message) => {
            let mut resp = side_bad_request(message);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    };
    // Router-internal markers never forward on side surfaces
    // either (a forged `_vibe_*` field must not reach an
    // upstream that might honour it).
    if let Some(obj) = body.as_object_mut() {
        obj.retain(|key, _| !key.starts_with("_vibe_"));
    }
    // Data-policy requirement applies to side endpoints too:
    // resolve against the same router snapshot that routes
    // below, inject the marker after the forged-marker strip.
    let router = state.router();
    let data_policy_marker =
        match resolve_data_policy_marker(&router.policy().data_policy_requirement, headers) {
            Ok(marker) => marker,
            Err(message) => {
                let mut resp = side_bad_request(message);
                attach_guardrails_headers(&mut resp, guardrails_stats);
                return resp;
            }
        };
    inject_data_policy_marker(&mut body, &data_policy_marker);
    // The server-derived retry marker, injected after
    // the forged-marker strip above (the data-policy
    // pattern); the driver rotates by it and strips it
    // before any upstream send, multipart included (the
    // marker rides the JSON body, never a form part).
    if let Some(ordinal) = retry_ordinal {
        body["_vibe_retry"] = Value::from(ordinal);
    }
    // Price ceiling applies to side endpoints too: the
    // header always works; a JSON body's `provider.max_price`
    // is honoured and stripped (multipart bodies carry no
    // such field — the header is their spelling). Side
    // models state prices through the same declarations as
    // chat models; an unknown-price side candidate is
    // ineligible under a ceiling, never silently billed.
    let client_price_ceiling = match parse_client_price_ceiling(headers, &body) {
        Ok(ceiling) => ceiling,
        Err(message) => {
            let mut resp = side_bad_request(message);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    };
    let provider_pref = match vibe_router_core::ProviderPreference::parse_body_field(&body) {
        Ok(pref) => pref,
        Err(message) => {
            let mut resp = side_bad_request(message);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    };
    // `models[]` (wave 48) on JSON side surfaces: strip the
    // client field, inject the marker, honour the opt-in.
    // Multipart transcriptions carry no JSON list (the
    // `provider.max_price` precedent: header/JSON spellings
    // only) and pass `None` here.
    apply_model_list_ingress(&mut body, &model_list);
    // `:nitro` / `:floor` model suffix (wave 66 batch B):
    // JSON and multipart side surfaces alike (the multipart
    // `model` part is the spelling there; the transport
    // rewrites it per candidate). `:floor` price-sorts the
    // side chain; `:nitro` is inert here exactly like
    // `provider.sort: "throughput"` — side endpoints carry
    // no measured decode samples to judge by.
    let (routing_model, provider_pref, model_list) = match apply_model_suffix_ingress(
        &state,
        &mut body,
        &requested_model,
        provider_pref,
        model_list,
    ) {
        Ok(triple) => triple,
        Err(err) => {
            let mut resp = error_response(&err);
            attach_guardrails_headers(&mut resp, guardrails_stats);
            return resp;
        }
    };
    inject_price_ceiling_marker(
        &mut body,
        &router.policy().price_ceiling,
        &client_price_ceiling,
    );
    inject_provider_pref_marker(&mut body, &provider_pref);
    inject_model_list_marker(&mut body, &model_list);
    if model_list_disabled(&model_list, router.policy()) {
        let mut resp = side_bad_request(vibe_router_routing::MODEL_LIST_DISABLED_MESSAGE.into());
        attach_guardrails_headers(&mut resp, guardrails_stats);
        return resp;
    }
    let effective_model = state.registry.resolve_alias(&routing_model);
    if effective_model != requested_model {
        body["model"] = Value::String(effective_model);
    }
    let mut disconnect_guard = HandlerDisconnectGuard::armed(DisconnectBooking {
        state: state.clone(),
        requested_model: requested_model.clone(),
        role: role.clone(),
        started,
        streamed: false,
        operation: operation.name(),
        request_id: request_id.clone(),
        trace_id: trace_id.clone(),
        tags: tags.clone(),
    });
    state.refresh_budget().await;
    let mut explain = None;
    let routed = router
        .route_operation_traced(
            body,
            operation,
            multipart,
            &mut explain,
            trace.clone(),
            deadline,
        )
        .await;
    note_deadline_exhausted(&state, &routed, &explain);
    let route_failovers = explanation_failovers(&explain);
    let served_model_header = explain.as_ref().and_then(|e| e.served.clone());
    let combo_strategy_header = explain
        .as_ref()
        .and_then(|e| e.combo_strategy)
        .map(|strategy| strategy.as_str());
    match routed {
        Ok(routed) => {
            let candidate = routed.candidate;
            let provider = routed.provider;
            let dropped_fields = routed.dropped_fields;
            // No usage from the upstream is an estimated zero,
            // never a reported zero (chat discipline).
            let mut usage = routed
                .usage
                .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
            if speech_input_chars.is_some() {
                usage.speech_input_chars = speech_input_chars;
            }
            let mut rec = record_for(
                &requested_model,
                &candidate,
                &provider,
                StatusCode::OK.as_u16(),
                false,
                &usage,
                started,
                routed.fell_back_past as u32,
                role,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            rec.route_explanation = explanation_json(&explain);
            rec.operation = operation.name().to_string();
            let cost = state.record_usage(rec).await;
            disconnect_guard.disarm();
            state
                .health
                .record_provider_latency(&provider, started.elapsed().as_millis() as u64);
            let latency_ms = started.elapsed().as_millis() as u64;
            let mut resp = match routed.response {
                UpstreamResponse::Json {
                    body: mut resp_body,
                    ..
                } => {
                    // Echo the client's model string where the
                    // upstream stated one; never invent fields
                    // the shape does not carry (images/rerank).
                    if resp_body.get("model").is_some() {
                        resp_body["model"] = Value::String(requested_model.clone());
                    }
                    if matches!(
                        operation,
                        UpstreamOperation::ImagesGenerations | UpstreamOperation::ImagesEdits
                    ) {
                        ensure_created(&mut resp_body);
                    }
                    inject_usage_cost(&mut resp_body, cost);
                    (StatusCode::OK, Json(resp_body)).into_response()
                }
                UpstreamResponse::Binary(binary) => {
                    let vibe_router_core::BinaryResponse {
                        content_type,
                        body: bytes,
                        ..
                    } = *binary;
                    let mut resp = Response::new(Body::from(bytes));
                    resp.headers_mut().insert(
                        header::CONTENT_TYPE,
                        side_binary_content_type(operation, content_type.as_deref()),
                    );
                    resp
                }
                UpstreamResponse::Stream { .. } | UpstreamResponse::Transport(_) => {
                    // Side operations never stream and the router
                    // never returns Ok with a transport failure.
                    tracing::error!("router returned a non-side response for {operation:?}");
                    return error_response(&RouterError::Internal(
                        "upstream response escaped the router".into(),
                    ));
                }
            };
            attach_telemetry_headers(&mut resp, cost, latency_ms, false, &provider);
            attach_dropped_fields_header(&mut resp, &dropped_fields);
            attach_route_headers(
                &mut resp,
                route_failovers,
                served_model_header.as_deref(),
                combo_strategy_header,
            );
            attach_guardrails_headers(&mut resp, guardrails_stats);
            // Side success bodies are upstream-shaped bytes
            // (audio, transcript text, JSON): never let a
            // browser sniff them into another type.
            resp.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp
        }
        Err(err) => {
            let status = err.status();
            let mut rec = record_for(
                &requested_model,
                &Candidate::direct(&requested_model),
                "",
                status,
                false,
                &vibe_router_core::Usage::default(),
                started,
                route_failovers,
                role,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            rec.error_code = Some(err.code().to_string());
            rec.route_explanation = explanation_json(&explain);
            rec.operation = operation.name().to_string();
            state.record_usage_deferred(rec);
            disconnect_guard.disarm();
            let mut resp = error_response(&err);
            attach_route_headers(
                &mut resp,
                route_failovers,
                served_model_header.as_deref(),
                combo_strategy_header,
            );
            attach_guardrails_headers(&mut resp, guardrails_stats);
            resp
        }
    }
}

/// JSON side endpoints share one handler shape; each public
/// handler below pins its operation.
#[allow(clippy::too_many_arguments)]
async fn side_json(
    state: Arc<AppState>,
    permit: RequestPermit,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: Value,
    operation: UpstreamOperation,
    request_id: String,
    trace: Option<vibe_router_core::TraceContext>,
    deadline: Result<Option<vibe_router_core::ClientDeadline>, String>,
    tags: crate::request_id::InferenceTags,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, false) {
        return err;
    }
    // Client-stated request tags (wave 74 batch B): loud
    // 400 before shape checks; header wins over body
    // `metadata.tags`, body forwarded exactly as it
    // arrived.
    let tags = match tags.resolve(&body) {
        Ok(tags) => tags,
        Err(message) => return side_bad_request(message),
    };
    // Client deadline (wave 72 batch B): loud 400 before
    // shape checks, like the guardrails header below.
    let deadline = match deadline {
        Ok(deadline) => deadline,
        Err(message) => return side_bad_request(message),
    };
    // An invalid guardrails header is a 400 on side surfaces
    // exactly as on chat (resolved before shape checks so the
    // verdict never depends on which error came first).
    let guardrails = match resolve_guardrails(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => return side_bad_request(message),
    };
    // `models[]` fallback list (wave 48), as on chat.
    let (requested_model, model_list) = match parse_model_list_ingress(&body) {
        Ok(pair) => pair,
        Err(message) => return side_bad_request(message),
    };
    if requested_model.trim().is_empty() {
        return side_bad_request("`model` is required and must be a string".into());
    }
    if requested_model.len() > MAX_MODEL_NAME_BYTES {
        return side_bad_request(format!("`model` exceeds {MAX_MODEL_NAME_BYTES} bytes"));
    }
    if let Some(message) = validate_side_shape(operation, &body) {
        return side_bad_request(message);
    }
    side_route(
        state,
        permit,
        &headers,
        requested_model,
        body,
        operation,
        None,
        guardrails,
        model_list,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn embeddings(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    side_json(
        state,
        permit,
        headers,
        uri,
        body,
        UpstreamOperation::Embeddings,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn rerank(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    side_json(
        state,
        permit,
        headers,
        uri,
        body,
        UpstreamOperation::Rerank,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn moderations(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    side_json(
        state,
        permit,
        headers,
        uri,
        body,
        UpstreamOperation::Moderations,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn audio_speech(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    side_json(
        state,
        permit,
        headers,
        uri,
        body,
        UpstreamOperation::AudioSpeech,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn images_generations(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    side_json(
        state,
        permit,
        headers,
        uri,
        body,
        UpstreamOperation::ImagesGenerations,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

/// Multipart side surfaces (`POST /v1/audio/transcriptions`,
/// `POST /v1/audio/translations`, `POST /v1/images/edits`) —
/// multipart form (`model` plus the operation's file/image
/// parts and provider fields verbatim — except parts named
/// `models` / `provider` or in the router-internal `_vibe_*`
/// namespace, which are a loud 400: router routing fields
/// have no multipart spelling and internal markers must
/// never forward for an upstream to reinterpret, wave 50
/// audit L2 / wave 57 audit). The form is parsed (bounded,
/// hand-rolled) so the
/// `model` part can be rewritten per candidate during
/// failover; parts re-encode at the transport under a fresh
/// boundary, every `image[]` part preserved.
#[allow(clippy::too_many_arguments)]
async fn side_multipart(
    state: Arc<AppState>,
    permit: RequestPermit,
    headers: axum::http::HeaderMap,
    uri: Uri,
    req: Request,
    operation: UpstreamOperation,
    request_id: String,
    trace: Option<vibe_router_core::TraceContext>,
    deadline: Result<Option<vibe_router_core::ClientDeadline>, String>,
    tags: crate::request_id::InferenceTags,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, false) {
        return err;
    }
    // Client-stated request tags (wave 74 batch B):
    // header spelling only on multipart surfaces; loud
    // 400 before the form is read, zero upstream
    // contact.
    let tags = match tags.resolve_header_only() {
        Ok(tags) => tags,
        Err(message) => return side_bad_request(message),
    };
    // Client deadline (wave 72 batch B): loud 400 before
    // the form is read, zero upstream contact.
    let deadline = match deadline {
        Ok(deadline) => deadline,
        Err(message) => return side_bad_request(message),
    };
    let guardrails = match resolve_guardrails(&state, &headers) {
        Ok(cfg) => cfg,
        Err(message) => return side_bad_request(message),
    };
    // Duplicate Content-Type is loud, not first-wins
    // (wave 78 batch B, the JSON ingress discipline).
    if req.headers().get_all(header::CONTENT_TYPE).iter().count() > 1 {
        return side_bad_request(
            "`Content-Type` header must appear exactly once; \
             duplicate or multiple values are not merged"
                .into(),
        );
    }
    let boundary = match multipart_boundary(req.headers()) {
        Some(boundary) => boundary,
        None => {
            return openai_error_code(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "requests must carry Content-Type: multipart/form-data with a boundary",
                "invalid_request",
            );
        }
    };
    let body_deadline = state.body_read_timeout();
    let bytes = match tokio::time::timeout(
        body_deadline,
        axum::body::to_bytes(req.into_body(), MAX_MULTIPART_UPLOAD_BYTES),
    )
    .await
    {
        Err(_) => {
            return openai_error_code(
                StatusCode::REQUEST_TIMEOUT,
                &format!(
                    "request body was not fully received within {} ms",
                    body_deadline.as_millis()
                ),
                "request_timeout",
            );
        }
        Ok(Err(_)) => {
            return openai_error_code(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds the 26 MiB upload limit",
                "invalid_request",
            );
        }
        Ok(Ok(bytes)) => bytes,
    };
    let parts = match parse_multipart(&bytes, &boundary) {
        Ok(parts) => parts,
        Err(message) => return side_bad_request(message),
    };
    // Router-enforced routing fields have no multipart
    // spelling (wave 50 audit L2; `fallbacks` wave 68;
    // `plugins` wave 71): a part named `models`,
    // `provider`, `fallbacks`, or `plugins` used
    // to forward verbatim, where an upstream
    // could read it as a fallback list / provider preference
    // the router never enforced. The router-internal
    // `_vibe_*` namespace forwarded the same way (wave 57
    // audit): JSON ingress strips/forbids those markers, so
    // a forged `_vibe_retry` / `_vibe_models` part must not
    // ride multipart upstream either. Consistent with the
    // JSON surfaces (a `models[]` list while the opt-in is
    // off, an unsupported `provider.*` key), both are a loud
    // 400 naming the part — never forwarded, never silently
    // stripped. (`response_format` stays a legitimate
    // transcription/translation field; the price-ceiling
    // header remains the multipart spelling for caps.)
    if let Some(part) = parts
        .iter()
        .find(|part| is_multipart_routing_part(&part.name))
    {
        return side_bad_request(format!(
            "multipart form part `{}` is not supported on {}: \
             routing fields have no multipart spelling and \
             router-internal `_vibe_*` fields are never forwarded; \
             send a single `model` (the `x-vibe-max-price` \
             header still caps price)",
            part.name,
            operation.name()
        ));
    }
    // Exactly one `model` part, and it must be a plain field:
    // a second `model` part hiding behind a filename would
    // forward unscanned and unrewritten (wave 34 audit M4).
    let model_parts: Vec<&MultipartPart> =
        parts.iter().filter(|part| part.name == "model").collect();
    if model_parts.len() != 1 || model_parts[0].filename.is_some() {
        return side_bad_request(
            "exactly one `model` form field (without a filename) is required".into(),
        );
    }
    let requested_model = String::from_utf8_lossy(&model_parts[0].data)
        .trim()
        .to_string();
    if requested_model.is_empty() || requested_model.len() > MAX_MODEL_NAME_BYTES {
        return side_bad_request("`model` is required and must be a non-empty string".into());
    }
    if requested_model.chars().any(char::is_control) {
        return side_bad_request("`model` is not a model string".into());
    }
    if let Some(message) = validate_multipart_shape(operation, &parts) {
        return side_bad_request(message);
    }
    side_route(
        state,
        permit,
        &headers,
        requested_model.clone(),
        json!({"model": requested_model}),
        operation,
        Some(parts),
        guardrails,
        None,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

/// A multipart part naming a router routing field or a
/// router-internal marker, in any spelling a form parser
/// might reinterpret as that field: plain, `[]`, or
/// bracket-index (`models[0]`, `provider[max_price]`,
/// `_vibe_retry[0]` — wave 60 audit for `[]`, wave 61 for
/// the bracket-index forms).
fn is_multipart_routing_part(name: &str) -> bool {
    name.starts_with("_vibe_")
        || ["models", "provider", "fallbacks", "plugins"]
            .iter()
            .any(|field| {
                name == *field
                    || name
                        .strip_prefix(field)
                        .is_some_and(|rest| rest.starts_with('['))
            })
}

/// Per-operation multipart shape validation. Extra parts pass
/// through verbatim — the upstream owns its full schema —
/// but known singleton fields appear at most once, so no
/// second copy can ride along for the upstream to pick
/// between (wave 58 audit: only `prompt`/`mask`/`n`/
/// `stream`/`model`/`file` were checked; a duplicated
/// `language`/`response_format`/`temperature`/`size`/…
/// forwarded both copies and the upstream's parser chose).
/// Array spellings (`image[]`, `timestamp_granularities[]`,
/// `include[]`) stay repeatable; every other bracket
/// spelling of a known field (`model[]`, `model[0]`,
/// `image[0]`, …) is rejected (wave 60 audit for `[]`,
/// wave 61 for bracket-index: it forwarded for a
/// bracket-parsing upstream to reinterpret while the
/// duplicate singular was a loud 400). Unknown
/// provider-extension parts still pass verbatim however
/// often they repeat. Singular + `[]` spellings of an
/// audio array field must not mix (wave 59, speaker
/// fields wave 62), a filename-bearing known singleton
/// text field rejects (wave 62), and
/// `stream` must state false (these surfaces do not stream
/// through the router, the JSON side rule in multipart
/// spelling).
fn validate_multipart_shape(
    operation: UpstreamOperation,
    parts: &[MultipartPart],
) -> Option<String> {
    let any = |name: &str| -> Vec<&MultipartPart> {
        parts.iter().filter(|part| part.name == name).collect()
    };
    // Routing/internal fields in any spelling (the ingress
    // check in `side_multipart` runs first; this keeps the
    // shape validator self-contained).
    if let Some(part) = parts
        .iter()
        .find(|part| is_multipart_routing_part(&part.name))
    {
        return Some(format!(
            "multipart form part `{}` is not supported on {}: \
             routing fields have no multipart spelling and \
             router-internal `_vibe_*` fields are never forwarded",
            part.name,
            operation.name()
        ));
    }
    // `stream`: at most one plain part, stating false.
    let stream_parts = any("stream");
    if stream_parts.len() > 1 || stream_parts.first().is_some_and(|p| p.filename.is_some()) {
        return Some("at most one `stream` form field (without a filename) is allowed".into());
    }
    if let Some(part) = stream_parts.first() {
        let value = String::from_utf8_lossy(&part.data);
        match value.trim().to_ascii_lowercase().as_str() {
            "false" | "0" => {}
            "true" | "1" => {
                return Some(format!(
                    "streaming is not supported on POST /v1/{}",
                    operation.name()
                ));
            }
            _ => return Some("`stream` must be a boolean".into()),
        }
    }
    // Known singleton fields beyond the ones checked
    // individually below (`model`/`stream` above,
    // `file`/`prompt`/`mask`/`n` in the operation arms):
    // a duplicate is a loud 400 naming the field, never
    // two copies for the upstream parser to choose between
    // (wave 58 audit).
    let singletons: &[&str] = match operation {
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations => &[
            "language",
            "prompt",
            "response_format",
            "temperature",
            "chunking_strategy",
            // Singular spellings of the array fields; the
            // `[]` spellings are the repeatable forms.
            "timestamp_granularities",
            "include",
        ],
        UpstreamOperation::ImagesEdits => &[
            "size",
            "quality",
            "response_format",
            "user",
            "background",
            "input_fidelity",
            "output_format",
            "output_compression",
            "partial_images",
        ],
        _ => &[],
    };
    for field in singletons {
        if any(field).len() > 1 {
            return Some(format!(
                "at most one `{field}` form field is allowed on {}",
                operation.name()
            ));
        }
    }
    // Wave 60 audit, widened wave 61: every bracket
    // spelling of a known field is rejected naming the
    // part — the `[]` spelling of a singleton (`model[]`)
    // and every bracket-index spelling (`model[0]`,
    // `chunking_strategy[type]`, `image[0]`) forwarded for
    // a bracket-parsing upstream to reinterpret as the
    // known field beside the router-checked plain part.
    // Only the exact `[]` spelling of the genuinely array
    // fields keeps it.
    let known_fields: &[(&str, bool)] = match operation {
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations => &[
            ("model", false),
            ("stream", false),
            ("file", false),
            ("language", false),
            ("prompt", false),
            ("response_format", false),
            ("temperature", false),
            ("chunking_strategy", false),
            ("timestamp_granularities", true),
            ("include", true),
            ("known_speaker_names", true),
            ("known_speaker_references", true),
        ],
        UpstreamOperation::ImagesEdits => &[
            ("model", false),
            ("stream", false),
            ("file", false),
            ("prompt", false),
            ("mask", false),
            ("n", false),
            ("size", false),
            ("quality", false),
            ("response_format", false),
            ("user", false),
            ("background", false),
            ("input_fidelity", false),
            ("output_format", false),
            ("output_compression", false),
            ("partial_images", false),
            ("image", true),
        ],
        _ => &[],
    };
    for part in parts {
        for (field, array_field) in known_fields {
            let bracketed = part
                .name
                .strip_prefix(field)
                .is_some_and(|rest| rest.starts_with('['));
            if bracketed && !(*array_field && part.name == format!("{field}[]")) {
                return Some(if *array_field {
                    format!(
                        "`{}` is not supported on {}: send `{field}` or `{field}[]` parts",
                        part.name,
                        operation.name()
                    )
                } else {
                    format!(
                        "`{}` is not supported on {}: `{field}` is a single form field, \
                         send one `{field}` part",
                        part.name,
                        operation.name()
                    )
                });
            }
        }
    }
    // Wave 62 audit (defensive): a filename-bearing known
    // singleton text field rejects naming the field — the
    // `model`/`stream`/`prompt`/`n` rule extended to every
    // other known singleton (`language`, `size`, `user`,
    // …), where a form parser may read the part as an
    // uploaded file instead of the field value the router
    // checked. The genuine file fields (`file`, `mask`,
    // `image`) keep their filenames; unknown extension
    // parts are the upstream's schema and pass as before.
    // One exception: the audio `prompt` part with a
    // filename is an established scanned text carrier
    // (wave 34 audit — guardrails redact it like any text
    // part), so it stays accepted; the edits `prompt`
    // keeps its plain-field rule.
    for (field, array_field) in known_fields {
        // The singular spelling of an array field that is
        // itself a singleton (`timestamp_granularities`,
        // `include`) counts too; `any` matches the exact
        // singular name, never the `[]` spelling.
        let audio_prompt_carrier = *field == "prompt"
            && matches!(
                operation,
                UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations
            );
        if (!array_field || singletons.contains(field))
            && !matches!(*field, "file" | "mask")
            && !audio_prompt_carrier
            && any(field).iter().any(|part| part.filename.is_some())
        {
            return Some(format!(
                "at most one `{field}` form field (without a filename) is allowed on {}",
                operation.name()
            ));
        }
    }
    // Wave 59 audit, widened wave 62 to the speaker fields:
    // singular + array spellings of the audio array fields
    // must not mix either (the image rule, wave 58): both
    // forwarded and the upstream parser chose between
    // them. Repeated `[]` parts stay accepted.
    if matches!(
        operation,
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations
    ) {
        for field in [
            "timestamp_granularities",
            "include",
            "known_speaker_names",
            "known_speaker_references",
        ] {
            if !any(field).is_empty() && !any(&format!("{field}[]")).is_empty() {
                return Some(format!(
                    "use a single `{field}` spelling on {}: one `{field}` part, \
                     or one or more `{field}[]` parts, not both spellings",
                    operation.name()
                ));
            }
        }
    }
    match operation {
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations => {
            // Exactly one `file` part (wave 37 audit): a
            // duplicate used to ride guardrails-exempt as
            // "audio bytes" while the upstream picked
            // whichever copy it liked — the unscanned second
            // file was the bypass. Reject at ingress; the
            // transport encoder drops duplicates as the
            // second lock.
            let file_parts = any("file");
            if file_parts.len() != 1 || file_parts[0].data.is_empty() {
                return Some("exactly one non-empty `file` form part is required".into());
            }
            // The temperature part is parsed loud (wave 78
            // batch B: garbage and out-of-range values
            // forwarded for the upstream to reject). The
            // transcription dialect range is 0..=1.
            if let Some(part) = any("temperature").first() {
                let value = String::from_utf8_lossy(&part.data);
                let parsed = value.trim().parse::<f64>();
                if !parsed.is_ok_and(|t| t.is_finite() && (0.0..=1.0).contains(&t)) {
                    return Some("`temperature` must be a number between 0 and 1".into());
                }
            }
            None
        }
        UpstreamOperation::ImagesEdits => {
            // One image spelling only (wave 58 audit):
            // exactly one `image` part, or one or more
            // `image[]` parts. A repeated singular `image`,
            // or mixing both spellings, forwarded every copy
            // and the upstream's parser picked — silently
            // dropping images it did not read. Each part
            // non-empty; every accepted part forwards.
            let image_parts: Vec<&MultipartPart> = parts
                .iter()
                .filter(|part| part.name == "image" || part.name == "image[]")
                .collect();
            if image_parts.is_empty() || image_parts.iter().any(|part| part.data.is_empty()) {
                return Some(
                    "at least one non-empty `image` (or `image[]`) form part is required".into(),
                );
            }
            let singular = any("image").len();
            if singular > 1 || (singular == 1 && !any("image[]").is_empty()) {
                return Some(
                    "use a single image spelling on images/edits: one `image` part,                      or one or more `image[]` parts, not repeated `image` or both spellings"
                        .into(),
                );
            }
            // Exactly one plain, non-empty, capped `prompt`
            // (the generations prompt rule, multipart form).
            let prompt_parts = any("prompt");
            if prompt_parts.len() != 1 || prompt_parts[0].filename.is_some() {
                return Some(
                    "exactly one `prompt` form field (without a filename) is required".into(),
                );
            }
            let prompt = String::from_utf8_lossy(&prompt_parts[0].data);
            if prompt.trim().is_empty() {
                return Some("`prompt` is required and must be a non-empty string".into());
            }
            if prompt.chars().count() > MAX_IMAGE_PROMPT_CHARS {
                return Some(format!(
                    "`prompt` exceeds {MAX_IMAGE_PROMPT_CHARS} characters"
                ));
            }
            // Optional `mask`: at most one, non-empty.
            let mask_parts = any("mask");
            if mask_parts.len() > 1 || mask_parts.first().is_some_and(|p| p.data.is_empty()) {
                return Some("at most one non-empty `mask` form part is allowed".into());
            }
            // An undefined `file` part forwards (and scans,
            // wave 56), but only one: the transport encoder
            // forwards a single `file` part, so a duplicate
            // used to drop silently at encode (wave 57
            // audit). Reject loud at ingress instead.
            if any("file").len() > 1 {
                return Some("at most one `file` form part is allowed on images/edits".into());
            }
            // Optional `n`: one plain field, integer 1..=10
            // (the generations rule).
            let n_parts = any("n");
            if n_parts.len() > 1 || n_parts.first().is_some_and(|p| p.filename.is_some()) {
                return Some("at most one `n` form field (without a filename) is allowed".into());
            }
            if let Some(part) = n_parts.first() {
                let value = String::from_utf8_lossy(&part.data);
                match value.trim().parse::<u64>() {
                    Ok(n) if (1..=10).contains(&n) => {}
                    _ => return Some("`n` must be an integer between 1 and 10".into()),
                }
            }
            None
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn audio_transcriptions(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    req: Request,
) -> Response {
    side_multipart(
        state,
        permit,
        headers,
        uri,
        req,
        UpstreamOperation::AudioTranscriptions,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn audio_translations(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    req: Request,
) -> Response {
    side_multipart(
        state,
        permit,
        headers,
        uri,
        req,
        UpstreamOperation::AudioTranslations,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn images_edits(
    State(state): State<Arc<AppState>>,
    _auth: InferenceAuth,
    InferencePermit(permit): InferencePermit,
    InferenceRequestId(request_id): InferenceRequestId,
    InferenceTraceContext(trace): InferenceTraceContext,
    InferenceDeadline(deadline): InferenceDeadline,
    InferenceTags(tags): InferenceTags,
    headers: axum::http::HeaderMap,
    uri: Uri,
    req: Request,
) -> Response {
    side_multipart(
        state,
        permit,
        headers,
        uri,
        req,
        UpstreamOperation::ImagesEdits,
        request_id,
        trace,
        deadline,
        tags,
    )
    .await
}

/// The `boundary` parameter of a `multipart/form-data`
/// content type, when present and sane (1..=70 chars, no
/// whitespace/controls — RFC 2046 bchars, conservatively).
fn multipart_boundary(headers: &axum::http::HeaderMap) -> Option<String> {
    if headers.get_all(header::CONTENT_TYPE).iter().count() > 1 {
        return None;
    }
    let raw = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let mut segments = raw.split(';');
    if !segments
        .next()?
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return None;
    }
    for segment in segments {
        let (name, value) = segment.split_once('=')?;
        if name.trim().eq_ignore_ascii_case("boundary") {
            let value = value.trim().trim_matches('"');
            if !value.is_empty()
                && value.len() <= 70
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "'()+_,-./:=? ".contains(c))
                && !value.ends_with(' ')
            {
                return Some(value.to_string());
            }
            return None;
        }
    }
    None
}

/// Parse a multipart body into parts. Bounded: at most 32
/// parts, 8 KiB of headers per part, names/filenames capped.
/// Anything malformed is an error message, never a panic or a
/// silently truncated form — a form the router cannot parse
/// exactly must not forward approximately.
fn parse_multipart(bytes: &[u8], boundary: &str) -> Result<Vec<MultipartPart>, String> {
    let delimiter = format!("--{boundary}").into_bytes();
    let separator = {
        let mut sep = b"\r\n".to_vec();
        sep.extend_from_slice(&delimiter);
        sep
    };
    // The body opens with the delimiter (a preamble is not
    // accepted: clients that send one are not speaking the
    // shape this endpoint states).
    if !bytes.starts_with(&delimiter) {
        return Err("malformed multipart body: missing opening boundary".into());
    }
    let mut rest = &bytes[delimiter.len()..];
    let mut parts = Vec::new();
    loop {
        if rest.starts_with(b"--") {
            // Closing delimiter; an optional trailing CRLF.
            let tail = &rest[2..];
            if tail.is_empty() || tail == b"\r\n" {
                break;
            }
            return Err("malformed multipart body: trailing data after closing boundary".into());
        }
        if !rest.starts_with(b"\r\n") {
            return Err("malformed multipart body: expected CRLF after boundary".into());
        }
        rest = &rest[2..];
        // Headers end at the first blank line.
        let header_end = find_subslice(rest, b"\r\n\r\n")
            .ok_or_else(|| "malformed multipart part: unterminated headers".to_string())?;
        if header_end > 8192 {
            return Err("multipart part headers exceed 8 KiB".into());
        }
        let header_text = String::from_utf8_lossy(&rest[..header_end]).into_owned();
        let data_start = header_end + 4;
        // Data runs to the CRLF before the next delimiter.
        let data_end = find_subslice(&rest[data_start..], &separator)
            .ok_or_else(|| "malformed multipart body: missing closing boundary".to_string())?;
        let data = rest[data_start..data_start + data_end].to_vec();
        rest = &rest[data_start + data_end + separator.len()..];
        parts.push(parse_multipart_part(&header_text, data)?);
        if parts.len() > 32 {
            return Err("multipart form exceeds 32 parts".into());
        }
    }
    if parts.is_empty() {
        return Err("multipart form carries no parts".into());
    }
    Ok(parts)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Split a `Content-Disposition` value on `;` outside quoted
/// strings (wave 56 audit): `filename="a;b.png"` is one
/// parameter, not two. A backslash inside quotes escapes the
/// next character, so `\"` does not end the value. An
/// unterminated quote runs to the end of the header — the
/// parameter then fails the caller's shape checks as before,
/// never silently splits.
fn split_disposition_segments(value: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if in_quotes && ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ';' && !in_quotes {
            segments.push(&value[start..idx]);
            start = idx + 1;
        }
    }
    segments.push(&value[start..]);
    segments
}

/// Decode an RFC 5987 extended parameter value
/// (`charset'lang'percent-encoded`, wave 78 batch B):
/// UTF-8 and ISO-8859-1 charsets, percent-decoding
/// strict (a malformed `%` escape, an unknown charset,
/// or bytes invalid in the stated charset are loud,
/// never a silently dropped or mangled name).
fn decode_rfc5987(raw: &str, param: &str) -> Result<String, String> {
    let malformed = || format!("multipart `{param}` parameter is malformed");
    let raw = raw
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(raw);
    let mut pieces = raw.splitn(3, '\'');
    let charset = pieces.next().unwrap_or_default();
    let lang = pieces.next().ok_or_else(malformed)?;
    let encoded = pieces.next().ok_or_else(malformed)?;
    if !lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(malformed());
    }
    let bytes = encoded.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = encoded.get(i + 1..i + 3).ok_or_else(malformed)?;
            decoded.push(u8::from_str_radix(hex, 16).map_err(|_| malformed())?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(decoded).map_err(|_| malformed())
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        Ok(decoded.iter().map(|b| char::from(*b)).collect())
    } else {
        Err(format!(
            "multipart `{param}` charset is not supported: send UTF-8"
        ))
    }
}

/// One part's headers: `Content-Disposition: form-data;
/// name="…"; filename="…"` plus an optional `Content-Type`.
/// Unknown headers are ignored; a missing disposition or
/// name is malformed. Duplicates are loud (wave 78 batch
/// B: a second disposition line, a repeated
/// `name=`/`filename=`/`name*=`/`filename*=` parameter, a
/// second `Content-Type`, or a parameter without `=` used
/// to merge/skip silently, so the part the router checked
/// was not necessarily the part an upstream parser read).
/// `name*`/`filename*` (RFC 5987) decode and win over the
/// plain spelling when both are sent (the decoded value
/// is the real name; the plain one is the ASCII fallback
/// for parsers without RFC 5987). A non-identity
/// `Content-Transfer-Encoding` (base64,
/// quoted-printable, …) is loud: the encoded bytes are
/// not the file, and forwarding them as one corrupts it.
fn parse_multipart_part(header_text: &str, data: Vec<u8>) -> Result<MultipartPart, String> {
    let mut name: Option<String> = None;
    let mut name_star: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut filename_star: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut seen_disposition = false;
    let mut seen_transfer_encoding = false;
    for line in header_text.lines() {
        let Some((field, value)) = line.split_once(':') else {
            return Err("malformed multipart part header".into());
        };
        let value = value.trim();
        if field.trim().eq_ignore_ascii_case("content-disposition") {
            if seen_disposition {
                return Err("multipart part carries duplicate Content-Disposition headers".into());
            }
            seen_disposition = true;
            let mut segments = split_disposition_segments(value).into_iter();
            if !segments
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("form-data"))
            {
                return Err("multipart part is not form-data".into());
            }
            for segment in segments {
                if segment.trim().is_empty() {
                    // A trailing `;` states no parameter.
                    continue;
                }
                let Some((param, raw)) = segment.split_once('=') else {
                    return Err("malformed multipart Content-Disposition parameter".into());
                };
                let param = param.trim().to_ascii_lowercase();
                let raw = raw.trim();
                let slot = match param.as_str() {
                    "name" => &mut name,
                    "name*" => &mut name_star,
                    "filename" => &mut filename,
                    "filename*" => &mut filename_star,
                    // Unknown parameters stay ignored (an
                    // upstream extension), as before.
                    _ => continue,
                };
                if slot.is_some() {
                    return Err(format!(
                        "multipart part carries duplicate `{param}` parameters"
                    ));
                }
                *slot = Some(if param.ends_with('*') {
                    decode_rfc5987(raw, &param)?
                } else {
                    raw.strip_prefix('"')
                        .and_then(|v| v.strip_suffix('"'))
                        .unwrap_or(raw)
                        .replace("\\\"", "\"")
                        .replace("\\\\", "\\")
                });
            }
        } else if field.trim().eq_ignore_ascii_case("content-type") {
            if content_type.is_some() {
                return Err("multipart part carries duplicate Content-Type headers".into());
            }
            content_type = Some(value.to_string());
        } else if field
            .trim()
            .eq_ignore_ascii_case("content-transfer-encoding")
        {
            if seen_transfer_encoding {
                return Err(
                    "multipart part carries duplicate Content-Transfer-Encoding headers".into(),
                );
            }
            seen_transfer_encoding = true;
            // 7bit/8bit/binary are the identity encodings;
            // anything else means the bytes on the wire are
            // an encoding of the part, not the part.
            if !matches!(
                value.to_ascii_lowercase().as_str(),
                "7bit" | "8bit" | "binary"
            ) {
                return Err(
                    "multipart part Content-Transfer-Encoding is not supported: \
                     send the part bytes unencoded (7bit, 8bit, or binary)"
                        .into(),
                );
            }
        }
    }
    let name = name_star
        .or(name)
        .ok_or_else(|| "multipart part carries no name".to_string())?;
    let filename = filename_star.or(filename);
    if name.is_empty() || name.len() > 128 || name.contains(['\r', '\n']) {
        return Err("multipart part name is empty or too long".into());
    }
    if filename.as_ref().is_some_and(|f| f.len() > 512) {
        return Err("multipart filename exceeds 512 bytes".into());
    }
    // A bare CR/LF inside a filename or content-type cannot
    // be re-emitted upstream: the transport encoder used to
    // strip the filename / content-type header silently, so
    // the upstream received a different part than the
    // client sent (wave 57 audit). Loud at ingress, like a
    // CR/LF part name above.
    if filename.as_ref().is_some_and(|f| f.contains(['\r', '\n'])) {
        return Err("multipart filename must not contain CR or LF".into());
    }
    if content_type.as_ref().is_some_and(|c| c.len() > 256) {
        return Err("multipart part content-type exceeds 256 bytes".into());
    }
    if content_type
        .as_ref()
        .is_some_and(|c| c.contains(['\r', '\n']))
    {
        return Err("multipart part content-type must not contain CR or LF".into());
    }
    Ok(MultipartPart {
        name,
        filename,
        content_type,
        data,
    })
}

#[cfg(test)]
mod multipart_part_tests {
    use super::{parse_multipart_part, validate_multipart_shape, MultipartPart, UpstreamOperation};

    #[test]
    fn quoted_semicolon_in_filename_and_name_survives() {
        // Wave 56 audit: the disposition split on every `;`,
        // so a quoted `filename="a;b.png"` was mangled to
        // `a` (and the tail read as a bogus parameter).
        let part = parse_multipart_part(
            "Content-Disposition: form-data; name=\"image\"; filename=\"a;b.png\"\r\n\
             Content-Type: image/png",
            b"PNG".to_vec(),
        )
        .expect("quoted-semicolon filename parses");
        assert_eq!(part.name, "image");
        assert_eq!(part.filename.as_deref(), Some("a;b.png"));
        assert_eq!(part.content_type.as_deref(), Some("image/png"));
        // Same for a quoted name, with parameters after it.
        let part = parse_multipart_part(
            "Content-Disposition: form-data; name=\"a;b\"; filename=\"c.png\"",
            b"PNG".to_vec(),
        )
        .expect("quoted-semicolon name parses");
        assert_eq!(part.name, "a;b");
        assert_eq!(part.filename.as_deref(), Some("c.png"));
        // An escaped quote inside the value does not end it.
        let part = parse_multipart_part(
            "Content-Disposition: form-data; name=\"image\"; filename=\"a\\\";b.png\"",
            b"PNG".to_vec(),
        )
        .expect("escaped-quote filename parses");
        assert_eq!(part.filename.as_deref(), Some("a\";b.png"));
    }

    #[test]
    fn bare_cr_in_filename_or_content_type_is_rejected_at_parse() {
        // Wave 57 audit: a bare CR inside a quoted filename
        // or a content-type survived parsing, then the
        // transport encoder silently stripped the filename /
        // content-type header — the upstream received a
        // different part than the client sent. Loud at
        // ingress instead, like a CR/LF part name.
        for header in [
            "Content-Disposition: form-data; name=\"image\"; filename=\"a\rb.png\"",
            "Content-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\n\
             Content-Type: image/png\rx-injected: 1",
            "Content-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\n\
             Content-Type: image/\rpng",
        ] {
            assert!(
                parse_multipart_part(header, b"PNG".to_vec()).is_err(),
                "bare CR must reject: {header:?}"
            );
        }
    }

    #[test]
    fn duplicate_file_parts_on_edits_are_rejected_at_ingress() {
        // Wave 57 audit: an undefined `file` part on edits
        // forwards (and scans, wave 56), but the transport
        // encoder forwards only the first `file` part, so a
        // duplicate was silently dropped upstream. Reject
        // duplicates loud; one `file` part stays forwarded.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let base = vec![
            part("model", None, "img/m"),
            part("image", Some("a.png"), "PNG"),
            part("prompt", None, "edit it"),
        ];
        let mut one_file = base.clone();
        one_file.push(part("file", Some("notes.txt"), "notes"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::ImagesEdits, &one_file),
            None
        );
        let mut two_files = one_file;
        two_files.push(part("file", Some("more.txt"), "more"));
        let message = validate_multipart_shape(UpstreamOperation::ImagesEdits, &two_files)
            .expect("duplicate file parts rejected");
        assert!(message.contains("file"), "{message}");
    }

    #[test]
    fn duplicate_known_singleton_fields_are_rejected() {
        // Wave 58 audit: known singleton fields beyond
        // prompt/mask/n/stream/model/file forwarded both
        // copies for the upstream parser to choose between.
        // Duplicates reject naming the field; array
        // spellings and unknown extension parts repeat
        // freely.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let audio = vec![
            part("model", None, "stt/m"),
            part("file", Some("a.wav"), "WAV"),
        ];
        for field in [
            "language",
            "prompt",
            "response_format",
            "temperature",
            "chunking_strategy",
            "timestamp_granularities",
            "include",
        ] {
            // A valid stated value per field (`temperature`
            // parses loud since wave 78 batch B).
            let value = if field == "temperature" { "0.5" } else { "one" };
            let mut parts = audio.clone();
            parts.push(part(field, None, value));
            parts.push(part(field, None, "two"));
            for operation in [
                UpstreamOperation::AudioTranscriptions,
                UpstreamOperation::AudioTranslations,
            ] {
                let message = validate_multipart_shape(operation, &parts)
                    .expect("duplicate singleton rejected");
                assert!(message.contains(field), "{field}: {message}");
            }
            // A single copy is fine.
            let mut parts = audio.clone();
            parts.push(part(field, None, value));
            assert_eq!(
                validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
                None,
                "{field} once"
            );
        }
        // Wave 59 audit: singular + array spellings mix
        // rejects naming the field, both operations.
        for field in ["timestamp_granularities", "include"] {
            let mut parts = audio.clone();
            parts.push(part(field, None, "one"));
            parts.push(part(&format!("{field}[]"), None, "two"));
            for operation in [
                UpstreamOperation::AudioTranscriptions,
                UpstreamOperation::AudioTranslations,
            ] {
                let message =
                    validate_multipart_shape(operation, &parts).expect("mixed spellings rejected");
                assert!(message.contains(field), "{field}: {message}");
            }
        }
        // Array spellings repeat.
        let mut parts = audio.clone();
        parts.push(part("timestamp_granularities[]", None, "word"));
        parts.push(part("timestamp_granularities[]", None, "segment"));
        parts.push(part("include[]", None, "logprobs"));
        parts.push(part("include[]", None, "usage"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
            None
        );

        let edits = vec![
            part("model", None, "img/m"),
            part("image", Some("a.png"), "PNG"),
            part("prompt", None, "edit it"),
        ];
        for field in [
            "size",
            "quality",
            "response_format",
            "user",
            "background",
            "input_fidelity",
            "output_format",
            "output_compression",
            "partial_images",
        ] {
            let mut parts = edits.clone();
            parts.push(part(field, None, "one"));
            parts.push(part(field, None, "two"));
            let message = validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts)
                .expect("duplicate singleton rejected");
            assert!(message.contains(field), "{field}: {message}");
        }
        // Unknown extension parts still pass verbatim,
        // repeated or not (the upstream owns its schema).
        let mut parts = edits.clone();
        parts.push(part("x-provider-option", None, "one"));
        parts.push(part("x-provider-option", None, "two"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts),
            None
        );
    }

    #[test]
    fn array_spelling_of_known_singletons_is_rejected() {
        // Wave 60 audit: the `[]` spelling of a known
        // singleton/routing field forwarded verbatim for
        // the upstream parser to reinterpret (`model[]`,
        // `language[]`, `size[]`, …), while the duplicate
        // singular was a loud 400. Only the genuinely
        // array fields (`image[]`,
        // `timestamp_granularities[]`, `include[]`) keep
        // the spelling; unknown extension `[]` parts still
        // pass verbatim.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let audio = vec![
            part("model", None, "stt/m"),
            part("file", Some("a.wav"), "WAV"),
        ];
        for field in [
            "model",
            "stream",
            "file",
            "language",
            "prompt",
            "response_format",
            "temperature",
            "chunking_strategy",
        ] {
            let mut parts = audio.clone();
            parts.push(part(&format!("{field}[]"), None, "x"));
            for operation in [
                UpstreamOperation::AudioTranscriptions,
                UpstreamOperation::AudioTranslations,
            ] {
                let message = validate_multipart_shape(operation, &parts)
                    .expect("array spelling of singleton rejected");
                assert!(message.contains(field), "{field}: {message}");
            }
        }
        let edits = vec![
            part("model", None, "img/m"),
            part("image", Some("a.png"), "PNG"),
            part("prompt", None, "edit it"),
        ];
        for field in [
            "model",
            "stream",
            "file",
            "prompt",
            "mask",
            "n",
            "size",
            "quality",
            "response_format",
            "user",
            "background",
            "input_fidelity",
            "output_format",
            "output_compression",
            "partial_images",
        ] {
            let mut parts = edits.clone();
            parts.push(part(&format!("{field}[]"), None, "x"));
            let message = validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts)
                .expect("array spelling of singleton rejected");
            assert!(message.contains(field), "{field}: {message}");
        }
        // The array fields and unknown extensions keep
        // their `[]` spelling.
        let mut parts = audio;
        parts.push(part("timestamp_granularities[]", None, "word"));
        parts.push(part("include[]", None, "logprobs"));
        parts.push(part("known_speaker_names[]", None, "alice"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
            None
        );
        let mut parts = edits;
        parts.push(part("x-provider-option[]", None, "x"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts),
            None
        );
    }

    #[test]
    fn bracket_index_spelling_of_known_fields_is_rejected() {
        // Wave 61 audit: wave 60 rejected the `[]` spelling
        // of known singleton/routing fields, but the
        // bracket-index spellings (`model[0]`,
        // `provider[max_price]`, `image[0]`, …) still
        // forwarded verbatim for a bracket-parsing upstream
        // (PHP/Rails-style form parsers) to reinterpret as
        // the known field — beside the router-checked plain
        // part, exactly the ambiguity `[]` was rejected
        // for. Only the exact `[]` spelling of the genuine
        // array fields stays; unknown extension brackets
        // still pass verbatim.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let audio = vec![
            part("model", None, "stt/m"),
            part("file", Some("a.wav"), "WAV"),
        ];
        for name in [
            "model[0]",
            "stream[0]",
            "file[0]",
            "language[0]",
            "prompt[0]",
            "response_format[0]",
            "temperature[0]",
            "chunking_strategy[type]",
            "timestamp_granularities[0]",
            "include[0]",
            "known_speaker_names[0]",
            "known_speaker_references[0]",
        ] {
            let mut parts = audio.clone();
            parts.push(part(name, None, "x"));
            for operation in [
                UpstreamOperation::AudioTranscriptions,
                UpstreamOperation::AudioTranslations,
            ] {
                let message = validate_multipart_shape(operation, &parts)
                    .expect("bracket-index spelling of known field rejected");
                assert!(message.contains(name), "{name}: {message}");
            }
        }
        let edits = vec![
            part("model", None, "img/m"),
            part("image", Some("a.png"), "PNG"),
            part("prompt", None, "edit it"),
        ];
        for name in [
            "model[0]",
            "stream[0]",
            "file[0]",
            "prompt[0]",
            "mask[0]",
            "n[0]",
            "size[0]",
            "quality[0]",
            "response_format[0]",
            "user[0]",
            "background[0]",
            "input_fidelity[0]",
            "output_format[0]",
            "output_compression[0]",
            "partial_images[0]",
            "image[0]",
        ] {
            let mut parts = edits.clone();
            parts.push(part(name, Some("b.png"), "x"));
            let message = validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts)
                .expect("bracket-index spelling of known field rejected");
            assert!(message.contains(name), "{name}: {message}");
        }
        // Routing fields in bracket spelling reject too.
        for name in [
            "models[0]",
            "provider[max_price]",
            "models[]",
            "_vibe_retry[0]",
        ] {
            let mut parts = audio.clone();
            parts.push(part(name, None, "x"));
            let message = validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts)
                .expect("bracket spelling of routing field rejected");
            assert!(message.contains(name), "{name}: {message}");
        }
        // Unknown extension brackets still pass verbatim.
        let mut parts = edits;
        parts.push(part("x-provider-option[0]", None, "x"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts),
            None
        );
    }

    #[test]
    fn edits_use_a_single_image_spelling() {
        // Wave 58 audit: repeated singular `image` parts,
        // or `image` mixed with `image[]`, forwarded every
        // copy and the upstream parser silently dropped the
        // spelling it did not read.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let edits = |images: Vec<MultipartPart>| {
            let mut parts = vec![part("model", None, "img/m")];
            parts.extend(images);
            parts.push(part("prompt", None, "edit it"));
            parts
        };
        // One `image`, or several `image[]`: accepted.
        assert_eq!(
            validate_multipart_shape(
                UpstreamOperation::ImagesEdits,
                &edits(vec![part("image", Some("a.png"), "PNG")])
            ),
            None
        );
        assert_eq!(
            validate_multipart_shape(
                UpstreamOperation::ImagesEdits,
                &edits(vec![
                    part("image[]", Some("a.png"), "PNG-A"),
                    part("image[]", Some("b.png"), "PNG-B"),
                ])
            ),
            None
        );
        // Repeated singular, or mixed spellings: rejected.
        for images in [
            vec![
                part("image", Some("a.png"), "PNG-A"),
                part("image", Some("b.png"), "PNG-B"),
            ],
            vec![
                part("image", Some("a.png"), "PNG-A"),
                part("image[]", Some("b.png"), "PNG-B"),
            ],
        ] {
            let message = validate_multipart_shape(UpstreamOperation::ImagesEdits, &edits(images))
                .expect("mixed/repeated image spelling rejected");
            assert!(message.contains("image"), "{message}");
        }
    }

    #[test]
    fn known_speaker_singular_and_array_spellings_must_not_mix() {
        // Wave 62 audit: wave 59 rejected singular + `[]`
        // mixing for `timestamp_granularities` / `include`,
        // but the other audio array fields
        // (`known_speaker_names`, `known_speaker_references`)
        // still forwarded both spellings for the upstream
        // parser to choose between. Mixing rejects naming
        // the field; repeated `[]` parts (the array
        // spelling) and a lone singular stay accepted.
        let part = |name: &str, data: &str| MultipartPart {
            name: name.to_string(),
            filename: None,
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let audio = vec![part("model", "stt/m"), part("file", "WAV")];
        for field in ["known_speaker_names", "known_speaker_references"] {
            let mut parts = audio.clone();
            parts.push(part(field, "alice"));
            parts.push(part(&format!("{field}[]"), "bob"));
            for operation in [
                UpstreamOperation::AudioTranscriptions,
                UpstreamOperation::AudioTranslations,
            ] {
                let message =
                    validate_multipart_shape(operation, &parts).expect("mixed spellings rejected");
                assert!(message.contains(field), "{field}: {message}");
            }
            // Repeated `[]` is the array spelling: accepted.
            let mut parts = audio.clone();
            parts.push(part(&format!("{field}[]"), "alice"));
            parts.push(part(&format!("{field}[]"), "bob"));
            assert_eq!(
                validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
                None,
                "{field}[] repeated"
            );
            // A lone singular stays accepted.
            let mut parts = audio.clone();
            parts.push(part(field, "alice"));
            assert_eq!(
                validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
                None,
                "{field} singular alone"
            );
        }
    }

    #[test]
    fn filename_bearing_known_singleton_fields_are_rejected() {
        // Wave 62 audit (defensive): only `model` / `stream`
        // / `prompt` / `n` rejected a filename; every other
        // known singleton text field (`language`, `size`,
        // `user`, …) forwarded filename-bearing, where a
        // form parser may read it as an uploaded file
        // instead of the field value the router checked.
        // All known singletons reject a filename naming
        // the field (the audio `prompt` carrier excepted,
        // below); the genuine file fields (`file`,
        // `image`, `mask`) keep theirs.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let audio = vec![
            part("model", None, "stt/m"),
            part("file", Some("a.wav"), "WAV"),
        ];
        for field in [
            "model",
            "stream",
            "language",
            "response_format",
            "temperature",
            "chunking_strategy",
            "timestamp_granularities",
            "include",
        ] {
            let mut parts = audio.clone();
            if field == "stream" {
                parts.push(part(field, Some("x.txt"), "false"));
            } else if field == "model" {
                parts[0] = part(field, Some("x.txt"), "stt/m");
            } else {
                parts.push(part(field, Some("x.txt"), "one"));
            }
            for operation in [
                UpstreamOperation::AudioTranscriptions,
                UpstreamOperation::AudioTranslations,
            ] {
                let message = validate_multipart_shape(operation, &parts)
                    .expect("filename-bearing singleton rejected");
                assert!(message.contains(field), "{field}: {message}");
                assert!(message.contains("filename"), "{field}: {message}");
            }
        }
        // The audio `prompt` with a filename is the wave
        // 34 scanned text carrier: still accepted here
        // (guardrails redact it), unlike the edits prompt.
        let mut parts = audio.clone();
        parts.push(part("prompt", Some("p.txt"), "names: alice"));
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
            None,
            "audio prompt filename carrier stays"
        );
        let edits = vec![
            part("model", None, "img/m"),
            part("image", Some("a.png"), "PNG"),
            part("mask", Some("mask.png"), "PNG"),
            part("prompt", None, "edit it"),
        ];
        // Genuine file fields keep their filenames.
        assert_eq!(
            validate_multipart_shape(UpstreamOperation::ImagesEdits, &edits),
            None
        );
        for field in [
            "model",
            "stream",
            "prompt",
            "n",
            "size",
            "quality",
            "response_format",
            "user",
            "background",
            "input_fidelity",
            "output_format",
            "output_compression",
            "partial_images",
        ] {
            let mut parts = edits.clone();
            match field {
                "model" => parts[0] = part(field, Some("x.txt"), "img/m"),
                "prompt" => parts[3] = part(field, Some("x.txt"), "edit it"),
                "stream" => parts.push(part(field, Some("x.txt"), "false")),
                "n" => parts.push(part(field, Some("x.txt"), "1")),
                _ => parts.push(part(field, Some("x.txt"), "one")),
            }
            let message = validate_multipart_shape(UpstreamOperation::ImagesEdits, &parts)
                .expect("filename-bearing singleton rejected");
            assert!(message.contains(field), "{field}: {message}");
            assert!(message.contains("filename"), "{field}: {message}");
        }
    }
}

// ------------------------------------------------- early commit (opt-in)

/// The spawned route task returns its explanation sink with
/// the result: the sink lives inside the task (the driver
/// fills it progressively), so an early-committed stream
/// still books the real trail and failover count when routing
/// resolves. A disconnect aborting the task loses it — that
/// 499 row honestly carries no explanation.
type RouteTask = tokio::task::JoinHandle<(
    vibe_router_core::RouterResult<vibe_router_routing::Routed>,
    Option<vibe_router_routing::RouteExplanation>,
)>;

/// What to book when the client disconnects before a terminal
/// row exists: the same 499 row a disconnect during committed
/// silence books. `streamed` is the request's own shape, so a
/// non-streaming disconnect does not masquerade as a stream.
struct DisconnectBooking {
    state: Arc<AppState>,
    requested_model: String,
    role: Option<String>,
    started: Instant,
    streamed: bool,
    /// Surface name for the usage row (`chat`, or the side
    /// operation's name) — a side disconnect must not book
    /// as chat traffic.
    operation: &'static str,
    /// The request's correlation id: the 499 row carries
    /// the same id the response headers carried (or would
    /// have, on a pre-headers disconnect), so the client
    /// can still find its row.
    request_id: String,
    /// The client's validated trace id, when one arrived:
    /// the 499 row joins the trace like any other row.
    trace_id: Option<String>,
    tags: Option<Vec<String>>,
}

impl DisconnectBooking {
    /// Book the 499 row from a drop guard. The handler future
    /// is being cancelled, so this cannot await storage — and
    /// must not spawn an unbounded detached task awaiting it
    /// either: each disconnect releases its concurrency
    /// permit, so a client cycling disconnects against a
    /// wedged store would accumulate parked booking tasks
    /// without bound, and shutdown's deferred-record drain
    /// would not cover the rows. The bounded deferred path
    /// caps in-flight bookings (dropping, counted, at the
    /// cap) and the shutdown barrier waits for them. A 499
    /// row is zero-cost, so deferring it has no budget effect.
    /// Outside a runtime there is nowhere to book to; the row
    /// is lost with the process that is already gone.
    fn book(self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _entered = handle.enter();
            record_committed_disconnect(
                &self.state,
                &self.requested_model,
                self.role,
                self.started,
                self.streamed,
                self.operation,
                &self.request_id,
                self.trace_id.as_deref(),
                self.tags.as_deref(),
            );
        }
    }
}

/// Abort-free drop guard for the default (non-early-commit)
/// path, where `route()` is awaited inline in the handler: a
/// client disconnect cancels the handler future at that await,
/// and without this guard no usage row was booked at all — the
/// request vanished from dashboards and aggregates while the
/// upstream may still have spent quota on it. Armed after the
/// cache lookup (a hit books its own row synchronously) and
/// disarmed on every terminal exit: the awaited record, the
/// deferred error record, the stream-task spawn (that task
/// books its own row, 499 included), and the early-commit
/// hand-off (whose [`RouteTaskGuard`] / committed-stream task
/// owns the booking from there). Dropping it still armed —
/// handler cancellation — books the 499 row exactly once via
/// the bounded deferred-record path, like [`RouteTaskGuard`].
struct HandlerDisconnectGuard {
    booking: Option<DisconnectBooking>,
}

impl HandlerDisconnectGuard {
    fn armed(booking: DisconnectBooking) -> Self {
        Self {
            booking: Some(booking),
        }
    }

    /// Terminal booking (or its new owner) exists: drop silently.
    fn disarm(&mut self) {
        self.booking = None;
    }

    /// Re-arm after the early-commit race resolved inside the
    /// grace and the ordinary path resumed ownership.
    fn rearm(&mut self, booking: DisconnectBooking) {
        self.booking = Some(booking);
    }
}

impl Drop for HandlerDisconnectGuard {
    fn drop(&mut self) {
        if let Some(booking) = self.booking.take() {
            booking.book();
        }
    }
}

/// Abort-on-drop owner of the spawned route task.
///
/// Dropping a bare `JoinHandle` *detaches* the task: a client
/// disconnect during the grace period (the handler future is
/// cancelled, dropping `race_route`) used to leave routing
/// running to completion for a client that was gone — spending
/// upstream quota, booking nothing. This guard aborts the task
/// on drop and books the 499 row. Both normal exits disarm it:
/// routing resolved inside the grace (ordinary path books its
/// own row), or the grace expired and the committed-stream
/// path took ownership (it books its own 499 on disconnect).
struct RouteTaskGuard {
    task: Option<RouteTask>,
    booking: Option<DisconnectBooking>,
}

impl Drop for RouteTaskGuard {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if let Some(booking) = self.booking.take() {
                booking.book();
            }
        }
    }
}

/// Race `route()` against the early-commit grace period. Routing
/// runs in a spawned task either way (only when the operator
/// opted in): completing inside the grace returns the result for
/// the ordinary path — real status, real envelope, telemetry
/// headers — while the timer firing hands the still-running task
/// to the committed-stream path. A disconnect during the grace
/// cancels this future; the guard then aborts routing and books
/// 499 instead of detaching it.
async fn race_route(
    router: Arc<crate::state::AppRouter>,
    body: Value,
    grace: std::time::Duration,
    booking: DisconnectBooking,
    trace: Option<vibe_router_core::TraceContext>,
    deadline: Option<vibe_router_core::ClientDeadline>,
) -> Result<
    (
        vibe_router_core::RouterResult<vibe_router_routing::Routed>,
        Option<vibe_router_routing::RouteExplanation>,
    ),
    RouteTask,
> {
    // The route task books the deadline-exhausted counter
    // itself (wave 72 batch B): on the committed path the
    // handler has already returned the stream when routing
    // resolves, and on the in-grace path the handler knows
    // the task counted (`deadline_counted`) and does not
    // book it twice. A disconnect abort books nothing —
    // routing never reached a terminal verdict.
    let task_state = booking.state.clone();
    let mut guard = RouteTaskGuard {
        task: Some(tokio::spawn(async move {
            let mut explain = None;
            let routed = router
                .route_operation_traced(
                    body,
                    vibe_router_core::UpstreamOperation::Chat,
                    None,
                    &mut explain,
                    trace,
                    deadline,
                )
                .await;
            note_deadline_exhausted(&task_state, &routed, &explain);
            (routed, explain)
        })),
        booking: Some(booking),
    };
    tokio::select! {
        biased;
        joined = guard.task.as_mut().expect("task present until disarmed") => {
            guard.task = None;
            guard.booking = None;
            Ok(joined.unwrap_or_else(|_| {
                (
                    Err(RouterError::Internal("routing task failed".into())),
                    None,
                )
            }))
        },
        _ = tokio::time::sleep(grace) => {
            guard.booking = None;
            Err(guard.task.take().expect("task present until disarmed"))
        },
    }
}

enum CommittedWait {
    // Boxed: the routed result + explanation trail is large
    // and this enum's other variant carries nothing.
    Routed(
        Box<(
            vibe_router_core::RouterResult<vibe_router_routing::Routed>,
            Option<vibe_router_routing::RouteExplanation>,
        )>,
    ),
    /// The client went away during committed silence: the route
    /// task has been cancelled.
    Disconnected,
}

/// Wait for routing inside a committed stream: immediate
/// keep-alive, then heartbeat keep-alives on the shared interval
/// while failover continues. A dropped receiver — detected via
/// `tx.closed()`, not just the next heartbeat — cancels the
/// route task at once instead of spending upstream quota for a
/// client that is gone.
async fn wait_committed(
    task: &mut RouteTask,
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
) -> CommittedWait {
    if sse::send_frame(tx, sse::KEEPALIVE_FRAME.to_vec(), sse::CLIENT_SEND_DEADLINE)
        .await
        .is_err()
    {
        task.abort();
        return CommittedWait::Disconnected;
    }
    let mut ticker = tokio::time::interval(sse::HEARTBEAT_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // interval's first tick is immediate; consume it
    loop {
        tokio::select! {
            joined = &mut *task => {
                let (routed, explain) = joined.unwrap_or_else(|_| {
                    (
                        Err(RouterError::Internal("routing task failed".into())),
                        None,
                    )
                });
                return CommittedWait::Routed(Box::new((routed, explain)));
            }
            _ = tx.closed() => {
                task.abort();
                return CommittedWait::Disconnected;
            }
            _ = ticker.tick() => {
                if sse::send_frame(tx, sse::KEEPALIVE_FRAME.to_vec(), sse::CLIENT_SEND_DEADLINE)
                    .await
                    .is_err()
                {
                    task.abort();
                    return CommittedWait::Disconnected;
                }
                ticker.reset();
            }
        }
    }
}

/// Book the 499 row for a client that disconnected before a
/// terminal row existed: during committed silence, during the
/// early-commit grace, or — via [`HandlerDisconnectGuard`] —
/// while the default path awaited routing inline (either
/// surface). Deferred (bounded, shutdown-drained; see
/// [`DisconnectBooking::book`]): the client is gone, so no
/// response waits on this row's priced cost — it is zero.
#[allow(clippy::too_many_arguments)]
fn record_committed_disconnect(
    state: &Arc<AppState>,
    requested_model: &str,
    role: Option<String>,
    started: Instant,
    streamed: bool,
    operation: &str,
    request_id: &str,
    trace_id: Option<&str>,
    tags: Option<&[String]>,
) {
    let mut rec = record_for(
        requested_model,
        &Candidate::direct(requested_model),
        "",
        499,
        streamed,
        &vibe_router_core::Usage::default(),
        started,
        0,
        role,
        request_id,
        trace_id,
        tags,
    );
    rec.error_code = Some("client_disconnected".to_string());
    rec.operation = operation.to_string();
    state.record_usage_deferred(rec);
}

/// Book the real terminal status for a route that failed after
/// commit: the client saw 200 + an in-stream error frame, but
/// the usage row (and every aggregate over it) keeps the true
/// status and error code.
#[allow(clippy::too_many_arguments)]
async fn record_committed_error(
    state: &Arc<AppState>,
    requested_model: &str,
    role: Option<String>,
    started: Instant,
    err: &RouterError,
    explain: &Option<vibe_router_routing::RouteExplanation>,
    request_id: &str,
    trace_id: Option<&str>,
    tags: Option<&[String]>,
) {
    let mut rec = record_for(
        requested_model,
        &Candidate::direct(requested_model),
        "",
        err.status(),
        true,
        &vibe_router_core::Usage::default(),
        started,
        explanation_failovers(explain),
        role,
        request_id,
        trace_id,
        tags,
    );
    rec.route_explanation = explanation_json(explain);
    rec.error_code = Some(err.code().to_string());
    let _ = state.record_usage(rec).await;
}

/// `200` SSE response for an early-committed OpenAI stream.
/// Telemetry headers are omitted — provider/cost/latency are
/// unknown at commit and a placeholder would be a fabricated
/// fact. A terminal failure after commit is an in-stream
/// `data: {"error": {...}}` frame with no `[DONE]`, is never
/// cached, and books its real status.
#[allow(clippy::too_many_arguments)]
fn openai_committed_stream(
    state: Arc<AppState>,
    mut task: RouteTask,
    requested_model: String,
    role: Option<String>,
    started: Instant,
    stream_cache_key: Option<String>,
    cache_generation: u64,
    permit: RequestPermit,
    caveman: Option<vibe_router_config::CavemanLevel>,
    rtk_saved_bytes: usize,
    guardrails: Option<vibe_router_translate::GuardrailsStats>,
    hold_usage_chunk: bool,
    request_id: String,
    trace_id: Option<String>,
    tags: Option<Vec<String>>,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    tokio::spawn(async move {
        // The slot is held across committed silence and the
        // relay, until the stream ends (or the client leaves).
        let _permit = permit;
        let (routed, explain) = match wait_committed(&mut task, &tx).await {
            CommittedWait::Disconnected => {
                record_committed_disconnect(
                    &state,
                    &requested_model,
                    role,
                    started,
                    true,
                    "chat",
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                );
                return;
            }
            CommittedWait::Routed(boxed) => *boxed,
        };
        match routed {
            Err(err) => {
                let frame = format!("data: {}\n\n", err.to_json());
                let _ = sse::send_frame(&tx, frame.into_bytes(), sse::CLIENT_SEND_DEADLINE).await;
                record_committed_error(
                    &state,
                    &requested_model,
                    role,
                    started,
                    &err,
                    &explain,
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                )
                .await;
            }
            Ok(routed) => {
                let candidate = routed.candidate;
                let provider = routed.provider;
                let dropped_fields = routed.dropped_fields;
                let failovers = routed.fell_back_past as u32;
                let ttft = routed.ttft.clone();
                match routed.response {
                    UpstreamResponse::Stream { .. } => {
                        let combo = candidate.combo.clone();
                        let served_model = candidate.model.clone();
                        // Same recording/cache rules as the
                        // uncommitted stream: fallback-served and
                        // truncated recordings never cache; the
                        // keep-alives sent while waiting are not
                        // part of the recording.
                        let record_cap = stream_cache_key
                            .is_some()
                            .then(|| state.cache.stream_partition_bytes());
                        // Same terminal cost hold as the
                        // uncommitted stream: the resolver books
                        // the row during the hold and the held
                        // usage chunk carries the recorded cost.
                        let mut candidate_rec = Candidate::direct(&served_model);
                        candidate_rec.combo = combo.clone();
                        let options = sse::RelayOptions {
                            record_cap,
                            hold_usage_chunk,
                            cost_resolver: hold_usage_chunk.then(|| {
                                stream_cost_resolver(
                                    state.clone(),
                                    requested_model.clone(),
                                    candidate_rec,
                                    provider.clone(),
                                    failovers,
                                    role.clone(),
                                    explanation_json(&explain),
                                    started,
                                    request_id.clone(),
                                    trace_id.clone(),
                                    tags.clone(),
                                    ttft.clone(),
                                )
                            }),
                        };
                        let outcome =
                            sse::relay(&candidate, routed.response, &requested_model, tx, options)
                                .await;
                        if failovers == 0 {
                            if let Some(key) = &stream_cache_key {
                                if outcome.completed
                                    && outcome.terminal_marker_seen
                                    && !outcome.recording_truncated
                                    && !outcome.recorded_frames.is_empty()
                                {
                                    state.cache.put_stream_if_generation(
                                        cache_generation,
                                        key.clone(),
                                        outcome.recorded_frames,
                                        Some(outcome.usage),
                                        outcome.finish_reason_normalized,
                                        outcome.finish_locked_choices,
                                        dropped_fields.clone(),
                                    );
                                }
                            }
                        }
                        if !outcome.usage_recorded {
                            let mut candidate_rec = Candidate::direct(&served_model);
                            candidate_rec.combo = combo;
                            let mut rec = record_for(
                                &requested_model,
                                &candidate_rec,
                                &provider,
                                stream_status(
                                    outcome.completed,
                                    outcome.client_disconnected,
                                    outcome.error_status,
                                ),
                                true,
                                &outcome.usage,
                                started,
                                failovers,
                                role,
                                &request_id,
                                trace_id.as_deref(),
                                tags.as_deref(),
                            );
                            if outcome.client_disconnected && !outcome.completed {
                                rec.error_code = Some("client_disconnected".to_string());
                            } else if outcome.truncated && !outcome.completed {
                                rec.error_code = Some("stream_truncated".to_string());
                            }
                            rec.ttft_ms = ttft.get_ms();
                            rec.route_explanation = explanation_json(&explain);
                            let _ = state.record_usage(rec).await;
                        }
                        state.health.record_provider_latency(
                            &provider,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    UpstreamResponse::Json { body, .. } => {
                        // Defensive: a stream request whose upstream
                        // answered plain JSON after we committed to
                        // SSE. Replay the completion as one data
                        // frame + [DONE] instead of dropping it.
                        let mut body = body;
                        if body.is_object() {
                            body["model"] = Value::String(requested_model.clone());
                        }
                        ensure_created(&mut body);
                        if vibe_router_translate::normalize_tool_finish_reason(&mut body) {
                            tracing::info!(
                                "finish_reason stop normalized to tool_calls (complete tool call in committed JSON)"
                            );
                        }
                        let usage = routed
                            .usage
                            .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                        // Record before replaying, so the frame
                        // carries the recorded cost in its usage
                        // object like a held terminal chunk (an
                        // include_usage opt-out strips instead;
                        // unknown cost strips, never 0). The row
                        // books 200 either way, as it did when
                        // recording followed the send.
                        let mut rec = record_for(
                            &requested_model,
                            &candidate,
                            &provider,
                            StatusCode::OK.as_u16(),
                            true,
                            &usage,
                            started,
                            failovers,
                            role,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        );
                        rec.route_explanation = explanation_json(&explain);
                        let cost = state.record_usage(rec).await;
                        inject_usage_cost(&mut body, hold_usage_chunk.then_some(cost).flatten());
                        let _ = sse::send_frame(
                            &tx,
                            format!("data: {body}\n\n").into_bytes(),
                            sse::CLIENT_SEND_DEADLINE,
                        )
                        .await;
                        let _ = sse::send_frame(
                            &tx,
                            b"data: [DONE]\n\n".to_vec(),
                            sse::CLIENT_SEND_DEADLINE,
                        )
                        .await;
                        state.health.record_provider_latency(
                            &provider,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    UpstreamResponse::Transport(e) => {
                        tracing::error!("router returned Ok(Transport): {e:?}");
                        let err = RouterError::Internal(
                            "upstream transport failure escaped the router".into(),
                        );
                        let frame = format!("data: {}\n\n", err.to_json());
                        let _ = sse::send_frame(&tx, frame.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                            .await;
                        record_committed_error(
                            &state,
                            &requested_model,
                            role,
                            started,
                            &err,
                            &explain,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        )
                        .await;
                    }
                    UpstreamResponse::Binary(_) => {
                        tracing::error!("router returned Ok(Binary) for chat");
                        let err = RouterError::Internal(
                            "upstream binary response escaped the router".into(),
                        );
                        let frame = format!("data: {}\n\n", err.to_json());
                        let _ = sse::send_frame(&tx, frame.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                            .await;
                        record_committed_error(
                            &state,
                            &requested_model,
                            role,
                            started,
                            &err,
                            &explain,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        )
                        .await;
                    }
                }
            }
        }
    });
    let stream = tokio_stream_from_receiver(rx);
    let mut resp = Response::new(Body::from_stream(stream));
    attach_sse_headers(&mut resp, "text/event-stream");
    attach_caveman_headers(&mut resp, caveman);
    attach_rtk_headers(&mut resp, rtk_saved_bytes);
    attach_guardrails_headers(&mut resp, guardrails);
    resp
}

/// `200` SSE response for an early-committed Anthropic stream:
/// same contract as [`openai_committed_stream`], with the
/// terminal failure as an Anthropic `error` event followed by
/// `message_stop`.
#[allow(clippy::too_many_arguments)]
fn anthropic_committed_stream(
    state: Arc<AppState>,
    mut task: RouteTask,
    requested_model: String,
    requested_stops: Vec<String>,
    role: Option<String>,
    started: Instant,
    permit: RequestPermit,
    caveman: Option<vibe_router_config::CavemanLevel>,
    rtk_saved_bytes: usize,
    guardrails: Option<vibe_router_translate::GuardrailsStats>,
    request_id: String,
    trace_id: Option<String>,
    tags: Option<Vec<String>>,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    tokio::spawn(async move {
        // The slot is held across committed silence and the
        // relay, until the stream ends (or the client leaves).
        let _permit = permit;
        let (routed, explain) = match wait_committed(&mut task, &tx).await {
            CommittedWait::Disconnected => {
                record_committed_disconnect(
                    &state,
                    &requested_model,
                    role,
                    started,
                    true,
                    "chat",
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                );
                return;
            }
            CommittedWait::Routed(boxed) => *boxed,
        };
        match routed {
            Err(err) => {
                let mut stream_state =
                    vibe_router_translate::AnthropicStreamState::new(&requested_model);
                for ev in vibe_router_translate::anthropic_stream_error_events_typed(
                    &mut stream_state,
                    &err.message(),
                    anthropic_error_type_for(&err),
                ) {
                    if sse::send_frame(&tx, ev.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                record_committed_error(
                    &state,
                    &requested_model,
                    role,
                    started,
                    &err,
                    &explain,
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                )
                .await;
            }
            Ok(routed) => {
                let candidate = routed.candidate;
                let provider = routed.provider;
                let failovers = routed.fell_back_past as u32;
                let ttft = routed.ttft.clone();
                match routed.response {
                    UpstreamResponse::Stream { events, .. } => {
                        let combo = candidate.combo.clone();
                        let served_model = candidate.model.clone();
                        let mut candidate_rec = Candidate::direct(&served_model);
                        candidate_rec.combo = combo.clone();
                        let resolver = stream_cost_resolver(
                            state.clone(),
                            requested_model.clone(),
                            candidate_rec,
                            provider.clone(),
                            failovers,
                            role.clone(),
                            explanation_json(&explain),
                            started,
                            request_id.clone(),
                            trace_id.clone(),
                            tags.clone(),
                            ttft.clone(),
                        );
                        let (
                            completed,
                            client_disconnected,
                            final_usage,
                            usage_recorded,
                            truncated,
                            error_status,
                        ) = anthropic_stream_task(
                            events,
                            &requested_model,
                            requested_stops.clone(),
                            tx,
                            sse::HEARTBEAT_INTERVAL,
                            Some(resolver),
                        )
                        .await;
                        if !usage_recorded {
                            let mut cand_rec = Candidate::direct(&served_model);
                            cand_rec.combo = combo;
                            let mut rec = record_for(
                                &requested_model,
                                &cand_rec,
                                &provider,
                                stream_status(completed, client_disconnected, error_status),
                                true,
                                &final_usage,
                                started,
                                failovers,
                                role,
                                &request_id,
                                trace_id.as_deref(),
                                tags.as_deref(),
                            );
                            if client_disconnected && !completed {
                                rec.error_code = Some("client_disconnected".to_string());
                            } else if truncated && !completed {
                                rec.error_code = Some("stream_truncated".to_string());
                            }
                            rec.ttft_ms = ttft.get_ms();
                            rec.route_explanation = explanation_json(&explain);
                            let _ = state.record_usage(rec).await;
                        }
                        state.health.record_provider_latency(
                            &provider,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    UpstreamResponse::Json { body, .. } => {
                        // Defensive JSON-after-commit, Anthropic
                        // shape: synthesize the event sequence
                        // from the complete message.
                        let mut final_openai = body;
                        if final_openai.is_object() {
                            final_openai["model"] = Value::String(requested_model.clone());
                        }
                        // Wave 57 batch B canonical normalization
                        // (headers already committed; logged).
                        // Wave 60 audit: report form keeps any
                        // finish lock for the converter to honor.
                        if vibe_router_translate::normalize_tool_finish_reason_report(
                            &mut final_openai,
                        )
                        .promoted
                        {
                            tracing::info!(
                                "finish_reason stop normalized to tool_calls (complete tool call in committed JSON)"
                            );
                        }
                        let usage = routed
                            .usage
                            .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                        let mut anthropic_resp =
                            vibe_router_translate::openai_to_anthropic_response_with_stops(
                                &final_openai,
                                &requested_model,
                                &requested_stops,
                            );
                        // Record before synthesizing so the
                        // terminal message_delta carries the
                        // recorded cost, like a held stream.
                        let mut rec = record_for(
                            &requested_model,
                            &candidate,
                            &provider,
                            StatusCode::OK.as_u16(),
                            true,
                            &usage,
                            started,
                            failovers,
                            role,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        );
                        rec.route_explanation = explanation_json(&explain);
                        let cost = state.record_usage(rec).await;
                        inject_usage_cost(&mut anthropic_resp, cost);
                        for ev in vibe_router_translate::anthropic_response_to_stream_events(
                            &anthropic_resp,
                        ) {
                            if sse::send_frame(&tx, ev.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        state.health.record_provider_latency(
                            &provider,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    response @ (UpstreamResponse::Transport(_) | UpstreamResponse::Binary(_)) => {
                        let err = RouterError::Internal(match &response {
                            UpstreamResponse::Transport(e) => {
                                format!("upstream transport error: {}", e.message)
                            }
                            _ => "upstream binary response escaped the router".into(),
                        });
                        let mut stream_state =
                            vibe_router_translate::AnthropicStreamState::new(&requested_model);
                        for ev in vibe_router_translate::anthropic_stream_error_events(
                            &mut stream_state,
                            &err.message(),
                        ) {
                            if sse::send_frame(&tx, ev.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        record_committed_error(
                            &state,
                            &requested_model,
                            role,
                            started,
                            &err,
                            &explain,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        )
                        .await;
                    }
                }
            }
        }
    });
    let stream = tokio_stream_from_receiver(rx);
    let mut resp = Response::new(Body::from_stream(stream));
    attach_sse_headers(&mut resp, "text/event-stream; charset=utf-8");
    attach_caveman_headers(&mut resp, caveman);
    attach_rtk_headers(&mut resp, rtk_saved_bytes);
    attach_guardrails_headers(&mut resp, guardrails);
    resp
}

/// `200` SSE response for an early-committed Responses stream:
/// same contract as [`anthropic_committed_stream`], with the
/// terminal failure as an `error` event followed by
/// `response.failed`. No stream cache on this surface in v1.
#[allow(clippy::too_many_arguments)]
fn responses_committed_stream(
    state: Arc<AppState>,
    mut task: RouteTask,
    requested_model: String,
    ctx: vibe_router_translate::ResponsesContext,
    role: Option<String>,
    started: Instant,
    permit: RequestPermit,
    caveman: Option<vibe_router_config::CavemanLevel>,
    rtk_saved_bytes: usize,
    guardrails: Option<vibe_router_translate::GuardrailsStats>,
    request_id: String,
    trace_id: Option<String>,
    tags: Option<Vec<String>>,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    tokio::spawn(async move {
        // The slot is held across committed silence and the
        // relay, until the stream ends (or the client leaves).
        let _permit = permit;
        let (routed, explain) = match wait_committed(&mut task, &tx).await {
            CommittedWait::Disconnected => {
                record_committed_disconnect(
                    &state,
                    &requested_model,
                    role,
                    started,
                    true,
                    "chat",
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                );
                return;
            }
            CommittedWait::Routed(boxed) => *boxed,
        };
        match routed {
            Err(err) => {
                let mut stream_state = vibe_router_translate::ResponsesStreamState::new(ctx);
                for ev in vibe_router_translate::responses_stream_error_events_typed(
                    &mut stream_state,
                    &err.message(),
                    err.code(),
                ) {
                    if sse::send_frame(&tx, ev.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                record_committed_error(
                    &state,
                    &requested_model,
                    role,
                    started,
                    &err,
                    &explain,
                    &request_id,
                    trace_id.as_deref(),
                    tags.as_deref(),
                )
                .await;
            }
            Ok(routed) => {
                let candidate = routed.candidate;
                let provider = routed.provider;
                let failovers = routed.fell_back_past as u32;
                let ttft = routed.ttft.clone();
                match routed.response {
                    UpstreamResponse::Stream { events, .. } => {
                        let combo = candidate.combo.clone();
                        let served_model = candidate.model.clone();
                        let mut candidate_rec = Candidate::direct(&served_model);
                        candidate_rec.combo = combo.clone();
                        let resolver = stream_cost_resolver(
                            state.clone(),
                            requested_model.clone(),
                            candidate_rec,
                            provider.clone(),
                            failovers,
                            role.clone(),
                            explanation_json(&explain),
                            started,
                            request_id.clone(),
                            trace_id.clone(),
                            tags.clone(),
                            ttft.clone(),
                        );
                        let (
                            completed,
                            client_disconnected,
                            final_usage,
                            usage_recorded,
                            truncated,
                            error_status,
                        ) = responses_stream_task(
                            events,
                            ctx,
                            tx,
                            sse::HEARTBEAT_INTERVAL,
                            Some(resolver),
                        )
                        .await;
                        if !usage_recorded {
                            let mut cand_rec = Candidate::direct(&served_model);
                            cand_rec.combo = combo;
                            let mut rec = record_for(
                                &requested_model,
                                &cand_rec,
                                &provider,
                                stream_status(completed, client_disconnected, error_status),
                                true,
                                &final_usage,
                                started,
                                failovers,
                                role,
                                &request_id,
                                trace_id.as_deref(),
                                tags.as_deref(),
                            );
                            if client_disconnected && !completed {
                                rec.error_code = Some("client_disconnected".to_string());
                            } else if truncated && !completed {
                                rec.error_code = Some("stream_truncated".to_string());
                            }
                            rec.ttft_ms = ttft.get_ms();
                            rec.route_explanation = explanation_json(&explain);
                            let _ = state.record_usage(rec).await;
                        }
                        state.health.record_provider_latency(
                            &provider,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    UpstreamResponse::Json { body, .. } => {
                        // Defensive JSON-after-commit, Responses
                        // shape: synthesize the event sequence
                        // from the complete response.
                        let mut final_openai = body;
                        if final_openai.is_object() {
                            final_openai["model"] = Value::String(requested_model.clone());
                        }
                        // Wave 57 batch B canonical normalization
                        // (headers already committed; logged).
                        // Wave 60 audit: report form keeps any
                        // finish lock for the converter to honor.
                        if vibe_router_translate::normalize_tool_finish_reason_report(
                            &mut final_openai,
                        )
                        .promoted
                        {
                            tracing::info!(
                                "finish_reason stop normalized to tool_calls (complete tool call in committed JSON)"
                            );
                        }
                        let usage = routed
                            .usage
                            .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                        let mut responses_resp =
                            vibe_router_translate::openai_to_responses_response(
                                &final_openai,
                                &ctx,
                            );
                        // Record before synthesizing so
                        // response.completed carries the recorded
                        // cost, like a held stream.
                        let mut rec = record_for(
                            &requested_model,
                            &candidate,
                            &provider,
                            StatusCode::OK.as_u16(),
                            true,
                            &usage,
                            started,
                            failovers,
                            role,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        );
                        rec.route_explanation = explanation_json(&explain);
                        let cost = state.record_usage(rec).await;
                        inject_usage_cost(&mut responses_resp, cost);
                        for ev in vibe_router_translate::responses_response_to_stream_events(
                            &responses_resp,
                        ) {
                            if sse::send_frame(&tx, ev.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        state.health.record_provider_latency(
                            &provider,
                            started.elapsed().as_millis() as u64,
                        );
                    }
                    response @ (UpstreamResponse::Transport(_) | UpstreamResponse::Binary(_)) => {
                        let err = RouterError::Internal(match &response {
                            UpstreamResponse::Transport(e) => {
                                format!("upstream transport error: {}", e.message)
                            }
                            _ => "upstream binary response escaped the router".into(),
                        });
                        let mut stream_state =
                            vibe_router_translate::ResponsesStreamState::new(ctx);
                        for ev in vibe_router_translate::responses_stream_error_events_typed(
                            &mut stream_state,
                            &err.message(),
                            err.code(),
                        ) {
                            if sse::send_frame(&tx, ev.into_bytes(), sse::CLIENT_SEND_DEADLINE)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        record_committed_error(
                            &state,
                            &requested_model,
                            role,
                            started,
                            &err,
                            &explain,
                            &request_id,
                            trace_id.as_deref(),
                            tags.as_deref(),
                        )
                        .await;
                    }
                }
            }
        }
    });
    let stream = tokio_stream_from_receiver(rx);
    let mut resp = Response::new(Body::from_stream(stream));
    attach_sse_headers(&mut resp, "text/event-stream; charset=utf-8");
    attach_caveman_headers(&mut resp, caveman);
    attach_rtk_headers(&mut resp, rtk_saved_bytes);
    attach_guardrails_headers(&mut resp, guardrails);
    resp
}

/// The presented API key, from `Authorization: Bearer …` or `X-API-Key`.
/// Bearer takes precedence when both are sent (documented);
/// duplicates of either are refused before this is read
/// (see `duplicate_auth_header`).
fn presented_key(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer)
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        })
}

pub(crate) fn check_auth(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Result<(InferenceIdentity, Arc<PerKeyGate>), Box<Response>> {
    if let Some(name) = duplicate_auth_header(headers) {
        return Err(Box::new(error_response(&RouterError::BadRequest(
            duplicate_auth_message(name),
        ))));
    }
    let presented = presented_key(headers);
    match state.identify_inference(presented) {
        Some(identity) => Ok(identity),
        None => {
            state.note_failed_auth("inference");
            Err(Box::new(error_response(&RouterError::Unauthorized(
                "Missing or invalid API key".into(),
            ))))
        }
    }
}

/// Read-only GET surfaces (`/v1/models`, `/v1/assignment`, and the
/// same handler under `/api/assignment`) accept either an inference
/// key or a configured admin key: the dashboard holds only the admin
/// key, and listing models/assignments spends no inference quota.
/// Inference endpoints (`/v1/chat/completions`, `/v1/messages`,
/// `/v1/responses`) keep
/// requiring an inference key — an admin key alone cannot spend.
pub(crate) fn check_auth_readonly(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Option<Response> {
    check_auth_readonly_surface(state, headers, false)
}

/// [`check_auth_readonly`] with the failure envelope chosen by
/// surface: the same assignment handler serves `/v1/assignment`
/// (OpenAI envelope) and `/api/assignment` (admin envelope), and
/// each surface's clients parse only their own shape.
pub(crate) fn check_auth_readonly_surface(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    admin_surface: bool,
) -> Option<Response> {
    if let Some(name) = duplicate_auth_header(headers) {
        let message = duplicate_auth_message(name);
        return Some(if admin_surface {
            admin_error(
                StatusCode::BAD_REQUEST,
                &message,
                "invalid_request_error",
                "invalid_request",
            )
        } else {
            error_response(&RouterError::BadRequest(message))
        });
    }
    let presented = presented_key(headers);
    // Either key set, from one auth-pair snapshot.
    if state.verify_readonly_auth(presented) {
        return None;
    }
    // Counted once, only on the final verdict: an admin key
    // failing the inference check above is a success, not a
    // probing signal.
    state.note_failed_auth("readonly");
    if admin_surface {
        Some(admin_error(
            StatusCode::UNAUTHORIZED,
            "Missing or invalid API key",
            "authentication_error",
            "invalid_api_key",
        ))
    } else {
        Some(error_response(&RouterError::Unauthorized(
            "Missing or invalid API key".into(),
        )))
    }
}

/// Same check as [`check_auth`], but the failure is an Anthropic envelope
/// for `/v1/messages` clients.
pub(crate) fn check_auth_anthropic(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Result<(InferenceIdentity, Arc<PerKeyGate>), Box<Response>> {
    if let Some(name) = duplicate_auth_header(headers) {
        return Err(Box::new(anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &duplicate_auth_message(name),
        )));
    }
    let presented = presented_key(headers);
    match state.identify_inference(presented) {
        Some(identity) => Ok(identity),
        None => {
            state.note_failed_auth("anthropic");
            Err(Box::new(anthropic_error(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "Missing or invalid API key",
            )))
        }
    }
}

/// Combo context of a cache hit, stored on its usage row
/// (wave 54 audit): a hit on a combo stores the combo
/// (and, on a direct combo request, its non-default
/// strategy), so the usage export states the same combo /
/// strategy a routed serve's row does instead of nulls.
/// The trail carries no attempts — no walk happened.
struct CacheHitCombo {
    name: String,
    chain_len: usize,
    /// `(strategy, sticky_limit)` when the combo's
    /// strategy is not the default fallback and the
    /// request named the combo directly.
    strategy: Option<(&'static str, Option<u32>)>,
}

/// The combo context of a cache hit on `effective_model`:
/// the effective combo when there is one. A client
/// `models[]` list never rotates (list order is the
/// client's ranking), so a list hit states the combo with
/// no strategy — header and stored row alike, exactly as
/// on a routed serve (wave 54 audit).
fn cache_hit_combo(
    state: &AppState,
    effective_model: &str,
    has_model_list: bool,
) -> Option<CacheHitCombo> {
    let combo = state.registry.combo(effective_model)?;
    let strategy = (!has_model_list)
        .then(|| {
            combo
                .strategy
                .sticky_limit()
                .map(|limit| (combo.strategy.as_str(), Some(limit)))
        })
        .flatten();
    Some(CacheHitCombo {
        name: combo.name,
        chain_len: combo.models.len(),
        strategy,
    })
}

/// Record a cache hit as a zero-cost usage row so dashboards and totals reflect
/// cached traffic. `cached = true` keeps it distinct from a reported upstream
/// response, and pricing forces cost to zero. Deferred (bounded
/// spawn): the response's cost header is hardcoded 0, so awaiting
/// storage would only put store latency on the cache-hit path —
/// the fastest path there is.
#[allow(clippy::too_many_arguments)]
fn record_cache_hit(
    state: &Arc<AppState>,
    requested: &str,
    streamed: bool,
    usage: Option<vibe_router_core::Usage>,
    role: Option<String>,
    latency: std::time::Duration,
    combo: Option<CacheHitCombo>,
    request_id: &str,
    trace_id: Option<&str>,
    tags: Option<&[String]>,
) {
    let usage = usage.unwrap_or_default();
    let route_explanation = combo.as_ref().map(|combo| {
        let mut value = json!({
            "v": 1,
            "combo": combo.name,
            "chain_len": combo.chain_len,
            "served": "cache",
            "fell_back_past": Value::Null,
            "failovers": 0,
            "truncated": false,
            "affinity": Value::Null,
            "attempts": [],
        });
        if let Some((strategy, sticky_limit)) = combo.strategy {
            value["combo_strategy"] = json!(strategy);
            if let Some(limit) = sticky_limit {
                value["sticky_limit"] = json!(limit);
            }
        }
        value.to_string()
    });
    let rec = vibe_router_storage::UsageRecord {
        requested_model: requested.to_string(),
        served_model: "cache".to_string(),
        provider: "cache".to_string(),
        combo: combo.map(|combo| combo.name),
        status: 200,
        streamed,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        cache_read_input_tokens: usage.cache_read_input_tokens,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
        usage_estimated: usage.estimated,
        cached: true,
        // Measured hit latency, not synthetic zero: zero rows
        // dragged avg/p50 latency aggregates toward a 0ms
        // bucket no request was measured in.
        latency,
        role,
        route_explanation,
        // The hit's own id, not the miss's: each request
        // correlates to its own row.
        request_id: Some(request_id.to_string()),
        // The hit's own trace id: echo and row agree even
        // though nothing was forwarded upstream.
        trace_id: trace_id.map(str::to_string),
        tags: tags.map(<[String]>::to_vec),
        ..vibe_router_storage::UsageRecord::default()
    };
    state.record_usage_deferred(rec);
}

/// Usage-row status for a finished stream: 200 when the client
/// got the complete stream, 499 when the client hung up first
/// (excluded from failed counts — see storage aggregates), the
/// typed in-stream error's own status when the upstream stated
/// one after first content (wave 76 audit: a mid-stream 429/401
/// booked a generic 502), else 502 for a genuine upstream
/// mid-stream failure.
fn stream_status(completed: bool, client_disconnected: bool, error_status: Option<u16>) -> u16 {
    if completed {
        200
    } else if client_disconnected {
        499
    } else {
        error_status.unwrap_or(502)
    }
}

#[allow(clippy::too_many_arguments)]
fn record_for(
    requested: &str,
    candidate: &Candidate,
    provider: &str,
    status: u16,
    streamed: bool,
    usage: &vibe_router_core::Usage,
    started: Instant,
    failovers: u32,
    role: Option<String>,
    request_id: &str,
    trace_id: Option<&str>,
    tags: Option<&[String]>,
) -> vibe_router_storage::UsageRecord {
    // Cost is priced once by the storage owner against the persisted rate
    // table (see `AppState::record_usage`); the row starts unpriced here.
    vibe_router_storage::UsageRecord {
        requested_model: requested.to_string(),
        served_model: candidate.model.clone(),
        provider: provider.to_string(),
        combo: candidate.combo.clone(),
        status,
        streamed,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        // Cache shares of the prompt total ride along so pricing
        // can charge them at cache rates instead of the full
        // prompt rate (zero on the estimated/disconnect paths,
        // whose usage carries no reported cache tokens).
        cache_read_input_tokens: usage.cache_read_input_tokens,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
        // Stated/known unit quantities ride along so storage
        // can price the unit component beside any token
        // component (absent stays absent, never zero).
        images_returned: usage.images_returned,
        speech_input_chars: usage.speech_input_chars,
        transcription_millis: usage.transcription_millis,
        search_units_micro: usage.search_units_micro,
        usage_estimated: usage.estimated,
        // Stated-but-unreadable streamed token field: the
        // row books unpriced (wave 78 audit), never priced
        // on the readable side alone.
        usage_unreadable: usage.unreadable,
        latency: started.elapsed(),
        failovers,
        role,
        // The id minted at ingress for this request — the
        // same value on the response headers.
        request_id: Some(request_id.to_string()),
        // The client's validated W3C trace id, when one
        // arrived and propagation is on; `None` books NULL,
        // never an empty or fabricated id.
        trace_id: trace_id.map(str::to_string),
        tags: tags.map(<[String]>::to_vec),
        ..vibe_router_storage::UsageRecord::default()
    }
}

/// Serialize a route explanation for the usage row:
/// `{"v":1,...}` with codes/statuses/counts only — the driver
/// never puts a detail string, URL, or credential in it, and
/// this serializer adds none. Byte-capped at
/// `MAX_ROUTE_EXPLANATION_BYTES` by dropping attempt entries
/// (marking `truncated`) in information-value order
/// (`AttemptOutcomeCode::truncation_rank`: not-tried first,
/// then policy skips, malformed/format, blocked, contacted
/// failures; earliest on ties) — never the terminal attempt,
/// which is the served or client-error entry the trail exists
/// to show (wave 33 audit L2; tail-pop dropped it first). If
/// even the empty trail exceeds the cap (pathological
/// combo/served names), the explanation is dropped (`None`)
/// rather than stored truncated into invalid JSON.
fn explanation_json(explain: &Option<vibe_router_routing::RouteExplanation>) -> Option<String> {
    let e = explain.as_ref()?;
    let mut attempts: Vec<(Value, u8)> = e
        .attempts
        .iter()
        .map(|a| {
            let mut entry = json!({
                "candidate": a.candidate,
                "provider": a.provider,
                "model": a.model,
                "index": a.index,
                "outcome": a.outcome.as_str(),
                "status": a.status,
                "contacted": a.contacted,
                "verdict": a.verdict.map(|v| v.as_str()),
                "cooldown_ms": a.cooldown_ms,
                "blocked_for_ms": a.blocked_for_ms,
                "sends": a.sends,
            });
            // Additive in v1 (wave 50 batch B): present
            // only when the opt-in per-member budget was
            // the binding constraint, so existing trails
            // serialize byte-identically.
            if a.member_budget_exhausted {
                entry["member_budget_exhausted"] = json!(true);
            }
            (entry, a.outcome.truncation_rank())
        })
        .collect();
    let mut truncated = e.truncated;
    loop {
        let mut value = json!({
            "v": 1,
            "combo": e.combo,
            "chain_len": e.chain_len,
            "served": e.served,
            "fell_back_past": e.fell_back_past,
            "failovers": e.failovers,
            "truncated": truncated,
            // Additive in v1: affinity disposition, codes and
            // a count only — never the session identity or
            // its hash. Null when affinity did not engage.
            "affinity": e.affinity.map(|a| json!({
                "outcome": a.outcome.as_str(),
                "source": a.source.as_str(),
                "promoted_from_index": a.promoted_from_index,
            })),
            "attempts": attempts.iter().map(|(v, _)| v).collect::<Vec<_>>(),
        });
        // Additive in v1 (wave 51 batch B): present only
        // when the combo's strategy is not the default
        // fallback, so existing trails serialize
        // byte-identically.
        if let Some(strategy) = e.combo_strategy {
            value["combo_strategy"] = json!(strategy.as_str());
            if let Some(limit) = strategy.sticky_limit() {
                value["sticky_limit"] = json!(limit);
            }
        }
        // Additive in v1 (wave 72 batch B): present only
        // when the client set `x-vibe-deadline-ms` — which
        // bound produced the effective deadline and that
        // bound in ms — so existing trails serialize
        // byte-identically. `deadline_exhausted` only when
        // the client bound ended the walk.
        if let (Some(source), Some(ms)) = (e.deadline_source, e.deadline_ms) {
            value["deadline_source"] = json!(source.as_str());
            value["deadline_ms"] = json!(ms);
        }
        if e.deadline_exhausted {
            value["deadline_exhausted"] = json!(true);
        }
        let text = value.to_string();
        if text.len() <= vibe_router_storage::MAX_ROUTE_EXPLANATION_BYTES {
            return Some(text);
        }
        if attempts.is_empty() {
            return None;
        }
        // Drop the least informative entry (earliest on
        // ties) — but keep the last (terminal) attempt while
        // anything else remains.
        let droppable = attempts.len().saturating_sub(1);
        let pos = attempts[..droppable]
            .iter()
            .enumerate()
            .min_by_key(|(_, (_, rank))| *rank)
            .map(|(i, _)| i)
            .unwrap_or(0);
        attempts.remove(pos);
        truncated = true;
    }
}

#[cfg(test)]
mod explanation_truncation_tests {
    use super::*;
    use vibe_router_routing::{AttemptExplanation, AttemptOutcomeCode, RouteExplanation};

    fn attempt(candidate: String, outcome: AttemptOutcomeCode) -> AttemptExplanation {
        AttemptExplanation {
            candidate,
            provider: None,
            model: None,
            index: 0,
            outcome,
            status: None,
            contacted: outcome == AttemptOutcomeCode::Served,
            verdict: None,
            cooldown_ms: None,
            blocked_for_ms: None,
            sends: 0,
            member_budget_exhausted: false,
        }
    }

    #[test]
    fn truncation_keeps_served_attempt_drops_early_blocked_first() {
        // Wave 33 audit L2: tail-pop truncation dropped the
        // served (last) attempt first — the one entry the trail
        // exists to show. Early blocked entries go first, then
        // early entries generally; the terminal attempt stays.
        let long = "x".repeat(600);
        let mut attempts: Vec<AttemptExplanation> = (0..20)
            .map(|i| {
                attempt(
                    format!("blocked-{i}-{long}"),
                    AttemptOutcomeCode::BlockedCooldown,
                )
            })
            .collect();
        attempts.push(attempt(
            format!("failed-{long}"),
            AttemptOutcomeCode::Failed,
        ));
        attempts.push(attempt("winner/model".into(), AttemptOutcomeCode::Served));
        let explain = Some(RouteExplanation {
            combo: Some("chain".into()),
            combo_strategy: None,
            chain_len: 22,
            served: Some("winner/model".into()),
            fell_back_past: Some(21),
            failovers: 21,
            attempts,
            affinity: None,
            deadline_source: None,
            deadline_ms: None,
            deadline_exhausted: false,
            truncated: false,
        });
        let text = explanation_json(&explain).expect("explanation fits after truncation");
        assert!(text.len() <= vibe_router_storage::MAX_ROUTE_EXPLANATION_BYTES);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["truncated"], true);
        let kept = value["attempts"].as_array().unwrap();
        assert_eq!(
            kept.last().unwrap()["candidate"],
            "winner/model",
            "served attempt survives truncation: {kept:?}"
        );
        assert_eq!(kept.last().unwrap()["outcome"], "served");
        // The contacted failure is kept ahead of blocked filler.
        assert!(
            kept.iter().any(|a| a["outcome"] == "failed"),
            "failed attempt kept: {kept:?}"
        );
    }

    #[test]
    fn member_budget_exhausted_serializes_only_when_true() {
        // Wave 50 batch B: additive in v1 — the flag is
        // present only on the attempt a per-member budget
        // actually bound, so other trails are unchanged.
        let mut bound = attempt("a/x".into(), AttemptOutcomeCode::Failed);
        bound.member_budget_exhausted = true;
        let explain = Some(RouteExplanation {
            combo: Some("chain".into()),
            combo_strategy: None,
            chain_len: 2,
            served: Some("b/y".into()),
            fell_back_past: Some(1),
            failovers: 1,
            attempts: vec![bound, attempt("b/y".into(), AttemptOutcomeCode::Served)],
            affinity: None,
            deadline_source: None,
            deadline_ms: None,
            deadline_exhausted: false,
            truncated: false,
        });
        let text = explanation_json(&explain).expect("explanation serializes");
        let value: Value = serde_json::from_str(&text).unwrap();
        let attempts = value["attempts"].as_array().unwrap();
        assert_eq!(attempts[0]["member_budget_exhausted"], true);
        assert!(
            attempts[1].get("member_budget_exhausted").is_none(),
            "absent when false: {attempts:?}"
        );
    }

    #[test]
    fn route_explanation_value_keeps_member_budget_exhausted() {
        // Wave 53 audit: the stored flag must survive the
        // /api/usage/recent pick-list (it was stripped, so
        // the dashboard trail could never show which attempt
        // a per-member budget bound); foreign fields still
        // cannot ride along.
        let stored = r#"{"v":1,"combo":"chain","attempts":[
            {"candidate":"a/x","outcome":"failed","member_budget_exhausted":true,"foreign":"drop"},
            {"candidate":"b/y","outcome":"served"}]}"#;
        let value = route_explanation_value(Some(stored));
        let attempts = value["attempts"].as_array().unwrap();
        assert_eq!(attempts[0]["member_budget_exhausted"], true);
        assert!(attempts[0].get("foreign").is_none(), "{attempts:?}");
    }

    #[test]
    fn deadline_fields_serialize_only_when_client_set() {
        // Wave 72 batch B: additive in v1 — present only
        // when the client set `x-vibe-deadline-ms`, so
        // existing trails serialize byte-identically; the
        // /api/usage/recent pick-list keeps them.
        let mut explain = Some(RouteExplanation {
            combo: Some("chain".into()),
            combo_strategy: None,
            chain_len: 2,
            served: None,
            fell_back_past: None,
            failovers: 1,
            attempts: vec![
                attempt("a/x".into(), AttemptOutcomeCode::Failed),
                attempt("b/y".into(), AttemptOutcomeCode::NotTriedDeadline),
            ],
            affinity: None,
            deadline_source: None,
            deadline_ms: None,
            deadline_exhausted: false,
            truncated: false,
        });
        let text = explanation_json(&explain).expect("explanation serializes");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("deadline_source").is_none(), "{value}");
        assert!(value.get("deadline_ms").is_none(), "{value}");
        assert!(value.get("deadline_exhausted").is_none(), "{value}");

        let e = explain.as_mut().unwrap();
        e.deadline_source = Some(vibe_router_core::DeadlineSource::Client);
        e.deadline_ms = Some(200);
        e.deadline_exhausted = true;
        let text = explanation_json(&explain).expect("explanation serializes");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["deadline_source"], "client");
        assert_eq!(value["deadline_ms"], 200);
        assert_eq!(value["deadline_exhausted"], true);
        let picked = route_explanation_value(Some(&text));
        assert_eq!(picked["deadline_source"], "client");
        assert_eq!(picked["deadline_ms"], 200);
        assert_eq!(picked["deadline_exhausted"], true);
    }

    #[test]
    fn truncation_drops_not_tried_before_blocked_explanation() {
        // Wave 35 (explanation truncation quality): the old
        // earliest-non-contacted rule dropped the blocked entry
        // — the one explaining why the preferred candidate did
        // not serve — before later not-tried filler that says
        // nothing chain_len does not. Drop order is by
        // information value now: not-tried first.
        let long = "x".repeat(600);
        let mut attempts = vec![attempt(
            format!("blocked-favourite-{long}"),
            AttemptOutcomeCode::BlockedCooldown,
        )];
        attempts.extend((0..20).map(|i| {
            attempt(
                format!("not-tried-{i}-{long}"),
                AttemptOutcomeCode::NotTriedAttemptCap,
            )
        }));
        attempts.push(attempt("winner/model".into(), AttemptOutcomeCode::Served));
        let explain = Some(RouteExplanation {
            combo: Some("chain".into()),
            combo_strategy: None,
            chain_len: 22,
            served: Some("winner/model".into()),
            fell_back_past: Some(21),
            failovers: 21,
            attempts,
            affinity: None,
            deadline_source: None,
            deadline_ms: None,
            deadline_exhausted: false,
            truncated: false,
        });
        let text = explanation_json(&explain).expect("explanation fits after truncation");
        let value: Value = serde_json::from_str(&text).unwrap();
        let kept = value["attempts"].as_array().unwrap();
        assert!(
            kept.iter().any(|a| a["outcome"] == "blocked_cooldown"),
            "blocked explanation kept ahead of not-tried filler: {kept:?}"
        );
        assert_eq!(kept.last().unwrap()["outcome"], "served");
    }
}

/// Failover count for a routed request's usage row / headers:
/// the explanation's transition count, 0 when routing never
/// ran (no sink filled).
fn explanation_failovers(explain: &Option<vibe_router_routing::RouteExplanation>) -> u32 {
    explain
        .as_ref()
        .map(|e| u32::try_from(e.failovers).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Route telemetry headers (with the short `x-vr-` aliases,
/// like the other telemetry headers): failover transitions
/// always, served model only when something actually served
/// (`"cache"` on a cache hit) — never a fabricated server on
/// an error. Absent on early-committed streams, where the
/// outcome is unknown when headers are sent, and on
/// pre-routing rejections (auth/validation/guardrails).
/// Route transparency headers: failover count, the concrete
/// `provider/model` that served, and — additive, present
/// only when the combo's strategy is not the default
/// fallback — the combo strategy (`round_robin`), so a
/// client can tell a rotated serve from a ladder serve
/// without reading the usage trail. Cache hits pass the
/// effective combo's strategy (no walk happened, but the
/// combo identity is the same) unless the request carried
/// a client `models[]` list, which never rotates (wave 54
/// audit); counts pass the directly requested combo's
/// strategy the same way.
/// Combo strategy header value for a directly requested
/// combo on `effective_model` (the count-tokens surface):
/// the combo's stated strategy when it is not the default
/// fallback. `None` for direct models and fallback
/// combos, exactly as on a routed serve.
fn cache_hit_combo_strategy(state: &AppState, effective_model: &str) -> Option<&'static str> {
    cache_hit_combo(state, effective_model, false)
        .and_then(|combo| combo.strategy)
        .map(|(strategy, _)| strategy)
}

fn attach_route_headers(
    resp: &mut Response,
    failovers: u32,
    served_model: Option<&str>,
    combo_strategy: Option<&str>,
) {
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&failovers.to_string()) {
        h.insert("x-vibe-router-failovers", v.clone());
        h.insert("x-vr-failovers", v);
    }
    if let Some(model) = served_model {
        if let Ok(v) = HeaderValue::from_str(model) {
            h.insert("x-vibe-router-served-model", v.clone());
            h.insert("x-vr-served-model", v);
        }
    }
    if let Some(strategy) = combo_strategy {
        if let Ok(v) = HeaderValue::from_str(strategy) {
            h.insert("x-vibe-router-combo-strategy", v.clone());
            h.insert("x-vr-combo-strategy", v);
        }
    }
}

/// `x-vibe-dropped-fields`: top-level client fields translation
/// dropped toward the serving candidate's wire format (names
/// only, comma-separated, capped/sanitized by the translator).
/// Absent when nothing was dropped. Present on non-streaming
/// and normally-committed streaming successes on chat,
/// Anthropic, Responses, and side surfaces, cache hits
/// included (the dropped set stored with the entry,
/// wave 79 audit); absent on early-committed streams
/// (headers precede routing) and routed errors (no
/// serving conversion to report).
fn attach_dropped_fields_header(resp: &mut Response, dropped_fields: &[String]) {
    if dropped_fields.is_empty() {
        return;
    }
    if let Ok(v) = HeaderValue::from_str(&dropped_fields.join(",")) {
        resp.headers_mut().insert("x-vibe-dropped-fields", v);
    }
}

/// `x-vibe-finish-reason-normalized: tool_calls` (wave 57
/// batch B): the upstream ended a complete tool call with
/// `finish_reason: "stop"` and the router promoted only the
/// terminal label to `tool_calls` — the same signalling
/// pattern as `x-vibe-dropped-fields`. Present on
/// non-streaming successes and cache hits (JSON and
/// stream-cache replay, where the frames are known before
/// headers) on chat, Anthropic, and Responses surfaces;
/// absent when nothing was promoted. Live streams cannot
/// carry it (headers precede the terminal chunk, like the
/// cost header): the relay logs the promotion and the
/// stream outcome flags it instead.
fn attach_finish_normalized_header(resp: &mut Response, normalized: bool) {
    if normalized {
        resp.headers_mut().insert(
            "x-vibe-finish-reason-normalized",
            HeaderValue::from_static("tool_calls"),
        );
    }
}

fn attach_telemetry_headers(
    resp: &mut Response,
    // `None` = cost unknown (live stream not yet finished/recorded,
    // or the usage record failed): omit the header rather than
    // claim a fabricated $0. Cache hits pass a true `Some(0)`.
    cost_micros: Option<u64>,
    latency_ms: u64,
    cache_hit: bool,
    provider: &str,
) {
    let h = resp.headers_mut();
    if let Some(cost_micros) = cost_micros {
        if let Ok(cv) = HeaderValue::from_str(&cost_micros.to_string()) {
            h.insert("x-vibe-router-cost-micros", cv.clone());
            h.insert("x-vr-cost-micros", cv);
        }
    }
    if let Ok(lv) = HeaderValue::from_str(&latency_ms.to_string()) {
        h.insert("x-vibe-router-latency-ms", lv.clone());
        h.insert("x-vr-latency-ms", lv);
    }
    let cache_val = if cache_hit {
        HeaderValue::from_static("HIT")
    } else {
        HeaderValue::from_static("MISS")
    };
    h.insert("x-vibe-router-cache", cache_val.clone());
    h.insert("x-vr-cache", cache_val);

    if !provider.is_empty() {
        if let Ok(pv) = HeaderValue::from_str(provider) {
            h.insert("x-vibe-router-provider", pv.clone());
            h.insert("x-vr-provider", pv);
        }
    }
}

fn error_response(err: &RouterError) -> Response {
    crate::error::into_response(err)
}

/// Parse one synthesized SSE event (`event: name\ndata: {json}`).
fn parse_sse_event(ev: &str) -> Option<(String, Value)> {
    let mut name = None;
    let mut data = None;
    for line in ev.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data = Some(rest.trim().to_string());
        }
    }
    let value: Value = serde_json::from_str(&data?).ok()?;
    Some((name?, value))
}

fn format_sse_event(name: &str, value: &Value) -> String {
    format!("event: {name}\ndata: {value}\n\n")
}

/// Anthropic terminal usage event: `message_delta` carrying the
/// cumulative `usage` object — the frame that gains the recorded
/// `usage.cost`, mirroring the OpenAI held usage chunk.
fn anthropic_terminal_usage(ev: &str) -> bool {
    parse_sse_event(ev).is_some_and(|(_, v)| {
        v.get("type").and_then(Value::as_str) == Some("message_delta")
            && v.get("usage").is_some_and(Value::is_object)
    })
}

/// Responses terminal usage event: `response.completed` /
/// `response.incomplete` carrying `response.usage`.
fn responses_terminal_usage(ev: &str) -> bool {
    parse_sse_event(ev).is_some_and(|(_, v)| {
        matches!(
            v.get("type").and_then(Value::as_str),
            Some("response.completed" | "response.incomplete")
        ) && v
            .get("response")
            .and_then(|r| r.get("usage"))
            .is_some_and(Value::is_object)
    })
}

/// Inject the recorded cost into a held terminal event. Unknown
/// cost strips (never a fabricated 0), exactly like the
/// non-streaming bodies.
fn inject_terminal_cost(ev: &str, cost: Option<u64>, responses: bool) -> String {
    let Some((name, mut value)) = parse_sse_event(ev) else {
        return ev.to_string();
    };
    if responses {
        if let Some(resp) = value.get_mut("response") {
            inject_usage_cost(resp, cost);
        }
    } else {
        inject_usage_cost(&mut value, cost);
    }
    format_sse_event(&name, &value)
}

/// Send synthesized events, holding the terminal usage event (and
/// everything after it, preserving order) when `hold` is set so
/// the recorded cost can be injected before the client sees it.
/// Returns true when the client disconnected.
async fn send_stream_events(
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    events: Vec<String>,
    deadline: std::time::Duration,
    held: &mut Vec<String>,
    hold: bool,
    responses: bool,
) -> bool {
    for ev in events {
        let terminal = if responses {
            responses_terminal_usage(&ev)
        } else {
            anthropic_terminal_usage(&ev)
        };
        if hold && (terminal || !held.is_empty()) {
            held.push(ev);
            continue;
        }
        if sse::send_frame(tx, ev.into_bytes(), deadline)
            .await
            .is_err()
        {
            return true;
        }
    }
    false
}

/// Resolve + flush held terminal events at stream end. Books the
/// usage row through the resolver (caller then skips its own
/// record) and injects the recorded cost into the terminal usage
/// event. A client already known disconnected never resolves:
/// the caller books the 499 row exactly as before. Keep-alives
/// ride the hold exactly as on the OpenAI relay (wave 76
/// audit: this await used to sit in silence, so a slow store
/// could idle-timeout the client at the very end); a failed
/// keep-alive is the disconnect signal during the hold — the
/// record still lands exactly once, the held events are simply
/// never sent.
#[allow(clippy::too_many_arguments)]
async fn flush_held_terminal(
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    held: Vec<String>,
    deadline: std::time::Duration,
    heartbeat: std::time::Duration,
    cost_resolver: &mut Option<sse::CostResolver>,
    usage: vibe_router_core::Usage,
    completed: bool,
    truncated: bool,
    error_status: Option<u16>,
    client_disconnected: &mut bool,
    responses: bool,
) -> bool {
    if held.is_empty() || *client_disconnected {
        return false;
    }
    let Some(resolver) = cost_resolver.take() else {
        return false;
    };
    let mut record = resolver(sse::TerminalStreamInfo {
        usage,
        completed,
        client_disconnected: false,
        terminal_marker_seen: completed,
        truncated,
        error_status,
    });
    let cost = loop {
        match tokio::time::timeout(
            heartbeat.max(std::time::Duration::from_millis(1)),
            &mut record,
        )
        .await
        {
            Ok(cost) => break cost,
            Err(_) => {
                if *client_disconnected {
                    break record.await;
                }
                if sse::send_frame(tx, sse::KEEPALIVE_FRAME.to_vec(), deadline)
                    .await
                    .is_err()
                {
                    *client_disconnected = true;
                }
            }
        }
    };
    if *client_disconnected {
        return true;
    }
    let mut injected = false;
    for ev in held {
        let terminal = if responses {
            responses_terminal_usage(&ev)
        } else {
            anthropic_terminal_usage(&ev)
        };
        let ev = if terminal && !injected {
            injected = true;
            inject_terminal_cost(&ev, cost, responses)
        } else {
            ev
        };
        if sse::send_frame(tx, ev.into_bytes(), deadline)
            .await
            .is_err()
        {
            *client_disconnected = true;
            break;
        }
    }
    true
}

/// Terminal evidence in one converted chunk, for the
/// Anthropic/Responses relays: `(clean_terminal, error_finish)`.
/// `[DONE]` or a non-blank, non-error `finish_reason` is clean
/// terminal evidence; a trimmed `"error"` finish is terminal
/// too, but it is a failure the relays must label as itself
/// (wave 72 audit), never as truncation and never as a clean
/// completion when `[DONE]` follows it — the chat relay's
/// `saw_error_finish` rule, mirrored.
fn chunk_terminal_evidence(chunk_data: &str, parsed: Option<&Value>) -> (bool, bool) {
    let mut clean = chunk_data.trim() == "[DONE]";
    let mut error_finish = false;
    if let Some(choices) = parsed
        .and_then(|v| v.get("choices"))
        .and_then(Value::as_array)
    {
        for choice in choices {
            if let Some(finish) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|f| !f.is_empty())
            {
                if finish == "error" {
                    error_finish = true;
                } else {
                    clean = true;
                }
            }
        }
    }
    (clean, error_finish)
}

/// Capture a chunk's typed in-stream error (wave 76
/// audit): records its classification into `error_status`
/// (first typed stands, upgraded only from the generic
/// 502 — the pump/relay rule) and returns
/// `(message, type, code)` for the surface's error frame,
/// mirroring the translators' own extraction. `None` when
/// the chunk states no error.
fn typed_error_payload(
    parsed: Option<&Value>,
    error_status: &mut Option<u16>,
) -> Option<(String, String, String)> {
    // Shared top-level-error predicate (wave 78 audit): a
    // bare `type: "error"` chunk is the error it states;
    // empty/false/blank `error` beside usable content is a
    // success envelope.
    let parsed = parsed?;
    if !vibe_router_core::body_has_top_level_error(parsed) {
        return None;
    }
    let generic = json!({"type": "api_error"});
    let error = parsed.get("error").unwrap_or(&generic);
    let status = vibe_router_core::in_stream_error_status(error).0;
    match *error_status {
        None => *error_status = Some(status),
        Some(502) if status != 502 => *error_status = Some(status),
        _ => {}
    }
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("upstream stream error")
        .to_string();
    let err_type = error
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| error.get("code").and_then(Value::as_str))
        .unwrap_or("api_error")
        .to_string();
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| error.get("type").and_then(Value::as_str))
        .unwrap_or("server_error")
        .to_string();
    Some((message, err_type, code))
}

/// Drive one Anthropic streaming response: translate upstream
/// OpenAI chunks to Anthropic SSE events into `tx`, with the same
/// reset-on-send keep-alive heartbeat as the OpenAI relay (shared
/// [`sse::HEARTBEAT_INTERVAL`] / [`sse::KEEPALIVE_FRAME`] — an SSE
/// comment, not a synthetic Anthropic `ping`, so no client sees a
/// protocol event the upstream never sent). A failed keep-alive
/// send is the client-disconnect signal during an upstream pause,
/// and every send is deadline-bounded
/// ([`sse::CLIENT_SEND_DEADLINE`] at the production heartbeat)
/// so a client that stops reading cannot pin the task/permit.
/// Returns `(completed, client_disconnected, usage, usage_recorded,
/// truncated, error_status)`; only termination via `StreamEvent::Done` without
/// an in-stream error, with at least one usable payload chunk
/// *and* terminal evidence (`[DONE]` or a finish_reason)
/// completes. A shapeless stream gets an `error` event and books
/// 502, never a clean empty message with a 200 row; content then
/// EOF with no terminal evidence is truncation (error event,
/// 502/`stream_truncated`, no synthesized end_turn) — defence in
/// depth behind the transport pump's own verdict.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn anthropic_stream_task(
    mut events: tokio::sync::mpsc::Receiver<vibe_router_core::StreamEvent>,
    requested_model: &str,
    requested_stops: Vec<String>,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    heartbeat: std::time::Duration,
    mut cost_resolver: Option<sse::CostResolver>,
) -> (bool, bool, vibe_router_core::Usage, bool, bool, Option<u16>) {
    // Requested stops ride the stream state so a tail-matched
    // stop reports `stop_sequence`, parity with the JSON path.
    let mut stream_state =
        vibe_router_translate::AnthropicStreamState::with_stops(requested_model, requested_stops);
    let mut acc = vibe_router_translate::UsageAccumulator::new();
    let mut completed = false;
    let mut client_disconnected = false;
    let mut saw_usable = false;
    let mut truncated = false;
    // Terminal evidence on the converted chunks: `[DONE]` or a
    // non-null, non-error finish_reason. An error finish is
    // tracked separately (wave 72 audit): content then an
    // error finish then EOF is the error it states, not
    // truncation, and `[DONE]` after it is not a completion.
    let mut saw_terminal_evidence = false;
    let mut saw_error_finish = false;
    // Typed in-stream error classification + whether any
    // error payload arrived (wave 76 audit): an error after
    // the finish chunk used to vanish into the finished
    // translator and book a clean completion.
    let mut error_status: Option<u16> = None;
    let mut saw_error_payload = false;
    let hold_terminal = cost_resolver.is_some();
    let mut held_terminal: Vec<String> = Vec::new();
    let deadline = sse::send_deadline(heartbeat);
    let mut ticker = tokio::time::interval(heartbeat.max(std::time::Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // interval's first tick is immediate; consume it
    'stream: loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => break 'stream,
            },
            _ = ticker.tick() => {
                if sse::send_frame(&tx, sse::KEEPALIVE_FRAME.to_vec(), deadline)
                    .await
                    .is_err()
                {
                    client_disconnected = true;
                    break 'stream;
                }
                ticker.reset();
                continue 'stream;
            }
        };
        match event {
            vibe_router_core::StreamEvent::Chunk(chunk_data) => {
                // Post-terminal gate (wave 79 audit): once
                // the translator finished, or awaits only
                // the pure trailing usage chunk, other
                // frames are ignored whole — booking
                // included — so booked usage equals the
                // terminal usage shown. Error payloads
                // still surface (wave 76), as does [DONE].
                let parsed_gate = serde_json::from_str::<Value>(&chunk_data).ok();
                let is_error_gate = parsed_gate
                    .as_ref()
                    .is_some_and(vibe_router_core::body_has_top_level_error);
                if chunk_data.trim() != "[DONE]"
                    && !is_error_gate
                    // An error finish on any choice books
                    // as error even after a clean finish
                    // (wave 80 audit, chat-relay parity):
                    // never dropped into a clean booking.
                    && !chunk_terminal_evidence(&chunk_data, parsed_gate.as_ref()).1
                    && (stream_state.finished
                        || (stream_state.finish_pending()
                            && !parsed_gate
                                .as_ref()
                                .is_some_and(vibe_router_translate::chunk_is_pure_trailing_usage)))
                {
                    ticker.reset();
                    continue 'stream;
                }
                acc.observe(&chunk_data);
                // Usable-payload gate (core predicate): envelope-only
                // chunks are not handed to the translator until real
                // content has flowed. Otherwise a shapeless stream's
                // finish+usage chunks would flush a clean
                // message_delta/message_stop before the terminal
                // verdict could turn it into an error. Error payloads
                // always pass (they terminate the message as an
                // error); the first usable chunk opens the message.
                let parsed = serde_json::from_str::<Value>(&chunk_data).ok();
                let typed_error = typed_error_payload(parsed.as_ref(), &mut error_status);
                let is_error = typed_error.is_some();
                saw_error_payload |= is_error;
                if !is_error
                    && parsed
                        .as_ref()
                        .is_some_and(vibe_router_core::openai_body_usable)
                {
                    saw_usable = true;
                }
                let (clean_terminal, error_finish) =
                    chunk_terminal_evidence(&chunk_data, parsed.as_ref());
                saw_terminal_evidence |= clean_terminal;
                saw_error_finish |= error_finish;
                if !saw_usable && !is_error {
                    ticker.reset();
                    continue 'stream;
                }
                if let Some((message, err_type, _code)) = &typed_error {
                    if stream_state.finished && !held_terminal.is_empty() {
                        // Error after the finish chunk, clean
                        // terminal still held for cost: drop
                        // the held clean end and terminate as
                        // the typed error instead (wave 76
                        // audit). Reopening `finished` lets
                        // the translator mint the error
                        // terminal; message_start/content
                        // already sent stand.
                        held_terminal.clear();
                        stream_state.finished = false;
                        let error_evs = vibe_router_translate::anthropic_stream_error_events_typed(
                            &mut stream_state,
                            message,
                            err_type,
                        );
                        if send_stream_events(
                            &tx,
                            error_evs,
                            deadline,
                            &mut held_terminal,
                            hold_terminal,
                            false,
                        )
                        .await
                        {
                            client_disconnected = true;
                            break 'stream;
                        }
                        ticker.reset();
                        continue 'stream;
                    }
                }
                let anthropic_events = vibe_router_translate::openai_chunk_to_anthropic_events(
                    &chunk_data,
                    &mut stream_state,
                );
                // Client disconnected: stop at once. Breaking
                // drops `events`, tearing the upstream
                // connection down instead of draining it.
                if send_stream_events(
                    &tx,
                    anthropic_events,
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    false,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                ticker.reset();
            }
            vibe_router_core::StreamEvent::Done => {
                // No usable payload ever arrived: an error event,
                // not the clean empty message `[DONE]` would
                // synthesize. Content with no terminal evidence
                // is truncation: error event, no end_turn. (An
                // errored stream already emitted its error event;
                // error_events is then a no-op.)
                if saw_usable
                    && !stream_state.errored
                    && !saw_terminal_evidence
                    && !saw_error_finish
                {
                    truncated = true;
                }
                let done_evs = if truncated {
                    vibe_router_translate::anthropic_stream_error_events(
                        &mut stream_state,
                        "upstream stream truncated: connection closed without a terminal marker",
                    )
                } else if saw_error_finish && !stream_state.finished {
                    vibe_router_translate::anthropic_stream_error_events(
                        &mut stream_state,
                        "upstream stream ended with an error finish_reason",
                    )
                } else if saw_usable || stream_state.errored {
                    vibe_router_translate::openai_chunk_to_anthropic_events(
                        "[DONE]",
                        &mut stream_state,
                    )
                } else {
                    vibe_router_translate::anthropic_stream_error_events(
                        &mut stream_state,
                        "upstream stream ended without any content",
                    )
                };
                if send_stream_events(
                    &tx,
                    done_evs,
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    false,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                // An in-stream error payload already terminated the
                // message with an error event: Done after it is not
                // success. Neither is Done over a shapeless or
                // truncated stream.
                completed = saw_usable
                    && !stream_state.errored
                    && !saw_error_payload
                    && saw_terminal_evidence
                    && !saw_error_finish;
                break;
            }
            vibe_router_core::StreamEvent::Truncated(err) => {
                tracing::warn!("anthropic stream truncated: {err}");
                truncated = true;
                if send_stream_events(
                    &tx,
                    vibe_router_translate::anthropic_stream_error_events(&mut stream_state, &err),
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    false,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                break;
            }
            vibe_router_core::StreamEvent::Error(err) => {
                tracing::warn!("anthropic stream error: {err}");
                // The client must learn the stream died: an `error`
                // event followed by `message_stop`, instead of a
                // silent hang with no terminal event.
                if send_stream_events(
                    &tx,
                    vibe_router_translate::anthropic_stream_error_events(&mut stream_state, &err),
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    false,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                break;
            }
        }
    }
    // A stream that ended without [DONE] (channel closed, no
    // Done/Error event) still owes the client its terminal events:
    // flush the deferred finish with the best-known usage. No-op
    // when Done/Error already terminated the message; on client
    // disconnect the send simply fails and is ignored. `completed`
    // is untouched — an unterminated stream still records 502
    // (or 499 when the client is the one who went away).
    if !stream_state.finished {
        // Channel closed with nothing usable: error events, not a
        // fabricated clean finish over an empty message. Content
        // with no terminal evidence: truncation, error events,
        // no synthesized end_turn.
        if saw_usable
            && !stream_state.errored
            && !saw_terminal_evidence
            && !saw_error_finish
            && !client_disconnected
        {
            truncated = true;
        }
        let terminal_evs = if truncated {
            vibe_router_translate::anthropic_stream_error_events(
                &mut stream_state,
                "upstream stream truncated: connection closed without a terminal marker",
            )
        } else if saw_error_finish {
            vibe_router_translate::anthropic_stream_error_events(
                &mut stream_state,
                "upstream stream ended with an error finish_reason",
            )
        } else if saw_usable || stream_state.errored {
            vibe_router_translate::anthropic_stream_finish_events(&mut stream_state)
        } else {
            vibe_router_translate::anthropic_stream_error_events(
                &mut stream_state,
                "upstream stream ended without any content",
            )
        };
        if send_stream_events(
            &tx,
            terminal_evs,
            deadline,
            &mut held_terminal,
            hold_terminal,
            false,
        )
        .await
        {
            client_disconnected = true;
        }
    }
    let usage = acc.finish();
    let usage_recorded = flush_held_terminal(
        &tx,
        held_terminal,
        deadline,
        heartbeat,
        &mut cost_resolver,
        usage,
        completed,
        truncated,
        error_status,
        &mut client_disconnected,
        false,
    )
    .await;
    (
        completed,
        client_disconnected,
        usage,
        usage_recorded,
        truncated,
        error_status,
    )
}

/// Drive one Responses streaming response: translate upstream
/// OpenAI chunks to Responses SSE events into `tx`, with the same
/// reset-on-send keep-alive heartbeat as the Anthropic relay. The
/// usable-payload gate keeps `response.created` /
/// `response.in_progress` lazy: envelope-only chunks are withheld
/// until real content flows, so a shapeless stream ends in error
/// events and a 502 row, never a clean empty response. Returns
/// `(completed, client_disconnected, usage)` like
/// [`anthropic_stream_task`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn responses_stream_task(
    mut events: tokio::sync::mpsc::Receiver<vibe_router_core::StreamEvent>,
    ctx: vibe_router_translate::ResponsesContext,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    heartbeat: std::time::Duration,
    mut cost_resolver: Option<sse::CostResolver>,
) -> (bool, bool, vibe_router_core::Usage, bool, bool, Option<u16>) {
    let mut stream_state = vibe_router_translate::ResponsesStreamState::new(ctx);
    let mut acc = vibe_router_translate::UsageAccumulator::new();
    let mut completed = false;
    let mut client_disconnected = false;
    let mut saw_usable = false;
    let mut truncated = false;
    // Terminal evidence on the converted chunks: `[DONE]` or a
    // non-null, non-error finish_reason; an error finish is
    // tracked separately (wave 72 audit, as on the Anthropic
    // relay).
    let mut saw_terminal_evidence = false;
    let mut saw_error_finish = false;
    // Typed in-stream error classification (wave 76 audit,
    // as on the Anthropic relay).
    let mut error_status: Option<u16> = None;
    let mut saw_error_payload = false;
    let hold_terminal = cost_resolver.is_some();
    let mut held_terminal: Vec<String> = Vec::new();
    let deadline = sse::send_deadline(heartbeat);
    let mut ticker = tokio::time::interval(heartbeat.max(std::time::Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // interval's first tick is immediate; consume it
    'stream: loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => break 'stream,
            },
            _ = ticker.tick() => {
                if sse::send_frame(&tx, sse::KEEPALIVE_FRAME.to_vec(), deadline)
                    .await
                    .is_err()
                {
                    client_disconnected = true;
                    break 'stream;
                }
                ticker.reset();
                continue 'stream;
            }
        };
        match event {
            vibe_router_core::StreamEvent::Chunk(chunk_data) => {
                // Post-terminal gate, as on the Anthropic
                // relay (wave 79 audit).
                let parsed_gate = serde_json::from_str::<Value>(&chunk_data).ok();
                let is_error_gate = parsed_gate
                    .as_ref()
                    .is_some_and(vibe_router_core::body_has_top_level_error);
                if chunk_data.trim() != "[DONE]"
                    && !is_error_gate
                    // An error finish on any choice books
                    // as error even after a clean finish
                    // (wave 80 audit, chat-relay parity):
                    // never dropped into a clean booking.
                    && !chunk_terminal_evidence(&chunk_data, parsed_gate.as_ref()).1
                    && (stream_state.finished
                        || (stream_state.finish_pending()
                            && !parsed_gate
                                .as_ref()
                                .is_some_and(vibe_router_translate::chunk_is_pure_trailing_usage)))
                {
                    ticker.reset();
                    continue 'stream;
                }
                acc.observe(&chunk_data);
                // Usable-payload gate, as on the Anthropic relay:
                // error payloads always pass (they terminate the
                // response as failed); the first usable chunk opens
                // the response.
                let parsed = serde_json::from_str::<Value>(&chunk_data).ok();
                let typed_error = typed_error_payload(parsed.as_ref(), &mut error_status);
                let is_error = typed_error.is_some();
                saw_error_payload |= is_error;
                if !is_error
                    && parsed
                        .as_ref()
                        .is_some_and(vibe_router_core::openai_body_usable)
                {
                    saw_usable = true;
                }
                let (clean_terminal, error_finish) =
                    chunk_terminal_evidence(&chunk_data, parsed.as_ref());
                saw_terminal_evidence |= clean_terminal;
                saw_error_finish |= error_finish;
                if !saw_usable && !is_error {
                    ticker.reset();
                    continue 'stream;
                }
                if let Some((message, _err_type, code)) = &typed_error {
                    if stream_state.finished && !held_terminal.is_empty() {
                        // Error after the finish chunk, clean
                        // terminal still held: drop it and
                        // terminate as the typed error (wave
                        // 76 audit, Anthropic parity).
                        held_terminal.clear();
                        stream_state.finished = false;
                        let error_evs = vibe_router_translate::responses_stream_error_events_typed(
                            &mut stream_state,
                            message,
                            code,
                        );
                        if send_stream_events(
                            &tx,
                            error_evs,
                            deadline,
                            &mut held_terminal,
                            hold_terminal,
                            true,
                        )
                        .await
                        {
                            client_disconnected = true;
                            break 'stream;
                        }
                        ticker.reset();
                        continue 'stream;
                    }
                }
                let responses_events = vibe_router_translate::openai_chunk_to_responses_events(
                    &chunk_data,
                    &mut stream_state,
                );
                if send_stream_events(
                    &tx,
                    responses_events,
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    true,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                ticker.reset();
            }
            vibe_router_core::StreamEvent::Done => {
                if saw_usable
                    && !stream_state.errored
                    && !saw_terminal_evidence
                    && !saw_error_finish
                {
                    truncated = true;
                }
                let done_evs = if truncated {
                    vibe_router_translate::responses_stream_error_events(
                        &mut stream_state,
                        "upstream stream truncated: connection closed without a terminal marker",
                    )
                } else if saw_error_finish && !stream_state.finished {
                    vibe_router_translate::responses_stream_error_events(
                        &mut stream_state,
                        "upstream stream ended with an error finish_reason",
                    )
                } else if saw_usable || stream_state.errored {
                    vibe_router_translate::openai_chunk_to_responses_events(
                        "[DONE]",
                        &mut stream_state,
                    )
                } else {
                    vibe_router_translate::responses_stream_error_events(
                        &mut stream_state,
                        "upstream stream ended without any content",
                    )
                };
                if send_stream_events(
                    &tx,
                    done_evs,
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    true,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                completed = saw_usable
                    && !stream_state.errored
                    && !saw_error_payload
                    && saw_terminal_evidence
                    && !saw_error_finish;
                break;
            }
            vibe_router_core::StreamEvent::Truncated(err) => {
                tracing::warn!("responses stream truncated: {err}");
                truncated = true;
                if send_stream_events(
                    &tx,
                    vibe_router_translate::responses_stream_error_events(&mut stream_state, &err),
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    true,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                break;
            }
            vibe_router_core::StreamEvent::Error(err) => {
                tracing::warn!("responses stream error: {err}");
                if send_stream_events(
                    &tx,
                    vibe_router_translate::responses_stream_error_events(&mut stream_state, &err),
                    deadline,
                    &mut held_terminal,
                    hold_terminal,
                    true,
                )
                .await
                {
                    client_disconnected = true;
                    break 'stream;
                }
                break;
            }
        }
    }
    // A stream that ended without [DONE] still owes the client
    // its terminal event. No-op when Done/Error already
    // terminated it; `completed` is untouched — an unterminated
    // stream still records 502 (or 499 on client disconnect).
    if !stream_state.finished {
        if saw_usable
            && !stream_state.errored
            && !saw_terminal_evidence
            && !saw_error_finish
            && !client_disconnected
        {
            truncated = true;
        }
        let terminal_evs = if truncated {
            vibe_router_translate::responses_stream_error_events(
                &mut stream_state,
                "upstream stream truncated: connection closed without a terminal marker",
            )
        } else if saw_error_finish {
            vibe_router_translate::responses_stream_error_events(
                &mut stream_state,
                "upstream stream ended with an error finish_reason",
            )
        } else if saw_usable || stream_state.errored {
            vibe_router_translate::responses_stream_finish_events(&mut stream_state)
        } else {
            vibe_router_translate::responses_stream_error_events(
                &mut stream_state,
                "upstream stream ended without any content",
            )
        };
        if send_stream_events(
            &tx,
            terminal_evs,
            deadline,
            &mut held_terminal,
            hold_terminal,
            true,
        )
        .await
        {
            client_disconnected = true;
        }
    }
    let usage = acc.finish();
    let usage_recorded = flush_held_terminal(
        &tx,
        held_terminal,
        deadline,
        heartbeat,
        &mut cost_resolver,
        usage,
        completed,
        truncated,
        error_status,
        &mut client_disconnected,
        true,
    )
    .await;
    (
        completed,
        client_disconnected,
        usage,
        usage_recorded,
        truncated,
        error_status,
    )
}

/// Headers every SSE response carries: event-stream content type,
/// no caching, and `X-Accel-Buffering: no` so nginx-style reverse
/// proxies stream frames (and heartbeats) instead of buffering
/// them into uselessness.
fn attach_sse_headers(resp: &mut Response, content_type: &'static str) {
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
}

/// Whether a streaming chat request's terminal usage chunk is
/// held for cost injection: everything except an explicit
/// `stream_options.include_usage: false` opt-out. Absent
/// `stream_options` means the router asks the upstream for usage
/// itself (translate ensures `include_usage: true`), so the
/// chunk the client already receives gains the recorded cost.
/// Opted out, usage is never synthesized and an upstream usage
/// chunk relays cost-stripped exactly as before.
fn hold_usage_chunk_for_cost(body: &Value) -> bool {
    body.get("stream_options")
        .and_then(|options| options.get("include_usage"))
        .and_then(Value::as_bool)
        != Some(false)
}

/// The terminal cost resolver for one OpenAI stream: books the
/// usage row during the relay's hold (same record the post-stream
/// task used to write) and returns the priced cost for injection
/// into the held chunk. When it runs, the caller must not record
/// again (`StreamOutcome::usage_recorded`).
#[allow(clippy::too_many_arguments)]
fn stream_cost_resolver(
    state: Arc<AppState>,
    requested_model: String,
    candidate: Candidate,
    provider: String,
    failovers: u32,
    role: Option<String>,
    explanation: Option<String>,
    started: Instant,
    request_id: String,
    trace_id: Option<String>,
    tags: Option<Vec<String>>,
    ttft: vibe_router_core::TtftSignal,
) -> sse::CostResolver {
    Box::new(move |info: sse::TerminalStreamInfo| {
        Box::pin(async move {
            let mut rec = record_for(
                &requested_model,
                &candidate,
                &provider,
                stream_status(info.completed, info.client_disconnected, info.error_status),
                true,
                &info.usage,
                started,
                failovers,
                role,
                &request_id,
                trace_id.as_deref(),
                tags.as_deref(),
            );
            if info.client_disconnected && !info.completed {
                rec.error_code = Some("client_disconnected".to_string());
            } else if info.truncated && !info.completed {
                rec.error_code = Some("stream_truncated".to_string());
            }
            // Measured TTFT (wave 63 batch B): the serving
            // send's first content-bearing chunk, stamped by
            // the transport. Unstamped books NULL.
            rec.ttft_ms = ttft.get_ms();
            rec.route_explanation = explanation;
            state.record_usage(rec).await
        })
    })
}

/// Stream-cache replay frames with the hit's true `0` cost
/// injected into the last usage-bearing frame (the recording is
/// pre-injection, so no frame carries the miss's cost; earlier
/// usage-bearing frames stay stripped, mirroring the miss where
/// only the terminal chunk carried cost). `inject_zero` is false
/// for an `include_usage: false` request — the cache key carries
/// `stream_options`, so a replay always matches the recorded
/// request's opt-out. Unparseable frames and `[DONE]` pass
/// through untouched.
///
/// Wave 57 batch B: frames also pass through the tool-call
/// finish normalizer, so a recording stored before
/// normalization (complete tool-call deltas ending `stop`)
/// replays as `tool_calls`; the returned flag signals the
/// promotion for the `x-vibe-finish-reason-normalized` header.
/// Wave 60 audit: the entry's finish-locked choice
/// identities seed the normalizer, so a locked recording
/// (whose frames carry no lock marker) replays `stop`,
/// never re-promoted. Only frames the normalizer or the
/// cost injection actually rewrote are re-serialized; the
/// rest replay byte-identical.
fn replay_stream_frames(
    frames: Vec<Vec<u8>>,
    inject_zero: bool,
    finish_locked_choices: &[vibe_router_core::FinishLockedChoice],
) -> (Vec<Vec<u8>>, bool) {
    let parse_frame = |frame: &[u8]| -> Option<Value> {
        let text = std::str::from_utf8(frame).ok()?;
        let payload = text.strip_prefix("data:")?.trim();
        serde_json::from_str(payload).ok()
    };
    let last_usage = if inject_zero {
        frames.iter().rposition(|frame| {
            parse_frame(frame)
                .is_some_and(|value| value.get("usage").is_some_and(|usage| usage.is_object()))
        })
    } else {
        None
    };
    let mut normalizer = vibe_router_translate::ToolFinishStreamNormalizer::with_locked_choices(
        finish_locked_choices,
    );
    let mut normalized = false;
    let frames = frames
        .into_iter()
        .enumerate()
        .map(|(index, frame)| {
            let Some(mut value) = parse_frame(&frame) else {
                return frame;
            };
            let promoted = normalizer.observe_chunk(&mut value);
            normalized |= promoted;
            let inject = Some(index) == last_usage;
            if inject {
                inject_usage_cost(&mut value, Some(0));
            }
            if promoted || inject {
                format!("data: {value}\n\n").into_bytes()
            } else {
                frame
            }
        })
        .collect();
    (frames, normalized)
}

/// Bridge the channel-based SSE relay into an axum response body.
///
/// The relay task pushes encoded frames into a bounded channel;
/// `Body::from_stream` drains it into the client connection. When the client
/// disconnects, the body is dropped, the channel closes, and the relay's send
/// fails — stopping the relay, which drops the upstream receiver and tears
/// down the provider connection. The relay's outcome (usage, completed) comes
/// back on a oneshot so the usage record can be written after the last byte.
fn stream_body(
    response: UpstreamResponse,
    candidate: Candidate,
    requested_model: &str,
    options: sse::RelayOptions,
) -> (Body, tokio::sync::oneshot::Receiver<sse::StreamOutcome>) {
    const CHANNEL_CAPACITY: usize = 64;
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
    let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
    let model = requested_model.to_string();
    tokio::spawn(async move {
        let outcome = sse::relay(&candidate, response, &model, tx, options).await;
        let _ = outcome_tx.send(outcome);
    });
    let stream = tokio_stream_from_receiver(rx);
    (Body::from_stream(stream), outcome_rx)
}

/// Adapt an mpsc receiver into the `Stream` axum wants: frames arrive as plain
/// bytes and are wrapped in `Ok` here — the relay never produces a body error,
/// it simply stops on failure and the stream ends.
fn tokio_stream_from_receiver(
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> impl futures_util::stream::Stream<Item = Result<Vec<u8>, std::convert::Infallible>> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx).map(|opt| opt.map(Ok)))
}

/// Query filters for `GET /v1/models`. Every parameter is
/// optional and they combine with AND; no parameters is the
/// unchanged full listing. A filter judges the entry's
/// advertised (stated) fields exactly as the listing presents
/// them — persisted rates, combo guarantee aggregation, and
/// alias target metadata included — and an unknown (`null`)
/// field never satisfies a filter that requires a stated
/// value, in either direction: `free=false` means known-paid,
/// not "not known-free", and `tools=false` means stated
/// no-tools. Unknown is excluded only by a filter that
/// requires the value; unfiltered fields exclude nothing.
///
/// * `capability=<name>` — repeatable, and comma-separated
///   lists are accepted (`capability=tools,vision`); every
///   named capability must be stated. Names are the canonical
///   `capabilities` spellings (aliases like `tts` parse too).
///   `tools`/`vision` are also satisfied by a stated
///   `supports_tools`/`supports_vision` of `true`, the same
///   positive evidence the listing folds into those fields.
/// * `min_context=<tokens>` — stated `context_length` at
///   least this many tokens (positive integer).
/// * `max_price_micros=<micros>` — stated per-million-token
///   price with both sides at most this many micro-dollars;
///   `max_prompt_price_micros` / `max_completion_price_micros`
///   cap one side. Combined caps all apply. A combo whose
///   members state differing prices advertises no single
///   price, so it satisfies no price cap.
/// * `free=true|false`, `tools=true|false`,
///   `vision=true|false` — the stated tri-state field equals
///   the given value exactly.
///
/// Anything else — an unknown parameter, a duplicate
/// single-value parameter, an empty value, a non-`true`/`false`
/// boolean, a signed/decimal/non-numeric number, an unknown
/// capability — is a loud 400 naming the parameter, never a
/// silently ignored filter returning the full list.
#[derive(Debug, Default, PartialEq, Eq)]
struct ModelFilters {
    capabilities: Vec<vibe_router_core::Capability>,
    min_context: Option<u64>,
    max_price_micros: Option<u64>,
    max_prompt_price_micros: Option<u64>,
    max_completion_price_micros: Option<u64>,
    free: Option<bool>,
    tools: Option<bool>,
    vision: Option<bool>,
}

impl ModelFilters {
    fn parse(query: Option<&str>) -> Result<Self, String> {
        let mut filters = Self::default();
        let Some(query) = query.filter(|q| !q.is_empty()) else {
            return Ok(filters);
        };
        let mut seen: Vec<String> = Vec::new();
        for (index, pair) in query.split('&').enumerate() {
            if index >= 64 {
                return Err("too many query parameters (max 64)".to_string());
            }
            let Some((raw_key, raw_value)) = pair.split_once('=') else {
                return Err(format!(
                    "query parameter `{pair}` must be `name=value`; supported: {}",
                    Self::SUPPORTED
                ));
            };
            let key = percent_decode(raw_key)?;
            let value = percent_decode(raw_value)?;
            if key.is_empty() || value.is_empty() {
                return Err(format!(
                    "query parameter `{key}` must have a non-empty value"
                ));
            }
            // `capability` is the one repeatable parameter.
            if key != "capability" {
                if seen.contains(&key) {
                    return Err(format!("duplicate query parameter `{key}`"));
                }
                seen.push(key.clone());
            }
            match key.as_str() {
                "capability" => {
                    for name in value.split(',') {
                        let name = name.trim();
                        let Some(capability) = vibe_router_core::Capability::parse_stated(name)
                        else {
                            return Err(format!(
                                "unknown capability `{name}`; valid: {}",
                                vibe_router_core::Capability::ALL
                                    .iter()
                                    .map(|c| c.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ));
                        };
                        if !filters.capabilities.contains(&capability) {
                            filters.capabilities.push(capability);
                        }
                    }
                }
                "min_context" => {
                    let parsed = Self::parse_u64(&key, &value)?;
                    if parsed == 0 {
                        return Err(
                            "query parameter `min_context` must be a positive integer".to_string()
                        );
                    }
                    filters.min_context = Some(parsed);
                }
                "max_price_micros" => {
                    filters.max_price_micros = Some(Self::parse_u64(&key, &value)?);
                }
                "max_prompt_price_micros" => {
                    filters.max_prompt_price_micros = Some(Self::parse_u64(&key, &value)?);
                }
                "max_completion_price_micros" => {
                    filters.max_completion_price_micros = Some(Self::parse_u64(&key, &value)?);
                }
                "free" => filters.free = Some(Self::parse_bool(&key, &value)?),
                "tools" => filters.tools = Some(Self::parse_bool(&key, &value)?),
                "vision" => filters.vision = Some(Self::parse_bool(&key, &value)?),
                _ => {
                    return Err(format!(
                        "unknown query parameter `{key}`; supported: {}",
                        Self::SUPPORTED
                    ));
                }
            }
        }
        Ok(filters)
    }

    const SUPPORTED: &'static str = "capability, min_context, max_price_micros, \
        max_prompt_price_micros, max_completion_price_micros, free, tools, vision";

    fn parse_bool(key: &str, value: &str) -> Result<bool, String> {
        match value {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(format!(
                "query parameter `{key}` must be `true` or `false`, got `{value}`"
            )),
        }
    }

    fn parse_u64(key: &str, value: &str) -> Result<u64, String> {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "query parameter `{key}` must be a non-negative integer, got `{value}`"
            ));
        }
        value
            .parse::<u64>()
            .map_err(|_| format!("query parameter `{key}` is too large, got `{value}`"))
    }

    fn matches(&self, info: &ModelInfo) -> bool {
        for capability in &self.capabilities {
            let stated = info.capabilities.contains(capability)
                || (*capability == vibe_router_core::Capability::Tools
                    && info.supports_tools == Some(true))
                || (*capability == vibe_router_core::Capability::Vision
                    && info.supports_vision == Some(true));
            if !stated {
                return false;
            }
        }
        if let Some(min_context) = self.min_context {
            if info
                .context_length
                .map(u64::from)
                .is_none_or(|c| c < min_context)
            {
                return false;
            }
        }
        if self.max_price_micros.is_some()
            || self.max_prompt_price_micros.is_some()
            || self.max_completion_price_micros.is_some()
        {
            let Some(price) = info.price_micros else {
                return false;
            };
            if self
                .max_price_micros
                .is_some_and(|cap| price.prompt > cap || price.completion > cap)
                || self
                    .max_prompt_price_micros
                    .is_some_and(|cap| price.prompt > cap)
                || self
                    .max_completion_price_micros
                    .is_some_and(|cap| price.completion > cap)
            {
                return false;
            }
        }
        if self.free.is_some_and(|free| info.free != Some(free)) {
            return false;
        }
        if self
            .tools
            .is_some_and(|tools| info.supports_tools != Some(tools))
        {
            return false;
        }
        if self
            .vision
            .is_some_and(|vision| info.supports_vision != Some(vision))
        {
            return false;
        }
        true
    }
}

/// Percent-decode one query component (`+` is a space, per
/// form encoding). Malformed escapes and non-UTF-8 bytes are
/// an error, never a lossy guess.
fn percent_decode(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .ok_or_else(|| format!("malformed percent-encoding in `{raw}`"))?;
                let hex = std::str::from_utf8(hex)
                    .map_err(|_| format!("malformed percent-encoding in `{raw}`"))?;
                let byte = u8::from_str_radix(hex, 16)
                    .map_err(|_| format!("malformed percent-encoding in `{raw}`"))?;
                out.push(byte);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| format!("query parameter is not valid UTF-8: `{raw}`"))
}

#[cfg(test)]
mod model_filter_tests {
    use super::*;

    fn info() -> ModelInfo {
        let mut info = ModelInfo::unknown("p/m", "p");
        info.context_length = Some(128_000);
        info.supports_tools = Some(true);
        info.supports_vision = Some(false);
        info.free = Some(false);
        info.price_micros = Some(PriceMicros {
            prompt: 1_000_000,
            completion: 2_000_000,
        });
        info.capabilities = vec![vibe_router_core::Capability::Pdf];
        info
    }

    #[test]
    fn empty_query_is_the_unchanged_listing() {
        for query in [None, Some("")] {
            let filters = ModelFilters::parse(query).unwrap();
            assert_eq!(filters, ModelFilters::default());
            assert!(filters.matches(&ModelInfo::unknown("x/y", "x")));
        }
    }

    #[test]
    fn filters_judge_stated_fields_exactly() {
        let info = info();
        for query in [
            "capability=pdf",
            "capability=tools", // stated supports_tools=true is the same evidence
            "capability=pdf,tools",
            "capability=pdf&capability=tools",
            "min_context=128000",
            "min_context=1",
            "max_price_micros=2000000",
            "max_prompt_price_micros=1000000&max_completion_price_micros=2000000",
            "free=false",
            "tools=true",
            "vision=false",
            "tools=true&vision=false&free=false&min_context=100000",
        ] {
            let filters = ModelFilters::parse(Some(query)).unwrap();
            assert!(filters.matches(&info), "{query}");
        }
        for query in [
            "capability=vision", // supports_vision=false stated
            "capability=embeddings",
            "capability=pdf,vision",
            "min_context=128001",
            "max_price_micros=1999999", // completion side over
            "max_prompt_price_micros=999999",
            "max_completion_price_micros=1999999",
            "free=true",
            "tools=false",
            "vision=true",
        ] {
            let filters = ModelFilters::parse(Some(query)).unwrap();
            assert!(!filters.matches(&info), "{query}");
        }
    }

    #[test]
    fn unknown_fields_never_satisfy_a_filter_in_either_direction() {
        // Unknown is not false, not free, not cheap, not
        // long-context: every filter requiring a stated value
        // excludes it, whichever direction it asks.
        let unknown = ModelInfo::unknown("x/y", "x");
        for query in [
            "capability=tools",
            "min_context=1",
            "max_price_micros=0",
            "max_price_micros=999999999",
            "free=true",
            "free=false",
            "tools=true",
            "tools=false",
            "vision=true",
            "vision=false",
        ] {
            let filters = ModelFilters::parse(Some(query)).unwrap();
            assert!(!filters.matches(&unknown), "{query}");
        }
    }

    #[test]
    fn invalid_filter_parameters_are_loud() {
        for query in [
            "bogus=1",
            "free=yes",
            "free=TRUE",
            "free=",
            "free",
            "free=true&free=false",
            "min_context=0",
            "min_context=-1",
            "min_context=1.5",
            "min_context=128k",
            "min_context=99999999999999999999999",
            "max_price_micros=-0",
            "capability=bogus",
            "capability=",
            "capability=tools,,vision",
            "=true",
            "free=true&",
            "free=%zz",
            "free=%ff",
        ] {
            assert!(ModelFilters::parse(Some(query)).is_err(), "{query}");
        }
        // Percent-encoded valid values still parse.
        let filters = ModelFilters::parse(Some("capability=audio%5Finput&free=true")).unwrap();
        assert_eq!(
            filters.capabilities,
            vec![vibe_router_core::Capability::AudioInput]
        );
        assert_eq!(filters.free, Some(true));
    }

    #[test]
    fn hold_usage_chunk_opt_out_is_exact() {
        assert!(hold_usage_chunk_for_cost(&json!({"stream": true})));
        assert!(hold_usage_chunk_for_cost(
            &json!({"stream_options": {"include_usage": true}})
        ));
        assert!(hold_usage_chunk_for_cost(&json!({"stream_options": {}})));
        assert!(!hold_usage_chunk_for_cost(
            &json!({"stream_options": {"include_usage": false}})
        ));
    }

    #[test]
    fn replay_injects_true_zero_into_last_usage_frame_only() {
        let frames = vec![
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n".to_vec(),
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n".to_vec(),
            b"data: [DONE]\n\n".to_vec(),
        ];
        let (replayed, _) = replay_stream_frames(frames.clone(), true, &[]);
        let text: Vec<String> = replayed
            .iter()
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect();
        assert!(!text[0].contains("cost"), "{}", text[0]);
        assert!(text[1].contains("\"cost_micros\":0"), "{}", text[1]);
        assert!(text[1].contains("\"cost\":0.0"), "{}", text[1]);
        assert_eq!(text[2], "data: [DONE]\n\n");
        // Opted out (and nothing to normalize): frames pass
        // through untouched.
        assert_eq!(
            replay_stream_frames(frames.clone(), false, &[]),
            (frames, false)
        );
        // No usage frame: nothing synthesized.
        let no_usage = vec![b"data: [DONE]\n\n".to_vec()];
        assert_eq!(
            replay_stream_frames(no_usage.clone(), true, &[]),
            (no_usage, false)
        );
    }

    #[test]
    fn replay_normalizes_stop_finish_after_tool_call() {
        // Wave 57 batch B: a stream recording stored before
        // finish-reason normalization (complete tool-call
        // deltas, terminal `stop`) replays as `tool_calls`,
        // with or without the usage-cost injection.
        let frames = vec![
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n".to_vec(),
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
                .to_vec(),
            b"data: [DONE]\n\n".to_vec(),
        ];
        for inject_zero in [true, false] {
            let (replayed, normalized) = replay_stream_frames(frames.clone(), inject_zero, &[]);
            assert!(normalized, "{inject_zero}");
            let text: Vec<String> = replayed
                .iter()
                .map(|f| String::from_utf8_lossy(f).into_owned())
                .collect();
            assert!(
                text[1].contains("\"finish_reason\":\"tool_calls\""),
                "{inject_zero}: {}",
                text[1]
            );
            assert_eq!(text[2], "data: [DONE]\n\n");
        }
        // Wave 60 audit: the same recording with the
        // entry's finish-lock metadata (Gemini `OTHER`
        // beside the complete call) replays `stop`, never
        // re-promoted — the recorded frames carry no lock
        // marker, the metadata is the lock.
        let (replayed, normalized) = replay_stream_frames(
            frames,
            true,
            &[vibe_router_core::FinishLockedChoice::StreamChoice {
                explicit_index: true,
                value: 0,
            }],
        );
        assert!(!normalized);
        let text: Vec<String> = replayed
            .iter()
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect();
        assert!(
            text[1].contains("\"finish_reason\":\"stop\""),
            "{}",
            text[1]
        );
        assert!(
            !text.join("").contains("\"finish_reason\":\"tool_calls\""),
            "{text:?}"
        );
    }
}

/// `GET /v1/models` — every addressable id: concrete provider/model entries
/// plus combo names, exactly what resolution accepts.
///
/// Beyond the OpenAI shape, each entry carries additive model-intelligence
/// fields. Every one is present and `null` when unknown — never a guessed
/// value: `context_length`, `max_output`, `supports_tools`, `free`,
/// `price_micros {prompt, completion}` (per million tokens),
/// `tier` / `quality_score` / `quality_source` (stated quality only),
/// `latency_p50_ms` / `success_rate` / `samples` / `success_samples`
/// (measured over the trailing 24h of recorded usage; when the
/// router has no measured samples, catalog-stated latency figures
/// are advertised in `latency_p50_ms` / `success_rate` / `samples`
/// instead — measured always wins, whole-block, never merged
/// field-by-field; `success_samples` is measured-only and stays
/// null for stated figures), `ttft_p50_ms` / `ttft_samples` /
/// `throughput_p50_tps_milli` / `throughput_samples` (measured
/// only, wave 63 batch B: first content-bearing streamed chunk
/// and reported-token decode rate; null for stated figures and
/// whenever no qualifying sample exists — never zero), and
/// `rpm_used` / `rpm_limit` / `rpm_reset_after_ms` / `observed_limit`
/// (live rate-limit state,
/// previously admin-only). `effort_levels` and combo `models` keep their
/// established present-when-known shape.
pub async fn models(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = check_auth_readonly(&state, &headers) {
        return err;
    }
    // Invalid filter parameters are a loud 400 before any
    // storage work; no parameters is the unchanged listing.
    let filters = match ModelFilters::parse(uri.query()) {
        Ok(filters) => filters,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    match models_data(&state, &filters).await {
        Ok(data) => Json(json!({"object": "list", "data": data})).into_response(),
        Err(resp) => *resp,
    }
}

/// The advertised model entries behind `GET /v1/models`,
/// shared verbatim with `GET /v1/models/{id}` (models
/// retrieve) so the single-model answer can never drift
/// from the listing: same stated fields, same persisted
/// rates, combo aggregation, alias targets, measured /
/// stated latency block, and rate-limit state. `filters`
/// is the listing's query filter set; retrieve passes the
/// empty filter and picks its entry out of the full list.
async fn models_data(
    state: &Arc<AppState>,
    filters: &ModelFilters,
) -> Result<Vec<Value>, Box<Response>> {
    let registry = router_registry(state);
    let mut list = registry.list();

    // Explicitly persisted rates are the operator's current stated price
    // and win over a catalog/config declaration. Embedded default rates
    // are excluded by `get_rates`: they estimate cost, they do not state
    // what this provider charges.
    // A storage failure is a 500, not an empty rate table: serving
    // the list with persisted prices silently dropped would
    // misstate what every model costs.
    let rates = match state.backend.get_rates().await {
        Ok(rates) => rates,
        Err(e) => return Err(Box::new(openai_persistence_error(&e.to_string()))),
    };
    for info in list
        .iter_mut()
        .filter(|m| m.owned_by != "combo" && m.owned_by != "alias")
    {
        // Same key matching as usage pricing (`price_keys`), so a
        // persisted bare-id rate advertises here exactly when it
        // would price a request — the old exact/upstream-only
        // lookup hid bare last-segment rates that still charged.
        let keys = vibe_router_storage::price_keys_for(&info.owned_by, &info.id);
        let rate = keys.iter().find_map(|k| rates.get(k));
        if let Some(rate) = rate {
            // Wave 63 audit: judge every side of the rate,
            // like the budget/ceiling gates — a unit-only
            // rate (per image/character/second) is not free,
            // and the advertised prompt price is the
            // effective input rate (cache sides included),
            // the figure the price filters then judge.
            info.price_micros = Some(PriceMicros {
                prompt: rate.effective_input_micros(),
                completion: rate.completion_micros,
            });
            info.free = Some(!rate.is_nonzero());
        }
    }

    // Re-aggregate combo price/free from the final member values, so a
    // persisted rate cannot leave a combo claiming a stale price.
    let by_id: HashMap<String, ModelInfo> =
        list.iter().map(|m| (m.id.clone(), m.clone())).collect();
    for info in list.iter_mut().filter(|m| m.owned_by == "combo") {
        let members: Vec<Option<&ModelInfo>> = info
            .models
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|m| by_id.get(m))
            .collect();
        info.free = combo_all_bool(members.iter().map(|m| m.and_then(|i| i.free)));
        let mut prices = members.iter().map(|m| m.and_then(|i| i.price_micros));
        info.price_micros = match prices.next() {
            Some(Some(first)) if prices.all(|p| p == Some(first)) => Some(first),
            _ => None,
        };
    }

    // Aliases advertise their resolved target's metadata: an alias is the
    // same addressable model under a shorter name.
    let by_id: HashMap<String, ModelInfo> =
        list.iter().map(|m| (m.id.clone(), m.clone())).collect();
    let mut alias_targets: HashMap<String, String> = HashMap::new();
    for info in list.iter_mut().filter(|m| m.owned_by == "alias") {
        let target = registry.resolve_alias(&info.id);
        if target != info.id {
            if let Some(t) = by_id.get(&target) {
                info.name = t.name.clone();
                info.effort_levels = t.effort_levels.clone();
                info.models = t.models.clone();
                info.context_length = t.context_length;
                info.max_output = t.max_output;
                info.supports_tools = t.supports_tools;
                info.supports_vision = t.supports_vision;
                info.free = t.free;
                info.price_micros = t.price_micros;
                info.tier = t.tier;
                info.quality_score_milli = t.quality_score_milli;
                info.quality_source = t.quality_source.clone();
                info.stated_latency_p50_ms = t.stated_latency_p50_ms;
                info.stated_success_rate_milli = t.stated_success_rate_milli;
                info.stated_samples = t.stated_samples;
                info.capabilities = t.capabilities.clone();
                info.data_policy = t.data_policy.clone();
            }
            alias_targets.insert(info.id.clone(), target);
        }
    }

    // Filters judge the final advertised fields (persisted
    // rates, combo aggregation, alias targets all folded in
    // above); the default empty filter keeps every entry.
    list.retain(|info| filters.matches(info));

    // TTL-cached + single-flight (45s): the 24h aggregate scan
    // is O(rows in window) and /v1/models is polled by clients.
    let aggregates = match state.model_aggregates_cached().await {
        Ok(aggregates) => aggregates,
        // Never feed an error-shaped empty map into the registry:
        // it would wipe the measured stats ordering relies on.
        Err(e) => return Err(Box::new(openai_persistence_error(&e))),
    };
    // Offer the measured aggregates to the registry for auto-combo
    // member ordering and combo latency ordering (throttled
    // inside; ordering only, never a routing gate). Deferred:
    // the remerge is O(models) CPU off the request path.
    state.feed_measured_stats_deferred(aggregates.clone());
    let health: HashMap<String, vibe_router_health::ModelHealth> = state
        .health
        .snapshot()
        .into_iter()
        .map(|h| (h.model.clone(), h))
        .collect();

    // Stable per process: `now` here made every model look
    // newly created on every listing.
    let created = state.started_at_unix;
    let data: Vec<Value> = list
        .into_iter()
        .map(|m| {
            let aggregate = aggregates
                .get(&m.id)
                .or_else(|| alias_targets.get(&m.id).and_then(|t| aggregates.get(t)))
                .filter(|a| a.samples >= 1);
            // Measured figures win whole-block; with no measured
            // samples the catalog-stated figures are advertised.
            // The two bases are never merged field-by-field — a
            // stated success rate beside a measured latency would
            // imply one sample set behind both.
            let (latency_p50_ms, success_rate, samples, success_samples) = match aggregate {
                Some(a) => (
                    a.latency_p50_ms,
                    Some(a.success_rate),
                    Some(a.samples),
                    Some(a.success_samples),
                ),
                None => (
                    m.stated_latency_p50_ms,
                    m.stated_success_rate_milli.map(|s| f64::from(s) / 1000.0),
                    m.stated_samples,
                    None,
                ),
            };
            // Measured TTFT/decode throughput (wave 63 batch
            // B): measured-only, never merged with stated
            // figures; null counts when no measured aggregate
            // exists, like `success_samples`.
            let (ttft_p50_ms, ttft_samples, throughput_p50_tps_milli, throughput_samples) =
                match aggregate {
                    Some(a) => (
                        a.ttft_p50_ms,
                        Some(a.ttft_samples),
                        a.throughput_p50_tps_milli,
                        Some(a.throughput_samples),
                    ),
                    None => (None, None, None, None),
                };
            // Rate-limit state is per concrete model. Combos advertise
            // null here — member quotas are separate and a summed figure
            // would promise capacity failover cannot guarantee; members
            // carry their own values. Aliases read their target's state.
            let health_key = if m.owned_by == "alias" {
                alias_targets.get(&m.id).map(String::as_str)
            } else if m.owned_by == "combo" {
                None
            } else {
                Some(m.id.as_str())
            };
            let model_health = health_key.and_then(|k| health.get(k));
            let mut entry = json!({
                "id": m.id,
                "object": "model",
                "created": created,
                "owned_by": m.owned_by,
                // Stated display name, null when unstated.
                "name": m.name,
                "context_length": m.context_length,
                "max_output": m.max_output,
                "supports_tools": m.supports_tools,
                "supports_vision": m.supports_vision,
                // Stated capabilities only (empty = none stated,
                // never "none supported"); side endpoints route
                // only to models stating the matching name. For
                // a combo this is the member intersection.
                "capabilities": m.capabilities.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                // Operator-declared data policy of the serving
                // provider (declared, not verified; null =
                // unknown). For a combo: the guarantee
                // aggregation over members, present only when
                // every member's provider declares one.
                "data_policy": m.data_policy.as_ref().map(|policy| policy.to_json()),
                "free": m.free,
                "price_micros": m.price_micros.map(|p| json!({
                    "prompt": p.prompt,
                    "completion": p.completion,
                })),
                // Stated quality only (catalog/config declaration);
                // null when no source has stated one. Never derived
                // from the model id or parameter count.
                "tier": m.tier.map(|t| t.as_str()),
                "quality_score": m.quality_score_milli.map(|s| f64::from(s) / 1000.0),
                "quality_source": m.quality_source,
                "latency_p50_ms": latency_p50_ms,
                "success_rate": success_rate,
                "samples": samples,
                // Additive: successes behind latency_p50_ms, so a
                // client can apply the same evidence floor the
                // router does. Measured-only: deriving it from a
                // stated rate would fabricate a count.
                "success_samples": success_samples,
                // Measured TTFT p50 + decode-throughput p50
                // (milli-tokens/sec) with sample counts, so a
                // client can apply the same >=5 evidence floor
                // the throughput sort/preference do.
                "ttft_p50_ms": ttft_p50_ms,
                "ttft_samples": ttft_samples,
                "throughput_p50_tps_milli": throughput_p50_tps_milli,
                "throughput_samples": throughput_samples,
                // Concrete models always report a number: 0 when
                // untracked (no health entry yet, or no configured
                // limit — the unbounded tracker's raw count is not
                // usage against anything). Combos stay null:
                // member quotas are separate (see above).
                "rpm_used": health_key.map(|_| {
                    model_health
                        .filter(|h| h.rpm_limit > 0)
                        .map_or(0, |h| h.rpm_used)
                }),
                // 0 in the tracker means "no configured limit": unknown
                // on the wire, not a limit of zero.
                "rpm_limit": model_health.map(|h| h.rpm_limit).filter(|l| *l > 0),
                // Additive: ms until the RPM window resets, when
                // a finite limit's window is running; else null.
                "rpm_reset_after_ms": model_health.and_then(|h| h.rpm_reset_after_ms),
                "observed_limit": model_health
                    .and_then(|h| h.observed_limit.as_ref())
                    .and_then(|o| serde_json::to_value(o).ok()),
            });
            if let Some(levels) = &m.effort_levels {
                entry["effort_levels"] = json!(levels);
            }
            if let Some(members) = &m.models {
                entry["models"] = json!(members);
            }
            entry
        })
        .collect();
    Ok(data)
}

/// `GET /v1/models/{id}` — OpenAI models.retrieve. Ids
/// contain slashes (`provider/model`, `auto/fast`), so the
/// route captures the rest of the path and the id is
/// everything after `/v1/models/`, percent-decoded as one
/// piece (`p%2Fm` and `p/m` name the same model; a `+`
/// stays a literal plus, as in any path segment). Same
/// read-only auth as the listing, checked before the id is
/// even decoded, so an unauthenticated caller learns
/// nothing about which ids exist. The answer is exactly
/// the entry `GET /v1/models` shows for that id — the same
/// [`models_data`] build, unfiltered — so combos, auto
/// models, and aliases retrieve exactly when (and as) the
/// listing shows them, and anything the listing does not
/// show is an honest OpenAI-shaped 404, never fabricated.
pub async fn model_retrieve(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = check_auth_readonly(&state, &headers) {
        return err;
    }
    if let Some(err) = reject_unknown_query(&uri, false) {
        return err;
    }
    let raw = uri.path().strip_prefix("/v1/models/").unwrap_or_default();
    let id = match String::from_utf8(percent_decode_segment(raw)) {
        Ok(id) => id,
        Err(_) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid model id in path (not valid UTF-8)",
            )
        }
    };
    let data = match models_data(&state, &ModelFilters::default()).await {
        Ok(data) => data,
        Err(resp) => return *resp,
    };
    match data.into_iter().find(|entry| entry["id"] == id.as_str()) {
        Some(entry) => Json(entry).into_response(),
        None => openai_error_code(
            StatusCode::NOT_FOUND,
            &format!("The model `{id}` does not exist"),
            "model_not_found",
        ),
    }
}

/// The unauthenticated probe paths, exactly as routed.
/// Shared with the host guard: these surfaces answer
/// without a key even on a keyed server, so on a loopback
/// bind they keep the DNS-rebinding Host allowlist that
/// keyed surfaces are exempt from.
pub(crate) fn is_health_probe_path(path: &str) -> bool {
    matches!(
        path,
        "/health/live" | "/healthz" | "/health/ready" | "/readyz"
    )
}

/// Probe answers are for orchestrators, not caches: a
/// stored `200` replayed after the process died would
/// defeat the probe.
fn probe_response(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// `GET /health/live` (alias `/healthz`) — liveness: the
/// process is up and serving HTTP. No auth (an
/// orchestrator health check carries no API key; the
/// Dockerfile HEALTHCHECK used to curl the keyed
/// `/v1/models` and restart-loop a healthy gateway
/// whenever keys were configured), no dependency checks,
/// and no inventory, config, or version detail — the
/// answer is the fixed body below and nothing else. The
/// loopback Host-rebinding guard still applies (see
/// [`is_health_probe_path`]). A storage failure or a
/// shutdown drain does not flip liveness: the process is
/// still alive, and killing it would not fix either.
pub async fn health_live() -> Response {
    probe_response(StatusCode::OK, json!({"status": "ok"}))
}

/// Why readiness failed, in the fixed vocabulary the
/// probe body carries. Nothing else is ever stated: no
/// storage error text (it can carry store paths), no
/// upstream or provider verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotReady {
    Draining,
    StorageUnavailable,
}

impl NotReady {
    fn reason(self) -> &'static str {
        match self {
            NotReady::Draining => "draining",
            NotReady::StorageUnavailable => "storage_unavailable",
        }
    }
}

/// The readiness verdict as a value: ready only when the
/// shutdown drain has not begun and storage answered its
/// bounded ping. Config is loaded by construction — the
/// router only exists after `AppState::build` succeeded —
/// so there is no separate config check to fail. Drain
/// wins over storage: a leaving process is not ready
/// whatever storage says. Upstream/provider health is
/// deliberately not judged here; a dead provider is a
/// routing fact, not a reason to pull this gateway out
/// of rotation.
fn readiness(draining: bool, storage_ok: bool) -> Result<(), NotReady> {
    if draining {
        Err(NotReady::Draining)
    } else if !storage_ok {
        Err(NotReady::StorageUnavailable)
    } else {
        Ok(())
    }
}

/// Bound on the readiness storage ping. The SQLite ping
/// fails fast when its connection mutex is held (wave 63
/// audit); this caps any backend whose ping waits longer,
/// so the probe answers inside ordinary orchestrator
/// timeouts instead of hanging behind storage.
const READINESS_PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `GET /health/ready` (alias `/readyz`) — readiness:
/// `200 {"status":"ok"}` only when config is loaded (by
/// construction, above), storage answers a cheap bounded
/// ping, and the shutdown drain has not begun; otherwise
/// `503` with a fixed-vocabulary `reason`
/// (`storage_unavailable` / `draining`). No auth, same
/// reasoning and same Host guard as liveness. Readiness
/// means process + storage + not-draining only — it never
/// claims any upstream or provider is healthy.
pub async fn health_ready(State(state): State<Arc<AppState>>) -> Response {
    // Drain first: a leaving process answers without
    // touching storage at all.
    let verdict = if state.is_draining() {
        readiness(true, false)
    } else {
        let storage_ok = matches!(
            tokio::time::timeout(READINESS_PING_TIMEOUT, state.backend.ping()).await,
            Ok(Ok(()))
        );
        readiness(false, storage_ok)
    };
    match verdict {
        Ok(()) => probe_response(StatusCode::OK, json!({"status": "ok"})),
        Err(not_ready) => probe_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "not_ready", "reason": not_ready.reason()}),
        ),
    }
}

/// Tri-state combo aggregation: true only when all members are
/// known-true, false when any is known-false, otherwise unknown.
fn combo_all_bool(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut all_known_true = true;
    let mut any = false;
    for value in values {
        any = true;
        match value {
            Some(true) => {}
            Some(false) => return Some(false),
            None => all_known_true = false,
        }
    }
    (any && all_known_true).then_some(true)
}

fn router_registry(state: &Arc<AppState>) -> Arc<vibe_router_providers::Registry> {
    state.registry.clone()
}

// ---------------------------------------------------------------- /api (dashboard)

/// `GET /api/status` — return full payload of active providers, combos, and health metrics.
pub async fn api_status(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let health = state.health.snapshot();
    // `auth_required` describes this admin surface: with distinct
    // admin keys configured it is true even when inference is open.
    // The explicit additive fields say which surface is which.
    let (inference_auth_required, admin_keys_configured) = state.auth_flags();
    let admin_auth_required = admin_keys_configured || inference_auth_required;
    let registry = state.registry.clone();
    let (concurrency_limit, concurrency_in_flight, concurrency_rejected) =
        state.concurrency.snapshot();
    let (connections_limit, connections_open, connections_rejected) = state.connections.snapshot();
    let (per_api_key_caps, per_api_key_rejected) = state.per_api_key_snapshot();
    let affinity = state.affinity.counters();
    let health_counters = state.health.counters();
    // Totals are TTL-cached but invalidated by every recorded
    // usage row (cache hits included), so this payload's live
    // cache counters and its totals cannot disagree about
    // whether a request happened.
    let totals = match state.totals_cached().await {
        Ok(totals) => totals,
        Err(e) => return persistence_error(&e),
    };

    let mut providers = Vec::new();
    let mut data_policy_declared = 0usize;
    let mut data_policy_unknown = 0usize;
    // Eligibility is judged only against a configured operator
    // requirement: with none set there is nothing to judge, so
    // the counts (and the per-provider flag) stay null rather
    // than reading as "everyone eligible" — absence of a
    // restriction is not a privacy verdict. The dashboard
    // renders these; the check itself is the routing gate's.
    let data_policy_requirement = state.router().policy().data_policy_requirement.clone();
    let data_policy_judged = !data_policy_requirement.is_empty();
    let mut data_policy_eligible = 0usize;
    let mut data_policy_ineligible = 0usize;
    for id in registry.provider_ids() {
        if let Some(p) = registry.provider(&id) {
            if p.data_policy.is_some() {
                data_policy_declared += 1;
            } else {
                data_policy_unknown += 1;
            }
            let eligible = data_policy_judged.then(|| {
                data_policy_requirement
                    .check(p.data_policy.as_deref())
                    .is_ok()
            });
            match eligible {
                Some(true) => data_policy_eligible += 1,
                Some(false) => data_policy_ineligible += 1,
                None => {}
            }
            providers.push(json!({
                "id": p.id,
                "display_name": p.display_name,
                "base_url": vibe_router_providers::redact_url_for_log(&p.transport.base_url),
                "models": p.models.iter().map(|m| &m.id).collect::<Vec<_>>(),
                "passthrough": p.passthrough,
                "billing": p.billing.map(|b| b.as_str()),
                "data_policy": p.data_policy.as_ref().map(|policy| policy.to_json()),
                // Null when no operator requirement is set (not
                // judged); otherwise whether this provider's
                // declaration satisfies it.
                "data_policy_eligible": eligible,
                "from_file": registry.is_file_provider(&p.id),
            }));
        }
    }

    let auto_combos: std::collections::HashSet<String> =
        registry.auto_combo_names().into_iter().collect();
    let mut combos = Vec::new();
    for info in registry.list() {
        if info.owned_by == "combo" {
            if let Some(c) = registry.combo(&info.id) {
                combos.push(combo_json(&registry, &c, &auto_combos));
            }
        }
    }

    let now = std::time::Instant::now();
    let health_metrics: Vec<Value> = health
        .iter()
        .map(|h| {
            json!({
                "model": h.model,
                "cooling": h.is_cooling(),
                "health": h.health_word(),
                "cooling_until_ms": h.cooling_until.map(|t| {
                    t.checked_duration_since(now).map(|d| d.as_millis()).unwrap_or(0)
                }),
                "backoff_level": h.backoff_level,
                // Untracked (no configured limit) reports 0, not
                // the unbounded tracker's raw count — consistent
                // with GET /v1/models.
                "rpm_used": if h.rpm_limit > 0 { h.rpm_used } else { 0 },
                // 0 means "no configured limit": null on the wire,
                // consistent with GET /v1/models.
                "rpm_limit": (h.rpm_limit > 0).then_some(h.rpm_limit),
                "rpm_reset_after_ms": h.rpm_reset_after_ms,
                "last_error_status": h.last_error.as_ref().map(|e| e.status),
            })
        })
        .collect();

    // Webhook alerts (`[alerts]`, wave 54 batch B): configured
    // shape + delivery counters since process start. Never
    // the URL, host, or secret. Precomputed: the status
    // `json!` below sits at the macro recursion limit.
    // Daily spend cap snapshot (read-only; the poll never
    // triggers a budget refresh). Null when no cap is
    // configured; spend/remaining null when no same-day
    // total is cached — unknown, not zero. Precomputed with
    // `alerts_status` for the recursion limit.
    let daily_budget_status = state.budget.snapshot().map(|b| {
        json!({
            "cap_micros": b.cap_micros,
            "spent_today_micros": b.spent_today_micros,
            "remaining_micros": b.remaining_micros,
            "reset_in_ms": b.reset_in_ms,
            "spend_as_of_age_ms": b.spend_as_of_age_ms,
            // Unknown-cost rows today (this process): spend is
            // a floor while nonzero, never presented exact.
            "unknown_spend_rows_today": b.unknown_spend_rows_today,
        })
    });
    let alerts_cfg = state.alerts.config_snapshot();
    let alerts_counters = state.alerts.counters();
    let alerts_status = json!({
        "configured": alerts_cfg.enabled(),
        "budget_events": alerts_cfg.budget_events,
        "provider_events": alerts_cfg.provider_events,
        "budget_threshold_pct": alerts_cfg.budget_threshold_pct,
        "queued_total": alerts_counters.queued_total,
        "delivered_total": alerts_counters.delivered_total,
        "failed_total": alerts_counters.failed_total,
        "dropped_total": alerts_counters.dropped_total,
        "suppressed_total": alerts_counters.suppressed_total,
    });

    let mut status = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "endpoint": state.endpoint_url,
        "auth_required": admin_auth_required,
        "admin_auth_required": admin_auth_required,
        "inference_auth_required": inference_auth_required,
        "admin_keys_configured": admin_keys_configured,
        // Registry models (addressable ids), not health-tracker
        // entries: health only knows models it has seen traffic
        // or limits for, so the old figure understated the
        // registry and grew with use.
        "models_tracked": registry.list().len(),
        "providers": providers,
        "combos": combos,
        "health": health_metrics,
        "totals": {
            "requests": totals.requests,
            "succeeded": totals.succeeded,
            "failed": totals.failed,
            "prompt_tokens": totals.prompt_tokens,
            "completion_tokens": totals.completion_tokens,
            "cache_read_input_tokens": totals.cache_read_input_tokens,
            "cache_creation_input_tokens": totals.cache_creation_input_tokens,
            "estimated_usage_rows": totals.estimated_usage_rows,
        },
        "cache": state.cache.stats(),
        // Global concurrent-inference gate: effective cap,
        // permits currently held, and saturation rejections
        // since process start.
        "concurrency": {
            "limit": concurrency_limit,
            "in_flight": concurrency_in_flight,
            "rejected_total": concurrency_rejected,
        },
        // Accepted-connection gate: effective cap, connections
        // currently open (this status request's own included),
        // and excess connections closed at accept since process
        // start.
        "connections": {
            "limit": connections_limit,
            "open": connections_open,
            "rejected_total": connections_rejected,
        },
        // Per-client-key fairness caps (`limits.per_api_key`):
        // the configured caps (null per unset dimension) plus
        // the aggregate rejection count across all keys. Null
        // when the table is absent. Aggregate only — a per-key
        // breakdown would fingerprint which key is busy.
        "per_api_key": per_api_key_caps.map(|caps| json!({
            "max_concurrent_requests": caps.max_concurrent_requests,
            "max_concurrent_body_mb": caps.max_concurrent_body_mb,
            "requests_per_minute": caps.requests_per_minute,
            "rejected_total": per_api_key_rejected,
        })),
        "daily_budget": daily_budget_status,
        // Authentication failures across every surface since
        // process start: credential probing must not be silent.
        "auth": {
            "failed_total": state.failed_auth_total(),
        },
        // Caveman mode (`[caveman]`): config state only — a
        // per-request `x-vibe-caveman` header can still override
        // it either way. No savings figure is reported.
        "caveman": {
            "enabled": state.caveman_snapshot().0,
            "level": state.caveman_snapshot().1.as_str(),
        },
        // RTK compression (`[rtk]`): config state plus the
        // cumulative exact saved bytes since process start.
        // A per-request `x-vibe-rtk` header can still override
        // the config either way. Bytes only, never tokens.
        "rtk": {
            "enabled": state.rtk_snapshot().enabled,
            "min_bytes": state.rtk_snapshot().min_bytes,
            "head_bytes": state.rtk_snapshot().head_bytes,
            "tail_bytes": state.rtk_snapshot().tail_bytes,
            "dedupe_repeated_lines": state.rtk_snapshot().dedupe_repeated_lines,
            "keep_latest": state.rtk_snapshot().keep_latest,
            "saved_bytes_total": state.rtk_saved_total(),
        },
        // Session affinity (`[strategy.affinity]`): config
        // state plus aggregate counters since process start.
        // Entries are never listed — no session identity, no
        // hash, no pinned model leaves the store.
        "affinity": {
            "enabled": state.router().policy().affinity_enabled,
            "allow_header_override": state.router().policy().affinity_allow_header_override,
            "entries": affinity.entries,
            "capacity": affinity.capacity,
            "hits": affinity.hits,
            "promoted": affinity.promoted,
            "failed": affinity.failed,
            "misses": affinity.misses,
            "blocked": affinity.blocked,
            "spilled": affinity.spilled,
            "records": affinity.records,
            "evictions": affinity.evictions,
        },
        // Health-map hard caps: aggregate occupancy and cap
        // activity only — never a tracked model/provider
        // name. `entries` may exceed `entry_cap` only by
        // pinned RPM config (`pinned_entries`); ephemeral
        // refusals are mints the cap turned away (served
        // without per-model/per-provider state).
        "health_counters": {
            "entries": health_counters.entries,
            "entry_cap": health_counters.entry_cap,
            "pinned_entries": health_counters.pinned_entries,
            "circuits": health_counters.circuits,
            "circuit_cap": health_counters.circuit_cap,
            "entry_cap_evictions": health_counters.entry_cap_evictions,
            "circuit_cap_evictions": health_counters.circuit_cap_evictions,
            "entry_ephemeral_refusals": health_counters.entry_ephemeral_refusals,
            "circuit_ephemeral_refusals": health_counters.circuit_ephemeral_refusals,
        },
        // Data-policy routing (`[strategy.data_policy]`): the
        // operator requirement (null = no restriction) plus
        // declared/unknown provider counts and, only when a
        // requirement is set, eligible/ineligible counts judged
        // by the routing gate's own check (null = not judged,
        // never "everyone eligible"). Declarations are
        // operator-declared, not verified; unknown providers
        // are ineligible under any requirement. A per-request
        // `x-vibe-data-policy` header can only tighten this.
        "data_policy": {
            "requirement": data_policy_judged
                .then(|| data_policy_requirement.to_json()),
            "providers_declared": data_policy_declared,
            "providers_unknown": data_policy_unknown,
            "providers_eligible": data_policy_judged.then_some(data_policy_eligible),
            "providers_ineligible": data_policy_judged.then_some(data_policy_ineligible),
        },
        // Price ceiling (`strategy.max_price_*_per_mtok`):
        // the operator floor in dollars per 1M tokens (null
        // when no floor is set, null per unrestricted side).
        // A per-request ceiling (`provider.max_price` body
        // field or `x-vibe-max-price` header) can only
        // tighten this; over-ceiling and unknown-price
        // candidates are ineligible under it, known-free and
        // subscription candidates always pass.
        "price_ceiling": (!state.router().policy().price_ceiling.is_empty())
            .then(|| state.router().policy().price_ceiling.to_json()),
        // Guardrails (`[guardrails]`): config state plus
        // cumulative counters since process start. Counts
        // and kinds only — a matched value is never reported.
        "guardrails": {
            "enabled": state.guardrails_snapshot().enabled,
            "scan_pii": state.guardrails_snapshot().scan_pii,
            "pii_action": state.guardrails_snapshot().pii_action.as_str(),
            "scan_injection": state.guardrails_snapshot().scan_injection,
            "injection_action": state.guardrails_snapshot().injection_action.as_str(),
            "allow_header_override": state.guardrails_snapshot().allow_header_override,
            "counters": {
                "requests_scanned": state.guardrails_counters().requests_scanned,
                "requests_with_matches": state.guardrails_counters().requests_with_matches,
                "blocked_requests": state.guardrails_counters().blocked_requests,
                "redacted_total": state.guardrails_counters().redacted_total,
                "email": state.guardrails_counters().email,
                "phone": state.guardrails_counters().phone,
                "credit_card": state.guardrails_counters().credit_card,
                "api_key": state.guardrails_counters().api_key,
                "iban": state.guardrails_counters().iban,
                "injection": state.guardrails_counters().injection,
            },
        },
        // Response healing (`[response_healing]`): config
        // state plus cumulative counters since process start
        // (per eligible string; attempted == healed +
        // unrepairable). Counts only — healed content is
        // never reported. A per-request header / body plugin
        // can still override the config either way.
        "response_healing": {
            "enabled": state.response_healing_enabled(),
            "attempted": state.response_healing_counters().attempted,
            "healed": state.response_healing_counters().healed,
            "unrepairable": state.response_healing_counters().unrepairable,
        },
        // W3C trace-context propagation (`[trace_context]`,
        // wave 71 batch B): config state plus cumulative
        // presented-header verdicts since process start.
        // Counts only — a trace id is never a label here or
        // in Prometheus.
        "trace_context": {
            "enabled": state.trace_context_enabled(),
            "valid": state.trace_context_counters().valid,
            "invalid": state.trace_context_counters().invalid,
        },
    });
    status["alerts"] = alerts_status;
    // Client deadline (`strategy.allow_client_deadline`,
    // wave 72 batch B): the switch state plus cumulative
    // accepted/clamped/exhausted counters since process
    // start. Counts only — a deadline value is never a
    // label. Added after the macro
    // like `alerts` (recursion limit).
    let deadline_counters = state.deadline_counters();
    // Client-stated request tags (wave 74 batch B):
    // recording switch plus the cumulative tagged count
    // since process start (authenticated inference
    // outcomes only). Counts only: a tag value is never
    // a label or a status field.
    status["usage_tags"] = json!({
        "enabled": state.record_request_tags(),
        "tagged_total": state.tagged_requests_total(),
    });
    status["deadline"] = json!({
        "allow_client": state.router().policy().allow_client_deadline,
        "client_set_total": deadline_counters.client_set_total,
        "client_clamped_total": deadline_counters.client_clamped_total,
        "client_deadline_exhausted_total": deadline_counters.client_deadline_exhausted_total,
    });
    Json(status).into_response()
}

/// The model connection snippets name: the first operator combo
/// with members, else a generated auto model, else the first
/// concrete provider/model, else `None` (snippets omit the model
/// with a warning). Registry list order is sorted, so the choice
/// is deterministic across calls.
fn connect_model(state: &Arc<AppState>) -> Option<String> {
    let list = state.registry.list();
    let auto: std::collections::HashSet<String> =
        state.registry.auto_combo_names().into_iter().collect();
    let combo = |want_auto: bool| {
        list.iter()
            .find(|m| {
                m.owned_by == "combo"
                    && m.models.as_ref().is_some_and(|members| !members.is_empty())
                    && auto.contains(&m.id) == want_auto
            })
            .map(|m| m.id.clone())
    };
    combo(false).or_else(|| combo(true)).or_else(|| {
        list.iter()
            .find(|m| m.owned_by != "combo" && m.owned_by != "alias")
            .map(|m| m.id.clone())
    })
}

/// `GET /api/connect` — server-rendered tool connection snippets
/// for the dashboard's Connect tab, from the same pure renderer
/// the CLI's `env` commands use. Admin-guarded like every `/api/*`
/// route. Snippets reference the inference key by env-var name or
/// placeholder; no literal key — and never the admin key — is in
/// the payload.
pub async fn api_connect(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let root = state
        .endpoint_url
        .strip_suffix("/v1")
        .unwrap_or(&state.endpoint_url)
        .to_string();
    let key = state.connect_key_ref();
    let model = connect_model(&state);
    let mut tools = serde_json::Map::new();
    for tool in vibe_router_config::connect::ConnectTool::ALL {
        match vibe_router_config::connect::render_connect_snippet(
            tool,
            &root,
            &key,
            model.as_deref(),
        ) {
            Ok((snippet, warnings)) => {
                tools.insert(
                    tool.id().to_string(),
                    json!({
                        "title": tool.title(),
                        "snippet": snippet,
                        "warnings": warnings,
                    }),
                );
            }
            Err(e) => {
                return admin_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &e.0,
                    "server_error",
                    "internal_error",
                );
            }
        }
    }
    Json(json!({
        "endpoint": root,
        "model": model,
        "tools": tools,
    }))
    .into_response()
}

/// `GET /api/cache/stats` — cache metrics for dashboards and agents.
pub async fn api_cache_stats(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    Json(state.cache.stats()).into_response()
}

/// `POST /api/cache/purge` — drop every cached prompt/response.
pub async fn api_cache_purge(State(state): State<Arc<AppState>>) -> Response {
    state.cache.purge();
    tracing::info!("prompt cache purged via API");
    Json(json!({"status": "purged"})).into_response()
}

/// `POST /api/alerts/test` — queue a `test.ping` webhook
/// alert (wave 54 batch B). Admin surface, so it sits behind
/// the same auth/CSRF middleware as every `/api/*` route.
/// Delivery is asynchronous through the bounded alert queue;
/// the answer is the queued event id, and delivery outcome
/// shows in `GET /api/status` `alerts` counters. With no
/// `alerts.webhook_url` configured this is a loud 409, not a
/// silent no-op success. Queued pings are rate-limited to
/// one per 5s (429 + `Retry-After`) so test traffic cannot
/// starve real alerts in the bounded queue.
pub async fn api_alerts_test(State(state): State<Arc<AppState>>) -> Response {
    if !state.alerts.config_snapshot().enabled() {
        return admin_error(
            StatusCode::CONFLICT,
            "webhook alerts are not configured (set alerts.webhook_url)",
            "invalid_request_error",
            "alerts_not_configured",
        );
    }
    match state.alerts.enqueue_test_ping() {
        crate::alerts::TestPingOutcome::Queued(id) => Json(json!({
            "status": "queued",
            "event": "test.ping",
            "id": id,
        }))
        .into_response(),
        // Wave 55 audit A4: test pings are rate-limited (one
        // queued ping per 5s) so they cannot fill the bounded
        // queue and starve real budget alerts.
        crate::alerts::TestPingOutcome::RateLimited { retry_after_secs } => {
            let mut resp = admin_error(
                StatusCode::TOO_MANY_REQUESTS,
                "test ping rate limit: one queued ping per 5 seconds",
                "rate_limit_error",
                "alerts_test_rate_limited",
            );
            if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, value);
            }
            resp
        }
        crate::alerts::TestPingOutcome::Unavailable => admin_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "test ping could not be queued (queue full or webhook secret unresolvable)",
            "server_error",
            "alerts_queue_unavailable",
        ),
    }
}

/// `GET /api/providers` — providers with per-model health.
pub async fn api_providers(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let registry = state.registry.clone();
    let health = state.health.snapshot();
    // Stored runtime providers carry the operator's enabled flag;
    // disabled ones are not in the registry at all (they must not
    // route or be advertised), so the list merges both sources or
    // a disabled provider would be invisible and un-re-enableable.
    let stored = match state.store.list_providers() {
        Ok(stored) => stored,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let stored_enabled: HashMap<&str, Option<bool>> = stored
        .iter()
        .map(|rp| (rp.id.as_str(), rp.enabled))
        .collect();
    let mut out = Vec::new();
    for id in registry.provider_ids() {
        let Some(p) = registry.provider(&id) else {
            continue;
        };
        // A file provider always serves (config has no enabled
        // flag); a runtime registration serves unless explicitly
        // disabled in storage.
        let enabled = registry.is_file_provider(&p.id)
            || stored_enabled
                .get(p.id.as_str())
                .copied()
                .flatten()
                .unwrap_or(true);
        let models: Vec<Value> = p
            .models
            .iter()
            .map(|m| {
                let qualified = format!("{}/{}", p.id, m.id);
                let h = health.iter().find(|x| x.model == qualified);
                // Never "healthy" by mere existence: a model
                // whose freshest verdict is a 503 reads
                // "degraded" even after its cooldown lapses
                // (see ModelHealth::health_word).
                let health_word = match h {
                    Some(x) => x.health_word(),
                    None => "unknown",
                };
                // Reason beside the word: the freshest upstream
                // error status (auth-dead 401, model-gone
                // 404/invalid-model 400, …), null when none.
                json!({
                    "id": m.id,
                    "health": health_word,
                    "last_error_status": h.and_then(|x| x.last_error.as_ref().map(|e| e.status)),
                })
            })
            .collect();
        out.push(json!({
            "id": p.id,
            "display_name": p.display_name,
            "base_url": vibe_router_providers::redact_url_for_log(&p.transport.base_url),
            "from_file": registry.is_file_provider(&p.id),
            "passthrough": p.passthrough,
            "billing": p.billing.map(|b| b.as_str()),
            "data_policy": p.data_policy.as_ref().map(|policy| policy.to_json()),
            "enabled": enabled,
            "key_count": p.key_pool.total_keys(),
            "healthy_keys": p.key_pool.healthy_keys(),
            "models": models,
        }));
    }
    // Disabled runtime providers: stored but deliberately absent
    // from the registry. List them (enabled: false) so the
    // operator can see and re-enable them; models report health
    // "unknown" because nothing is serving them.
    for rp in &stored {
        if rp.enabled != Some(false)
            || registry.is_file_provider(&rp.id)
            || registry.provider(&rp.id).is_some()
        {
            continue;
        }
        let built = vibe_router_providers::build_provider(&crate::state::provider_from_runtime(rp));
        let models: Vec<Value> = rp
            .models
            .iter()
            .map(|m| json!({"id": m.id, "health": "unknown"}))
            .collect();
        out.push(json!({
            "id": rp.id,
            "display_name": built.display_name,
            "base_url": vibe_router_providers::redact_url_for_log(&rp.base_url),
            "from_file": false,
            "passthrough": rp.passthrough,
            "billing": rp.billing,
            "data_policy": rp.data_policy,
            "enabled": false,
            "key_count": built.key_pool.total_keys(),
            "healthy_keys": 0,
            "models": models,
        }));
    }
    Json(Value::Array(out)).into_response()
}

/// Deserialize a double-Option field: absent = `None` (preserve
/// stored), explicit `null` = `Some(None)` (clear), value =
/// `Some(Some(v))` (replace). Without this, a disable-only
/// update (`{"id": ..., "enabled": false}`) was indistinguishable
/// from "clear everything" and wiped models/keys.
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderInput {
    pub id: String,
    #[serde(default, deserialize_with = "double_option")]
    pub display_name: Option<Option<String>>,
    /// Required for a new provider; omitted on update preserves
    /// the stored URL (disable-only updates carry no URL).
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub format: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub auth_scheme: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub auth_secret: Option<Option<String>>,
    /// Multiple API keys for pool rotation. Omitted preserves
    /// the stored pool; an explicit `[]` clears it.
    #[serde(default)]
    pub api_keys: Option<Vec<String>>,
    /// "round-robin" (default) or "least-loaded".
    #[serde(default, deserialize_with = "double_option")]
    pub key_strategy: Option<Option<String>>,
    #[serde(default)]
    pub headers: Option<Vec<(String, String)>>,
    #[serde(default)]
    pub models: Option<Vec<RuntimeModelInput>>,
    #[serde(default)]
    pub passthrough: Option<bool>,
    /// Operator-declared billing shape: only `"subscription"`
    /// (absent preserves, explicit `null` clears). Anything else
    /// is a 400 at config parity — never silently undeclared.
    #[serde(default, deserialize_with = "double_option")]
    pub billing: Option<Option<String>>,
    /// Operator-declared data policy object (absent preserves,
    /// explicit `null` clears to unknown). Validated at config
    /// parity: unknown fields/enum spellings and malformed
    /// declarations are a 400, never silently unknown.
    #[serde(default, deserialize_with = "double_option")]
    pub data_policy: Option<Option<Value>>,
    /// Explicit enable/disable. Absent preserves the stored value on
    /// update (new providers default to enabled).
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeModelInput {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub free: Option<bool>,
    #[serde(default)]
    pub price_micros: Option<vibe_router_storage::PriceMicros>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quality_score: Option<f64>,
    #[serde(default)]
    pub quality_source: Option<String>,
    /// Stated capability names (side-endpoint gating), at
    /// config parity: unknown names are rejected, never
    /// silently dropped.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Normalize an auth scheme before persist: trim, and any
/// case-insensitive `bearer` spelling becomes `Bearer`.
/// Validation trimmed/case-folded but the raw value persisted,
/// so `BEARER` / ` Bearer ` built a custom header of that name
/// and the secret went out raw with no `Authorization`, behind
/// a 201 echoing it as applied. A genuine custom header name is
/// trimmed and otherwise kept as written.
fn normalize_auth_scheme(scheme: &str) -> String {
    let scheme = scheme.trim();
    if scheme.eq_ignore_ascii_case("bearer") {
        "Bearer".to_string()
    } else {
        scheme.to_string()
    }
}

/// Runtime-provider validation at config parity: everything the
/// TOML loader rejects (header name/value syntax, key_strategy
/// and auth scheme typos, duplicate/empty/whitespace model ids,
/// unknown effort levels, tier typos, quality range, zero
/// context/max_output) is rejected here too. The admin API used
/// to accept all of these and fail mysteriously at request time
/// (an invalid header name panics reqwest's builder). Empty/
/// duplicate keys, an empty `auth_secret`, duplicate/reserved/
/// auth-colliding headers, and over-cap model `price_micros`
/// are rejected too: the pool silently drops/dedups the keys
/// (so the echo overstated the pool), a reserved or colliding
/// header duplicates a transport/auth header on the wire, and
/// an over-cap price was advertised raw on `/v1/models` while
/// pricing clamped it, so `/api/rates` disagreed. A *new*
/// provider named `auto` is rejected (reserved for the generated
/// auto models, at config parity); a pre-existing stored `auto`
/// provider stays editable and disable-able — it owns the name
/// and generation yields to it, and trapping the operator out of
/// disabling it would be worse than the collision.
fn validate_runtime_provider(
    rp: &vibe_router_storage::RuntimeProvider,
    is_new: bool,
) -> Result<(), String> {
    if rp.id.is_empty() || rp.id.contains('/') || rp.id.chars().any(char::is_whitespace) {
        return Err("provider id must be non-empty without `/` or whitespace".into());
    }
    // Reserved ids reject only on create: a provider stored
    // before the reservation can still be updated/disabled
    // (config parity — the file loader rejects outright,
    // since a file declaration is re-authored every load).
    if is_new && rp.id == vibe_router_core::AUTO_MODEL {
        return Err(
            "provider id `auto` is reserved for the generated auto model \
             (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/tiered`); rename the provider"
                .into(),
        );
    }
    if is_new && matches!(rp.id.as_str(), "combo" | "alias") {
        return Err(format!(
            "provider id `{}` is reserved for virtual {} entries (`owned_by`); rename the provider",
            rp.id, rp.id
        ));
    }
    let url = rp.base_url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let host_ok = rest.is_some_and(|r| {
        let host = r.split(['/', '?', '#']).next().unwrap_or("");
        !host.is_empty() && !host.chars().any(char::is_whitespace)
    });
    if !host_ok || url.chars().any(char::is_whitespace) {
        return Err("base_url must be a valid http:// or https:// URL with a host".into());
    }
    if let Some(format) = &rp.format {
        if !format.trim().is_empty() && format.parse::<vibe_router_core::WireFormat>().is_err() {
            return Err(format!(
                "unknown format `{format}` (expected `openai`, `anthropic`, `gemini`, or `ollama`)"
            ));
        }
        // Config parity: a Gemini base_url is a prefix, not a
        // complete endpoint (see the TOML loader).
        if format.parse::<vibe_router_core::WireFormat>()
            == Ok(vibe_router_core::WireFormat::Gemini)
        {
            vibe_router_core::validate_gemini_base_url(&rp.base_url)?;
        }
    }
    if let Some(scheme) = &rp.auth_scheme {
        let scheme = scheme.trim();
        if scheme.is_empty() {
            return Err("auth_scheme must not be empty (omit it or use `Bearer`)".into());
        }
        if !scheme.eq_ignore_ascii_case("bearer") && !vibe_router_config::valid_header_name(scheme)
        {
            return Err(format!(
                "auth_scheme `{scheme}` is neither `Bearer` nor a valid header name"
            ));
        }
    }
    if let Some(billing) = &rp.billing {
        if billing != "subscription" {
            return Err(format!(
                "unknown billing `{billing}` (expected `subscription`, or omit/null for undeclared)"
            ));
        }
    }
    if let Some(value) = &rp.data_policy {
        let mut policy: vibe_router_core::DataPolicy = serde_json::from_value(value.clone())
            .map_err(|e| format!("invalid data_policy: {e}"))?;
        policy.normalize();
        policy.validate()?;
    }
    if let Some(strategy) = &rp.key_strategy {
        let known = matches!(
            strategy.trim().to_ascii_lowercase().as_str(),
            "round-robin" | "round_robin" | "least-loaded" | "least_loaded" | "weighted"
        );
        if !known {
            return Err(format!(
                "unknown key_strategy `{strategy}` (expected `round-robin`, `least-loaded`, or `weighted`)"
            ));
        }
    }
    // Credentials: no empty/whitespace entries, no duplicates
    // (trimmed, across `auth_secret` + `api_keys` — the pool
    // dedups, so a duplicate is a stated pool larger than the
    // real one). Explicit `null` clears `auth_secret`; an empty
    // string is a typo, not a clear.
    let mut seen_keys = std::collections::HashSet::new();
    if let Some(secret) = &rp.auth_secret {
        if secret.trim().is_empty() {
            return Err(
                "auth_secret must not be empty (omit it to preserve, or use null to clear)".into(),
            );
        }
        seen_keys.insert(secret.trim().to_string());
    }
    for key in &rp.api_keys {
        if key.trim().is_empty() {
            return Err("api_keys must not contain empty or whitespace-only keys".into());
        }
        if !seen_keys.insert(key.trim().to_string()) {
            return Err("api_keys contains a duplicate key (the pool would dedup it)".into());
        }
    }
    // Headers at config parity: duplicates (case-insensitive)
    // send both values; Content-Type/Content-Length/Host are
    // owned by the transport; and a static copy of the auth
    // header duplicates the credential — but only when a
    // credential will actually be sent: with none, a pinned
    // `Authorization` header IS the credential mechanism.
    let has_credential = !seen_keys.is_empty();
    let auth_header = match rp.auth_scheme.as_deref() {
        Some(scheme) if !scheme.trim().eq_ignore_ascii_case("bearer") => {
            scheme.trim().to_ascii_lowercase()
        }
        _ => "authorization".to_string(),
    };
    let mut seen_headers = std::collections::HashSet::new();
    for (name, value) in &rp.headers {
        if !vibe_router_config::valid_header_name(name) {
            return Err(format!("invalid header name `{name}`"));
        }
        if !vibe_router_config::valid_header_value(value) {
            return Err(format!(
                "header `{name}` has a value that is not a valid HTTP header value"
            ));
        }
        let lower = name.to_ascii_lowercase();
        if !seen_headers.insert(lower.clone()) {
            return Err(format!("header `{name}` declared twice"));
        }
        if matches!(lower.as_str(), "content-type" | "content-length" | "host") {
            return Err(format!(
                "header `{name}` is reserved: the transport sets it itself, \
                 so a static value would duplicate or fight it"
            ));
        }
        if has_credential && lower == auth_header {
            return Err(format!(
                "header `{name}` collides with the auth header: the configured \
                 secret is sent in it, so a static value would duplicate it (drop one)"
            ));
        }
    }
    let mut seen_models = std::collections::HashSet::new();
    for m in &rp.models {
        if m.id.trim().is_empty() || m.id.chars().any(char::is_whitespace) {
            return Err(format!(
                "model id `{}` must be non-empty without whitespace",
                m.id
            ));
        }
        if !seen_models.insert(m.id.clone()) {
            return Err(format!("model `{}` declared twice", m.id));
        }
        if m.context == Some(0) {
            return Err(format!("model `{}` context must be > 0 when set", m.id));
        }
        if m.max_output == Some(0) {
            return Err(format!("model `{}` max_output must be > 0 when set", m.id));
        }
        if let Some(levels) = &m.effort_levels {
            for level in levels {
                if vibe_router_core::effort_rank(level).is_none() {
                    return Err(format!(
                        "model `{}` declares unknown effort level `{level}` (expected one of: {})",
                        m.id,
                        vibe_router_core::EFFORT_LADDER.join(", ")
                    ));
                }
            }
        }
        for cap in &m.capabilities {
            if vibe_router_core::Capability::parse_stated(cap).is_none() {
                return Err(format!(
                    "model `{}` declares unknown capability `{cap}` (expected one of: {})",
                    m.id,
                    vibe_router_core::Capability::ALL
                        .iter()
                        .map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if let Some(tier) = &m.tier {
            if vibe_router_core::QualityTier::parse(tier).is_none() {
                return Err(format!(
                    "model `{}` declares unknown tier `{tier}` (expected `weak`, `standard`, or `strong`)",
                    m.id
                ));
            }
        }
        if let Some(score) = m.quality_score {
            if !score.is_finite() || !(0.0..=1.0).contains(&score) {
                return Err(format!(
                    "model `{}` quality_score {score} is outside 0.0..=1.0",
                    m.id
                ));
            }
        }
        if let Some(price) = m.price_micros {
            for (field, value) in [("prompt", price.prompt), ("completion", price.completion)] {
                if value > vibe_router_storage::MAX_RATE_MICROS {
                    return Err(format!(
                        "model `{}` price_micros.{field} {value} exceeds the maximum \
                         rate of {} micros per million tokens",
                        m.id,
                        vibe_router_storage::MAX_RATE_MICROS
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The effective provider state echoed after a save: what is
/// actually stored/serving, with credentials reduced to counts
/// and the base_url userinfo + query string redacted (a
/// `?api_key=...` base URL must not echo its secret). The old response was
/// `{id, status: "saved"}` even when the update had silently
/// wiped models/keys, so the caller could not tell.
fn provider_echo(rp: &vibe_router_storage::RuntimeProvider, enabled: bool) -> Value {
    json!({
        "id": rp.id,
        "display_name": rp.display_name,
        "base_url": vibe_router_providers::redact_url_for_log(&rp.base_url),
        "format": rp.format,
        "auth_scheme": rp.auth_scheme,
        // Pool-derived, like GET /api/providers: the raw count
        // overstated legacy pools carrying empty/duplicate
        // entries the pool drops/dedups (["", " ", "k", "k"] +
        // auth_secret "k" echoed 5 for a real pool of 1).
        "key_count": vibe_router_providers::build_provider(
            &crate::state::provider_from_runtime(rp),
        )
        .key_pool
        .total_keys(),
        "key_strategy": rp.key_strategy,
        "header_names": rp.headers.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        "models": rp.models.iter().map(|m| json!({
            "id": m.id,
            "name": m.name,
            "context": m.context,
            "max_output": m.max_output,
            "effort_levels": m.effort_levels,
            "supports_tools": m.supports_tools,
            "supports_vision": m.supports_vision,
            "free": m.free,
            "price_micros": m.price_micros,
            "tier": m.tier,
            "quality_score": m.quality_score,
            "quality_source": m.quality_source,
            "capabilities": m.capabilities,
        })).collect::<Vec<_>>(),
        "passthrough": rp.passthrough,
        "billing": rp.billing,
        "data_policy": rp.data_policy,
        "enabled": enabled,
    })
}

/// `POST /api/providers` — add or update a runtime provider.
/// Omitted fields preserve the stored values on update (a
/// disable-only `{"id", "enabled": false}` must not wipe
/// models/keys); explicit values replace, explicit `null`
/// clears the nullable ones.
pub async fn api_provider_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<ProviderInput>,
) -> Response {
    let id = input.id.trim().to_string();
    if id.is_empty() {
        return bad_request("provider id is required");
    }
    if id.contains('/') || id.chars().any(char::is_whitespace) {
        return bad_request("provider id cannot contain `/` or whitespace");
    }

    // A runtime provider must not shadow a trusted config-file provider by id.
    // The registry enforces the same precedence (file wins over a
    // runtime registration of the same id), so this rejects even when
    // a shadowed runtime registration already exists: editing that
    // registration through the API would silently not take effect
    // while the file provider serves. Remove the file provider (or
    // edit the file) to manage this id at runtime.
    if state.registry.is_file_provider(&id) {
        return file_managed_error(format!(
            "provider `{id}` is declared in the config file and cannot be overridden at runtime"
        ));
    }

    // Runtime secrets must be literals: `env:`/`file:` references would let an
    // attacker exfiltrate host secrets to a chosen base_url. Only
    // newly supplied values are checked — a preserved stored pool
    // may legitimately hold references the operator added via CLI.
    if let Some(Some(secret)) = &input.auth_secret {
        if is_forbidden_runtime_secret(secret) {
            return bad_request("runtime providers cannot use `env:` or `file:` secret references");
        }
    }
    if input
        .api_keys
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|k| is_forbidden_runtime_secret(k))
    {
        return bad_request("runtime api_keys cannot use `env:` or `file:` secret references");
    }
    // Header values are resolved at request time too (`env:`/`file:`), so they
    // are the same exfiltration vector as the auth secret: a runtime provider
    // must not smuggle host secrets to a chosen base_url via a custom header.
    if input
        .headers
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|(_, v)| is_forbidden_runtime_secret(v))
    {
        return bad_request(
            "runtime provider headers cannot use `env:` or `file:` secret references",
        );
    }

    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    // Re-check under the mutation lock: the preservation read,
    // persist, and publish below are one atomic unit against
    // other admin mutations.
    if state.registry.is_file_provider(&id) {
        return file_managed_error(format!(
            "provider `{id}` is declared in the config file and cannot be overridden at runtime"
        ));
    }
    let stored = match state.store.list_providers() {
        Ok(stored) => stored,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let existing = stored.iter().find(|p| p.id == id);
    if existing.is_none() && input.base_url.is_none() {
        return bad_request(
            "base_url is required for a new provider (omitting it only preserves an existing provider's URL)",
        );
    }
    // Env/file secret boundary (wave 79 batch C, HIGH): a
    // stored provider seeded locally may carry `env:`/`file:`
    // references the admin API itself may never supply.
    // Repointing where the resolved host secret is delivered
    // (base_url, auth_scheme, or headers) while a reference
    // is preserved would deliver that secret to an
    // admin-chosen destination/header. Refuse unless every
    // reference-bearing field is re-supplied (literals only,
    // checked above) or cleared in the same request. A
    // same-value resave and disable-only updates repoint
    // nothing and stay allowed. Literal stored keys are the
    // owner's documented scope decision (SECURITY.md) and
    // are unchanged here.
    if let Some(existing) = existing {
        let preserved_ref = (input.auth_secret.is_none()
            && existing
                .auth_secret
                .as_deref()
                .is_some_and(is_forbidden_runtime_secret))
            || (input.api_keys.is_none()
                && existing
                    .api_keys
                    .iter()
                    .any(|k| is_forbidden_runtime_secret(k)))
            || (input.headers.is_none()
                && existing
                    .headers
                    .iter()
                    .any(|(_, v)| is_forbidden_runtime_secret(v)));
        let repoints = input
            .base_url
            .as_deref()
            .is_some_and(|url| url.trim() != existing.base_url)
            || input.auth_scheme.as_ref().is_some_and(|supplied| {
                supplied.as_deref().map(normalize_auth_scheme)
                    != existing.auth_scheme.as_deref().map(normalize_auth_scheme)
            })
            || input
                .headers
                .as_ref()
                .is_some_and(|headers| *headers != existing.headers);
        if preserved_ref && repoints {
            return bad_request(
                "provider carries preserved `env:`/`file:` secret references: \
                 changing base_url, auth_scheme, or headers would deliver the \
                 resolved host secret to the new destination; re-supply or clear \
                 auth_secret, api_keys, and headers in the same request, or edit \
                 the provider where the references were seeded",
            );
        }
    }
    // Merge: omitted preserves, explicit replaces/clears.
    let pick = |supplied: Option<Option<String>>, stored: Option<&String>| match supplied {
        Some(v) => v,
        None => stored.cloned(),
    };
    let mut rp = vibe_router_storage::RuntimeProvider {
        id: id.clone(),
        display_name: pick(
            input.display_name.clone(),
            existing.and_then(|p| p.display_name.as_ref()),
        ),
        base_url: match &input.base_url {
            Some(url) => url.trim().to_string(),
            None => existing.map(|p| p.base_url.clone()).unwrap_or_default(),
        },
        format: pick(
            input.format.clone(),
            existing.and_then(|p| p.format.as_ref()),
        ),
        auth_scheme: pick(
            input.auth_scheme.clone(),
            existing.and_then(|p| p.auth_scheme.as_ref()),
        ),
        auth_secret: pick(
            input.auth_secret.clone(),
            existing.and_then(|p| p.auth_secret.as_ref()),
        ),
        api_keys: match &input.api_keys {
            Some(keys) => keys.clone(),
            None => existing.map(|p| p.api_keys.clone()).unwrap_or_default(),
        },
        key_strategy: pick(
            input.key_strategy.clone(),
            existing.and_then(|p| p.key_strategy.as_ref()),
        ),
        headers: match &input.headers {
            Some(headers) => headers.clone(),
            None => existing.map(|p| p.headers.clone()).unwrap_or_default(),
        },
        models: match &input.models {
            Some(models) => models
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
                    price_micros: m.price_micros,
                    tier: m.tier.clone(),
                    quality_score: m.quality_score,
                    quality_source: m.quality_source.clone(),
                    capabilities: m.capabilities.clone(),
                })
                .collect(),
            None => existing.map(|p| p.models.clone()).unwrap_or_default(),
        },
        passthrough: input
            .passthrough
            .unwrap_or_else(|| existing.is_some_and(|p| p.passthrough)),
        billing: pick(
            input.billing.clone(),
            existing.and_then(|p| p.billing.as_ref()),
        ),
        data_policy: match &input.data_policy {
            Some(value) => value.clone(),
            None => existing.and_then(|p| p.data_policy.clone()),
        },
        enabled: input.enabled,
        last_health_check: None,
    };
    // Normalize before persist (and echo): `BEARER` / ` Bearer `
    // must store and serve as Bearer, not as a custom header.
    rp.auth_scheme = rp.auth_scheme.as_deref().map(normalize_auth_scheme);
    // Canonicalize a supplied data-policy declaration (region
    // labels) before persist/echo; an unparsable value is left
    // for validation to reject naming the field.
    if let Some(value) = &rp.data_policy {
        if let Ok(mut policy) =
            serde_json::from_value::<vibe_router_core::DataPolicy>(value.clone())
        {
            policy.normalize();
            if let Ok(normalized) = serde_json::to_value(&policy) {
                rp.data_policy = Some(normalized);
            }
        }
    }
    // Validate the effective merged provider at config parity.
    if let Err(e) = validate_runtime_provider(&rp, existing.is_none()) {
        return bad_request(&e);
    }
    // SSRF guard on the upstream target (only when the URL is
    // newly supplied or the provider is new: a preserved URL was
    // already validated when stored, and re-resolving DNS on a
    // disable-only update could block disabling a provider
    // whose host stopped resolving).
    if input.base_url.is_some() {
        // Same re-validation loop as the proxy create: a config
        // reload can tighten `allow_local_upstreams` while DNS
        // validation awaits, and the verdict under the old,
        // looser setting must not persist a local upstream the
        // new config forbids. Loosening needs no re-check — a
        // pass under the stricter setting stands. At most one
        // extra pass: the re-validation runs with
        // `allow_local == false`. (The reload watcher also
        // serializes its swap against this lock — see
        // `AppState::swap_config_serialized` — so this loop is
        // the belt to that brace, covering any future swap
        // caller that forgets the lock.)
        let mut allow_local = state.allow_local_upstreams();
        loop {
            if let Err(e) = validate_upstream_url(&rp.base_url, allow_local).await {
                return bad_request(&e);
            }
            let now = state.allow_local_upstreams();
            if now == allow_local || now {
                break;
            }
            allow_local = now;
        }
    }
    // Re-check file ownership after the DNS await, immediately
    // before persist: a reload landing during validation may
    // have declared this id in the config file, and persisting
    // a runtime shadow of it would silently not take effect
    // (file wins) while reporting 201.
    if state.registry.is_file_provider(&id) {
        return file_managed_error(format!(
            "provider `{id}` is declared in the config file and cannot be overridden at runtime"
        ));
    }

    // Effective enabled: explicit input wins, an absent field
    // preserves the stored value (the store's upsert does the
    // same), and a brand-new provider defaults to enabled.
    let stored_enabled = existing.and_then(|p| p.enabled);
    let enabled = input.enabled.or(stored_enabled).unwrap_or(true);

    // Persist first; only publish to the live registry once durable, so a
    // storage failure surfaces as a real error instead of a phantom 201.
    if let Err(e) = state.store.upsert_provider(&rp) {
        return persistence_error(&e.to_string());
    }
    // A disabled provider is stored but never registered: it must
    // not route or be advertised until re-enabled. Disabling a
    // live provider deregisters it immediately.
    // Publish bracketed by cache purges (wave 40 audit A2):
    // no request may hit a pre-change answer under the new
    // routing, and no mid-publish put may survive it.
    purge_around_publish(
        || state.cache.purge(),
        || {
            if enabled {
                // Clear any remembered disable first, or the registry
                // guard would hide the registration being restored.
                state.registry.set_provider_disabled(&id, false);
                let p_cfg = crate::state::provider_from_runtime(&rp);
                let config_provider = vibe_router_providers::build_provider(&p_cfg);
                state.registry.set_runtime_provider(config_provider);
            } else {
                // Remember the disable, not just the deregistration: a
                // later catalog sync / discovery pass must not re-register
                // this id anonymously.
                state.registry.set_provider_disabled(&id, true);
                state.registry.remove_runtime_provider(&id);
            }
            // Runtime declarations may state prices; pricing must see them.
            state.refresh_declared_rates();
        },
    );
    tracing::info!(provider = %id, enabled, "runtime provider saved");
    (
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "status": "saved",
            "enabled": enabled,
            "provider": provider_echo(&rp, enabled),
        })),
    )
        .into_response()
}

/// Storage failure on the OpenAI surface (`GET /v1/models`): the
/// admin envelope used to leak here, and OpenAI clients could not
/// parse it. The raw storage error embeds filesystem paths and
/// rusqlite/SQL text, so inference clients (inference-key or
/// open) get a generic message + code; the detail goes to the
/// log. The admin surface keeps the detail (`persistence_error`).
fn openai_persistence_error(msg: &str) -> Response {
    tracing::error!(error = %msg, "persistence failed on the inference surface");
    openai_error_code(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persistence failed",
        "persistence_failed",
    )
}

fn persistence_error(msg: &str) -> Response {
    admin_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("persistence failed: {msg}"),
        "server_error",
        "persistence_failed",
    )
}

/// `DELETE /api/providers/:id` — remove a stored runtime
/// provider. A stored registration shadowed by a file provider
/// of the same id can still be deleted (the file provider keeps
/// serving). A file-only id is 403 (config-managed); a
/// catalog/discovery registration (live in the registry but not
/// stored) is 409 — deleting it would only last until the next
/// sync, and must not clear the operator's disable memory; an
/// unknown id is 404.
pub async fn api_provider_delete(
    State(state): State<Arc<AppState>>,
    EnvelopePath(id): EnvelopePath,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    let stored = match state.store.list_providers() {
        Ok(stored) => stored,
        Err(e) => return persistence_error(&e.to_string()),
    };
    if !stored.iter().any(|p| p.id == id) {
        if state.registry.runtime_provider_ids().contains(&id) {
            return managed_conflict_error(format!(
                "`{id}` is registered by the remote catalog or local discovery, not stored; \
                 it would regenerate on the next sync — disable it via POST /api/providers \
                 with enabled=false, or remove it from the catalog/discovery source"
            ));
        }
        if state.registry.is_file_provider(&id) {
            return file_managed_error(format!(
                "`{id}` is declared in the config file; remove it from {}",
                config_file_display(&state)
            ));
        }
        return not_found_error(format!("no provider `{id}`"));
    }
    // Delete durably first: a storage failure must surface, not be
    // swallowed behind a 204 while the row resurrects on restart.
    match state.store.delete_provider(&id) {
        Ok(true) => {}
        Ok(false) => return not_found_error(format!("no provider `{id}`")),
        Err(e) => return persistence_error(&e.to_string()),
    }
    // Routing changed: a cached answer for a now-removed model must not
    // survive — publish bracketed by purges (wave 40 audit A2).
    purge_around_publish(
        || state.cache.purge(),
        || {
            state.registry.remove_runtime_provider(&id);
            // The stored provider is gone, so its disable is forgotten too:
            // the id is free for catalog/discovery registration again.
            // (Only on this stored-delete path — never for a 409 above.)
            state.registry.set_provider_disabled(&id, false);
            // A removed provider's declared prices stop pricing with it.
            state.refresh_declared_rates();
        },
    );
    StatusCode::NO_CONTENT.into_response()
}

/// One combo in an admin payload. `auto` / `origin` distinguish
/// generated auto-combos (same-model groups and the five `auto`
/// models) from file/runtime combos so the UI does not offer
/// delete on a combo that would regenerate.
fn combo_json(
    registry: &vibe_router_providers::Registry,
    combo: &vibe_router_core::Combo,
    auto_combos: &std::collections::HashSet<String>,
) -> Value {
    let is_runtime = registry.runtime_combo_names().contains(&combo.name);
    let is_file = registry.is_file_combo(&combo.name);
    let auto = auto_combos.contains(&combo.name) && !is_file && !is_runtime;
    // Origin is what actually serves: a runtime combo shadowing
    // a file combo reports origin "runtime" with
    // `shadowed_file: true` (the old payload said from_file=true
    // and origin="runtime" simultaneously, and the dashboard
    // hid its delete button — deleting the runtime shadow is
    // exactly how the file combo is restored).
    let mut value = json!({
        "name": combo.name,
        "description": combo.description,
        "models": combo.models,
        "from_file": is_file && !is_runtime && !auto,
        "auto": auto,
        "origin": if auto {
            "auto"
        } else if is_runtime {
            "runtime"
        } else {
            "file"
        },
        "shadowed_file": is_runtime && is_file,
    });
    // Additive: present only for a round-robin combo, so
    // fallback rows (and generated chains, always fallback)
    // serialize exactly as before.
    if let Some(limit) = combo.strategy.sticky_limit() {
        value["strategy"] = json!(combo.strategy.as_str());
        value["sticky_limit"] = json!(limit);
    }
    value
}

/// `GET /api/combos` — file and runtime combos with provenance.
pub async fn api_combos(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let registry = state.registry.clone();
    let auto_combos: std::collections::HashSet<String> =
        registry.auto_combo_names().into_iter().collect();
    let mut out = Vec::new();
    // Merged view (what resolution sees), tagged with origin.
    for info in registry.list() {
        if info.owned_by != "combo" {
            continue;
        }
        let Some(combo) = registry.combo(&info.id) else {
            continue;
        };
        out.push(combo_json(&registry, &combo, &auto_combos));
    }
    Json(Value::Array(out)).into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComboInput {
    pub name: String,
    /// Preserve-on-omit like `ProviderInput`: absent preserves
    /// the stored description, explicit `null` clears, a value
    /// replaces. Replace-always meant the dashboard's blank
    /// description box erased the stored text on every save.
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    pub models: Vec<String>,
    /// Selection strategy (`"fallback"` / `"round_robin"`),
    /// preserve-on-omit like `description`: the dashboard
    /// combo editor does not send it yet, and its save must
    /// not silently reset a strategy set via the API.
    /// Explicit `null` clears to fallback.
    #[serde(default, deserialize_with = "double_option")]
    pub strategy: Option<Option<String>>,
    /// Round-robin sticky batch, preserve-on-omit like
    /// `strategy`. Explicit `null` clears to the default.
    #[serde(default, deserialize_with = "double_option")]
    pub sticky_limit: Option<Option<u32>>,
}

/// `POST /api/combos` — create or replace a runtime combo. Model ids are
/// validated against the registry so a typo fails here, not at request time.
///
/// Shadow policy (deliberate asymmetry): a runtime combo *may* shadow a
/// file combo of the same name (runtime precedence is the documented
/// override path for routing preference, and deleting the runtime
/// combo restores the file one), while a runtime provider may not
/// shadow a file provider (it would redirect credentials to a new
/// base_url). Deleting a file-only provider/combo is 403 either way.
pub async fn api_combo_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<ComboInput>,
) -> Response {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return bad_request("combo name is required");
    }
    if name.contains('/') {
        return bad_request("combo names cannot contain `/` (reserved for provider/model ids)");
    }
    if name.chars().any(char::is_control) {
        return bad_request("combo name must not contain control characters (ESC, newline, …)");
    }
    if input.models.is_empty() {
        return bad_request("a combo needs at least one model");
    }
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    let registry = state.registry.clone();
    // Members must be concrete provider/model ids: a combo,
    // alias, or self reference used to pass via resolve() and
    // then fail at request time masked as 503.
    if let Err(e) = registry.validate_combo_members(&name, &input.models) {
        return bad_request(&e);
    }
    // Preserve-on-omit: an absent description/strategy/
    // sticky_limit keeps the stored one; explicit null
    // clears; a value replaces. With no stored runtime
    // combo, preserve falls back to the effective combo
    // being shadowed (wave 52 audit): shadowing a file
    // round-robin combo from an editor that omits strategy
    // must not silently reset it to fallback. (Auto/catalog
    // combos carry no strategy to preserve; their
    // description is generated text, never preserved.)
    let stored = match state.store.list_combos() {
        Ok(stored) => stored.into_iter().find(|c| c.name == name),
        Err(e) => return persistence_error(&e.to_string()),
    };
    let effective = if stored.is_none() && registry.is_file_combo(&name) {
        registry.combo(&name)
    } else {
        None
    };
    let description = match &input.description {
        Some(description) => description.clone(),
        None => stored
            .as_ref()
            .and_then(|c| c.description.clone())
            .or_else(|| effective.as_ref().and_then(|c| c.description.clone())),
    };
    let strategy = match &input.strategy {
        Some(strategy) => strategy.clone(),
        None => stored
            .as_ref()
            .and_then(|c| c.strategy.clone())
            .or_else(|| {
                effective.as_ref().and_then(|c| {
                    c.strategy
                        .sticky_limit()
                        .map(|_| c.strategy.as_str().to_string())
                })
            }),
    };
    let mut sticky_limit = match &input.sticky_limit {
        Some(sticky_limit) => *sticky_limit,
        None => stored
            .as_ref()
            .and_then(|c| c.sticky_limit)
            .or_else(|| effective.as_ref().and_then(|c| c.strategy.sticky_limit())),
    };
    // An explicit fallback/null strategy drops a merely
    // preserved sticky batch (wave 52 audit): the client
    // stated the strategy change, not the invalid pair, so
    // it must not 400 on a batch it never sent. An explicit
    // sticky beside explicit fallback still validates loud
    // below.
    let explicit_fallback = matches!(&input.strategy, Some(None))
        || matches!(&input.strategy, Some(Some(v)) if v.trim().eq_ignore_ascii_case("fallback"));
    if explicit_fallback && input.sticky_limit.is_none() {
        sticky_limit = None;
    }
    // Validate the effective pair loudly, exactly as config
    // load does: an unknown strategy, a zero batch, or a
    // batch without round-robin is a 400, never a silent
    // fallback. (Preserved stored values re-validate too, so
    // a hand-edited store cannot publish an invalid pair.)
    let parsed_strategy =
        match vibe_router_core::ComboStrategy::parse(strategy.as_deref(), sticky_limit) {
            Ok(parsed) => parsed,
            Err(detail) => return bad_request(&format!("combo `{name}`: {detail}")),
        };
    // Persist the trimmed name first; only publish once durable.
    if let Err(e) = state
        .store
        .upsert_combo(&vibe_router_storage::RuntimeCombo {
            name: name.clone(),
            description: description.clone(),
            models: input.models.clone(),
            strategy: strategy.clone(),
            sticky_limit,
            // Server-managed: None preserves the stored created_at.
            created_at: None,
            updated_at: None,
        })
    {
        return persistence_error(&e.to_string());
    }
    purge_around_publish(
        || state.cache.purge(),
        || {
            registry.set_runtime_combo(vibe_router_core::Combo {
                name: name.clone(),
                description: description.clone(),
                models: input.models.clone(),
                strategy: parsed_strategy,
            });
        },
    );
    tracing::info!(combo = %name, "runtime combo saved");
    // Echo the effective state, including whether this runtime
    // combo shadows a file combo of the same name. Strategy
    // fields are additive: present only for round-robin.
    let shadowed_file = registry.is_file_combo(&name);
    let mut echo = json!({
        "name": name,
        "description": description,
        "models": input.models,
        "origin": "runtime",
        "shadowed_file": shadowed_file,
    });
    if let Some(limit) = parsed_strategy.sticky_limit() {
        echo["strategy"] = json!(parsed_strategy.as_str());
        echo["sticky_limit"] = json!(limit);
    }
    (StatusCode::CREATED, Json(echo)).into_response()
}

/// `DELETE /api/combos/:name` — remove a stored runtime combo.
/// A runtime shadow of a file combo deletes normally, restoring
/// the file combo. A file-only combo is 403 (config-managed);
/// an auto-generated or catalog (`daily-free`) combo is 409 —
/// it would regenerate on the next rebuild/sync; an unknown
/// name is 404. (All three used to answer 204.)
pub async fn api_combo_delete(
    State(state): State<Arc<AppState>>,
    EnvelopePath(name): EnvelopePath,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    let stored = match state.store.list_combos() {
        Ok(stored) => stored,
        Err(e) => return persistence_error(&e.to_string()),
    };
    if !stored.iter().any(|c| c.name == name) {
        if state.registry.auto_combo_names().contains(&name) {
            return managed_conflict_error(format!(
                "`{name}` is a generated auto-combo; it regenerates from the declared \
                 models — disable server.auto_combos to remove it"
            ));
        }
        if state.registry.runtime_combo_names().contains(&name) {
            return managed_conflict_error(format!(
                "`{name}` is managed by the remote catalog, not stored; \
                 it would regenerate on the next catalog sync"
            ));
        }
        if state.registry.is_file_combo(&name) {
            return file_managed_error(format!(
                "`{name}` is declared in the config file; remove it from {}",
                config_file_display(&state)
            ));
        }
        return not_found_error(format!("no combo `{name}`"));
    }
    // Durable delete first, like providers: on storage failure the
    // combo stays live and the error surfaces.
    match state.store.delete_combo(&name) {
        Ok(true) => {
            // Routing changed: drop cached answers so a deleted combo
            // stops serving — bracketed purges (wave 40 audit A2).
            purge_around_publish(
                || state.cache.purge(),
                || state.registry.remove_runtime_combo(&name),
            );
            // The combo is gone (or back to its file form):
            // drop its rotation cursor so a later combo of
            // the same name starts at its first member
            // instead of inheriting a stale position
            // (wave 52 audit).
            state.rotation.remove(&name);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => not_found_error(format!("no combo `{name}`")),
        Err(e) => persistence_error(&e.to_string()),
    }
}

fn bad_request(msg: &str) -> Response {
    admin_error(
        StatusCode::BAD_REQUEST,
        msg,
        "invalid_request_error",
        "invalid_request",
    )
}

/// The config file to name in operator errors: the path the
/// server actually loaded, or generic wording when none is
/// known (wave 78 batch C — errors hardcoded
/// `vibe-router.toml` even under `-c other.toml`).
fn config_file_display(state: &AppState) -> String {
    state
        .config_path
        .clone()
        .unwrap_or_else(|| "the config file".to_string())
}

/// A file-declared entity the admin API may not override or delete:
/// one status (403) and envelope for shadow-create and file-delete.
fn file_managed_error(message: String) -> Response {
    admin_error(
        StatusCode::FORBIDDEN,
        &message,
        "permission_error",
        "file_managed",
    )
}

/// DELETE of something that does not exist: 404, not a 204 that
/// claims a deletion happened.
fn not_found_error(message: String) -> Response {
    admin_error(
        StatusCode::NOT_FOUND,
        &message,
        "not_found_error",
        "not_found",
    )
}

/// DELETE of something owned by a generator/feed (auto-combo,
/// catalog, discovery): 409 with the reason — it would simply
/// regenerate, and pretending otherwise (204 + removing the
/// live registration + clearing disable memory) was the bug.
fn managed_conflict_error(message: String) -> Response {
    admin_error(
        StatusCode::CONFLICT,
        &message,
        "conflict_error",
        "managed_elsewhere",
    )
}

/// Parse a stored route explanation for `/api/usage/recent`,
/// re-emitting only the known v1 fields: a corrupt, foreign,
/// or wrong-version value reads as `null`, and no field the
/// driver did not write can ride along.
fn route_explanation_value(stored: Option<&str>) -> Value {
    let Some(text) = stored else {
        return Value::Null;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Value::Null;
    };
    if value.get("v").and_then(Value::as_u64) != Some(1) {
        return Value::Null;
    }
    let pick = |obj: &Value, keys: &[&str]| {
        let mut out = serde_json::Map::new();
        for key in keys {
            out.insert(
                (*key).to_string(),
                obj.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        Value::Object(out)
    };
    let attempts: Vec<Value> = value
        .get("attempts")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|a| {
                    pick(
                        a,
                        &[
                            "candidate",
                            "provider",
                            "model",
                            "index",
                            "outcome",
                            "status",
                            "contacted",
                            "verdict",
                            "cooldown_ms",
                            "blocked_for_ms",
                            "sends",
                            // Additive in v1 (wave 50): present
                            // only when a per-member budget
                            // bound the attempt (wave 53 audit:
                            // the pick-list stripped it).
                            "member_budget_exhausted",
                        ],
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = pick(
        &value,
        &[
            "v",
            "combo",
            "chain_len",
            "served",
            "fell_back_past",
            "failovers",
            "truncated",
            // Additive in v1 (wave 51/52): the combo
            // strategy a round-robin serve rotated under,
            // so the usage log can name it. Null on
            // fallback/direct rows.
            "combo_strategy",
            "sticky_limit",
            // Additive in v1 (wave 72): the client-deadline
            // disposition, so the usage log can name the
            // bound a walk ran under. Null on rows where
            // the client set no deadline.
            "deadline_source",
            "deadline_ms",
            "deadline_exhausted",
        ],
    );
    if let Value::Object(map) = &mut out {
        // Affinity disposition (additive in v1): sub-fields
        // picked like the attempts, so nothing else stored
        // under `affinity` can ride along. Absent/null on
        // rows where affinity did not engage.
        let affinity = match value.get("affinity") {
            Some(a) if a.is_object() => pick(a, &["outcome", "source", "promoted_from_index"]),
            _ => Value::Null,
        };
        map.insert("affinity".to_string(), affinity);
        map.insert("attempts".to_string(), Value::Array(attempts));
    }
    out
}

/// `GET /api/usage/recent?limit=N&request_id=vr_…`
///
/// `request_id` (wave 60 batch B) is an exact-match filter
/// on the server-minted correlation id — the header-to-row
/// lookup. `trace_id` (wave 71 batch B) is the same shape
/// on the client's W3C trace id: every recorded row of
/// that trace (the default limit rises to the 500 cap so
/// a whole trace is not silently cut at 50; an explicit
/// `limit` still bounds). A malformed id is a loud 400 (it
/// can never match a row, and answering an empty list
/// would read as "no such request" for what is really a
/// typo); a well-formed id with no row is an empty list.
/// Duplicate parameters are loud too, like the export,
/// and the exact-match filters together are a loud
/// 400: one lookup axis at a time. `tag` (wave 74
/// batch B) filters on client-stated request tags:
/// repeatable, AND semantics (a row must carry every
/// stated tag), exact match, default limit rises to
/// the 500 cap like a trace lookup. A malformed tag is
/// a loud 400; a well-formed tag no row carries is an
/// empty list. Each row states its canonical `tags`
/// array, or null when untagged / pre-v10.
pub async fn api_usage_recent(
    State(state): State<Arc<AppState>>,
    EnvelopeQuery(pairs): EnvelopeQuery<Vec<(String, String)>>,
) -> Response {
    // Pairs, not a map: a duplicate parameter must be a
    // loud 400, never last-one-wins silently. `tag` is
    // the one repeatable parameter (AND semantics).
    let mut params: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut tags: Vec<String> = Vec::new();
    for (key, value) in pairs {
        if key == "tag" {
            tags.push(value);
        } else if params.insert(key.clone(), value).is_some() {
            return bad_request(&format!("duplicate query parameter: `{key}`"));
        }
    }
    // Unknown params are a client error, not silently ignored:
    // `limt=5` used to return the default 50 rows as if asked.
    if let Some(unknown) = params
        .keys()
        .find(|k| !matches!(k.as_str(), "limit" | "request_id" | "trace_id"))
    {
        return bad_request(&format!(
            "unknown query parameter: `{unknown}` (expected `limit`, `request_id`, `trace_id`, `tag`)"
        ));
    }
    for tag in &tags {
        if !vibe_router_storage::is_valid_request_tag(tag) {
            return bad_request(&format!(
                "invalid `tag` query parameter: `{tag}` \
                 (expected 1-64 characters of [A-Za-z0-9._:/=-])"
            ));
        }
    }
    tags.sort();
    tags.dedup();
    let request_id = match params.get("request_id") {
        None => None,
        Some(raw) if vibe_router_storage::is_valid_request_id(raw) => Some(raw.clone()),
        Some(raw) => {
            return bad_request(&format!(
                "invalid `request_id` query parameter: `{raw}` \
                 (expected `vr_` followed by 32 lowercase hex characters)"
            ))
        }
    };
    let trace_id = match params.get("trace_id") {
        None => None,
        Some(raw) if vibe_router_storage::is_valid_trace_id(raw) => Some(raw.clone()),
        Some(raw) => {
            return bad_request(&format!(
                "invalid `trace_id` query parameter: `{raw}` \
                 (expected 32 lowercase hex characters, not all zero)"
            ))
        }
    };
    let lookup_axes = usize::from(request_id.is_some())
        + usize::from(trace_id.is_some())
        + usize::from(!tags.is_empty());
    if lookup_axes > 1 {
        return bad_request(
            "pass only one of `request_id`, `trace_id`, and `tag` \
             (one exact-match lookup at a time)",
        );
    }
    // An unparsable limit is a client error, not a silent
    // default: `limit=abc` used to return 50 rows as if asked.
    let limit = match params.get("limit") {
        // A trace/tag lookup asks for every matching row:
        // default to the endpoint cap, not the recent-list
        // 50, so the answer is not silently truncated.
        None if trace_id.is_some() || !tags.is_empty() => 500,
        None => 50,
        Some(raw) => match raw.parse::<u32>() {
            Ok(n) => n.min(500),
            Err(_) => {
                return bad_request(&format!(
                    "invalid `limit` query parameter: `{raw}` (expected a non-negative integer)"
                ))
            }
        },
    };
    // A flush error means accepted rows were dropped: report
    // it instead of serving a recent list that silently omits
    // them.
    if let Err(e) = state.sqlite.flush().await {
        return persistence_error(&e.to_string());
    }
    let rows = if let Some(id) = &request_id {
        state.store.recent_by_request_id(id, limit)
    } else if let Some(id) = &trace_id {
        state.store.recent_by_trace_id(id, limit)
    } else if !tags.is_empty() {
        state.store.recent_by_tags(&tags, limit)
    } else {
        state.store.recent(limit)
    };
    match rows {
        Ok(rows) => {
            let data: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.id,
                        // Correlation id minted at ingress (the
                        // response headers' value), or null on
                        // pre-v7 rows.
                        "request_id": r.record.request_id,
                        // Client W3C trace id (the
                        // `x-vibe-trace-id` echo's value),
                        // or null when untraced / pre-v9.
                        "trace_id": r.record.trace_id,
                        // Client-stated request tags (the
                        // `x-vibe-router-tags` echo's
                        // canonical set), or null when
                        // untagged / pre-v10. Self-asserted
                        // labels, never identity.
                        "tags": r.record.tags,
                        "ts_ms": r.ts_ms,
                        "requested_model": r.record.requested_model,
                        "served_model": r.record.served_model,
                        "provider": r.record.provider,
                        "combo": r.record.combo,
                        "status": r.record.status,
                        "streamed": r.record.streamed,
                        "prompt_tokens": r.record.prompt_tokens,
                        "completion_tokens": r.record.completion_tokens,
                        // Prompt-cache subsets of `prompt_tokens`, same
                        // field names as `/api/costs` metrics/lines.
                        "cache_read_input_tokens": r.record.cache_read_input_tokens,
                        "cache_creation_input_tokens": r.record.cache_creation_input_tokens,
                        // Stated/known unit quantities (null =
                        // absent/unknown, never zero).
                        "images_returned": r.record.images_returned,
                        "speech_input_chars": r.record.speech_input_chars,
                        "transcription_millis": r.record.transcription_millis,
                        "search_units_micro": r.record.search_units_micro,
                        // The flag travels with the numbers: the UI renders
                        // estimates with a ~, and this field is why it can.
                        "usage_estimated": r.record.usage_estimated,
                        "latency_ms": r.record.latency.as_millis() as u64,
                        // Measured time to first content-bearing
                        // streamed chunk (wave 63 batch B); null
                        // when unknown, never zero.
                        "ttft_ms": r.record.ttft_ms,
                        "failovers": r.record.failovers,
                        "error_code": r.record.error_code,
                        "cached": r.record.cached,
                        // Surface that served the row: `chat`
                        // or the side operation's name.
                        "operation": r.record.operation,
                        // Route explanation object, or null for
                        // direct-model cache hits / disconnects /
                        // pre-v4 rows (a combo cache hit carries
                        // the combo/strategy trail, no attempts).
                        "route": route_explanation_value(
                            r.record.route_explanation.as_deref()
                        ),
                    })
                })
                .collect();
            Json(Value::Array(data)).into_response()
        }
        Err(e) => persistence_error(&e.to_string()),
    }
}

/// Export columns, in order: the existing usage fields
/// (the `/api/usage/recent` row plus cost/role/unpriced,
/// and the route trail's combo strategy stated flat).
/// No prompt/response content exists in a usage row, so
/// none can leak; the full route trail stays on
/// `/api/usage/recent`.
const USAGE_EXPORT_FIELDS: [&str; 31] = [
    "id",
    "ts_ms",
    "requested_model",
    "served_model",
    "provider",
    "combo",
    "status",
    "streamed",
    "prompt_tokens",
    "completion_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "usage_estimated",
    "latency_ms",
    "failovers",
    "cost_micros",
    "unpriced",
    "role",
    "cached",
    "error_code",
    "operation",
    "combo_strategy",
    "sticky_limit",
    "images_returned",
    "speech_input_chars",
    "transcription_millis",
    "search_units_micro",
    // Appended (wave 60 batch B) so existing column
    // positions never move: the correlation id, empty/
    // null on pre-v7 rows.
    "request_id",
    // Appended (wave 63 batch B): measured TTFT, empty/
    // null when unknown or on pre-v8 rows.
    "ttft_ms",
    // Appended (wave 71 batch B): client W3C trace id,
    // empty/null when untraced or on pre-v9 rows.
    "trace_id",
    // Appended (wave 74 batch B): client-stated request
    // tags, comma-joined canonical set, empty/null when
    // untagged or on pre-v10 rows. The CSV formula guard
    // covers a tag set starting with `=`/`-` like any
    // other client-stated cell.
    "tags",
];

/// One export row as a JSON object over
/// [`USAGE_EXPORT_FIELDS`].
fn usage_export_row(row: &vibe_router_storage::StoredUsage) -> Value {
    let r = &row.record;
    let route = route_explanation_value(r.route_explanation.as_deref());
    json!({
        "id": row.id,
        "ts_ms": row.ts_ms,
        "requested_model": r.requested_model,
        "served_model": r.served_model,
        "provider": r.provider,
        "combo": r.combo,
        "status": r.status,
        "streamed": r.streamed,
        "prompt_tokens": r.prompt_tokens,
        "completion_tokens": r.completion_tokens,
        "cache_read_input_tokens": r.cache_read_input_tokens,
        "cache_creation_input_tokens": r.cache_creation_input_tokens,
        "usage_estimated": r.usage_estimated,
        "latency_ms": r.latency.as_millis() as u64,
        "ttft_ms": r.ttft_ms,
        "failovers": r.failovers,
        "cost_micros": r.cost_micros,
        "unpriced": r.unpriced,
        "role": r.role,
        "cached": r.cached,
        "error_code": r.error_code,
        "operation": r.operation,
        "combo_strategy": route.get("combo_strategy").cloned().unwrap_or(Value::Null),
        "sticky_limit": route.get("sticky_limit").cloned().unwrap_or(Value::Null),
        "images_returned": r.images_returned,
        "speech_input_chars": r.speech_input_chars,
        "transcription_millis": r.transcription_millis,
        "search_units_micro": r.search_units_micro,
        "request_id": r.request_id,
        "trace_id": r.trace_id,
        "tags": r.tags.as_ref().map(|tags| tags.join(",")),
    })
}

/// One CSV cell: RFC 4180 quoting, plus a spreadsheet
/// formula guard — a client-stated model/role name whose
/// first non-whitespace/control character is `=`, `+`,
/// `-`, `@`, or `|` is prefixed with `'` so opening the
/// export in a spreadsheet cannot execute it (wave 54
/// audit: leading spaces/control characters must not
/// smuggle a formula past the guard, and `|` opens a
/// DDE-style entry in some spreadsheets).
fn usage_export_csv_cell(value: &Value) -> String {
    let raw = match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(text) => {
            let first = text
                .trim_start_matches(|c: char| c.is_whitespace() || c.is_control())
                .chars()
                .next();
            if matches!(first, Some('=' | '+' | '-' | '@' | '|')) {
                format!("'{text}")
            } else {
                text.clone()
            }
        }
        other => other.to_string(),
    };
    if raw.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw
    }
}

/// `GET /api/usage/export?format=csv|jsonl&from_ms=&to_ms=&limit=`
/// (wave 53 batch B) — usage/audit export behind the
/// `/api/*` admin guard (an admin key when
/// `server.admin_keys` is configured, else the inference
/// key, else open in no-key mode). Chronological rows in
/// the inclusive epoch-ms range (either bound open),
/// bounded by `limit` (default 1,000, max 10,000; one
/// extra row is read so `x-vibe-export-truncated` states
/// honestly whether the cap cut the range, and
/// `x-vibe-export-retention-truncated` states whether
/// retention-folded history sits inside the range, so a
/// folded export never reads as the complete record —
/// wave 54 audit). Unknown params, duplicate params, and
/// malformed values are loud 400s, like
/// `/api/usage/recent`; an over-cap limit (even past
/// u32) clamps to 10,000.
pub async fn api_usage_export(
    State(state): State<Arc<AppState>>,
    EnvelopeQuery(pairs): EnvelopeQuery<Vec<(String, String)>>,
) -> Response {
    // Pairs, not a map: a duplicate parameter must be a
    // loud 400, never last-one-wins silently (wave 54).
    let mut params: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (key, value) in pairs {
        if params.insert(key.clone(), value).is_some() {
            return bad_request(&format!("duplicate query parameter: `{key}`"));
        }
    }
    if let Some(unknown) = params
        .keys()
        .find(|k| !matches!(k.as_str(), "format" | "from_ms" | "to_ms" | "limit"))
    {
        return bad_request(&format!(
            "unknown query parameter: `{unknown}` (expected `format`, `from_ms`, `to_ms`, `limit`)"
        ));
    }
    let format = match params.get("format").map(String::as_str) {
        None | Some("jsonl") => "jsonl",
        Some("csv") => "csv",
        Some(other) => {
            return bad_request(&format!(
                "invalid `format` query parameter: `{other}` (expected `csv` or `jsonl`)"
            ))
        }
    };
    let bound = |name: &str| -> Result<Option<i64>, String> {
        match params.get(name) {
            None => Ok(None),
            Some(raw) => match raw.parse::<i64>() {
                Ok(n) if n >= 0 => Ok(Some(n)),
                _ => Err(format!(
                    "invalid `{name}` query parameter: `{raw}` (expected epoch milliseconds)"
                )),
            },
        }
    };
    let from_ms = match bound("from_ms") {
        Ok(v) => v,
        Err(message) => return bad_request(&message),
    };
    let to_ms = match bound("to_ms") {
        Ok(v) => v,
        Err(message) => return bad_request(&message),
    };
    if let (Some(from), Some(to)) = (from_ms, to_ms) {
        if from > to {
            return bad_request("`from_ms` must not exceed `to_ms`");
        }
    }
    let limit = match params.get("limit") {
        None => 1_000,
        Some(raw) => match raw.parse::<u32>() {
            Ok(0) => {
                return bad_request(
                    "invalid `limit` query parameter: `0` (expected a positive integer)",
                )
            }
            Ok(n) => n.min(10_000),
            // Wave 54 audit: a digit string past u32 is an
            // over-cap limit and clamps like any other,
            // not a 400. Anything else unparsable stays
            // loud.
            Err(_)
                if {
                    let digits = raw.strip_prefix('+').unwrap_or(raw);
                    !digits.is_empty()
                        && digits.bytes().all(|b| b.is_ascii_digit())
                        && digits.bytes().any(|b| b != b'0')
                } =>
            {
                10_000
            }
            Err(_) => {
                return bad_request(&format!(
                    "invalid `limit` query parameter: `{raw}` (expected a positive integer)"
                ))
            }
        },
    };
    if let Err(e) = state.sqlite.flush().await {
        return persistence_error(&e.to_string());
    }
    // One row past the cap states truncation honestly.
    let mut rows = match state.store.export_range(from_ms, to_ms, limit + 1) {
        Ok(rows) => rows,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let truncated = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    // Retention-folded history inside the range is a
    // different incompleteness from the row cap: state
    // it on its own header (wave 54 audit).
    let retention_truncated = match state.store.export_folded_in_range(from_ms, to_ms) {
        Ok(folded) => folded,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let values: Vec<Value> = rows.iter().map(usage_export_row).collect();
    let (content_type, filename, body) = if format == "csv" {
        let mut body = USAGE_EXPORT_FIELDS.join(",");
        body.push('\n');
        for value in &values {
            let cells: Vec<String> = USAGE_EXPORT_FIELDS
                .iter()
                .map(|field| usage_export_csv_cell(value.get(field).unwrap_or(&Value::Null)))
                .collect();
            body.push_str(&cells.join(","));
            body.push('\n');
        }
        ("text/csv; charset=utf-8", "vibe-router-usage.csv", body)
    } else {
        let mut body = String::new();
        for value in &values {
            body.push_str(&value.to_string());
            body.push('\n');
        }
        (
            "application/x-ndjson; charset=utf-8",
            "vibe-router-usage.jsonl",
            body,
        )
    };
    let mut resp = Response::new(Body::from(body));
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(disposition) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
    {
        headers.insert(header::CONTENT_DISPOSITION, disposition);
    }
    if let Ok(count) = HeaderValue::from_str(&values.len().to_string()) {
        headers.insert("x-vibe-export-rows", count);
    }
    headers.insert(
        "x-vibe-export-truncated",
        HeaderValue::from_static(if truncated { "true" } else { "false" }),
    );
    headers.insert(
        "x-vibe-export-retention-truncated",
        HeaderValue::from_static(if retention_truncated { "true" } else { "false" }),
    );
    resp
}

/// `GET /api/usage/totals`
pub async fn api_usage_totals(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    match state.totals_cached().await {
        Ok(t) => Json(json!({
            "requests": t.requests,
            "succeeded": t.succeeded,
            "failed": t.failed,
            "prompt_tokens": t.prompt_tokens,
            "completion_tokens": t.completion_tokens,
            // Prompt-cache subsets of `prompt_tokens`, same field
            // names as `/api/costs` metrics.
            "cache_read_input_tokens": t.cache_read_input_tokens,
            "cache_creation_input_tokens": t.cache_creation_input_tokens,
            "estimated_usage_rows": t.estimated_usage_rows,
        }))
        .into_response(),
        Err(e) => persistence_error(&e),
    }
}

/// Default and hard cap for `GET /api/usage/daily?days=N`
/// (wave 65 batch B): a year of daily bars is the most a
/// trend view can usefully state, and the bound keeps the
/// zero-filled response small whatever the client asks.
const USAGE_DAILY_DEFAULT_DAYS: u32 = 30;
const USAGE_DAILY_MAX_DAYS: u32 = 366;

/// Parse the `/api/usage/daily` query: only `days`, at most
/// once, an integer in `1..=366`. Anything else is a loud
/// 400, like the sibling usage endpoints — a silently
/// clamped or defaulted window would state a trend over a
/// different span than the caller asked for.
fn parse_usage_daily_days(pairs: &[(String, String)]) -> Result<u32, String> {
    let mut days = None;
    for (key, value) in pairs {
        match key.as_str() {
            "days" => {
                if days.is_some() {
                    return Err("duplicate query parameter: `days`".to_string());
                }
                days = Some(value.clone());
            }
            unknown => {
                return Err(format!(
                    "unknown query parameter: `{unknown}` (expected `days`)"
                ));
            }
        }
    }
    match days {
        None => Ok(USAGE_DAILY_DEFAULT_DAYS),
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (1..=i64::from(USAGE_DAILY_MAX_DAYS)).contains(&n) => Ok(n as u32),
            _ => Err(format!(
                "invalid `days` query parameter: `{raw}` \
                 (expected an integer between 1 and {USAGE_DAILY_MAX_DAYS})"
            )),
        },
    }
}

/// `YYYY-MM-DD` for a UTC day start (epoch seconds), via
/// the civil-from-days algorithm — no date crate for one
/// label. Exact for any day the series can contain.
fn utc_date_label(day_start_ts: i64) -> String {
    let z = day_start_ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Zero-fill the sparse per-day aggregates into the full
/// `days`-long UTC series ending today: explicit zero
/// days, no gaps, today flagged `partial` (it is still
/// accumulating). `cost_is_floor` states per day whether
/// `cost_micros` understates the true cost because some
/// rows were unpriced.
fn usage_daily_series(
    days: u32,
    today_start_ts: i64,
    sparse: &[vibe_router_storage::DailyUsage],
) -> Vec<Value> {
    let by_day: std::collections::HashMap<i64, &vibe_router_storage::DailyUsage> =
        sparse.iter().map(|d| (d.day_start_ts, d)).collect();
    (0..i64::from(days))
        .map(|back| {
            let day_start_ts = today_start_ts - (i64::from(days) - 1 - back) * 86_400;
            let d = by_day.get(&day_start_ts).copied();
            let get = |f: fn(&vibe_router_storage::DailyUsage) -> u64| d.map_or(0, f);
            let prompt = get(|d| d.prompt_tokens);
            let completion = get(|d| d.completion_tokens);
            let unpriced = get(|d| d.unpriced_rows);
            json!({
                "date": utc_date_label(day_start_ts),
                "day_start_ts": day_start_ts,
                "partial": day_start_ts == today_start_ts,
                "requests": get(|d| d.requests),
                "succeeded": get(|d| d.succeeded),
                "failed": get(|d| d.failed),
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": prompt.saturating_add(completion),
                "estimated_rows": get(|d| d.estimated_rows),
                "cost_micros": get(|d| d.cost_micros),
                "unpriced_rows": unpriced,
                "cost_is_floor": unpriced > 0,
            })
        })
        .collect()
}

/// `GET /api/usage/daily?days=N` (wave 65 batch B) — the
/// recorded-usage time series: one entry per UTC day for
/// the last `days` days (default 30, max 366; invalid is
/// a loud 400), zero-filled, today partial. Behind the
/// same `/api/*` admin guard as the sibling usage
/// endpoints. Figures are exact across raw rows and the
/// retention rollup (see `DailyUsage`): `succeeded` is
/// 200-299, `failed` is >=400 except 499, token sums are
/// as recorded (estimates included, counted in
/// `estimated_rows`), and `cost_micros` is the priced sum
/// — a floor whenever `unpriced_rows` is nonzero.
pub async fn api_usage_daily(
    State(state): State<Arc<AppState>>,
    EnvelopeQuery(pairs): EnvelopeQuery<Vec<(String, String)>>,
) -> Response {
    let days = match parse_usage_daily_days(&pairs) {
        Ok(days) => days,
        Err(message) => return bad_request(&message),
    };
    // A flush error means accepted rows were dropped:
    // report it instead of serving a series that silently
    // omits them (the `/api/usage/recent` rule).
    if let Err(e) = state.sqlite.flush().await {
        return persistence_error(&e.to_string());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let today_start_ts = now - now.rem_euclid(86_400);
    let from = today_start_ts - (i64::from(days) - 1) * 86_400;
    // The grouped scan holds the connection mutex like the
    // other dashboard scans: blocking pool, not a worker.
    let store = state.store.clone();
    let sparse =
        match tokio::task::spawn_blocking(move || store.daily_usage(from, today_start_ts + 86_400))
            .await
        {
            Ok(Ok(sparse)) => sparse,
            Ok(Err(e)) => return persistence_error(&e.to_string()),
            Err(e) => return persistence_error(&format!("usage daily scan task failed: {e}")),
        };
    Json(json!({
        "days": days,
        "timezone": "UTC",
        "today_partial": true,
        "series": usage_daily_series(days, today_start_ts, &sparse),
    }))
    .into_response()
}

/// `GET /api/costs` — cost breakdown and usage metrics (including p50/p95/p99 latency).
/// The breakdown's `by_tag` (wave 74 batch B) attributes
/// retained raw rows to client-stated request tags: not
/// a partition (a multi-tag row counts its full cost
/// under each tag, so per-tag sums exceed the total),
/// explicit untagged bucket, `cost_is_floor` per line
/// when unpriced rows are present, and
/// `retention_truncated` when folded history exists
/// beyond the raw rows it covers.
pub async fn api_costs(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    // TTL-cached (10s) + single-flight: breakdown+metrics scan
    // all usage rows (~307ms CPU/poll at 100k rows) and the
    // dashboard polls every 5s.
    let (breakdown, metrics) = match state.costs_cached().await {
        Ok(pair) => pair,
        Err(e) => return persistence_error(&e),
    };
    Json(json!({
        "breakdown": breakdown,
        "metrics": metrics,
    }))
    .into_response()
}

fn rate_json(rate: Option<vibe_router_storage::Rates>) -> Value {
    match rate {
        Some(r) => {
            let mut value = json!({
                "prompt_micros": r.prompt_micros,
                "completion_micros": r.completion_micros,
            });
            // Stated cache rates only: unstated means pricing
            // applies the 0.1x / 1.25x prompt-rate multipliers,
            // and the view must not present a derived figure as a
            // stated price.
            if let Some(cache_read) = r.cache_read_micros {
                value["cache_read_micros"] = json!(cache_read);
            }
            if let Some(cache_creation) = r.cache_creation_micros {
                value["cache_creation_micros"] = json!(cache_creation);
            }
            // Stated unit rates only, same rule: unstated is
            // absent, never presented as a zero price.
            if let Some(image) = r.image_micros {
                value["image_micros"] = json!(image);
            }
            if let Some(speech_char) = r.speech_char_micros {
                value["speech_char_micros"] = json!(speech_char);
            }
            if let Some(transcription_second) = r.transcription_second_micros {
                value["transcription_second_micros"] = json!(transcription_second);
            }
            if let Some(search_unit) = r.search_unit_micros {
                value["search_unit_micros"] = json!(search_unit);
            }
            value
        }
        None => Value::Null,
    }
}

/// Concrete registry models (no combos/aliases): the ids usage
/// pricing actually keys on.
fn concrete_models(state: &Arc<AppState>) -> Vec<ModelInfo> {
    state
        .registry
        .list()
        .into_iter()
        .filter(|m| m.owned_by != "combo" && m.owned_by != "alias")
        .collect()
}

/// `GET /api/rates` — how every concrete model is priced, tier by
/// tier. `effective`/`source` mirror usage pricing precedence
/// exactly (persisted operator rate, then declared `price_micros`,
/// then the embedded frontier estimate) using the same
/// `price_keys` matching, so this view cannot drift from what a
/// request is charged — including frontier estimates, which gate
/// the daily budget and used to be invisible. Frontier figures
/// are estimates, not stated prices: they appear here flagged
/// `source: "frontier"` and are never advertised on `/v1/models`.
pub async fn api_rates(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let persisted = match state.backend.get_rates().await {
        Ok(rates) => rates,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let declared = state.sqlite.declared_rates_snapshot();
    let mut out = Vec::new();
    for info in concrete_models(&state) {
        let keys = vibe_router_storage::price_keys_for(&info.owned_by, &info.id);
        let persisted_rate = keys.iter().find_map(|k| persisted.get(k).copied());
        let declared_rate = keys.iter().find_map(|k| declared.get(k).copied());
        let frontier_rate = vibe_router_storage::frontier_rate_for_keys(&keys);
        let (effective, source) = if let Some(r) = persisted_rate {
            (Some(r), "persisted")
        } else if let Some(r) = declared_rate {
            (Some(r), "declared")
        } else if let Some(r) = frontier_rate {
            (Some(r), "frontier")
        } else {
            (None, "unpriced")
        };
        out.push(json!({
            "id": info.id,
            "effective": rate_json(effective),
            "source": source,
            "persisted": rate_json(persisted_rate),
            "declared": rate_json(declared_rate),
            "frontier": rate_json(frontier_rate),
        }));
    }
    Json(json!({ "rates": out })).into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateInput {
    pub model: String,
    pub prompt_micros: u64,
    pub completion_micros: u64,
    /// Optional stated cache rates (micro-dollars per 1M
    /// cache-read / cache-creation prompt tokens). Absent prices
    /// cache tokens at the documented 0.1x / 1.25x prompt-rate
    /// multipliers; an explicit 0 states free cache tokens.
    #[serde(default)]
    pub cache_read_micros: Option<u64>,
    #[serde(default)]
    pub cache_creation_micros: Option<u64>,
    /// Optional stated unit rates for side operations
    /// (wave 58 batch B): micro-dollars per returned image,
    /// per 1M speech input characters, per transcription
    /// second, per rerank search unit. Absent is unstated
    /// (a stated unit quantity then books unpriced, never
    /// $0); an explicit 0 states the unit side free.
    #[serde(default)]
    pub image_micros: Option<u64>,
    #[serde(default)]
    pub speech_char_micros: Option<u64>,
    #[serde(default)]
    pub transcription_second_micros: Option<u64>,
    #[serde(default)]
    pub search_unit_micros: Option<u64>,
}

/// `POST /api/rates` — set a persisted operator rate. The model
/// must be a concrete registry id or a bare/upstream key that
/// pricing would match for one (`price_keys`), so a typo cannot
/// persist a rate that never prices anything. Zero is accepted:
/// it is the explicit statement that a model is free. Either
/// side above `MAX_RATE_MICROS` is a 400: an unbounded rate
/// priced usage at a cost that wrapped negative in storage and
/// silently disabled the daily-budget gate. Optional
/// `cache_read_micros` / `cache_creation_micros` state explicit
/// prompt-cache rates; absent, cache tokens price at 0.1x / 1.25x
/// the prompt rate. Optional unit rates (`image_micros` per
/// returned image, `speech_char_micros` per 1M speech input
/// characters, `transcription_second_micros` per transcription
/// second, `search_unit_micros` per rerank search unit) price
/// the unit component of side operations beside any token
/// component; absent, a stated unit quantity books unpriced.
pub async fn api_rate_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<RateInput>,
) -> Response {
    let model = input.model.trim().to_string();
    if model.is_empty() {
        return bad_request("model is required");
    }
    let _mutation = state.admin_mutations.lock().await;
    let known = concrete_models(&state).iter().any(|info| {
        info.id == model
            || vibe_router_storage::price_keys_for(&info.owned_by, &info.id).contains(&model)
    });
    if !known {
        return bad_request(&format!(
            "model `{model}` does not resolve to a concrete registry model \
             (or a bare id pricing would match for one); combos and aliases \
             price through their members"
        ));
    }
    let rates = vibe_router_storage::Rates {
        prompt_micros: input.prompt_micros,
        completion_micros: input.completion_micros,
        cache_read_micros: input.cache_read_micros,
        cache_creation_micros: input.cache_creation_micros,
        image_micros: input.image_micros,
        speech_char_micros: input.speech_char_micros,
        transcription_second_micros: input.transcription_second_micros,
        search_unit_micros: input.search_unit_micros,
    };
    if let Err(e) = rates.validate() {
        return bad_request(&e);
    }
    if let Err(e) = state.backend.set_rate(&model, rates).await {
        return persistence_error(&e.to_string());
    }
    // The ceiling gate judges the persisted rate from the
    // registry snapshot: refresh it before answering, so
    // the next capped request already sees this rate.
    // Refresh bracketed by cache purges (wave 50 audit M1):
    // a persisted rate is part of the identity a cached
    // answer was produced under (`sort:price` ordering,
    // `max_price` eligibility), so — like every other
    // identity change — no pre-rate answer may replay under
    // the new rate and no mid-refresh put may survive it.
    purge_around_publish(|| state.cache.purge(), || state.refresh_persisted_rates());
    tracing::info!(model = %model, "persisted rate set");
    let mut body = json!({
        "model": model,
        "prompt_micros": rates.prompt_micros,
        "completion_micros": rates.completion_micros,
        "source": "persisted",
    });
    if let Some(cache_read) = rates.cache_read_micros {
        body["cache_read_micros"] = json!(cache_read);
    }
    if let Some(cache_creation) = rates.cache_creation_micros {
        body["cache_creation_micros"] = json!(cache_creation);
    }
    if let Some(image) = rates.image_micros {
        body["image_micros"] = json!(image);
    }
    if let Some(speech_char) = rates.speech_char_micros {
        body["speech_char_micros"] = json!(speech_char);
    }
    if let Some(transcription_second) = rates.transcription_second_micros {
        body["transcription_second_micros"] = json!(transcription_second);
    }
    if let Some(search_unit) = rates.search_unit_micros {
        body["search_unit_micros"] = json!(search_unit);
    }
    (StatusCode::CREATED, Json(body)).into_response()
}

/// `DELETE /api/rates/:model` — remove a persisted rate by its
/// stored key (wildcard path: keys contain `/`). Pricing falls
/// back to declared, then frontier. No registry validation here:
/// a rate for a since-removed model must stay deletable. 404
/// when no persisted rate exists under that key.
pub async fn api_rate_delete(
    State(state): State<Arc<AppState>>,
    EnvelopePath(model): EnvelopePath,
) -> Response {
    let _mutation = state.admin_mutations.lock().await;
    match state.backend.delete_rate(&model).await {
        Ok(true) => {
            // Bracketed purge like rate creation (wave 50
            // audit M1): removing a rate changes the
            // sort:price / max_price identity cached answers
            // were produced under.
            purge_around_publish(|| state.cache.purge(), || state.refresh_persisted_rates());
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => not_found_error(format!("no persisted rate for `{model}`")),
        Err(e) => persistence_error(&e.to_string()),
    }
}

/// Provider part of a `provider/model` health key (the whole
/// string when there is no `/`, matching health's own
/// `provider_of`).
fn provider_of_model(model: &str) -> &str {
    model.split_once('/').map(|(p, _)| p).unwrap_or(model)
}

/// Measured block for one model from its trailing-24h
/// aggregate: `null` when there are no samples (absence is
/// "no evidence", never a fabricated 0% / 0ms).
fn measured_model_json(aggregate: Option<&vibe_router_storage::ModelUsageAggregate>) -> Value {
    match aggregate.filter(|a| a.samples >= 1) {
        Some(a) => json!({
            "samples": a.samples,
            "success_samples": a.success_samples,
            "success_rate": a.success_rate,
            "latency_p50_ms": a.latency_p50_ms,
            "ttft_p50_ms": a.ttft_p50_ms,
            "ttft_samples": a.ttft_samples,
            "throughput_p50_tps_milli": a.throughput_p50_tps_milli,
            "throughput_samples": a.throughput_samples,
        }),
        None => Value::Null,
    }
}

/// One provider's seed for the `/api/health` rollup: identity,
/// declared models (qualified), and key-pool state, gathered
/// from the registry (serving) or storage (disabled).
struct ProviderRollupSeed {
    id: String,
    display_name: String,
    enabled: bool,
    declared_models: Vec<String>,
    keys_healthy: usize,
    keys_total: usize,
    earliest_cooldown_ms: Option<u64>,
}

/// Build one `providers[]` rollup entry for `GET /api/health`.
///
/// Quota is the *lowest* provider-reported remaining among
/// reporting models — never summed across models or keys,
/// because each report describes one model's window on
/// whichever key served it and a sum would promise capacity
/// failover cannot guarantee. Measured pools the aggregates of
/// the provider's served model keys only (declared ∪ tracked):
/// combo/alias-addressed rows also aggregate under the
/// requested name, and pooling those keys too would count one
/// request twice. No provider latency is reported: per-model
/// p50s do not pool into an honest provider p50.
fn provider_rollup_json(
    seed: &ProviderRollupSeed,
    tracked: &[&str],
    health_by_model: &HashMap<&str, &vibe_router_health::ModelHealth>,
    circuits_by_provider: &HashMap<&str, &vibe_router_health::CircuitSnapshot>,
    aggregates: Option<&HashMap<String, vibe_router_storage::ModelUsageAggregate>>,
    now_ms: u64,
) -> Value {
    // Declared ∪ tracked for a serving provider (passthrough
    // models are tracked but undeclared; declared models may
    // be untracked). A disabled provider serves nothing: its
    // stale tracked entries are history, so health/quota read
    // unknown/none and only declared keys pool measured rows.
    // `tracked` is pre-grouped by provider in the handler:
    // scanning every tracked name per provider made the
    // dashboard poll O(providers × tracked), with the tracked
    // set client-mintable within the prune age.
    let mut union: std::collections::BTreeSet<&str> =
        seed.declared_models.iter().map(String::as_str).collect();
    if seed.enabled {
        union.extend(tracked.iter().copied());
    }

    let mut health_counts = json!({
        "healthy": 0, "cooling": 0, "degraded": 0, "unknown": 0,
    });
    for model in &union {
        let word = if seed.enabled {
            health_by_model
                .get(*model)
                .map(|h| h.health_word())
                .unwrap_or("unknown")
        } else {
            "unknown"
        };
        health_counts[word] = json!(health_counts[word].as_u64().unwrap_or(0) + 1);
    }

    // Quota: models reporting a remaining figure, and the
    // lowest such report (ties break by model name via the
    // BTreeSet walk, so the answer is deterministic).
    let mut models_reporting = 0usize;
    let mut lowest: Option<Value> = None;
    let mut lowest_remaining = u64::MAX;
    if seed.enabled {
        for model in &union {
            let Some(observed) = health_by_model
                .get(*model)
                .and_then(|h| h.observed_limit.as_ref())
            else {
                continue;
            };
            let Some(remaining) = observed.remaining_requests else {
                continue;
            };
            models_reporting += 1;
            if remaining < lowest_remaining {
                lowest_remaining = remaining;
                lowest = Some(json!({
                    "model": model,
                    "remaining_requests": remaining,
                    "limit_requests": observed.limit_requests,
                    "reset_in_ms": observed.reset_in_ms(now_ms),
                    "age_ms": observed.age_ms(now_ms),
                    "reset_clamped": observed.reset_clamped,
                }));
            }
        }
    }

    // Measured: pool samples/successes over served keys only.
    // `null` when storage failed (aggregates `None`) or no
    // pooled samples exist — the top-level `measured_available`
    // distinguishes the two.
    let measured = aggregates.and_then(|aggregates| {
        let (mut samples, mut success_samples) = (0u64, 0u64);
        for model in &union {
            if let Some(a) = aggregates.get(*model) {
                samples = samples.saturating_add(a.samples);
                success_samples = success_samples.saturating_add(a.success_samples);
            }
        }
        (samples >= 1).then(|| {
            json!({
                "samples": samples,
                "success_samples": success_samples,
                "success_rate": success_samples as f64 / samples as f64,
            })
        })
    });

    json!({
        "id": seed.id,
        "display_name": seed.display_name,
        "enabled": seed.enabled,
        "circuit": circuits_by_provider.get(seed.id.as_str()).map(|c| json!({
            "state": c.state,
            "consecutive_failures": c.consecutive_failures,
            "tripped_until_ms": c.tripped_until_ms,
            "last_latency_ms": c.last_latency_ms,
        })),
        "keys": {
            "healthy": seed.keys_healthy,
            "total": seed.keys_total,
            "earliest_cooldown_ms": seed.earliest_cooldown_ms,
        },
        "health_counts": health_counts,
        "quota": {
            "models_reporting": models_reporting,
            "models_declared": seed.declared_models.len(),
            "lowest_remaining": lowest,
        },
        "measured": measured,
    })
}

/// `GET /api/health` — provider health, latencies, and circuit breaker states.
///
/// Additive quota/health surface for the dashboard cards:
/// per-model provider/cooling/RPM-remaining/last-success/
/// in-flight/measured fields, a top-level `providers[]` rollup
/// (keys, circuit, health counts, lowest-reported quota,
/// pooled measured success), and `measured_window_secs` /
/// `measured_available`. A storage failure degrades measured
/// to unavailable (`measured_available: false`, measured
/// blocks null) with a 200 — health itself must not go dark
/// because the usage store did.
/// Caps on the `/api/health` arrays. Tracked models/circuits
/// include client-minted passthrough names retained for the
/// prune age, so without a cap the 5s dashboard poll response
/// is client-sized. Cooling/degraded/in-flight models and
/// non-closed circuits are kept first; omitted counts are
/// reported exactly (`models_omitted` / `circuits_omitted`)
/// and totals (`tracked_models`) stay exact.
const MAX_HEALTH_MODELS: usize = 1024;
const MAX_HEALTH_CIRCUITS: usize = 512;

pub async fn api_health(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let circuits = state.health.circuit_snapshots();
    let models = state.health.snapshot();
    let now = Instant::now();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // TTL-cached + single-flight (45s), shared with
    // /v1/models: the 5s dashboard poll costs no scan.
    let (aggregates, measured_available) = match state.model_aggregates_cached().await {
        Ok(aggregates) => (Some(aggregates), true),
        Err(e) => {
            tracing::warn!(
                "health measured aggregates unavailable, reporting measured as unknown: {e}"
            );
            (None, false)
        }
    };
    let health_by_model: HashMap<&str, &vibe_router_health::ModelHealth> =
        models.iter().map(|m| (m.model.as_str(), m)).collect();
    let circuits_by_provider: HashMap<&str, &vibe_router_health::CircuitSnapshot> =
        circuits.iter().map(|c| (c.provider.as_str(), c)).collect();
    // Tracked names grouped by provider once (see
    // provider_rollup_json): the rollup must not rescan the
    // whole tracked set per provider.
    let mut tracked_by_provider: HashMap<&str, Vec<&str>> = HashMap::new();
    for m in &models {
        tracked_by_provider
            .entry(provider_of_model(&m.model))
            .or_default()
            .push(m.model.as_str());
    }
    // Capped model selection: cooling/degraded/in-flight
    // first, then the rest (snapshot order is name-sorted);
    // emission re-sorted by name for a stable dashboard.
    let selected_models: Vec<&vibe_router_health::ModelHealth> = {
        let (active, quiet): (Vec<_>, Vec<_>) = models
            .iter()
            .partition(|m| m.in_flight > 0 || matches!(m.health_word(), "cooling" | "degraded"));
        let mut selected: Vec<_> = active
            .into_iter()
            .chain(quiet)
            .take(MAX_HEALTH_MODELS)
            .collect();
        selected.sort_by(|a, b| a.model.cmp(&b.model));
        selected
    };
    let selected_circuits: Vec<&vibe_router_health::CircuitSnapshot> = {
        let (active, quiet): (Vec<_>, Vec<_>) = circuits.iter().partition(|c| c.state != "closed");
        let mut selected: Vec<_> = active
            .into_iter()
            .chain(quiet)
            .take(MAX_HEALTH_CIRCUITS)
            .collect();
        selected.sort_by(|a, b| a.provider.cmp(&b.provider));
        selected
    };

    let models_json: Vec<Value> = selected_models
        .iter()
        .map(|m| {
            let mut entry = json!({
                "model": m.model,
                "provider": provider_of_model(&m.model),
                "cooling": m.is_cooling(),
                // Milliseconds until the cooldown/pacing window
                // lifts (same remaining-duration semantics as
                // /api/status), null when not cooling.
                "cooling_until_ms": m.cooling_until.map(|t| {
                    t.checked_duration_since(now)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)
                }),
                "health": m.health_word(),
                "backoff_level": m.backoff_level,
                "in_flight": m.in_flight,
                // Age of the last success this process observed;
                // null = never observed succeeding, not "just now".
                "last_success_age_secs": m.last_success_at.map(|t| {
                    now.checked_duration_since(t)
                        .map(|d| d.as_secs())
                        .unwrap_or(0)
                }),
                // Untracked (no configured limit) reports 0, not
                // the unbounded tracker's raw count — consistent
                // with /api/status and GET /v1/models.
                "rpm_used": if m.rpm_limit > 0 { m.rpm_used } else { 0 },
                "rpm_limit": (m.rpm_limit > 0).then_some(m.rpm_limit),
                // Configured-RPM headroom; null when no limit is
                // configured (unknown, not zero remaining).
                "rpm_remaining": (m.rpm_limit > 0)
                    .then(|| m.rpm_limit.saturating_sub(m.rpm_used)),
                "rpm_reset_after_ms": m.rpm_reset_after_ms,
                "last_error": m.last_error.as_ref().map(|e| json!({
                    "status": e.status,
                    "provider_fault": e.provider_fault,
                })),
                "measured": measured_model_json(
                    aggregates.as_deref().and_then(|a| a.get(&m.model)),
                ),
            });
            // Backwards-compatible addition: `observed_limit` appears only
            // once the upstream has actually sent rate-limit headers for
            // this model; consumers written before it see the old shape.
            // Server-computed `reset_in_ms` (null = reset unknown) and
            // `age_ms` ride along so clients never do clock math
            // against `observed_at_ms`.
            if let Some(observed) = &m.observed_limit {
                if let Ok(mut v) = serde_json::to_value(observed) {
                    v["reset_in_ms"] = json!(observed.reset_in_ms(now_ms));
                    v["age_ms"] = json!(observed.age_ms(now_ms));
                    entry["observed_limit"] = v;
                }
            }
            entry
        })
        .collect();

    // Provider rollup seeds: serving providers from the
    // registry, then disabled runtime providers from storage
    // (absent from the registry by design, but the operator
    // must still see them — same merge as /api/providers). A
    // storage failure degrades to serving-only rather than
    // darkening health, matching the measured degradation.
    let stored = match state.store.list_providers() {
        Ok(stored) => stored,
        Err(e) => {
            tracing::warn!(
                "health provider rollup: stored providers unavailable, \
                 disabled providers omitted: {e}"
            );
            Vec::new()
        }
    };
    let stored_enabled: HashMap<&str, Option<bool>> = stored
        .iter()
        .map(|rp| (rp.id.as_str(), rp.enabled))
        .collect();
    let registry = state.registry.clone();
    let mut seeds: Vec<ProviderRollupSeed> = Vec::new();
    for id in registry.provider_ids() {
        let Some(p) = registry.provider(&id) else {
            continue;
        };
        // A file provider always serves; a runtime registration
        // serves unless explicitly disabled in storage.
        let enabled = registry.is_file_provider(&p.id)
            || stored_enabled
                .get(p.id.as_str())
                .copied()
                .flatten()
                .unwrap_or(true);
        seeds.push(ProviderRollupSeed {
            declared_models: p
                .models
                .iter()
                .map(|m| format!("{}/{}", p.id, m.id))
                .collect(),
            keys_healthy: p.key_pool.healthy_keys(),
            keys_total: p.key_pool.total_keys(),
            earliest_cooldown_ms: p.key_pool.earliest_cooldown().map(|d| d.as_millis() as u64),
            id: p.id.clone(),
            display_name: p.display_name.clone(),
            enabled,
        });
    }
    let mut disabled: Vec<&vibe_router_storage::RuntimeProvider> = stored
        .iter()
        .filter(|rp| {
            rp.enabled == Some(false)
                && !registry.is_file_provider(&rp.id)
                && registry.provider(&rp.id).is_none()
        })
        .collect();
    disabled.sort_by(|a, b| a.id.cmp(&b.id));
    for rp in disabled {
        let built = vibe_router_providers::build_provider(&crate::state::provider_from_runtime(rp));
        seeds.push(ProviderRollupSeed {
            declared_models: rp
                .models
                .iter()
                .map(|m| format!("{}/{}", rp.id, m.id))
                .collect(),
            // Not serving: no key is healthy in service, and the
            // discarded live pool's cooldowns are unknown (null),
            // not a fabricated "all clear".
            keys_healthy: 0,
            keys_total: built.key_pool.total_keys(),
            earliest_cooldown_ms: None,
            id: rp.id.clone(),
            display_name: built.display_name,
            enabled: false,
        });
    }
    let providers_json: Vec<Value> = seeds
        .iter()
        .map(|seed| {
            provider_rollup_json(
                seed,
                tracked_by_provider
                    .get(seed.id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                &health_by_model,
                &circuits_by_provider,
                aggregates.as_deref(),
                now_ms,
            )
        })
        .collect();

    // Additive disambiguation: health only tracks models it has
    // seen traffic or limits for, so an empty `models` beside a
    // non-zero registry and a fresh uptime means "no traffic
    // yet", not "nothing is registered" or "health is broken".
    let now_unix = now_ms / 1000;
    Json(json!({
        "circuits": selected_circuits,
        "circuits_omitted": circuits.len() - selected_circuits.len(),
        "tracked_models": models.len(),
        "models_omitted": models.len() - selected_models.len(),
        "registry_models": state.registry.list().len(),
        "started_at_unix": state.started_at_unix,
        "uptime_secs": now_unix.saturating_sub(state.started_at_unix),
        "measured_window_secs": crate::state::MODEL_AGGREGATE_WINDOW.as_secs(),
        "measured_available": measured_available,
        "providers": providers_json,
        "models": models_json,
    }))
    .into_response()
}

/// One registered provider's seed for the free-tiers view:
/// identity plus its declared model specs (catalog overlays
/// already merged by the registry).
struct FreeTierSeed {
    id: String,
    display_name: String,
    /// Redacted endpoint (see `redact_url_for_log`): shown to
    /// the operator and used as the duplicate-registration key,
    /// so a credentialed URL never reaches the wire.
    base_url: String,
    billing: Option<String>,
    models: Vec<vibe_router_core::ModelSpec>,
}

fn stated_limits_json(limits: &vibe_router_core::StatedLimits) -> Value {
    json!({
        "rpm": limits.rpm,
        "rpd": limits.rpd,
        "rpw": limits.rpw,
        "rpmo": limits.rpmo,
        "tpm": limits.tpm,
        "tpd": limits.tpd,
        "tpw": limits.tpw,
        "tpmo": limits.tpmo,
        "concurrency": limits.concurrency,
        "basis": limits.basis,
        "reset_window": limits.reset_window,
        "source": limits.source,
    })
}

fn monthly_estimate_json(estimate: Option<vibe_router_core::MonthlyEstimate>) -> Value {
    match estimate {
        Some(estimate) => json!({
            "value": estimate.value,
            "basis": estimate.basis.as_str(),
        }),
        None => Value::Null,
    }
}

/// Build the `GET /api/free-tiers` payload from registered
/// providers. Honesty rules, in order:
///
/// * Only catalog-stated limits appear. A dimension no source
///   stated is `null` (unknown) — never unlimited, never zero,
///   never derived from another dimension.
/// * Identical stated limit sets across a provider's models
///   collapse into one set, shown once and never multiplied by
///   the model count: the feed states limits per model but
///   does not say whether the quota is shared per account or
///   granted per model, and multiplying would invent capacity.
/// * A provider-level monthly estimate exists only when the
///   provider has exactly one stated limit set; several
///   distinct sets are not summed (their sharing is unknown).
///   Estimates derive only from stated daily (×30) and/or
///   stated monthly limits.
/// * Headline totals sum stated-only estimates, and only from
///   providers whose single limit set covers known-free models
///   exclusively — a stated limit on a known-paid or
///   free-unknown model is not free quota. Providers without
///   a stated estimate are counted beside the total, never
///   folded into it as zero or as a guess.
/// * Duplicate registrations (identical redacted endpoint and
///   identical stated limits) count once in the totals: the
///   same account registered three times is one quota. The
///   same account reached through different endpoints can
///   still double-count, and distinct accounts sharing one
///   endpoint undercount — both stated in `notes`.
fn free_tiers_json(seeds: &[FreeTierSeed]) -> Value {
    // Per-provider aggregation first; totals need every
    // provider's estimate and duplicate verdict.
    struct ProviderView {
        json: Value,
        has_stated_quota: bool,
        requests_estimate: Option<u64>,
        tokens_estimate: Option<u64>,
        counted_requests: bool,
        counted_tokens: bool,
        duplicate_of: Option<String>,
    }
    let mut views: Vec<ProviderView> = Vec::new();
    // (redacted base_url, stated limits) -> first provider id,
    // for duplicate-registration detection.
    let mut seen_sets: Vec<(&str, &vibe_router_core::StatedLimits, &str)> = Vec::new();

    for seed in seeds {
        // Group models by identical stated limit set. Models
        // with no stated quota (no limits, or a note-only set)
        // count as unknown-quota; a note-only set still shows
        // as a set so its basis/source statement is visible.
        let mut sets: Vec<(
            &vibe_router_core::StatedLimits,
            Vec<&vibe_router_core::ModelSpec>,
        )> = Vec::new();
        let mut models_with_stated_quota = 0usize;
        for model in &seed.models {
            if let Some(limits) = &model.stated_limits {
                if limits.has_quota() {
                    models_with_stated_quota += 1;
                }
                match sets.iter_mut().find(|(known, _)| *known == limits) {
                    Some((_, members)) => members.push(model),
                    None => sets.push((limits, vec![model])),
                }
            }
        }
        // Deterministic order: by first member model id.
        for (_, members) in &mut sets {
            members.sort_by(|a, b| a.id.cmp(&b.id));
        }
        sets.sort_by(|a, b| a.1[0].id.cmp(&b.1[0].id));

        let free_count = |models: &[&vibe_router_core::ModelSpec]| {
            let mut free = 0usize;
            let mut paid = 0usize;
            for model in models {
                match model.effective_free() {
                    Some(true) => free += 1,
                    Some(false) => paid += 1,
                    None => {}
                }
            }
            (free, paid, models.len() - free - paid)
        };
        let all_models: Vec<&vibe_router_core::ModelSpec> = seed.models.iter().collect();
        let (free_models, paid_models, unknown_free_models) = free_count(&all_models);

        let sets_json: Vec<Value> = sets
            .iter()
            .map(|(limits, members)| {
                let (free, paid, unknown) = free_count(members);
                json!({
                    "limits": stated_limits_json(limits),
                    "models": members.iter().map(|m| &m.id).collect::<Vec<_>>(),
                    "model_count": members.len(),
                    "free_models": free,
                    "paid_models": paid,
                    "unknown_free_models": unknown,
                    "monthly_requests_estimate":
                        monthly_estimate_json(limits.monthly_requests_estimate()),
                    "monthly_tokens_estimate":
                        monthly_estimate_json(limits.monthly_tokens_estimate()),
                })
            })
            .collect();

        // Provider-level estimate: single stated set only.
        let single = (sets.len() == 1).then(|| sets[0].0);
        let requests = single.and_then(|l| l.monthly_requests_estimate());
        let tokens = single.and_then(|l| l.monthly_tokens_estimate());
        // Counted in totals only when the set is stated for
        // known-free models exclusively.
        let set_all_free = single.is_some_and(|_| {
            let (_, members) = &sets[0];
            free_count(members).0 == members.len()
        });
        // Duplicate registration: identical endpoint + limits
        // as an earlier provider (seeds arrive id-sorted).
        let duplicate_of = single.and_then(|limits| {
            seen_sets
                .iter()
                .find(|(url, known, _)| *url == seed.base_url && *known == limits)
                .map(|(_, _, id)| (*id).to_string())
        });
        if let Some(limits) = single {
            if duplicate_of.is_none() {
                seen_sets.push((&seed.base_url, limits, &seed.id));
            }
        }
        let counted_requests = requests.is_some() && set_all_free && duplicate_of.is_none();
        let counted_tokens = tokens.is_some() && set_all_free && duplicate_of.is_none();

        views.push(ProviderView {
            json: json!({
                "id": seed.id,
                "display_name": seed.display_name,
                "base_url": seed.base_url,
                "billing": seed.billing,
                "models_total": seed.models.len(),
                "models_with_stated_quota": models_with_stated_quota,
                "models_unknown_quota": seed.models.len() - models_with_stated_quota,
                "free_models": free_models,
                "paid_models": paid_models,
                "unknown_free_models": unknown_free_models,
                "limit_sets": sets_json,
                "monthly_requests_estimate": monthly_estimate_json(requests),
                "monthly_tokens_estimate": monthly_estimate_json(tokens),
                "counted_in_totals": {
                    "requests": counted_requests,
                    "tokens": counted_tokens,
                },
                "duplicate_of": duplicate_of,
            }),
            has_stated_quota: models_with_stated_quota > 0,
            requests_estimate: requests.map(|e| e.value),
            tokens_estimate: tokens.map(|e| e.value),
            counted_requests,
            counted_tokens,
            duplicate_of,
        });
    }

    // Totals: sum of stated-only counted estimates. No counted
    // provider (or an overflowing sum) is `null` — unknown,
    // never a fabricated zero.
    let total = |counted: &[Option<u64>]| -> Option<u64> {
        let mut sum: Option<u64> = None;
        for value in counted.iter().flatten() {
            sum = Some(match sum {
                None => *value,
                Some(acc) => acc.checked_add(*value)?,
            });
        }
        sum
    };
    let counted_requests: Vec<Option<u64>> = views
        .iter()
        .map(|v| v.counted_requests.then_some(v.requests_estimate).flatten())
        .collect();
    let counted_tokens: Vec<Option<u64>> = views
        .iter()
        .map(|v| v.counted_tokens.then_some(v.tokens_estimate).flatten())
        .collect();
    let with_requests = views
        .iter()
        .filter(|v| v.requests_estimate.is_some())
        .count();
    let with_tokens = views.iter().filter(|v| v.tokens_estimate.is_some()).count();
    let with_quota = views.iter().filter(|v| v.has_stated_quota).count();

    json!({
        "generated_from": "catalog_stated_limits",
        "monthly_estimate_days": vibe_router_core::MONTHLY_ESTIMATE_DAYS,
        "notes": [
            "Stated limits only: a dimension no catalog source stated is null (unknown), never unlimited or zero.",
            "Identical stated limit sets across a provider's models are shown once and never multiplied by model count: the feed does not say whether quota is shared per account or per model.",
            "Monthly estimates derive only from stated daily (x30) and/or stated monthly limits; minute and weekly limits never scale to a month.",
            "Totals sum stated-only monthly estimates from providers whose single stated limit set covers known-free models only; providers without a stated estimate are counted beside the total, not assumed.",
            "Registrations with identical endpoint and identical stated limits count once in totals; the same upstream account reached through different endpoints can still double-count, and multiple accounts on one endpoint undercount.",
            "Only registered providers appear; catalog providers the router has no route to are not listed.",
        ],
        "totals": {
            "providers_total": views.len(),
            "providers_with_stated_quota": with_quota,
            "providers_unknown_quota": views.len() - with_quota,
            "providers_with_monthly_requests_estimate": with_requests,
            "providers_without_monthly_requests_estimate": views.len() - with_requests,
            "providers_with_monthly_tokens_estimate": with_tokens,
            "providers_without_monthly_tokens_estimate": views.len() - with_tokens,
            "providers_counted_in_requests_total":
                views.iter().filter(|v| v.counted_requests).count(),
            "providers_counted_in_tokens_total":
                views.iter().filter(|v| v.counted_tokens).count(),
            "monthly_requests_estimate_stated_only": total(&counted_requests),
            "monthly_tokens_estimate_stated_only": total(&counted_tokens),
            "duplicate_registrations_excluded": views
                .iter()
                .filter(|v| v.duplicate_of.is_some())
                .map(|v| v.json["id"].clone())
                .collect::<Vec<_>>(),
        },
        "providers": views.into_iter().map(|v| v.json).collect::<Vec<_>>(),
    })
}

/// `GET /api/free-tiers` — documented free quota per registered
/// provider, from catalog-stated limits only (see
/// [`free_tiers_json`] for the honesty rules). Unknown quota is
/// stated as unknown; nothing here is measured, observed, or
/// invented.
pub async fn api_free_tiers(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let registry = state.registry.clone();
    let mut seeds = Vec::new();
    for id in registry.provider_ids() {
        if let Some(p) = registry.provider(&id) {
            seeds.push(FreeTierSeed {
                id: p.id.clone(),
                display_name: p.display_name.clone(),
                base_url: vibe_router_providers::redact_url_for_log(&p.transport.base_url),
                billing: p.billing.map(|b| b.as_str().to_string()),
                models: p.models.clone(),
            });
        }
    }
    Json(free_tiers_json(&seeds)).into_response()
}

#[cfg(test)]
mod free_tiers_tests {
    use super::*;
    use vibe_router_core::{ModelSpec, StatedLimits};

    fn spec(id: &str, free: Option<bool>, limits: Option<StatedLimits>) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            name: None,
            context: None,
            max_output: None,
            capabilities: Vec::new(),
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free,
            price_micros: None,
            quality: None,
            stated_latency: None,
            stated_limits: limits,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn limits(
        rpm: Option<u64>,
        rpd: Option<u64>,
        rpmo: Option<u64>,
        tpd: Option<u64>,
        tpmo: Option<u64>,
    ) -> Option<StatedLimits> {
        StatedLimits::stated(
            rpm,
            rpd,
            None,
            rpmo,
            None,
            tpd,
            None,
            tpmo,
            None,
            Some("requests".into()),
            Some("daily 00:00 UTC".into()),
            Some("docs".into()),
        )
    }

    fn seed(id: &str, base_url: &str, models: Vec<ModelSpec>) -> FreeTierSeed {
        FreeTierSeed {
            id: id.into(),
            display_name: id.into(),
            base_url: base_url.into(),
            billing: None,
            models,
        }
    }

    #[test]
    fn unknown_quota_is_unknown_not_zero() {
        let v = free_tiers_json(&[seed(
            "kilo",
            "https://api.kilo.ai/gateway",
            vec![spec("m1", Some(true), None), spec("m2", None, None)],
        )]);
        let p = &v["providers"][0];
        assert_eq!(p["models_with_stated_quota"], 0);
        assert_eq!(p["models_unknown_quota"], 2);
        assert_eq!(p["limit_sets"].as_array().unwrap().len(), 0);
        assert!(p["monthly_requests_estimate"].is_null());
        assert!(p["monthly_tokens_estimate"].is_null());
        let t = &v["totals"];
        assert_eq!(t["providers_total"], 1);
        assert_eq!(t["providers_with_stated_quota"], 0);
        assert_eq!(t["providers_unknown_quota"], 1);
        // No stated estimate anywhere: totals are null, not 0.
        assert!(t["monthly_requests_estimate_stated_only"].is_null());
        assert!(t["monthly_tokens_estimate_stated_only"].is_null());
    }

    #[test]
    fn identical_sets_collapse_and_never_multiply() {
        // Seven models, one identical stated set (the live
        // OpenRouter shape): one set, estimate 50x30 once —
        // never 7x.
        let models: Vec<ModelSpec> = (0..7)
            .map(|i| {
                spec(
                    &format!("m{i}:free"),
                    Some(true),
                    limits(Some(20), Some(50), None, None, None),
                )
            })
            .collect();
        let v = free_tiers_json(&[seed("openrouter", "https://openrouter.ai/api/v1", models)]);
        let p = &v["providers"][0];
        assert_eq!(p["models_with_stated_quota"], 7);
        assert_eq!(p["limit_sets"].as_array().unwrap().len(), 1);
        assert_eq!(p["limit_sets"][0]["model_count"], 7);
        assert_eq!(p["limit_sets"][0]["limits"]["rpm"], 20);
        assert_eq!(p["limit_sets"][0]["limits"]["rpd"], 50);
        assert!(p["limit_sets"][0]["limits"]["tpd"].is_null());
        assert_eq!(p["monthly_requests_estimate"]["value"], 1_500);
        assert_eq!(p["monthly_requests_estimate"]["basis"], "stated_daily_x30");
        assert!(p["monthly_tokens_estimate"].is_null());
        assert_eq!(p["counted_in_totals"]["requests"], true);
        assert_eq!(v["totals"]["monthly_requests_estimate_stated_only"], 1_500);
        assert_eq!(v["totals"]["providers_counted_in_requests_total"], 1);
    }

    #[test]
    fn distinct_sets_are_not_summed_at_provider_level() {
        let v = free_tiers_json(&[seed(
            "mixed",
            "https://mixed.example/v1",
            vec![
                spec("a", Some(true), limits(None, Some(50), None, None, None)),
                spec("b", Some(true), limits(None, Some(100), None, None, None)),
            ],
        )]);
        let p = &v["providers"][0];
        assert_eq!(p["limit_sets"].as_array().unwrap().len(), 2);
        // Per-set estimates exist; the provider estimate does
        // not (sharing between sets is unknown).
        assert_eq!(
            p["limit_sets"][0]["monthly_requests_estimate"]["value"],
            1_500
        );
        assert!(p["monthly_requests_estimate"].is_null());
        assert!(v["totals"]["monthly_requests_estimate_stated_only"].is_null());
        assert_eq!(
            v["totals"]["providers_without_monthly_requests_estimate"],
            1
        );
        assert_eq!(v["totals"]["providers_with_stated_quota"], 1);
    }

    #[test]
    fn paid_or_unknown_free_models_keep_estimates_out_of_totals() {
        let v = free_tiers_json(&[
            seed(
                "paid",
                "https://paid.example/v1",
                vec![spec(
                    "m",
                    Some(false),
                    limits(None, None, None, Some(1_000_000), None),
                )],
            ),
            seed(
                "unknownfree",
                "https://unknown.example/v1",
                vec![spec("m", None, limits(None, Some(10), None, None, None))],
            ),
        ]);
        // Estimates are shown per provider…
        assert_eq!(
            v["providers"][0]["monthly_tokens_estimate"]["value"],
            30_000_000
        );
        assert_eq!(v["providers"][1]["monthly_requests_estimate"]["value"], 300);
        // …but neither is free quota, so neither counts.
        assert_eq!(v["providers"][0]["counted_in_totals"]["tokens"], false);
        assert_eq!(v["providers"][1]["counted_in_totals"]["requests"], false);
        assert!(v["totals"]["monthly_tokens_estimate_stated_only"].is_null());
        assert!(v["totals"]["monthly_requests_estimate_stated_only"].is_null());
        assert_eq!(v["totals"]["providers_with_stated_quota"], 2);
    }

    #[test]
    fn duplicate_registrations_count_once() {
        // Same endpoint + identical stated limits registered
        // three times (the live pollinations shape).
        let make = |id: &str| {
            seed(
                id,
                "https://text.pollinations.ai/openai",
                vec![spec(
                    "openai-fast",
                    Some(true),
                    limits(None, Some(100), None, None, None),
                )],
            )
        };
        let v = free_tiers_json(&[
            make("pollinations"),
            make("pollinations-live"),
            make("radar-pollinations-text"),
            seed(
                "other",
                "https://other.example/v1",
                vec![spec(
                    "m",
                    Some(true),
                    limits(None, None, Some(900), None, None),
                )],
            ),
        ]);
        assert!(v["providers"][0]["duplicate_of"].is_null());
        assert_eq!(v["providers"][1]["duplicate_of"], "pollinations");
        assert_eq!(v["providers"][2]["duplicate_of"], "pollinations");
        assert_eq!(
            v["totals"]["duplicate_registrations_excluded"],
            json!(["pollinations-live", "radar-pollinations-text"])
        );
        // 100x30 once + stated-monthly 900, never 3x3000+900.
        assert_eq!(v["totals"]["monthly_requests_estimate_stated_only"], 3_900);
        assert_eq!(v["totals"]["providers_counted_in_requests_total"], 2);
    }

    #[test]
    fn note_only_limits_state_no_quota() {
        let note = StatedLimits::stated(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("credits".into()),
            None,
            Some("docs".into()),
        );
        let v = free_tiers_json(&[seed(
            "credits",
            "https://credits.example/v1",
            vec![spec("m", Some(true), note)],
        )]);
        let p = &v["providers"][0];
        assert_eq!(p["models_with_stated_quota"], 0);
        assert_eq!(p["models_unknown_quota"], 1);
        assert_eq!(p["limit_sets"].as_array().unwrap().len(), 1);
        assert_eq!(p["limit_sets"][0]["limits"]["basis"], "credits");
        assert!(p["monthly_requests_estimate"].is_null());
        assert_eq!(v["totals"]["providers_unknown_quota"], 1);
    }
}

/// `GET /api/aliases` — list all model aliases.
pub async fn api_aliases_list(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let aliases = state.registry.aliases();
    Json(json!({ "aliases": aliases })).into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AliasInput {
    pub alias: String,
    pub target: String,
}

/// `POST /api/aliases` — register or update a virtual model alias.
pub async fn api_alias_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<AliasInput>,
) -> Response {
    let alias = input.alias.trim().to_string();
    let target = input.target.trim().to_string();
    if alias.is_empty() || target.is_empty() {
        return bad_request("alias and target cannot be empty");
    }
    if alias.contains('/') {
        return bad_request("alias names cannot contain `/`");
    }
    // Same control-character rejection as the CLI/MCP surface:
    // a stored ESC/newline injects terminal escapes into every
    // later list/TUI render. The value is not echoed back.
    if alias.chars().any(char::is_control) || target.chars().any(char::is_control) {
        return bad_request(
            "alias and target must not contain control characters (ESC, newline, …)",
        );
    }
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    // No shadowing a combo name, no cycles (constructible by
    // update before this check existed, or by two racing
    // creates without the mutation lock).
    if let Err(e) = state.registry.validate_alias(&alias, &target) {
        return bad_request(&e);
    }
    // The target must resolve to a real model, combo, or alias chain.
    if state.registry.resolve(&target).is_err() {
        return bad_request(&format!(
            "alias target `{target}` does not resolve to a known model or combo"
        ));
    }
    if let Err(e) = state.backend.save_alias(&alias, &target).await {
        return persistence_error(&e.to_string());
    }
    purge_around_publish(
        || state.cache.purge(),
        || state.registry.set_alias(alias.clone(), target.clone()),
    );
    tracing::info!(alias = %alias, target = %target, "alias registered");
    (
        StatusCode::CREATED,
        Json(json!({"alias": alias, "target": target})),
    )
        .into_response()
}

/// `DELETE /api/aliases/:alias` — remove a virtual model alias.
pub async fn api_alias_delete(
    State(state): State<Arc<AppState>>,
    EnvelopePath(alias): EnvelopePath,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    match state.backend.delete_alias(&alias).await {
        Ok(true) => {
            purge_around_publish(
                || state.cache.purge(),
                || {
                    state.registry.remove_alias(&alias);
                },
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => {
            if state.registry.aliases().contains_key(&alias) {
                managed_conflict_error(format!(
                    "alias `{alias}` is registered by the remote catalog, not stored; \
                     it would regenerate on the next catalog sync"
                ))
            } else {
                not_found_error(format!("no alias `{alias}`"))
            }
        }
        Err(e) => persistence_error(&e.to_string()),
    }
}

/// `GET /api/proxies` — list all registered tagged proxies.
pub async fn api_proxies_list(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    // Proxy URLs routinely embed credentials (auto-discovered env proxies
    // included), in userinfo or the query string; the admin API
    // must never echo either back.
    let list: Vec<_> = state
        .registry
        .proxies()
        .list()
        .into_iter()
        .map(|mut p| {
            p.url = vibe_router_providers::redact_url_for_log(&p.url);
            p
        })
        .collect();
    Json(json!({ "proxies": list })).into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyInput {
    pub id: String,
    pub url: String,
    pub tag: String,
    /// Omitted preserves the stored flag on update (new proxies
    /// default to enabled) instead of silently re-enabling.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Omitted preserves the stored weight (new proxies: 1).
    /// An explicit 0 is rejected, not clamped to 1.
    #[serde(default)]
    pub weight: Option<u32>,
}

/// `POST /api/proxies` — register a tagged proxy.
pub async fn api_proxy_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<ProxyInput>,
) -> Response {
    let tag: vibe_router_providers::ProxyTag = match input.tag.parse() {
        Ok(t) => t,
        Err(e) => return bad_request(&e),
    };
    let id = input.id.trim().to_string();
    let url = input.url.trim().to_string();
    if id.is_empty() {
        return bad_request("proxy id is required");
    }
    // Same control-character rejection as the CLI/MCP surface.
    if id.chars().any(char::is_control) || url.chars().any(char::is_control) {
        return bad_request(
            "proxy id and url must not contain control characters (ESC, newline, …)",
        );
    }
    if input.weight == Some(0) {
        return bad_request("proxy weight must be >= 1");
    }
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations). The SSRF validation runs
    // only once the lock is held and reads `allow_local_upstreams`
    // fresh: validating before queueing on the lock let a reload
    // flip the flag true→false while this create waited, then
    // persist a local proxy the new config forbids (the
    // transport's use-time literal re-check would refuse it,
    // but persisting a dead-on-arrival entry is still wrong).
    let _mutation = state.admin_mutations.lock().await;
    let mut allow_local = state.allow_local_upstreams();
    loop {
        if let Err(e) = validate_upstream_url(&url, allow_local).await {
            return bad_request(&e);
        }
        // A reload can still tighten the flag while validation
        // awaits DNS: re-validate under the stricter setting
        // before persisting. Loosening needs no re-check — a pass
        // under the stricter setting stands. At most one extra
        // pass: the re-validation runs with `allow_local == false`.
        let now = state.allow_local_upstreams();
        if now == allow_local || now {
            break;
        }
        allow_local = now;
    }
    let existing = match state.backend.get_proxies().await {
        Ok(proxies) => proxies.into_iter().find(|p| p.id == id),
        Err(e) => return persistence_error(&e.to_string()),
    };
    let proxy = vibe_router_providers::ProxyEntry {
        id: id.clone(),
        url,
        tag,
        enabled: input
            .enabled
            .unwrap_or_else(|| existing.as_ref().is_none_or(|p| p.enabled)),
        weight: input
            .weight
            .unwrap_or_else(|| existing.as_ref().map_or(1, |p| p.weight)),
        origin: vibe_router_providers::ProxyOrigin::Stored,
    };
    let record = crate::state::proxy_record_from_entry(&proxy);
    // Honest outcome against the previously stored record, so
    // callers (the dashboard) need not claim "added" for an
    // update or a no-op re-save.
    let outcome = match &existing {
        None => "created",
        Some(prev) if *prev == record => "unchanged",
        Some(_) => "updated",
    };
    if let Err(e) = state.backend.save_proxy(&record).await {
        return persistence_error(&e.to_string());
    }
    // Routing changed (egress for future answers): purge
    // bracketed like provider/combo/alias/rate mutations
    // (wave 78 batch C — proxy mutations were the gap).
    purge_around_publish(
        || state.cache.purge(),
        || state.registry.proxies().add(proxy.clone()),
    );
    let mut shown = proxy;
    shown.url = vibe_router_providers::redact_url_for_log(&shown.url);
    (
        StatusCode::CREATED,
        Json(json!({"proxy": shown, "outcome": outcome})),
    )
        .into_response()
}

/// `DELETE /api/proxies/:id` — remove a tagged proxy.
pub async fn api_proxy_delete(
    State(state): State<Arc<AppState>>,
    EnvelopePath(id): EnvelopePath,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    match state.backend.delete_proxy(&id).await {
        Ok(true) => {
            purge_around_publish(
                || state.cache.purge(),
                || {
                    state.registry.proxies().remove(&id);
                },
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => {
            if state.registry.proxies().list().iter().any(|p| p.id == id) {
                managed_conflict_error(format!(
                    "proxy `{id}` was auto-discovered, not stored; \
                     it would reappear while its source is present"
                ))
            } else {
                not_found_error(format!("no proxy `{id}`"))
            }
        }
        Err(e) => persistence_error(&e.to_string()),
    }
}

/// `GET /api/relay/worker.js` — Cloudflare Worker reverse-proxy script.
pub async fn api_relay_worker_script(OriginalUri(uri): OriginalUri) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    let mut resp = Response::new(Body::from(vibe_router_providers::CLOUDFLARE_WORKER_SCRIPT));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/javascript; charset=utf-8"),
    );
    resp
}

// ---------------------------------------------------------------- UI

/// `GET /` — the embedded dashboard.
pub async fn dashboard() -> Response {
    match vibe_router_ui::index() {
        Some(asset) => serve_asset(asset.data, asset.mime),
        None => admin_error(
            StatusCode::NOT_FOUND,
            "dashboard missing",
            "not_found_error",
            "not_found",
        ),
    }
}

/// Which surface an unknown path belongs to, for the JSON 404
/// envelope. The first segment is matched case-insensitively,
/// leading slashes are collapsed, and percent-escapes in the
/// first segment are decoded before matching: `//api/rates`,
/// `/API/rates`, and `/%61pi/rates` are not routes (routing is
/// exact), but they are plainly admin-surface attempts, and
/// answering them with the asset handler's plain-text 404 — or,
/// worse, without the auth verdict a real `/api/*` path gets —
/// leaked the distinction. Normalization here only chooses the
/// envelope, the auth check, and the host-guard surface; it
/// never makes the path routable.
///
/// Decoding is confined to the first raw segment and compared
/// as bytes (no UTF-8 requirement): an encoded slash inside
/// that segment (`/api%2frates`) still classifies as the admin
/// surface it plainly attempts, while escapes deeper in the
/// path cannot reclassify a dashboard asset (`/app%2fapi` is
/// `Other`, its first decoded piece is `app`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Admin,
    OpenAi,
    Other,
}

pub(crate) fn surface_of(path: &str) -> Surface {
    let first = path
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default();
    let decoded = percent_decode_segment(first);
    let first = decoded.split(|b| *b == b'/').next().unwrap_or_default();
    if first.eq_ignore_ascii_case(b"api") {
        Surface::Admin
    } else if first.eq_ignore_ascii_case(b"v1") {
        Surface::OpenAi
    } else {
        Surface::Other
    }
}

/// Percent-decode one path segment to raw bytes. A `%` not
/// followed by two hex digits stays literal (it cannot smuggle
/// a surface name past the comparison either way: `%61pi`
/// decodes, `%6` + `1pi` does not spell `api`).
fn percent_decode_segment(segment: &str) -> Vec<u8> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Whether a path belongs to the Anthropic surface,
/// trailing-slash spellings included (wave 77 batch B:
/// `POST /v1/messages/` answered in the OpenAI envelope).
fn is_anthropic_path(path: &str) -> bool {
    matches!(
        path,
        "/v1/messages"
            | "/v1/messages/"
            | "/v1/messages/count_tokens"
            | "/v1/messages/count_tokens/"
    )
}

/// `GET /*path` — embedded static assets. Unknown `/v1/*` GETs
/// land here (the wildcard wins over the fallback), so they
/// answer with the OpenAI JSON 404 envelope instead of the asset
/// plain-text 404. Unknown `/api/*` GETs are caught earlier by
/// the nested admin fallback (auth first); the admin branch here
/// covers the lookalikes that miss the nested router entirely
/// (`//api/rates`, `/API/rates`), with the same auth verdict
/// first, then the admin JSON 404 — never the asset plain text,
/// and never the endpoint itself. Bare `/v1` and `/api` (no
/// trailing slash) are surface roots, not dashboard assets.
/// Any other unknown path is a JSON 404 in the admin envelope,
/// matching the router-wide fallback: no plain-text 404s.
pub async fn asset(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    EnvelopePath(path): EnvelopePath,
) -> Response {
    match surface_of(&path) {
        Surface::Admin => {
            if let Some(err) = admin_auth_failure(&state, &Method::GET, &headers) {
                return err;
            }
            admin_error(
                StatusCode::NOT_FOUND,
                &format!("no such endpoint: /{path}"),
                "not_found_error",
                "not_found",
            )
        }
        Surface::OpenAi if is_anthropic_path(&format!("/{path}")) => anthropic_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            &format!("no such endpoint: /{path}"),
        ),
        Surface::OpenAi => openai_error_code(
            StatusCode::NOT_FOUND,
            &format!("no such endpoint: /{path}"),
            "not_found",
        ),
        Surface::Other => match vibe_router_ui::get(&path) {
            Some(asset) => serve_asset(asset.data, asset.mime),
            None => admin_error(
                StatusCode::NOT_FOUND,
                &format!("no such endpoint: /{path}"),
                "not_found_error",
                "not_found",
            ),
        },
    }
}

fn serve_asset(data: impl AsRef<[u8]>, mime: &'static str) -> Response {
    let bytes = data.as_ref().to_vec();
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // The dashboard ships inside the binary and changes with it:
    // without a cache directive a browser may heuristically cache
    // app.js/index.html and keep running a stale dashboard
    // against a newer server. no-cache forces revalidation on
    // every load (the assets are tiny and local).
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

// ---------------------------------------------------------------- router

/// 405 for a known `/v1/*` (or dashboard) path hit with the wrong
/// method, in the surface's envelope. Axum adds the `Allow`
/// header itself for method-router fallbacks. `/v1/messages`
/// speaks Anthropic; everything else under `/v1` speaks OpenAI.
async fn method_not_allowed(uri: Uri, method: Method) -> Response {
    let path = uri.path();
    let message = format!("method not allowed: {method} {path}");
    if is_anthropic_path(path) {
        anthropic_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "invalid_request_error",
            &message,
        )
    } else if surface_of(path) == Surface::OpenAi {
        openai_error_code(
            StatusCode::METHOD_NOT_ALLOWED,
            &message,
            "method_not_allowed",
        )
    } else {
        admin_error(
            StatusCode::METHOD_NOT_ALLOWED,
            &message,
            "invalid_request_error",
            "method_not_allowed",
        )
    }
}

/// 405 for a known `/api/*` path hit with the wrong method, in
/// the admin envelope (auth + CSRF middleware already ran, so an
/// unauthenticated wrong-method call still answers 401 first).
async fn admin_method_not_allowed(OriginalUri(uri): OriginalUri, method: Method) -> Response {
    admin_error(
        StatusCode::METHOD_NOT_ALLOWED,
        &format!("method not allowed: {method} {}", uri.path()),
        "invalid_request_error",
        "method_not_allowed",
    )
}

/// Unknown `/api/*` path, any method: the same auth + CSRF
/// verdict as a known admin route first (401/415), then the
/// admin JSON 404. An unauthenticated caller cannot distinguish
/// "no such endpoint" from "endpoint exists" — previously the
/// unknown path answered 404 with no auth at all while known
/// routes answered 401.
async fn admin_not_found(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: axum::http::HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = admin_auth_failure(&state, &method, &headers) {
        return err;
    }
    admin_error(
        StatusCode::NOT_FOUND,
        &format!("no such endpoint: {}", uri.path()),
        "not_found_error",
        "not_found",
    )
}

/// Unknown path, any method, outside the known routes: a JSON
/// 404 in the surface's envelope. This is the non-GET counterpart
/// of the asset handler (the wildcard route is GET-only, so a
/// `POST /v1/nope` used to answer axum's empty 405 instead of a
/// parseable 404) and the router-wide fallback.
async fn unknown_path(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: axum::http::HeaderMap,
    uri: Uri,
) -> Response {
    let path = uri.path();
    // Api-ish lookalikes (`//api/...`, `/API/...`, any method)
    // get the admin auth verdict first, exactly like a real
    // `/api/*` path — normalization chooses the envelope/auth,
    // it never routes the request to the endpoint.
    match surface_of(path) {
        Surface::Admin => {
            if let Some(err) = admin_auth_failure(&state, &method, &headers) {
                return err;
            }
            admin_error(
                StatusCode::NOT_FOUND,
                &format!("no such endpoint: {path}"),
                "not_found_error",
                "not_found",
            )
        }
        Surface::OpenAi if is_anthropic_path(path) => anthropic_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            &format!("no such endpoint: {path}"),
        ),
        Surface::OpenAi => openai_error_code(
            StatusCode::NOT_FOUND,
            &format!("no such endpoint: {path}"),
            "not_found",
        ),
        Surface::Other => {
            // Wave 76 batch B: a wrong method on a known
            // embedded asset (`POST /app.js`) is a 405 with
            // Allow, like every other known path — it used
            // to answer 404 for a path that plainly exists.
            // Unknown paths stay 404.
            if vibe_router_ui::get(path.trim_start_matches('/')).is_some() {
                let mut resp = admin_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &format!("method not allowed: {method} {path}"),
                    "invalid_request_error",
                    "method_not_allowed",
                );
                resp.headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
                resp
            } else {
                admin_error(
                    StatusCode::NOT_FOUND,
                    &format!("no such endpoint: {path}"),
                    "not_found_error",
                    "not_found",
                )
            }
        }
    }
}

// ---------------------------------------------------------------- panic guard

/// Hand-rolled `catch_unwind` for one future: a panic while polling
/// becomes `Err(payload)` instead of unwinding through hyper and
/// dropping the connection with no response at all. (futures-util's
/// `FutureExt::catch_unwind` needs its `std` feature, which this
/// workspace deliberately does not enable; this is the same twenty
/// lines without a dependency change. The `Pin<Box<_>>` is what
/// makes the projection safe without `unsafe`.)
///
/// After a caught panic the inner future is dropped, never polled
/// again, so a half-advanced handler state machine cannot be
/// observed. `AssertUnwindSafe` is justified the same way: shared
/// state sits behind parking_lot locks, which do not poison, and
/// the worst case — a mutation interrupted mid-apply — is exactly
/// what a task abort already produced before this layer existed;
/// the difference is the client now gets an envelope and the
/// connection survives.
struct CatchUnwind<F> {
    fut: Pin<Box<F>>,
}

impl<F> CatchUnwind<F> {
    fn new(fut: F) -> Self {
        Self { fut: Box::pin(fut) }
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match std::panic::catch_unwind(AssertUnwindSafe(|| self.fut.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// The panic's message for the server log only. It never reaches
/// the client: payloads can carry file paths, upstream URLs, or
/// fragments of request data.
fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s
    } else {
        "non-string panic payload"
    }
}

/// The 500 a caught panic answers with, in the envelope of the
/// surface the path belongs to — the same selection the 404/405
/// fallbacks make, so a client never has to parse a second shape
/// precisely when something already went wrong.
fn internal_error_response(path: &str) -> Response {
    let message = "internal error";
    if is_anthropic_path(path) {
        anthropic_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            anthropic_error_type(500),
            message,
        )
    } else if surface_of(path) == Surface::OpenAi {
        openai_error_code(StatusCode::INTERNAL_SERVER_ERROR, message, "internal_error")
    } else {
        admin_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            message,
            "server_error",
            "internal_error",
        )
    }
}

/// Outermost middleware: a panic in any handler, extractor, guard,
/// or fallback becomes a clean 500 envelope instead of a dropped
/// connection (hyper aborting the connection task mid-request).
///
/// Scope limit, deliberate: this wraps the handler future, which
/// resolves when the `Response` is produced. A streaming (SSE)
/// body is polled by hyper afterwards, outside this layer — a
/// panic there cannot be turned into an envelope: headers may
/// already be on the wire (the client keeps the chunks sent so
/// far, then the connection aborts), and even when hyper has not
/// flushed the head yet there is no response left to replace,
/// because the handler already committed to its status. The
/// alternative (buffering streams to make them panic-proof)
/// would destroy streaming.
async fn catch_panics(req: Request, next: middleware::Next) -> Response {
    let path = req.uri().path().to_owned();
    match CatchUnwind::new(next.run(req)).await {
        Ok(resp) => resp,
        Err(payload) => {
            tracing::error!(
                path = %path,
                panic = %panic_message(&*payload),
                "handler panicked; answering 500 internal_error"
            );
            internal_error_response(&path)
        }
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    // Every /api/* route sits behind authentication + CSRF middleware. The
    // dashboard supplies the session key as a Bearer token. The
    // method-not-allowed fallback is registered before the
    // route_layer so wrong-method calls still pass auth/CSRF
    // first; the unknown-path fallback authenticates itself
    // (route_layer does not cover fallbacks).
    let api = Router::new()
        .route("/assignment", get(get_assignment))
        .route("/status", get(api_status))
        .route("/metrics", get(crate::metrics::api_metrics))
        .route("/connect", get(api_connect))
        .route("/providers", get(api_providers).post(api_provider_create))
        .route("/providers/:id", delete(api_provider_delete))
        .route("/combos", get(api_combos).post(api_combo_create))
        .route("/combos/:name", delete(api_combo_delete))
        .route("/aliases", get(api_aliases_list).post(api_alias_create))
        .route("/aliases/:alias", delete(api_alias_delete))
        .route("/proxies", get(api_proxies_list).post(api_proxy_create))
        .route("/proxies/:id", delete(api_proxy_delete))
        .route("/relay/worker.js", get(api_relay_worker_script))
        .route("/costs", get(api_costs))
        .route("/rates", get(api_rates).post(api_rate_create))
        .route("/rates/*model", delete(api_rate_delete))
        .route("/health", get(api_health))
        .route("/free-tiers", get(api_free_tiers))
        .route("/usage/recent", get(api_usage_recent))
        .route("/usage/export", get(api_usage_export))
        .route("/usage/totals", get(api_usage_totals))
        .route("/usage/daily", get(api_usage_daily))
        .route("/cache/stats", get(api_cache_stats))
        .route("/cache/purge", post(api_cache_purge))
        .route("/alerts/test", post(api_alerts_test))
        .method_not_allowed_fallback(admin_method_not_allowed)
        .fallback(admin_not_found)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            guard::admin_auth,
        ));

    let app = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/messages/count_tokens", post(anthropic_count_tokens))
        .route("/v1/responses", post(responses))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/rerank", post(rerank))
        .route("/v1/moderations", post(moderations))
        .route("/v1/audio/speech", post(audio_speech))
        .route("/v1/audio/transcriptions", post(audio_transcriptions))
        .route("/v1/audio/translations", post(audio_translations))
        .route("/v1/images/generations", post(images_generations))
        .route("/v1/images/edits", post(images_edits))
        .route("/v1/models", get(models))
        .route("/v1/models/*id", get(model_retrieve))
        .route("/v1/assignment", get(get_assignment))
        // Unauthenticated orchestrator probes (wave 62 batch
        // B). Wrong methods land in the same JSON 405
        // fallback as every other known path; the loopback
        // Host guard still applies via `is_health_probe_path`.
        .route("/health/live", get(health_live))
        .route("/healthz", get(health_live))
        .route("/health/ready", get(health_ready))
        .route("/readyz", get(health_ready))
        .nest("/api", api)
        .route("/", get(dashboard))
        // Wrong method on any known /v1 or dashboard path: JSON
        // 405 in the surface envelope + axum's Allow header,
        // instead of axum's empty 405. (The nested /api routes
        // keep their own admin 405 fallback; nest endpoints are
        // not method routers, so this does not overwrite them.
        // The wildcard asset route is registered after this on
        // purpose: unknown paths are 404s, not 405s.)
        .method_not_allowed_fallback(method_not_allowed)
        // Explicit non-GET methods beside the asset GET:
        // through a method-router fallback axum advertised
        // `Allow: GET, HEAD` on the unknown-path 404 for a
        // path that does not exist (wave 77 batch B). A
        // known asset hit with a wrong method still earns
        // its 405 + Allow inside `unknown_path`.
        .route(
            "/*path",
            get(asset)
                .post(unknown_path)
                .put(unknown_path)
                .patch(unknown_path)
                .delete(unknown_path),
        )
        .fallback(unknown_path);
    outer_layers(app, &state).with_state(state)
}

/// The whole-router layer stack, outermost last-applied
/// (layers run outside-in). Factored out so tests exercise
/// the production ordering, not a miniature of it.
fn outer_layers(app: Router<Arc<AppState>>, state: &Arc<AppState>) -> Router<Arc<AppState>> {
    app
        // Vision payloads (base64 images) need headroom above axum's 2MB default.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        // DNS-rebinding guard over every surface (dashboard,
        // /api/*, /v1/*), per surface: bites on loopback binds
        // wherever that surface is unauthenticated — admin keys
        // do not exempt open inference (see guard::host_guard).
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard::host_guard,
        ))
        // A panic anywhere inside — guard, extractor, handler,
        // fallback — answers a 500 envelope instead of dropping
        // the connection.
        .layer(middleware::from_fn(catch_panics))
        // Request-id correlation (wave 60 batch B): mint at
        // ingress for every inference path and stamp both id
        // headers on whatever comes back. Outside catch_panics
        // and the host guard so panic 500s and host rejections
        // carry the id too; inside CORS so a preflight (not an
        // inference request) mints nothing.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::request_id::request_id_layer,
        ))
        // Opt-in exact-origin CORS for /v1/*, OUTSIDE both the
        // host guard (an allowlisted preflight, sent without
        // credentials, can answer; actual requests still pass
        // host guard + auth inside) and `catch_panics` (wave 38
        // audit: with catch_panics outermost, a panic 500
        // carried no Access-Control-Allow-Origin/Vary, so a
        // browser client could not even read the error). Empty
        // allowlist = inert.
        .layer(middleware::from_fn_with_state(state.clone(), guard::cors))
}

#[cfg(test)]
mod panic_guard_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The production layering in miniature: panicking handlers on
    /// each surface behind the same outermost `catch_panics`.
    /// The panic payload carries a marker that must appear in the
    /// server log only, never in a client body.
    fn panicking_router() -> Router {
        async fn boom() -> Response {
            panic!("boom-marker-secret-detail")
        }
        async fn ok() -> &'static str {
            "fine"
        }
        async fn stream_then_panic() -> Response {
            // One good chunk, a pause (so hyper flushes the 200
            // head + chunk), then a panic while hyper polls the
            // body — after commit, so no envelope is possible
            // (see `catch_panics`).
            let stream = futures_util::stream::unfold(0u8, |state| async move {
                match state {
                    0 => Some((
                        Ok::<_, std::convert::Infallible>(b"data: first\n\n".to_vec()),
                        1,
                    )),
                    _ => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        panic!("boom-marker-stream")
                    }
                }
            });
            Response::new(Body::from_stream(stream))
        }
        Router::new()
            .route("/v1/chat/completions", post(boom))
            .route("/v1/messages", post(boom))
            .route("/api/status", get(boom))
            .route("/ok", get(ok))
            .route("/stream", get(stream_then_panic))
            .layer(middleware::from_fn(catch_panics))
    }

    async fn spawn() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, panicking_router()).await;
        });
        format!("http://{addr}")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    /// Regression (wave 38 audit): with `catch_panics`
    /// outermost, a panic 500 carried no CORS headers, so an
    /// allowlisted browser client could not read the error.
    /// Through the production `outer_layers`, the 500 must
    /// carry Access-Control-Allow-Origin + Vary: Origin.
    #[tokio::test]
    async fn panic_500_carries_cors_headers_for_allowlisted_origin() {
        use tower::ServiceExt as _;
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.host = "0.0.0.0".to_string();
        cfg.server.cors_allowed_origins = vec!["https://app.example".to_string()];
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        async fn boom() -> Response {
            panic!("boom-marker-cors")
        }
        let app = outer_layers(
            Router::new().route("/v1/chat/completions", post(boom)),
            &state,
        )
        .with_state(state);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::ORIGIN, "https://app.example")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://app.example"),
            "panic 500 must be readable by the allowlisted origin"
        );
        let vary = resp
            .headers()
            .get(header::VARY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            vary.split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("origin")),
            "Vary must name Origin: {vary}"
        );
    }

    /// Wave 71 batch B: a caught panic 500 on an
    /// inference path still echoes the trace pair (the
    /// ingress layer sits outside `catch_panics`), and a
    /// handler-set traceparent is overwritten by this
    /// hop's value.
    #[tokio::test]
    async fn panic_500_echoes_trace_context() {
        use tower::ServiceExt as _;
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.host = "0.0.0.0".to_string();
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        async fn boom() -> Response {
            panic!("boom-marker-trace")
        }
        async fn spoof() -> Response {
            let mut resp = Response::new(Body::from("ok"));
            resp.headers_mut().insert(
                "traceparent",
                "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01"
                    .parse()
                    .unwrap(),
            );
            resp.headers_mut().insert(
                "x-vibe-trace-id",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse().unwrap(),
            );
            resp
        }
        let app = outer_layers(
            Router::new()
                .route("/v1/chat/completions", post(boom))
                .route("/v1/messages", post(spoof)),
            &state,
        )
        .with_state(state);
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            resp.headers()
                .get("x-vibe-trace-id")
                .and_then(|v| v.to_str().ok()),
            Some(trace),
            "panic 500 echoes the trace id"
        );
        let outbound = resp
            .headers()
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            outbound.starts_with(&format!("00-{trace}-")) && outbound.ends_with("-01"),
            "panic 500 echoes outbound traceparent: {outbound}"
        );
        // Handler-set values are overwritten, never relayed.
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-00"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.headers()
                .get("x-vibe-trace-id")
                .and_then(|v| v.to_str().ok()),
            Some(trace)
        );
        let outbound = resp
            .headers()
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            outbound.starts_with(&format!("00-{trace}-")) && outbound.ends_with("-00"),
            "handler traceparent overwritten: {outbound}"
        );
    }

    #[test]
    fn duplicate_data_policy_headers_merge_never_weaken() {
        // Wave 40 audit A2: only the first `x-vibe-data-policy`
        // header was honoured, so a client (or an intermediary
        // splitting tokens across header lines) asking for
        // no-train AND zdr got only the first protection,
        // silently. Every value must merge via tightened(), and
        // an unknown token in ANY value stays a loud error.
        let floor = vibe_router_core::DataPolicyRequirement::default();
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-vibe-data-policy", "no-train".parse().unwrap());
        headers.append("x-vibe-data-policy", "zdr".parse().unwrap());
        let marker = resolve_data_policy_marker(&floor, &headers).expect("both known");
        assert_eq!(
            marker.as_deref(),
            Some("no-train;retention<=zero"),
            "both protections survive"
        );
        // Order does not matter; duplicates are idempotent.
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-vibe-data-policy", "zdr".parse().unwrap());
        headers.append("x-vibe-data-policy", "no-train,zdr".parse().unwrap());
        let marker = resolve_data_policy_marker(&floor, &headers).expect("both known");
        assert_eq!(marker.as_deref(), Some("no-train;retention<=zero"));
        // Unknown token in the second value: loud, not dropped.
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-vibe-data-policy", "no-train".parse().unwrap());
        headers.append("x-vibe-data-policy", "private".parse().unwrap());
        let err = resolve_data_policy_marker(&floor, &headers).expect_err("unknown token");
        assert!(err.contains("`private`"), "{err}");
    }

    #[test]
    fn price_ceiling_parse_merges_and_inject_strips_and_tightens() {
        // Wave 40 batch B: header values merge (never weaken),
        // body and header tighten together, malformed values
        // are loud, and injection strips `provider.max_price`
        // while the effective marker can only tighten the
        // operator floor.
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-vibe-max-price", "input=2".parse().unwrap());
        headers.append("x-vibe-max-price", "output=6".parse().unwrap());
        let body = json!({"provider": {"max_price": {"prompt": 1.5}, "order": ["a"]}});
        let ceiling = parse_client_price_ceiling(&headers, &body).expect("both known");
        assert_eq!(
            ceiling.prompt_micros,
            Some(1_500_000),
            "body tightens header"
        );
        assert_eq!(ceiling.completion_micros, Some(6_000_000));

        // Malformed in any source is a loud error.
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-vibe-max-price", "input=1".parse().unwrap());
        headers.append("x-vibe-max-price", "input=abc".parse().unwrap());
        assert!(parse_client_price_ceiling(&headers, &json!({})).is_err());
        assert!(parse_client_price_ceiling(
            &axum::http::HeaderMap::new(),
            &json!({"provider": {"max_price": {"prompt": -1}}})
        )
        .is_err());

        // Injection: max_price and the preference keys the
        // router enforces itself are stripped (wave 45: order
        // rides the `_vibe_provider_pref` marker instead),
        // marker is the tightened effective ceiling.
        let operator = vibe_router_core::PriceCeiling {
            prompt_micros: Some(2_000_000),
            completion_micros: Some(8_000_000),
        };
        let mut body = json!({
            "model": "auto",
            "provider": {"max_price": {"prompt": 100}, "order": ["a"]},
        });
        let client = vibe_router_core::PriceCeiling {
            prompt_micros: Some(100_000_000),
            completion_micros: Some(4_000_000),
        };
        inject_price_ceiling_marker(&mut body, &operator, &client);
        assert!(body.get("provider").is_none(), "{body}");
        assert_eq!(
            body["_vibe_max_price"],
            json!("input<=2000000;output<=4000000"),
            "floor holds on input, client tightens output"
        );
        // Emptied provider object is removed; unrestricted
        // removes the marker (incl. a forged one).
        let mut body = json!({
            "model": "auto",
            "provider": {"max_price": {"prompt": 1}},
            "_vibe_max_price": "input<=1",
        });
        inject_price_ceiling_marker(
            &mut body,
            &vibe_router_core::PriceCeiling::default(),
            &vibe_router_core::PriceCeiling::default(),
        );
        assert!(body.get("provider").is_none(), "{body}");
        assert!(body.get("_vibe_max_price").is_none(), "{body}");
    }

    #[test]
    fn provider_pref_inject_strips_sort_and_require_parameters() {
        // Wave 48 audit: the strip list predated wave 47, so
        // `provider.sort` / `provider.require_parameters`
        // leaked upstream verbatim (OpenAI identity + side
        // endpoints), split the cache identity by spelling
        // despite the canonical marker, and on the Anthropic
        // surface were bagged as Anthropic-only fields —
        // refusing every non-Anthropic candidate and restoring
        // a `provider` object toward Anthropic upstreams.
        // Every supported `provider.*` routing key is enforced
        // by the router itself and stripped.
        let mut body = json!({
            "model": "auto",
            "provider": {"sort": "price", "require_parameters": true},
        });
        let pref = vibe_router_core::ProviderPreference::parse_body_field(&body)
            .unwrap()
            .unwrap();
        inject_provider_pref_marker(&mut body, &Some(pref));
        assert!(body.get("provider").is_none(), "{body}");
        assert!(body.get("_vibe_provider_pref").is_some(), "{body}");
        // The Anthropic/Responses pre-translation strip (same
        // helper) removes them from the original body too.
        let mut original = json!({
            "model": "auto",
            "provider": {"sort": {"by": "latency"}, "require_parameters": false,
                         "order": ["a"], "max_price": {"prompt": 1}},
        });
        strip_provider_max_price(&mut original);
        assert!(original.get("provider").is_none(), "{original}");
    }

    #[tokio::test]
    async fn round_robin_combo_skips_prompt_cache() {
        // Wave 80 audit: round-robin reorders members per
        // request, beyond the cache key's reach, but was
        // missing from the cache bypasses (latency ordering
        // and measured sort skip): a cached answer pinned
        // the first member and rotation never happened.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let state = AppState::build(&cfg, None).await.expect("state builds");
        let mut rr = vibe_router_core::Combo::new("spread", vec!["a/x".into(), "b/y".into()]);
        rr.strategy = vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 1 };
        state.registry.set_runtime_combo(rr);
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "ladder",
                vec!["a/x".into(), "b/y".into()],
            ));
        let identity = crate::state::InferenceIdentity {
            slot: None,
            affinity_salt: None,
        };
        let body = json!({"model": "spread", "messages": []});
        assert!(
            request_cache_key(&state, false, false, "spread", "spread", &body, &identity).is_none(),
            "round-robin combo must skip cache get and put"
        );
        assert!(
            round_robin_skips_cache(&state, "spread", false),
            "direct round-robin request bypasses the cache"
        );
        assert!(
            !round_robin_skips_cache(&state, "spread", true),
            "a client models[] list never rotates"
        );
        assert!(
            request_cache_key(&state, false, true, "spread", "spread", &body, &identity).is_some(),
            "a client models[] list naming the combo still caches"
        );
        let body = json!({"model": "ladder", "messages": []});
        assert!(
            request_cache_key(&state, false, false, "ladder", "ladder", &body, &identity).is_some(),
            "fallback combo caches as usual"
        );
        assert!(!round_robin_skips_cache(&state, "ladder", false));
    }

    #[tokio::test]
    async fn wave49_null_provider_strip_model_trim_and_list_cache_skip() {
        // `provider: null` is stripped, not forwarded/bagged.
        let mut body = json!({"model": "a/m", "provider": null});
        strip_provider_max_price(&mut body);
        assert!(body.get("provider").is_none(), "{body}");
        // A whitespace `model` beside a list normalizes to
        // the trimmed primary everywhere.
        let mut body = json!({"model": " a/m ", "models": ["a/m", "b/n"]});
        let (requested, list) = parse_model_list_ingress(&body).unwrap();
        assert_eq!(requested, "a/m");
        apply_model_list_ingress(&mut body, &list);
        assert_eq!(body["model"], "a/m");
        assert!(body.get("models").is_none(), "{body}");

        // Cache skip: a fallback combo's member order is not
        // in the key when latency ordering reorders it or it
        // is a generated auto-combo; a plain file/runtime
        // combo fallback (identity-purged on reorder) and a
        // concrete fallback cache as usual, and provider.sort
        // replaces latency ordering.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let state = AppState::build(&cfg, None).await.expect("state builds");
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "chain",
                vec!["a/x".into(), "b/y".into()],
            ));
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "auto/fast",
                vec!["a/x".into(), "b/y".into()],
            ));
        let list = |entries: &[&str]| {
            vibe_router_core::ModelList::parse_body_field(&json!({"models": entries})).unwrap()
        };
        assert!(model_list_skips_cache(
            &state,
            &list(&["a/x", "chain"]),
            true,
            false
        ));
        assert!(!model_list_skips_cache(
            &state,
            &list(&["a/x", "chain"]),
            true,
            true
        ));
        assert!(!model_list_skips_cache(
            &state,
            &list(&["a/x", "chain"]),
            false,
            false
        ));
        assert!(model_list_skips_cache(
            &state,
            &list(&["a/x", "auto/fast"]),
            false,
            false
        ));
        assert!(!model_list_skips_cache(
            &state,
            &list(&["chain", "b/y"]),
            true,
            false
        ));
        assert!(!model_list_skips_cache(
            &state,
            &list(&["a/x", "b/y"]),
            true,
            false
        ));
        assert!(!model_list_skips_cache(&state, &None, true, false));
    }

    #[test]
    fn anthropic_fallbacks_ingress_strips_and_falls_through() {
        // Wave 67 batch B: `fallbacks` parses to the
        // `models[]` list it ranks and leaves the body at
        // ingress, so the translator's preserved-fields
        // carrier never sees it (no require-anthropic mark,
        // no verbatim forward). Unset spellings leave too
        // and fall through to the `models[]` parse.
        let mut body = json!({
            "model": "bad/m",
            "fallbacks": [{"model": "good/m"}],
            "messages": [],
        });
        let (requested, list) = parse_anthropic_model_ingress(&body).unwrap();
        assert_eq!(requested, "bad/m");
        assert_eq!(list.as_ref().unwrap().entries(), ["bad/m", "good/m"]);
        apply_anthropic_model_ingress(&mut body, &list);
        assert!(body.get("fallbacks").is_none(), "{body}");
        assert_eq!(body["model"], "bad/m");

        let mut body = json!({
            "models": ["bad/m", "good/m"],
            "fallbacks": [],
            "messages": [],
        });
        let (requested, list) = parse_anthropic_model_ingress(&body).unwrap();
        assert_eq!(requested, "bad/m");
        assert_eq!(list.as_ref().unwrap().entries(), ["bad/m", "good/m"]);
        apply_anthropic_model_ingress(&mut body, &list);
        assert!(body.get("fallbacks").is_none(), "{body}");
        assert!(body.get("models").is_none(), "{body}");

        // Two rankings: loud, naming both spellings.
        let err = parse_anthropic_model_ingress(&json!({
            "model": "bad/m",
            "models": ["bad/m"],
            "fallbacks": [{"model": "good/m"}],
        }))
        .unwrap_err();
        assert!(err.contains("fallbacks") && err.contains("models"), "{err}");
    }

    #[test]
    fn fallbacks_enforced_on_every_json_surface_ingress() {
        // Wave 68 audit regression: `fallbacks` was parsed
        // only on the Anthropic surfaces; on chat /
        // Responses / JSON side endpoints (all of which call
        // `parse_model_list_ingress` + `apply_model_list_ingress`)
        // it forwarded verbatim, bypassing the opt-in. Now
        // the generic ingress parses it to the same list and
        // strips it, unset spellings included, and malformed
        // shapes are loud.
        let mut body = json!({
            "model": "bad/m",
            "fallbacks": [{"model": "good/m"}],
            "messages": [],
        });
        let (requested, list) = parse_model_list_ingress(&body).unwrap();
        assert_eq!(requested, "bad/m");
        assert_eq!(list.as_ref().unwrap().entries(), ["bad/m", "good/m"]);
        apply_model_list_ingress(&mut body, &list);
        assert!(body.get("fallbacks").is_none(), "{body}");

        let mut body = json!({"model": "bad/m", "fallbacks": null, "messages": []});
        let (_, list) = parse_model_list_ingress(&body).unwrap();
        assert!(list.is_none());
        apply_model_list_ingress(&mut body, &list);
        assert!(
            body.get("fallbacks").is_none(),
            "unset spelling stripped: {body}"
        );

        for bad in [
            json!({"model": "bad/m", "fallbacks": "good/m"}),
            json!({"model": "bad/m", "models": ["bad/m"],
                   "fallbacks": [{"model": "good/m"}]}),
            json!({"fallbacks": [{"model": "good/m"}]}),
        ] {
            let err = parse_model_list_ingress(&bad).unwrap_err();
            assert!(err.contains("fallbacks"), "{err}");
        }

        // Multipart has no spelling for it either: loud 400
        // part, bracket spellings included, like `models`.
        for name in [
            "fallbacks",
            "fallbacks[]",
            "fallbacks[0]",
            "fallbacks[0][model]",
            // `plugins` likewise (wave 71 audit).
            "plugins",
            "plugins[]",
            "plugins[0]",
            "plugins[0][id]",
        ] {
            assert!(is_multipart_routing_part(name), "{name}");
        }
        assert!(!is_multipart_routing_part("fallback"));
    }

    #[test]
    fn chat_wrong_typed_consumed_fields_are_loud_shape_errors() {
        // Wave 75 batch A: wrong-typed known consumed fields
        // used to vanish toward native upstreams (converters
        // read them with as_u64/as_f64/as_bool), so
        // `max_tokens: "10"` became a fabricated 4096 on
        // Anthropic / uncapped elsewhere and `tools: "bogus"`
        // dropped silently. Every one is a local 400 naming
        // the field; `null` stays unset.
        let base = json!({"model": "a/m", "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(validate_chat_shape(&base), None);
        for (field, value) in [
            ("max_tokens", json!("10")),
            ("max_tokens", json!(-5)),
            ("max_tokens", json!(1.5)),
            ("max_completion_tokens", json!("10")),
            ("max_completion_tokens", json!(-1)),
            ("temperature", json!("hot")),
            ("top_p", json!(true)),
            ("frequency_penalty", json!("x")),
            ("presence_penalty", json!([])),
            ("repetition_penalty", json!({})),
            ("top_k", json!(-1)),
            ("top_k", json!("3")),
            ("parallel_tool_calls", json!("yes")),
            ("seed", json!("42")),
            ("seed", json!(1.5)),
            ("tools", json!("bogus")),
        ] {
            let mut body = base.clone();
            body[field] = value;
            let message = validate_chat_shape(&body)
                .unwrap_or_else(|| panic!("{field} wrong type accepted: {body}"));
            assert!(message.contains(field), "{field}: {message}");
        }
        let mut body = base.clone();
        body["messages"][0]["tool_calls"] = json!("bogus");
        let message = validate_chat_shape(&body).expect("tool_calls wrong type accepted");
        assert!(message.contains("tool_calls"), "{message}");
        // Null means unset; well-typed values pass.
        let mut body = base.clone();
        for field in [
            "max_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "frequency_penalty",
            "presence_penalty",
            "repetition_penalty",
            "top_k",
            "parallel_tool_calls",
            "seed",
            "tools",
        ] {
            body[field] = Value::Null;
        }
        body["messages"][0]["tool_calls"] = Value::Null;
        assert_eq!(validate_chat_shape(&body), None, "{body}");
        let mut body = base;
        body["max_tokens"] = json!(0);
        body["temperature"] = json!(0);
        body["seed"] = json!(-7);
        body["tools"] = json!([]);
        body["parallel_tool_calls"] = json!(false);
        assert_eq!(validate_chat_shape(&body), None, "{body}");
    }

    #[test]
    fn anthropic_malformed_nested_shapes_are_loud_shape_errors() {
        // Wave 75 batch A: nested malformed shapes used to
        // drop silently (system text `text: 42` vanished,
        // `messages: [42]` became an empty user turn, a bogus
        // role forwarded). Each names its entry; valid shapes
        // including verbatim-preserved non-text blocks pass.
        let base = json!({
            "model": "a/m", "max_tokens": 16,
            "system": [{"type": "text", "text": "be nice"}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}},
            ]}],
        });
        assert_eq!(validate_anthropic_shape(&base), None, "{base}");
        for (body, needle) in [
            (
                json!({"model": "a/m", "system": [{"type": "text", "text": 42}],
                       "messages": [{"role": "user", "content": "hi"}]}),
                "system[0].text",
            ),
            (json!({"model": "a/m", "messages": [42]}), "messages[0]"),
            (
                json!({"model": "a/m", "messages": [{"role": "bogus", "content": "hi"}]}),
                "messages[0].role",
            ),
            (
                json!({"model": "a/m", "messages": [{"content": "hi"}]}),
                "messages[0].role",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "user", "content": [
                    {"type": "text", "text": "hi"},
                    {"type": "text", "text": 42},
                ]}]}),
                "messages[0].content[1].text",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant", "content": [
                    {"type": "text"},
                ]}]}),
                "messages[0].content[0].text",
            ),
        ] {
            let message = validate_anthropic_shape(&body)
                .unwrap_or_else(|| panic!("malformed nested shape accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
    }

    #[test]
    fn responses_empty_input_is_a_loud_shape_error() {
        // Wave 75 batch A: `input: []` routed zero messages;
        // it is the same loud 400 (param `input`) as absent.
        let (message, param) = validate_responses_shape(&json!({"model": "a/m", "input": []}))
            .expect("empty input accepted");
        assert_eq!(param, "input");
        assert!(message.contains("input"), "{message}");
        assert_eq!(
            validate_responses_shape(&json!({"model": "a/m", "input": "hi"})),
            None
        );
    }

    #[test]
    fn plain_model_control_chars_are_rejected_at_ingress() {
        // Wave 75 batch A: `models[]` entries rejected
        // control characters; the plain `model` string did
        // not, on any surface sharing this ingress.
        for body in [
            json!({"model": "a/\u{1}m", "messages": []}),
            json!({"model": "a/m\nb", "messages": []}),
        ] {
            let err = parse_model_list_ingress(&body).unwrap_err();
            assert!(err.contains("model"), "{err}");
            let err = parse_anthropic_model_ingress(&body).unwrap_err();
            assert!(err.contains("model"), "{err}");
        }
        assert!(parse_model_list_ingress(&json!({"model": " a/m ", "messages": []})).is_ok());
    }

    #[tokio::test]
    async fn duplicate_caveman_rtk_guardrails_headers_are_loud() {
        // Wave 75 batch A: duplicate differing (or identical,
        // matching healing) x-vibe-caveman / x-vibe-rtk /
        // x-vibe-guardrails headers were first-wins; the
        // second stated value silently lost. Now loud.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let state = AppState::build(&cfg, None).await.expect("state builds");
        let dup = |name: &'static str, values: [&'static str; 2]| {
            let mut headers = axum::http::HeaderMap::new();
            for value in values {
                headers.append(name, axum::http::HeaderValue::from_static(value));
            }
            headers
        };
        assert!(resolve_caveman(&state, &dup("x-vibe-caveman", ["off", "full"])).is_err());
        assert!(resolve_caveman(&state, &dup("x-vibe-caveman", ["off", "off"])).is_err());
        assert!(resolve_rtk(&state, &dup("x-vibe-rtk", ["off", "on"])).is_err());
        assert!(resolve_rtk(&state, &dup("x-vibe-rtk", ["on", "on"])).is_err());
        assert!(resolve_guardrails(&state, &dup("x-vibe-guardrails", ["off", "on"])).is_err());
        assert!(resolve_guardrails(&state, &dup("x-vibe-guardrails", ["on", "on"])).is_err());
        // Single values still resolve.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-vibe-caveman",
            axum::http::HeaderValue::from_static("off"),
        );
        assert!(resolve_caveman(&state, &headers).is_ok());
    }

    #[tokio::test]
    async fn wave50_plain_model_trim_and_single_member_auto_fallback_cache_skip() {
        // L1: a plain whitespace `model` with no list routes
        // trimmed — the body itself normalizes, so cache key,
        // translators, and upstream all see the trimmed id
        // (before, only the requested string was trimmed and
        // the untrimmed body routed).
        let mut body = json!({"model": " a/m ", "messages": []});
        let (requested, list) = parse_model_list_ingress(&body).unwrap();
        assert_eq!(requested, "a/m");
        assert!(list.is_none());
        apply_model_list_ingress(&mut body, &list);
        assert_eq!(body["model"], "a/m", "plain model normalized in body");

        // M2: a generated auto fallback skips the cache
        // regardless of member count — a single-member
        // generated combo can regenerate to a different
        // member with no identity purge. A single-member
        // latency-ordered file/runtime combo still caches:
        // one member has no order to reorder.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let state = AppState::build(&cfg, None).await.expect("state builds");
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "auto/fast",
                vec!["a/x".into()],
            ));
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new("chain", vec!["a/x".into()]));
        let list = |entries: &[&str]| {
            vibe_router_core::ModelList::parse_body_field(&json!({"models": entries})).unwrap()
        };
        assert!(
            model_list_skips_cache(&state, &list(&["b/y", "auto/fast"]), false, false),
            "single-member generated fallback skips cache"
        );
        assert!(
            model_list_skips_cache(&state, &list(&["b/y", "auto"]), false, false),
            "generated fallback skips cache regardless of members"
        );
        assert!(
            !model_list_skips_cache(&state, &list(&["b/y", "chain"]), true, false),
            "single-member latency combo has no order to lose"
        );
    }

    /// Regression (wave 38 audit): the cache generation was
    /// captured after the router snapshot, so a purge landing
    /// between them paired the old router with the new
    /// generation and the put survived the purge. The factored
    /// capture must read the generation first: a purge inside
    /// the router-snapshot step invalidates the put.
    #[tokio::test]
    async fn cache_generation_is_captured_before_router_snapshot() {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let order = std::cell::RefCell::new(Vec::new());
        let (generation, _router) = snapshot_router_with_cache_generation(
            || {
                order.borrow_mut().push("generation");
                state.cache.generation()
            },
            || {
                order.borrow_mut().push("router");
                // Reload+purge landing at snapshot time.
                state.cache.purge();
                state.router()
            },
        );
        assert_eq!(*order.borrow(), vec!["generation", "router"]);
        let body = json!({
            "id": "cmpl-1",
            "choices": [{"message": {"role": "assistant", "content": "old identity"}}]
        });
        assert!(
            !state.cache.put_if_generation(
                generation,
                "k".to_string(),
                body,
                None,
                false,
                Vec::new(),
                Vec::new()
            ),
            "put from before the purge must be discarded"
        );
    }

    #[tokio::test]
    async fn handler_panic_answers_500_in_each_surface_envelope() {
        let base = spawn().await;
        let client = client();

        // OpenAI surface.
        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({"model": "m", "messages": []}))
            .send()
            .await
            .expect("panic must not drop the connection");
        assert_eq!(resp.status(), 500);
        let text = resp.text().await.unwrap();
        assert!(!text.contains("boom-marker"), "payload leaked: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"]["code"], "internal_error");
        assert_eq!(v["error"]["type"], "server_error");
        assert_eq!(v["error"]["message"], "internal error");

        // Anthropic surface.
        let resp = client
            .post(format!("{base}/v1/messages"))
            .json(&json!({"model": "m", "messages": []}))
            .send()
            .await
            .expect("panic must not drop the connection");
        assert_eq!(resp.status(), 500);
        let text = resp.text().await.unwrap();
        assert!(!text.contains("boom-marker"), "payload leaked: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "api_error");
        assert_eq!(v["error"]["message"], "internal error");

        // Admin surface.
        let resp = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .expect("panic must not drop the connection");
        assert_eq!(resp.status(), 500);
        let text = resp.text().await.unwrap();
        assert!(!text.contains("boom-marker"), "payload leaked: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"]["code"], "internal_error");
        assert_eq!(v["error"]["type"], "server_error");

        // The server is unharmed afterwards.
        let resp = client.get(format!("{base}/ok")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "fine");
    }

    /// Read one HTTP/1.1 response (head + Content-Length body)
    /// from a raw socket, leaving any pipelined bytes unread.
    async fn read_response(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let text = String::from_utf8_lossy(&buf);
            if let Some(head_end) = text.find("\r\n\r\n") {
                let len: usize = text[..head_end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())
                    })
                    .expect("response carries content-length");
                if buf.len() >= head_end + 4 + len {
                    return String::from_utf8_lossy(&buf[..head_end + 4 + len]).into_owned();
                }
            }
            let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut chunk))
                .await
                .expect("response within 5s")
                .expect("socket readable");
            assert!(n > 0, "connection dropped mid-response: {buf:?}");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    #[tokio::test]
    async fn panic_response_keeps_the_connection_usable() {
        let base = spawn().await;
        let addr = base.strip_prefix("http://").unwrap();
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();

        sock.write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\n\
              content-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
        )
        .await
        .unwrap();
        let resp = read_response(&mut sock).await;
        assert!(resp.starts_with("HTTP/1.1 500"), "{resp}");
        assert!(resp.contains("internal_error"), "{resp}");
        assert!(!resp.contains("boom-marker"), "{resp}");

        // Same socket, second request: keep-alive survived the
        // panic — before the layer this read hit a reset.
        sock.write_all(b"GET /ok HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        let resp = read_response(&mut sock).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.ends_with("fine"), "{resp}");
    }

    #[tokio::test]
    async fn panic_inside_streaming_body_aborts_after_sent_chunks() {
        // Documented scope limit of the layer: the handler
        // returned a 200 streaming response, so a panic while
        // polling the body cannot become a 500 envelope. The
        // client keeps the chunks already sent and then sees the
        // connection abort — pinned here so the behavior is a
        // decision, not an accident.
        let base = spawn().await;
        let mut resp = client().get(format!("{base}/stream")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let first = resp.chunk().await.unwrap().expect("first chunk sent");
        assert_eq!(&first[..], b"data: first\n\n");
        assert!(
            resp.chunk().await.is_err(),
            "body panic must abort the stream, not end it cleanly"
        );
    }
}

#[cfg(test)]
mod wave76_batch_b_tests {
    use super::*;
    use tower::ServiceExt as _;

    async fn open_state() -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> Response {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "127.0.0.1");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        router(state)
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[test]
    fn anthropic_thinking_output_config_tool_nested_wrong_types_are_loud() {
        // Wave 76 batch B: wrong-typed known nested fields
        // used to vanish (budget `"1024"` mapped no effort,
        // effort `42` dropped, a tool description `42`
        // became empty). Each names its entry; legit
        // unknown/future shapes stay verbatim.
        let base = json!({
            "model": "a/m", "max_tokens": 16,
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "output_config": {"effort": "high",
                              "format": {"type": "json_schema",
                                         "schema": {"type": "object"}}},
            "tools": [{"name": "t", "description": "d", "strict": true,
                       "input_schema": {"type": "object"}}],
        });
        assert_eq!(validate_anthropic_shape(&base), None, "{base}");
        // Future thinking type + unknown effort spelling are
        // not wrong types: preserved, not locally rejected.
        let mut future = base.clone();
        future["thinking"] = json!({"type": "between_tools"});
        future["output_config"] = json!({"effort": "ultra"});
        assert_eq!(validate_anthropic_shape(&future), None, "{future}");
        for (mut body, needle) in [
            (base.clone(), "thinking.budget_tokens"),
            (base.clone(), "thinking.type"),
            (base.clone(), "thinking.display"),
            (base.clone(), "output_config.effort"),
            (base.clone(), "output_config.format"),
            (base.clone(), "output_config.format.schema"),
            (base.clone(), "tools[0].description"),
            (base.clone(), "tools[0].strict"),
            (base.clone(), "tools[0].type"),
            (base.clone(), "tools[0].input_schema"),
            (base.clone(), "tools[0]"),
            (base.clone(), "tool_choice.disable_parallel_tool_use"),
            (base.clone(), "messages[0].content"),
        ] {
            match needle {
                "thinking.budget_tokens" => body["thinking"]["budget_tokens"] = json!("1024"),
                "thinking.type" => body["thinking"]["type"] = json!(42),
                "thinking.display" => body["thinking"]["display"] = json!(42),
                "output_config.effort" => body["output_config"]["effort"] = json!(42),
                "output_config.format" => body["output_config"]["format"] = json!("json"),
                "output_config.format.schema" => {
                    body["output_config"]["format"]["schema"] = json!("object")
                }
                "tools[0].description" => body["tools"][0]["description"] = json!(42),
                "tools[0].strict" => body["tools"][0]["strict"] = json!("yes"),
                "tools[0].type" => body["tools"][0]["type"] = json!(42),
                "tools[0].input_schema" => body["tools"][0]["input_schema"] = json!("object"),
                "tools[0]" => body["tools"] = json!([42]),
                "tool_choice.disable_parallel_tool_use" => {
                    body["tool_choice"] =
                        json!({"type": "auto", "disable_parallel_tool_use": "yes"})
                }
                "messages[0].content" => body["messages"][0]["content"] = json!(42),
                _ => unreachable!(),
            }
            let message = validate_anthropic_shape(&body)
                .unwrap_or_else(|| panic!("{needle} wrong type accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
        // Wave 77 batch C known-field losses.
        for (mut body, needle) in [
            (base.clone(), "thinking.budget_tokens"),
            (base.clone(), "service_tier"),
            (base.clone(), "bogus"),
            (base.clone(), "tools[0].defer_loading"),
            (base.clone(), "tools[0].allowed_callers"),
        ] {
            match needle {
                "thinking.budget_tokens" => body["thinking"] = json!({"type": "enabled"}),
                "service_tier" => body["service_tier"] = json!(42),
                "bogus" => body["tool_choice"] = json!({"type": "auto", "bogus": 1}),
                "tools[0].defer_loading" => body["tools"][0]["defer_loading"] = json!("yes"),
                "tools[0].allowed_callers" => body["tools"][0]["allowed_callers"] = json!("direct"),
                _ => unreachable!(),
            }
            let message = validate_anthropic_shape(&body)
                .unwrap_or_else(|| panic!("{needle} accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
    }

    #[test]
    fn chat_nested_wrong_types_are_loud_shape_errors() {
        // Wave 76 batch B hostile hunt: nested chat fields
        // defaulted silently toward non-OpenAI upstreams.
        let base = json!({"model": "a/m", "messages": [
            {"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "tools": [{"type": "function", "function": {
                "name": "t", "description": "d", "strict": true,
                "parameters": {"type": "object"}}}]});
        assert_eq!(validate_chat_shape(&base), None, "{base}");
        for (mut body, needle) in [
            (base.clone(), "messages[0].role"),
            (base.clone(), "messages[0].content"),
            (base.clone(), "messages[0].content[0].text"),
            (base.clone(), "messages[0].reasoning_content"),
            (base.clone(), "tools[0].function.description"),
            (base.clone(), "tools[0].function.strict"),
            (base.clone(), "tools[0].function.parameters"),
        ] {
            match needle {
                "messages[0].role" => body["messages"][0]["role"] = json!(42),
                "messages[0].content" => body["messages"][0]["content"] = json!(42),
                "messages[0].content[0].text" => {
                    body["messages"][0]["content"][0]["text"] = json!(42)
                }
                "messages[0].reasoning_content" => {
                    body["messages"][0]["reasoning_content"] = json!(42)
                }
                "tools[0].function.description" => {
                    body["tools"][0]["function"]["description"] = json!(42)
                }
                "tools[0].function.strict" => body["tools"][0]["function"]["strict"] = json!("yes"),
                "tools[0].function.parameters" => {
                    body["tools"][0]["function"]["parameters"] = json!("object")
                }
                _ => unreachable!(),
            }
            let message = validate_chat_shape(&body)
                .unwrap_or_else(|| panic!("{needle} wrong type accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
    }

    #[tokio::test]
    async fn garbage_query_params_on_no_param_gets_are_loud() {
        // Wave 76 batch B: `GET /api/status?bogus=1` and
        // `/api/costs?limit=5` answered 200 as if the
        // parameter had been honoured. No-param dashboard /
        // API GETs now name the unknown parameter; probes,
        // the dashboard document, and assets stay tolerant
        // (orchestrator / cache-busting queries).
        let state = open_state().await;
        for path in [
            "/api/status?bogus=1",
            "/api/costs?limit=5",
            "/api/providers?bogus",
            "/api/usage/totals?days=7",
            "/api/assignment?bogus=1",
            "/v1/assignment?bogus=1",
            "/v1/models/p%2Fm?bogus=1",
        ] {
            let resp = request(state.clone(), "GET", path, &[], Value::Null).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let body = body_json(resp).await;
            let message = body["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("unknown query parameter"),
                "{path}: {body}"
            );
        }
        for path in [
            "/api/status",
            "/api/status?",
            "/health/live?probe=1",
            "/?v=2",
            "/app.js?v=2",
        ] {
            let resp = request(state.clone(), "GET", path, &[], Value::Null).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
        }
    }

    #[tokio::test]
    async fn known_asset_wrong_method_is_405_unknown_stays_404() {
        // Wave 76 batch B: `POST /app.js` answered 404
        // (with an Allow header) for a path that exists.
        let state = open_state().await;
        let resp = request(state.clone(), "POST", "/app.js", &[], Value::Null).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let allow = resp
            .headers()
            .get(header::ALLOW)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(allow.contains("GET"), "allow: {allow}");
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], "method_not_allowed", "{body}");
        let resp = request(state, "POST", "/nope.js", &[], Value::Null).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn count_tokens_resolves_caveman_and_rtk_like_messages() {
        // Wave 76 batch B: count_tokens ignored the
        // caveman/RTK headers entirely (even invalid
        // values), so the count described a different
        // request than /v1/messages would send.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nhost = \"127.0.0.1\"\nauto_discover_proxies = false\n\
             [rtk]\nmin_bytes = 8192\nhead_bytes = 1024\ntail_bytes = 1024\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture config");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let plain = json!({"model": "p/m",
                           "messages": [{"role": "user", "content": "hi"}]});
        // Invalid header values are the same loud 400 as
        // /v1/messages, before any model lookup.
        for (name, value) in [("x-vibe-caveman", "banana"), ("x-vibe-rtk", "maybe")] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/messages/count_tokens",
                &[(name, value)],
                plain.clone(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{name}");
            let body = body_json(resp).await;
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(name),
                "{body}"
            );
        }
        let count = |headers: &[(&str, &str)], body: Value| {
            let state = state.clone();
            let headers: Vec<(String, String)> = headers
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect();
            async move {
                let refs: Vec<(&str, &str)> = headers
                    .iter()
                    .map(|(n, v)| (n.as_str(), v.as_str()))
                    .collect();
                let resp = request(state, "POST", "/v1/messages/count_tokens", &refs, body).await;
                assert_eq!(resp.status(), StatusCode::OK);
                let caveman = resp
                    .headers()
                    .get("x-vibe-router-caveman")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let rtk_saved = resp
                    .headers()
                    .get("x-vibe-router-rtk-saved-bytes")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body = body_json(resp).await;
                (
                    body["input_tokens"].as_u64().expect("input_tokens"),
                    caveman,
                    rtk_saved,
                )
            }
        };
        let (off, caveman, _) = count(&[("x-vibe-caveman", "off")], plain.clone()).await;
        assert_eq!(caveman, None);
        let (full, caveman, _) = count(&[("x-vibe-caveman", "full")], plain).await;
        assert_eq!(caveman.as_deref(), Some("full"));
        assert!(full > off, "directive counted: full {full} vs off {off}");
        // RTK: an oversized tool result counts compressed.
        let big: String = (0..220)
            .map(|i| format!("line {i:03} {}\n", "x".repeat(32)))
            .collect();
        let with_tool = json!({"model": "p/m", "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": big}]},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "continue"},
        ]});
        let (raw, _, saved) = count(&[("x-vibe-rtk", "off")], with_tool.clone()).await;
        assert_eq!(saved, None);
        let (compressed, _, saved) = count(&[("x-vibe-rtk", "on")], with_tool).await;
        assert!(saved.is_some(), "rtk saved header present");
        assert!(
            compressed < raw,
            "compression counted: {compressed} vs {raw}"
        );
    }
}

#[cfg(test)]
mod host_guard_tests {
    use super::*;
    use tower::ServiceExt as _;

    async fn state_with(host: &str, api_keys: Vec<String>) -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.host = host.to_string();
        cfg.server.api_keys = api_keys;
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn get(state: Arc<AppState>, path: &str, host: Option<&str>) -> Response {
        let mut req = axum::http::Request::builder().method("GET").uri(path);
        if let Some(host) = host {
            req = req.header(header::HOST, host);
        }
        router(state)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// Open + loopback: a rebound hostname is refused on the
    /// admin API, the dashboard, and inference alike, while
    /// loopback Host values serve normally.
    #[tokio::test]
    async fn open_loopback_rejects_rebound_host() {
        let state = state_with("127.0.0.1", Vec::new()).await;
        for path in ["/api/status", "/", "/app.js", "/v1/models"] {
            let resp = get(state.clone(), path, Some("evil.example")).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["code"], "host_not_allowed", "{path}: {v}");
        }
        // No Host at all fails closed in this mode.
        let resp = get(state.clone(), "/api/status", None).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        for host in ["127.0.0.1:20140", "localhost:20140", "[::1]:20140"] {
            let resp = get(state.clone(), "/api/status", Some(host)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{host}");
        }
    }

    /// Keyed mode is untouched: the key is the boundary, so a
    /// foreign Host gets the ordinary auth verdict, not a 403.
    #[tokio::test]
    async fn keyed_mode_ignores_host() {
        let state = state_with("127.0.0.1", vec!["secret-key".to_string()]).await;
        let resp = get(state.clone(), "/api/status", Some("evil.example")).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/status")
            .header(header::HOST, "evil.example")
            .header(header::AUTHORIZATION, "Bearer secret-key")
            .body(Body::empty())
            .unwrap();
        let resp = router(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Open on a non-loopback bind is a deliberate LAN deployment:
    /// clients arrive under LAN hostnames and must keep working.
    #[tokio::test]
    async fn open_non_loopback_bind_ignores_host() {
        let state = state_with("0.0.0.0", Vec::new()).await;
        let resp = get(state, "/api/status", Some("router.lan:20140")).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Wave 63 audit: loopback binds spelled `localhost.`
    /// or as IPv4-mapped IPv6 keep the rebinding guard —
    /// before the fix `bind_is_loopback` missed both and an
    /// evil Host was served on the open surface.
    #[tokio::test]
    async fn open_loopback_spellings_reject_rebound_host() {
        for host in ["localhost.", "::ffff:127.0.0.1"] {
            let state = state_with(host, Vec::new()).await;
            let resp = get(state.clone(), "/api/status", Some("evil.example")).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "bind {host}");
            let resp = get(state, "/api/status", Some("localhost:20140")).await;
            assert_eq!(resp.status(), StatusCode::OK, "bind {host} loopback Host");
        }
    }

    /// Dashboard assets revalidate instead of heuristically
    /// caching a stale dashboard against a newer binary.
    #[tokio::test]
    async fn dashboard_assets_send_no_cache() {
        let state = state_with("127.0.0.1", Vec::new()).await;
        for path in ["/", "/app.js", "/app.css", "/index.html"] {
            let resp = get(state.clone(), path, Some("127.0.0.1:20140")).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache"),
                "{path}"
            );
        }
    }
}

#[cfg(test)]
mod storage_error_tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;
    use vibe_router_storage::{
        BackendError, BackendResult, Combo, ComboStore, CostBreakdown, ModelUsageAggregate,
        Provider, ProviderStore, ProxyRecord, Rates, RuntimeCombo, RuntimeProvider, StorageError,
        StorageResult, StoredUsage, Totals, UsageMetricsSummary, UsageRecord, UsageStore,
    };

    fn backend_err<T>() -> BackendResult<T> {
        Err(BackendError::Unavailable("stub storage down".into()))
    }
    fn store_err<T>() -> StorageResult<T> {
        Err(StorageError::Backend("stub storage down".into()))
    }

    pub(super) struct FailingBackend;
    #[async_trait]
    impl vibe_router_storage::StorageBackend for FailingBackend {
        async fn get_providers(&self) -> BackendResult<Vec<Provider>> {
            backend_err()
        }
        async fn save_provider(&self, _p: &Provider) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_provider(&self, _id: &str) -> BackendResult<()> {
            backend_err()
        }
        async fn get_combos(&self) -> BackendResult<Vec<Combo>> {
            backend_err()
        }
        async fn save_combo(&self, _c: &Combo) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_combo(&self, _id: &str) -> BackendResult<()> {
            backend_err()
        }
        async fn get_aliases(&self) -> BackendResult<HashMap<String, String>> {
            backend_err()
        }
        async fn save_alias(&self, _a: &str, _t: &str) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_alias(&self, _a: &str) -> BackendResult<bool> {
            backend_err()
        }
        async fn get_proxies(&self) -> BackendResult<Vec<ProxyRecord>> {
            backend_err()
        }
        async fn save_proxy(&self, _p: &ProxyRecord) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_proxy(&self, _id: &str) -> BackendResult<bool> {
            backend_err()
        }
        async fn record_usage(&self, _s: &UsageRecord) -> BackendResult<Option<u64>> {
            backend_err()
        }
        async fn get_usage_metrics(&self) -> BackendResult<UsageMetricsSummary> {
            backend_err()
        }
        async fn get_model_usage_aggregates(
            &self,
            _w: Duration,
        ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
            backend_err()
        }
        async fn get_spend_micros_since(&self, _s: i64) -> BackendResult<u64> {
            backend_err()
        }
        async fn get_cost_breakdown(&self) -> BackendResult<CostBreakdown> {
            backend_err()
        }
        async fn set_rate(&self, _m: &str, _r: Rates) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_rate(&self, _m: &str) -> BackendResult<bool> {
            backend_err()
        }
        async fn get_rates(&self) -> BackendResult<HashMap<String, Rates>> {
            backend_err()
        }
    }

    pub(super) struct FailingStore;
    impl UsageStore for FailingStore {
        fn append(&self, _r: UsageRecord) {}
        fn recent(&self, _l: u32) -> StorageResult<Vec<StoredUsage>> {
            store_err()
        }
        fn recent_by_request_id(&self, _id: &str, _l: u32) -> StorageResult<Vec<StoredUsage>> {
            store_err()
        }
        fn recent_by_trace_id(&self, _id: &str, _l: u32) -> StorageResult<Vec<StoredUsage>> {
            store_err()
        }
        fn recent_by_tags(&self, _t: &[String], _l: u32) -> StorageResult<Vec<StoredUsage>> {
            store_err()
        }
        fn export_range(
            &self,
            _f: Option<i64>,
            _t: Option<i64>,
            _l: u32,
        ) -> StorageResult<Vec<StoredUsage>> {
            store_err()
        }
        fn totals(&self) -> StorageResult<Totals> {
            store_err()
        }
        fn daily_usage(
            &self,
            _f: i64,
            _t: i64,
        ) -> StorageResult<Vec<vibe_router_storage::DailyUsage>> {
            store_err()
        }
    }
    impl ProviderStore for FailingStore {
        fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>> {
            store_err()
        }
        fn upsert_provider(&self, _p: &RuntimeProvider) -> StorageResult<()> {
            store_err()
        }
        fn delete_provider(&self, _id: &str) -> StorageResult<bool> {
            store_err()
        }
    }
    impl ComboStore for FailingStore {
        fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>> {
            store_err()
        }
        fn upsert_combo(&self, _c: &RuntimeCombo) -> StorageResult<()> {
            store_err()
        }
        fn delete_combo(&self, _n: &str) -> StorageResult<bool> {
            store_err()
        }
    }

    async fn failing_state() -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let mut state = AppState::build(&cfg, None).await.unwrap();
        state.backend = Arc::new(FailingBackend);
        state.store = Arc::new(FailingStore);
        Arc::new(state)
    }

    /// Storage errors must surface as 500s, never as fabricated zeros.
    #[tokio::test]
    async fn storage_errors_are_500_not_fabricated_zeros() {
        let state = failing_state().await;
        let resp = api_costs(State(state.clone()), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/costs"
        );
        let resp = api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/status"
        );
        let resp = models(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            OriginalUri("/v1/models".parse().unwrap()),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/v1/models"
        );
        // OpenAI envelope on the OpenAI surface, param included —
        // the admin envelope used to leak here.
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], "persistence_failed");
        assert_eq!(v["error"]["type"], "server_error");
        assert!(v["error"]["param"].is_null(), "{v}");
        let resp = api_rates(State(state.clone()), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/rates"
        );
        let resp = api_providers(State(state), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/providers"
        );
    }

    /// Wave 28 batch 2: a storage failure degrades
    /// `/api/health` measured to unavailable with a 200 —
    /// health must not go dark because the usage store did,
    /// and unknown measured is null, never zero traffic.
    #[tokio::test]
    async fn api_health_degrades_measured_on_storage_error() {
        let state = failing_state().await;
        let _ = state.health.reserve("p/m");
        let resp = api_health(State(state.clone()), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(resp.status(), StatusCode::OK, "health stays up");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["measured_available"], false, "{v}");
        assert_eq!(v["measured_window_secs"], 86_400, "{v}");
        assert!(v["providers"].is_array(), "{v}");
        let entry = v["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model"] == "p/m")
            .expect("tracked model");
        assert_eq!(entry["provider"], "p", "{entry}");
        assert_eq!(entry["measured"], Value::Null, "{entry}");
    }

    /// A storage failure degrades `/api/metrics` instead of
    /// erroring it: process metrics still render, availability
    /// reads 0, the `recorded_*` families are omitted (unknown,
    /// never zero traffic), and the storage error text — which
    /// can carry store paths — never reaches the scrape body.
    #[tokio::test]
    async fn metrics_degrades_on_storage_error() {
        let state = failing_state().await;
        state.note_failed_auth("admin");
        let resp =
            crate::metrics::api_metrics(State(state), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(resp.status(), StatusCode::OK, "metrics stays up");
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "text/plain; version=0.0.4"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            body.contains("vibe_router_usage_metrics_available 0"),
            "{body}"
        );
        assert!(
            body.contains("vibe_router_auth_failures_total{surface=\"admin\"} 1"),
            "process counters still render: {body}"
        );
        assert!(
            !body.contains("vibe_router_recorded_"),
            "recorded families omitted, not zeroed: {body}"
        );
        assert!(
            !body.contains("stub storage down"),
            "storage error text leaked: {body}"
        );
    }

    /// A failed usage record has no known cost: `None`, never $0.
    #[tokio::test]
    async fn record_usage_failure_is_unknown_cost_not_zero() {
        let state = failing_state().await;
        assert_eq!(state.record_usage(UsageRecord::default()).await, None);
    }
}

#[cfg(test)]
mod health_probe_tests {
    use super::*;
    use tower::ServiceExt as _;

    /// Keyed server (inference + admin keys) with one
    /// declared model and one combo, on `host`.
    async fn keyed_state(host: &str) -> Arc<AppState> {
        let cfg = vibe_router_config::AppConfig::parse_str(&format!(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nhost = \"{host}\"\n\
             api_keys = [\"inference-secret\"]\n\
             admin_keys = [\"admin-secret\"]\n\
             auto_discover_proxies = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"Em Model\"\n\
             [[combos]]\nname = \"resilient\"\nmodels = [\"p/m\"]\n"
        ))
        .expect("fixture config");
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        host: &str,
        key: Option<&str>,
    ) -> Response {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host);
        if let Some(key) = key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        router(state)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    /// Wave 62 batch B: the probes answer without any key
    /// on a keyed server — the Dockerfile HEALTHCHECK used
    /// to curl the keyed `/v1/models`, which 401'd forever
    /// once keys were set and restart-looped a healthy
    /// gateway. The body is the fixed status and nothing
    /// else (no version, inventory, or config detail).
    #[tokio::test]
    async fn keyed_probes_answer_without_auth() {
        let state = keyed_state("127.0.0.1").await;
        // The server really is keyed.
        let resp = request(state.clone(), "GET", "/v1/models", "127.0.0.1", None).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "keyed listing");
        for path in ["/health/live", "/healthz", "/health/ready", "/readyz"] {
            let resp = request(state.clone(), "GET", path, "127.0.0.1", None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{path}"
            );
            let body = body_json(resp).await;
            assert_eq!(body, json!({"status": "ok"}), "{path}: {body}");
        }
        // Wrong method: the same JSON 405 as every known path.
        let resp = request(state, "POST", "/health/live", "127.0.0.1", None).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], "method_not_allowed", "{body}");
    }

    /// Storage failure flips readiness only; drain flips
    /// readiness only; liveness stays up through both. The
    /// 503 body carries the fixed reason and never the
    /// storage error text.
    #[tokio::test]
    async fn readiness_storage_failure_and_drain() {
        // Decision function, all four combinations: drain
        // wins over storage.
        assert_eq!(readiness(false, true), Ok(()));
        assert_eq!(readiness(false, false), Err(NotReady::StorageUnavailable));
        assert_eq!(readiness(true, true), Err(NotReady::Draining));
        assert_eq!(readiness(true, false), Err(NotReady::Draining));

        // Failing storage (the storage_error_tests seam):
        // ready 503 storage_unavailable, live 200.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let mut failing = AppState::build(&cfg, None).await.unwrap();
        failing.backend = Arc::new(super::storage_error_tests::FailingBackend);
        let failing = Arc::new(failing);
        let resp = request(failing.clone(), "GET", "/health/ready", "127.0.0.1", None).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(resp).await;
        assert_eq!(
            body,
            json!({"status": "not_ready", "reason": "storage_unavailable"}),
            "{body}"
        );
        assert!(
            !body.to_string().contains("stub storage down"),
            "storage error text leaked: {body}"
        );
        let resp = request(failing, "GET", "/health/live", "127.0.0.1", None).await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "live through storage failure"
        );

        // Drain begun: ready 503 draining, live still 200.
        let state = keyed_state("127.0.0.1").await;
        state.begin_drain();
        let resp = request(state.clone(), "GET", "/readyz", "127.0.0.1", None).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(resp).await;
        assert_eq!(
            body,
            json!({"status": "not_ready", "reason": "draining"}),
            "{body}"
        );
        let resp = request(state, "GET", "/healthz", "127.0.0.1", None).await;
        assert_eq!(resp.status(), StatusCode::OK, "live through drain");
    }

    /// The probes are unauthenticated even when keyed, so
    /// on a loopback bind they keep the DNS-rebinding Host
    /// allowlist keyed surfaces are exempt from; a
    /// non-loopback bind serves them under any Host, like
    /// every other surface there.
    #[tokio::test]
    async fn probes_keep_host_guard_when_keyed() {
        let state = keyed_state("127.0.0.1").await;
        for path in ["/health/live", "/healthz", "/health/ready", "/readyz"] {
            let resp = request(state.clone(), "GET", path, "evil.example", None).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            let body = body_json(resp).await;
            assert_eq!(body["error"]["code"], "host_not_allowed", "{path}: {body}");
            let resp = request(state.clone(), "GET", path, "localhost:20128", None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path} loopback Host");
        }
        let lan = keyed_state("0.0.0.0").await;
        let resp = request(lan, "GET", "/health/ready", "router.lan:20128", None).await;
        assert_eq!(resp.status(), StatusCode::OK, "non-loopback bind");
    }

    /// Models retrieve returns exactly the listing entry —
    /// concrete slash id, percent-encoded slash, combo, and
    /// auto model alike — 404s honestly for anything the
    /// listing does not show, and shares the listing's
    /// read-only auth (inference or admin key; neither
    /// learns whether an id exists).
    #[tokio::test]
    async fn models_retrieve_matches_listing_and_auth_parity() {
        let state = keyed_state("127.0.0.1").await;
        let listing = body_json(
            request(
                state.clone(),
                "GET",
                "/v1/models",
                "127.0.0.1",
                Some("inference-secret"),
            )
            .await,
        )
        .await;
        let entry = |id: &str| {
            listing["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} listed in {listing}"))
                .clone()
        };
        for (path, id) in [
            ("/v1/models/p/m", "p/m"),
            ("/v1/models/p%2Fm", "p/m"),
            ("/v1/models/resilient", "resilient"),
            ("/v1/models/auto/fast", "auto/fast"),
        ] {
            let resp = request(
                state.clone(),
                "GET",
                path,
                "127.0.0.1",
                Some("inference-secret"),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(body_json(resp).await, entry(id), "{path} == listing entry");
        }
        // Admin key: read-only parity with the listing.
        let resp = request(
            state.clone(),
            "GET",
            "/v1/models/p/m",
            "127.0.0.1",
            Some("admin-secret"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "admin key retrieves");
        // No key / wrong key: 401, hit or miss alike.
        for (path, key) in [
            ("/v1/models/p/m", None),
            ("/v1/models/nope/m", None),
            ("/v1/models/p/m", Some("wrong-secret")),
        ] {
            let resp = request(state.clone(), "GET", path, "127.0.0.1", key).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{path} key={key:?}"
            );
        }
        // Unknown id: honest OpenAI-shaped 404.
        let resp = request(
            state.clone(),
            "GET",
            "/v1/models/nope/m",
            "127.0.0.1",
            Some("inference-secret"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert_eq!(body["error"]["code"], "model_not_found", "{body}");
        assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
        assert!(body["error"]["param"].is_null(), "{body}");
        // Whatever the listing does not show 404s — the bare
        // upstream id is not an advertised entry.
        if !listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "m")
        {
            let resp = request(
                state,
                "GET",
                "/v1/models/m",
                "127.0.0.1",
                Some("inference-secret"),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "unlisted bare id");
        }
    }

    /// The image healthcheck probes readiness, not the
    /// keyed listing, with a tool the image installs.
    #[test]
    fn dockerfile_healthcheck_uses_readiness_probe() {
        let dockerfile = include_str!("../../../Dockerfile");
        assert!(dockerfile.contains("HEALTHCHECK"), "healthcheck declared");
        assert!(
            dockerfile.contains("curl -fsS http://127.0.0.1:20128/health/ready"),
            "healthcheck must curl the unauthenticated readiness probe"
        );
        assert!(
            !dockerfile.contains("20128/v1/models"),
            "healthcheck must not curl the keyed model listing"
        );
        assert!(
            dockerfile.contains("ca-certificates curl"),
            "curl must stay installed in the runtime image"
        );
    }
}

#[cfg(test)]
mod wave63_models_rate_tests {
    use super::*;

    /// Wave 63 audit: the persisted-rate overlay judged
    /// `free` and the advertised prompt price from the raw
    /// token sides only. A unit-only rate (per-image) read
    /// free and passed `?free=true`; a stated cache-creation
    /// side above the prompt rate was hidden from the
    /// advertised price the filters judge.
    #[tokio::test]
    async fn persisted_unit_and_cache_sides_advertise_honestly() {
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_discover_proxies = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers.models]]\nid = \"n\"\n",
        )
        .expect("fixture config");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state
            .backend
            .set_rate(
                "p/m",
                vibe_router_storage::Rates {
                    image_micros: Some(40_000),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        state
            .backend
            .set_rate(
                "p/n",
                vibe_router_storage::Rates {
                    prompt_micros: 1_000_000,
                    completion_micros: 2_000_000,
                    cache_creation_micros: Some(3_000_000),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let data = models_data(&state, &ModelFilters::default())
            .await
            .expect("listing builds");
        let entry = |id: &str| {
            data.iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} listed in {data:?}"))
                .clone()
        };
        assert_eq!(entry("p/m")["free"], false, "unit-only rate is not free");
        assert_eq!(
            entry("p/n")["price_micros"]["prompt"],
            3_000_000,
            "cache-creation side is the effective input price"
        );
        assert_eq!(entry("p/n")["price_micros"]["completion"], 2_000_000);
        assert_eq!(entry("p/n")["free"], false);

        let free_only = ModelFilters::parse(Some("free=true")).unwrap();
        let data = models_data(&state, &free_only)
            .await
            .expect("listing builds");
        assert!(
            !data.iter().any(|m| m["id"] == "p/m"),
            "unit-priced model excluded by free=true: {data:?}"
        );
    }
}

#[cfg(test)]
mod batch3_tests {
    use super::*;

    async fn state_from(toml: &str) -> Arc<AppState> {
        let cfg = vibe_router_config::AppConfig::parse_str(toml).expect("fixture config");
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    const EMPTY: &str = "[storage]\nsqlite_path = \"\"\n";

    #[test]
    fn admin_inputs_deny_unknown_fields() {
        // A typo'd field used to be silently dropped while the
        // create reported success with defaults.
        assert!(serde_json::from_value::<ProviderInput>(
            json!({"id": "p", "base_url": "https://x.test", "modells": []})
        )
        .is_err());
        assert!(serde_json::from_value::<ComboInput>(
            json!({"name": "c", "models": ["a/b"], "model": []})
        )
        .is_err());
        assert!(serde_json::from_value::<AliasInput>(
            json!({"alias": "a", "target": "b", "targte": "c"})
        )
        .is_err());
        assert!(serde_json::from_value::<RateInput>(
            json!({"model": "a/b", "prompt_micros": 1, "completion_micros": 2, "promt_micros": 3})
        )
        .is_err());
        assert!(serde_json::from_value::<ProxyInput>(
            json!({"id": "p", "url": "https://x.test", "tag": "direct", "weigth": 2})
        )
        .is_err());
        // Nested model inputs too.
        assert!(serde_json::from_value::<ProviderInput>(json!({
            "id": "p", "base_url": "https://x.test",
            "models": [{"id": "m", "contex": 10}]
        }))
        .is_err());
    }

    #[test]
    fn record_for_threads_cache_tokens_and_disconnect_books_zero() {
        // Regression (audit): core Usage carried cache tokens but
        // the booked record dropped them, so pricing charged the
        // full prompt rate on cache-heavy traffic. Every booking
        // path goes through record_for (success, stream, error,
        // disconnect), so threading here threads everywhere; the
        // zero-usage paths book zero cache tokens.
        let usage = vibe_router_core::Usage::reported_with_cache(1_000, 50, 100, 800);
        let request_id = "vr_0123456789abcdef0123456789abcdef";
        for (status, streamed) in [(200, false), (200, true), (502, true)] {
            let rec = record_for(
                "paid/m",
                &Candidate::direct("paid/m"),
                "paid",
                status,
                streamed,
                &usage,
                Instant::now(),
                0,
                None,
                request_id,
                Some("4bf92f3577b34da6a3ce929d0e0e4736"),
                Some(&["env=prod".to_string()]),
            );
            assert_eq!(rec.prompt_tokens, 1_000);
            assert_eq!(
                rec.trace_id.as_deref(),
                Some("4bf92f3577b34da6a3ce929d0e0e4736")
            );
            assert_eq!(rec.request_id.as_deref(), Some(request_id));
            assert_eq!(
                rec.tags.as_deref(),
                Some(["env=prod".to_string()].as_slice()),
                "tags book on the row beside the trace id"
            );
            assert_eq!(rec.cache_read_input_tokens, 800);
            assert_eq!(rec.cache_creation_input_tokens, 100);
        }
        // Disconnect (499) and routed-error rows book the default
        // zero usage, cache included.
        let rec = record_for(
            "paid/m",
            &Candidate::direct("paid/m"),
            "",
            499,
            true,
            &vibe_router_core::Usage::default(),
            Instant::now(),
            0,
            None,
            request_id,
            None,
            None,
        );
        assert_eq!(rec.trace_id, None, "untraced books NULL");
        assert_eq!(rec.tags, None, "untagged books NULL");
        assert_eq!(rec.cache_read_input_tokens, 0);
        assert_eq!(rec.cache_creation_input_tokens, 0);
    }

    #[tokio::test]
    async fn usage_totals_recent_and_status_carry_cache_tokens() {
        // Additive JSON: storage Totals/UsageRecord carried the
        // prompt-cache subsets and /api/costs exposed them, but
        // /api/usage/totals, /api/usage/recent, and the /api/status
        // totals object omitted them, so the dashboard could not
        // show per-request cache tokens. Same field names as
        // /api/costs metrics/lines.
        let state = state_from(EMPTY).await;
        let rec = vibe_router_storage::UsageRecord {
            requested_model: "paid/m".into(),
            served_model: "paid/m".into(),
            provider: "paid".into(),
            status: 200,
            prompt_tokens: 1_000,
            completion_tokens: 50,
            cache_read_input_tokens: 800,
            cache_creation_input_tokens: 100,
            ..Default::default()
        };
        // Unpriced (no rate for paid/m): cost unknown (`None`,
        // wave 33 audit M2), but the row is still recorded —
        // the totals/recent/status asserts below prove it.
        assert!(state.record_usage(rec).await.is_none());

        let totals = body_json(
            api_usage_totals(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
        )
        .await;
        assert_eq!(totals["prompt_tokens"], 1_000, "{totals}");
        assert_eq!(totals["cache_read_input_tokens"], 800, "{totals}");
        assert_eq!(totals["cache_creation_input_tokens"], 100, "{totals}");

        let recent =
            body_json(api_usage_recent(State(state.clone()), EnvelopeQuery(Vec::new())).await)
                .await;
        let rows = recent.as_array().expect("recent rows array");
        assert_eq!(rows.len(), 1, "{recent}");
        assert_eq!(rows[0]["cache_read_input_tokens"], 800, "{recent}");
        assert_eq!(rows[0]["cache_creation_input_tokens"], 100, "{recent}");

        let status =
            body_json(api_status(State(state), OriginalUri(Uri::from_static("/"))).await).await;
        assert_eq!(status["totals"]["cache_read_input_tokens"], 800, "{status}");
        assert_eq!(
            status["totals"]["cache_creation_input_tokens"], 100,
            "{status}"
        );
    }

    #[test]
    fn rate_input_cache_rates_optional_and_view_shows_only_stated() {
        // Absent cache rates stay absent (multiplier pricing);
        // stated ones parse; the rates view shows stated cache
        // rates only, never a derived figure as a stated price.
        let plain: RateInput = serde_json::from_value(
            json!({"model": "a/b", "prompt_micros": 1, "completion_micros": 2}),
        )
        .unwrap();
        assert_eq!(plain.cache_read_micros, None);
        assert_eq!(plain.cache_creation_micros, None);
        assert_eq!(plain.image_micros, None);
        assert_eq!(plain.speech_char_micros, None);
        assert_eq!(plain.transcription_second_micros, None);
        assert_eq!(plain.search_unit_micros, None);
        let stated: RateInput = serde_json::from_value(json!({
            "model": "a/b", "prompt_micros": 1, "completion_micros": 2,
            "cache_read_micros": 0, "cache_creation_micros": 3,
            "image_micros": 40_000, "speech_char_micros": 15_000_000,
            "transcription_second_micros": 100, "search_unit_micros": 0
        }))
        .unwrap();
        assert_eq!(stated.cache_read_micros, Some(0));
        assert_eq!(stated.cache_creation_micros, Some(3));
        assert_eq!(stated.image_micros, Some(40_000));
        assert_eq!(stated.speech_char_micros, Some(15_000_000));
        assert_eq!(stated.transcription_second_micros, Some(100));
        assert_eq!(stated.search_unit_micros, Some(0));

        let view = rate_json(Some(vibe_router_storage::Rates {
            prompt_micros: 10,
            completion_micros: 20,
            ..Default::default()
        }));
        assert!(view.get("cache_read_micros").is_none(), "{view}");
        assert!(view.get("image_micros").is_none(), "{view}");
        let view = rate_json(Some(vibe_router_storage::Rates {
            prompt_micros: 10,
            completion_micros: 20,
            cache_read_micros: Some(1),
            cache_creation_micros: None,
            image_micros: Some(40_000),
            search_unit_micros: Some(0),
            ..Default::default()
        }));
        assert_eq!(view["cache_read_micros"], 1);
        assert!(view.get("cache_creation_micros").is_none(), "{view}");
        assert_eq!(view["image_micros"], 40_000);
        assert_eq!(view["search_unit_micros"], 0);
        assert!(view.get("speech_char_micros").is_none(), "{view}");
    }

    #[tokio::test]
    async fn provider_create_validation_parity_with_config() {
        let state = state_from(EMPTY).await;
        let cases: Vec<Value> = vec![
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "headers": [["bad header", "v"]]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "headers": [["x-a", "a\u{1}b"]]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "key_strategy": "roundrobin"}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "auth_scheme": "bad header!"}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": ""}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": "m"}, {"id": "m"}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": "my model"}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": "m", "effort_levels": ["turbo"]}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": "m", "tier": "strongg"}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": "m", "quality_score": 1.7}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "models": [{"id": "m", "context": 0}]}),
            json!({"id": "p", "base_url": "https://93.184.216.34/v1",
                   "billing": "free"}),
            json!({"id": "p", "base_url": "not a url"}),
            json!({"id": "new-provider"}),
        ];
        for case in cases {
            let input: ProviderInput = serde_json::from_value(case.clone()).unwrap();
            let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {case}");
        }
    }

    #[tokio::test]
    async fn disable_only_update_preserves_models_and_keys() {
        let state = state_from(EMPTY).await;
        let create: ProviderInput = serde_json::from_value(json!({
            "id": "dyn",
            "base_url": "https://user:pass@93.184.216.34/v1",
            "api_keys": ["sk-one", "sk-two"],
            "models": [{"id": "m1", "name": "Model One", "context": 1000}]
        }))
        .unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(create)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        // Effective state echoed, credentials redacted/counted.
        assert_eq!(body["provider"]["key_count"], 2);
        assert_eq!(body["provider"]["models"][0]["id"], "m1");
        assert!(
            !body.to_string().contains("pass@"),
            "userinfo redacted in echo: {body}"
        );
        assert!(!body.to_string().contains("sk-one"), "keys never echoed");

        // Disable-only update: no base_url/models/keys supplied.
        let disable: ProviderInput =
            serde_json::from_value(json!({"id": "dyn", "enabled": false})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(disable)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["enabled"], false);
        assert_eq!(
            body["provider"]["models"][0]["id"], "m1",
            "models preserved: {body}"
        );
        assert_eq!(body["provider"]["key_count"], 2, "keys preserved");
        let stored = state.store.list_providers().unwrap();
        let rp = stored.iter().find(|p| p.id == "dyn").unwrap();
        assert_eq!(rp.models.len(), 1);
        assert_eq!(rp.api_keys.len(), 2);
        assert_eq!(rp.enabled, Some(false));
        assert!(
            state.registry.provider("dyn").is_none(),
            "disabled: not serving"
        );

        // Explicit empty models clears (distinguishable from omitted).
        let clear: ProviderInput =
            serde_json::from_value(json!({"id": "dyn", "models": [], "enabled": true})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(clear)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let stored = state.store.list_providers().unwrap();
        assert!(stored
            .iter()
            .find(|p| p.id == "dyn")
            .unwrap()
            .models
            .is_empty());
    }

    #[tokio::test]
    async fn provider_billing_subscription_round_trips() {
        let state = state_from(EMPTY).await;
        let create: ProviderInput = serde_json::from_value(json!({
            "id": "subco",
            "base_url": "https://93.184.216.34/v1",
            "billing": "subscription",
            "models": [{"id": "m1"}]
        }))
        .unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(create)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["provider"]["billing"], "subscription", "{body}");
        // Persisted and live in the registry (auto/tiered input).
        let stored = state.store.list_providers().unwrap();
        assert_eq!(
            stored
                .iter()
                .find(|p| p.id == "subco")
                .unwrap()
                .billing
                .as_deref(),
            Some("subscription")
        );
        assert_eq!(
            state.registry.provider("subco").unwrap().billing,
            Some(vibe_router_config::ProviderBilling::Subscription)
        );
        assert_eq!(
            state.registry.combo("auto/tiered").unwrap().models,
            vec!["subco/m1".to_string()]
        );

        // Omitted on update preserves; explicit null clears.
        let update: ProviderInput =
            serde_json::from_value(json!({"id": "subco", "enabled": true})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(update)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(body_json(resp).await["provider"]["billing"], "subscription");
        let clear: ProviderInput =
            serde_json::from_value(json!({"id": "subco", "billing": null})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(clear)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert!(body_json(resp).await["provider"]["billing"].is_null());
        assert!(state.registry.provider("subco").unwrap().billing.is_none());
    }

    #[tokio::test]
    async fn provider_data_policy_round_trips_and_validates() {
        // Wave 39 batch B: data_policy on the provider API at
        // config parity — persisted, live in the registry,
        // omitted-preserves / null-clears, malformed = 400.
        let state = state_from(EMPTY).await;
        let create: ProviderInput = serde_json::from_value(json!({
            "id": "zdrco",
            "base_url": "https://93.184.216.34/v1",
            "data_policy": {
                "training": false,
                "retention": "zero",
                "regions": ["EU"],
                "as_of": "2026-12-19"
            },
            "models": [{"id": "m1"}]
        }))
        .unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(create)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["provider"]["data_policy"]["training"], false, "{body}");
        assert_eq!(body["provider"]["data_policy"]["retention"], "zero");
        assert_eq!(
            body["provider"]["data_policy"]["regions"],
            json!(["eu"]),
            "regions normalized: {body}"
        );
        let live = state.registry.provider("zdrco").unwrap();
        assert_eq!(
            live.data_policy.as_deref().and_then(|p| p.training),
            Some(false)
        );
        let stored = state.store.list_providers().unwrap();
        assert!(
            stored
                .iter()
                .find(|p| p.id == "zdrco")
                .unwrap()
                .data_policy
                .is_some(),
            "persisted in the provider payload"
        );

        // Omitted preserves; explicit null clears to unknown.
        let update: ProviderInput =
            serde_json::from_value(json!({"id": "zdrco", "enabled": true})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(update)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(
            body_json(resp).await["provider"]["data_policy"]["retention"],
            "zero"
        );
        let clear: ProviderInput =
            serde_json::from_value(json!({"id": "zdrco", "data_policy": null})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(clear)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert!(body_json(resp).await["provider"]["data_policy"].is_null());
        assert!(state
            .registry
            .provider("zdrco")
            .unwrap()
            .data_policy
            .is_none());

        // Malformed declarations reject at config parity.
        for bad in [
            json!({"training": false, "retention": "forever"}),
            json!({"training": false, "private": true}),
            json!({"retention": "zero", "retention_days": 30}),
            json!({"regions": []}),
        ] {
            let input: ProviderInput = serde_json::from_value(json!({
                "id": "badco",
                "base_url": "https://93.184.216.34/v1",
                "data_policy": bad,
                "models": [{"id": "m1"}]
            }))
            .unwrap();
            let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {bad}");
        }
    }

    #[tokio::test]
    async fn delete_honesty_404_409_and_disable_memory() {
        let state = state_from(EMPTY).await;
        // Nonexistent: 404 across the admin surface.
        assert_eq!(
            api_provider_delete(State(state.clone()), EnvelopePath("nope".into()))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            api_combo_delete(State(state.clone()), EnvelopePath("nope".into()))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            api_alias_delete(State(state.clone()), EnvelopePath("nope".into()))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            api_proxy_delete(State(state.clone()), EnvelopePath("nope".into()))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );

        // Catalog/discovery-owned provider: live in registry, not
        // stored. 409, registration untouched, disable memory kept.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[[providers]]\nid = \"cat\"\nbase_url = \"https://93.184.216.34/v1\"\n",
        )
        .unwrap();
        state
            .registry
            .set_runtime_provider(vibe_router_providers::build_provider(&cfg.providers[0]));
        state.registry.set_provider_disabled("cat", true);
        let resp = api_provider_delete(State(state.clone()), EnvelopePath("cat".into())).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(
            state.registry.is_provider_disabled("cat"),
            "409 delete must not clear disable memory"
        );
        assert!(
            state
                .registry
                .runtime_provider_ids()
                .contains(&"cat".to_string()),
            "409 delete must not remove the registration"
        );

        // Catalog combo (daily-free shape): runtime layer, not stored.
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "daily-free",
                vec!["cat/m".into()],
            ));
        assert_eq!(
            api_combo_delete(State(state.clone()), EnvelopePath("daily-free".into()))
                .await
                .status(),
            StatusCode::CONFLICT
        );

        // Catalog alias: registry-only.
        state.registry.set_alias("free", "daily-free");
        assert_eq!(
            api_alias_delete(State(state.clone()), EnvelopePath("free".into()))
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn shadow_combo_origin_is_truthful() {
        let state = state_from(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\"]\n",
        )
        .await;
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new("chain", vec!["p/m".into()]));
        let resp = api_combos(State(state.clone()), OriginalUri(Uri::from_static("/"))).await;
        let body = body_json(resp).await;
        let chain = body
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "chain")
            .unwrap();
        assert_eq!(chain["origin"], "runtime");
        assert_eq!(chain["shadowed_file"], true);
        assert_eq!(chain["from_file"], false);
    }

    #[tokio::test]
    async fn base_url_userinfo_redacted_on_status_and_providers() {
        let state = state_from(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://user:secretpass@93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"Em\"\n",
        )
        .await;
        for resp in [
            api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
            api_providers(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
        ] {
            let body = body_json(resp).await;
            assert!(
                !body.to_string().contains("secretpass"),
                "userinfo must not echo: {body}"
            );
            assert!(body.to_string().contains("***@"), "{body}");
        }
        // models_tracked counts registry models: the one declared
        // model plus the five generated auto models.
        let body =
            body_json(api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        assert_eq!(body["models_tracked"], 6);
    }

    #[tokio::test]
    async fn models_created_stable_and_name_surfaced() {
        let state = state_from(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"Em Model\"\n",
        )
        .await;
        let first = body_json(
            models(
                State(state.clone()),
                axum::http::HeaderMap::new(),
                OriginalUri("/v1/models".parse().unwrap()),
            )
            .await,
        )
        .await;
        let second = body_json(
            models(
                State(state.clone()),
                axum::http::HeaderMap::new(),
                OriginalUri("/v1/models".parse().unwrap()),
            )
            .await,
        )
        .await;
        // The declared model (the generated auto models sort
        // ahead of it in the list).
        let entry = |v: &Value| {
            v["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == "p/m")
                .expect("p/m listed")
                .clone()
        };
        assert_eq!(entry(&first)["created"], entry(&second)["created"]);
        assert_eq!(
            entry(&first)["created"].as_u64().unwrap(),
            state.started_at_unix
        );
        assert_eq!(entry(&first)["name"], "Em Model");
    }

    #[tokio::test]
    async fn assignment_empty_registry_invents_no_default_model() {
        let state = state_from(EMPTY).await;
        let resp = crate::assignment::get_assignment(
            State(state.clone()),
            axum::extract::OriginalUri("/v1/assignment".parse().unwrap()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let body = body_json(resp).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert!(body["roles"][role]["model"].is_null(), "{role}: {body}");
            assert_eq!(body["roles"][role]["status"], "unavailable", "{role}");
            assert!(body["roles"][role]["context_window"].is_null(), "{role}");
        }
        assert_eq!(body["offline_fallback_recommended"], true);
    }

    #[tokio::test]
    async fn assignment_context_default_is_marked() {
        let state = state_from(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"Em\"\n",
        )
        .await;
        let resp = crate::assignment::get_assignment(
            State(state.clone()),
            axum::extract::OriginalUri("/v1/assignment".parse().unwrap()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let body = body_json(resp).await;
        assert_eq!(body["roles"]["boss"]["model"], "p/m");
        assert_eq!(body["roles"]["boss"]["name"], "Em");
        assert_eq!(body["roles"]["boss"]["context_window"], 131072);
        assert_eq!(body["roles"]["boss"]["context_window_defaulted"], true);
        assert_eq!(body["roles"]["code"]["context_window_defaulted"], true);
    }

    #[tokio::test]
    async fn providers_health_degraded_after_503_not_healthy() {
        // Rehearsal finding: a provider that just 503'd (one
        // consecutive failure, circuit closed) reported model
        // health "healthy" on /api/providers. While its
        // cooldown runs it is "cooling"; the health-crate test
        // covers the post-cooldown "degraded" word. Either way
        // it must never read "healthy" without a success.
        let state = state_from(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .await;
        // No traffic yet: unknown, not healthy.
        let body = body_json(
            api_providers(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
        )
        .await;
        assert_eq!(body[0]["models"][0]["health"], "unknown", "{body}");
        state
            .health
            .record("p/m", vibe_router_core::Outcome::fallback(503));
        let body = body_json(
            api_providers(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
        )
        .await;
        assert_eq!(body[0]["models"][0]["health"], "cooling", "{body}");
        state.health.clear("p/m");
        let body =
            body_json(api_providers(State(state), OriginalUri(Uri::from_static("/"))).await).await;
        assert_eq!(
            body[0]["models"][0]["health"], "degraded",
            "cooldown cleared, failure still freshest verdict: {body}"
        );
    }

    #[tokio::test]
    async fn aggregates_costs_totals_are_ttl_cached() {
        // Fill each cache, then break storage: within the TTL the
        // cached answer must still serve (proving no rescan).
        let mut state = AppState::build(
            &vibe_router_config::AppConfig::parse_str(EMPTY).unwrap(),
            None,
        )
        .await
        .unwrap();
        let aggregates = state.model_aggregates_cached().await.unwrap();
        assert!(aggregates.is_empty());
        let _ = state.costs_cached().await.unwrap();
        let _ = state.totals_cached().await.unwrap();
        state.backend = Arc::new(super::storage_error_tests::FailingBackend);
        state.store = Arc::new(super::storage_error_tests::FailingStore);
        let state = Arc::new(state);
        assert!(
            state.model_aggregates_cached().await.is_ok(),
            "aggregates cached"
        );
        assert!(state.costs_cached().await.is_ok(), "costs cached");
        assert!(state.totals_cached().await.is_ok(), "totals cached");
    }

    #[test]
    fn auth_keys_trimmed_like_cli() {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.server.api_keys = vec!["  sk-spaced  ".into()];
        cfg.server.admin_keys = vec!["\tsk-admin ".into()];
        let auth = crate::state::Auth::from_config(&cfg).unwrap();
        assert!(auth.verify(Some("sk-spaced")));
        let admin = crate::state::Auth::from_admin_config(&cfg)
            .unwrap()
            .unwrap();
        assert!(admin.verify(Some("sk-admin")));
    }
    #[tokio::test]
    async fn anthropic_stream_heartbeat_keepalive_and_terminal_intact() {
        // Same idle-gap contract as the OpenAI relay: SSE comment
        // keep-alives during the pause (not synthetic ping events),
        // terminal message_stop intact, usage unaffected.
        let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
        tokio::spawn(async move {
            let chunk = r#"{"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#;
            let _ = etx
                .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let _ = etx
                .send(vibe_router_core::StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#
                        .into(),
                ))
                .await;
            let _ = etx
                .send(vibe_router_core::StreamEvent::Chunk(
                    r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#.into(),
                ))
                .await;
            let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            frames
        });
        let (completed, disconnected, usage, _recorded, _truncated, ..) = anthropic_stream_task(
            erx,
            "claude-test",
            Vec::new(),
            tx,
            std::time::Duration::from_millis(20),
            None,
        )
        .await;
        assert!(!disconnected);
        let frames = tokio::time::timeout(std::time::Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        assert!(completed, "{frames:?}");
        assert_eq!(usage, vibe_router_core::Usage::reported(3, 1));
        let keepalives = frames
            .iter()
            .filter(|f| f.as_str() == ": keep-alive\n\n")
            .count();
        assert!(
            keepalives >= 2,
            "idle gap must yield keep-alives: {frames:?}"
        );
        assert!(
            frames.iter().any(|f| f.contains("message_stop")),
            "terminal event intact: {frames:?}"
        );
        assert!(
            !frames.iter().any(|f| f.contains("event: ping")),
            "no synthetic ping events: {frames:?}"
        );
    }

    #[tokio::test]
    async fn held_terminal_heartbeat_parity_anthropic_and_responses() {
        // Wave 76 audit: the OpenAI relay heartbeats while
        // the terminal usage chunk is held for the cost
        // resolver; Anthropic/Responses awaited the resolver
        // in silence, so a slow store could idle-timeout the
        // client at the very end. Both must keep-alive
        // through the hold and still deliver the held
        // terminal event with the recorded cost.
        let slow_resolver = || -> sse::CostResolver {
            Box::new(|_info| {
                Box::pin(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    Some(42)
                })
            })
        };
        let chunks = [
            r#"{"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
            r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
        ];
        // Anthropic surface.
        {
            let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
            tokio::spawn(async move {
                for chunk in chunks {
                    let _ = etx
                        .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                        .await;
                }
                let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
            let collector = tokio::spawn(async move {
                let mut frames = Vec::new();
                while let Some(bytes) = rx.recv().await {
                    frames.push(String::from_utf8_lossy(&bytes).into_owned());
                }
                frames
            });
            let (completed, disconnected, _usage, recorded, _truncated, ..) =
                anthropic_stream_task(
                    erx,
                    "claude-test",
                    Vec::new(),
                    tx,
                    std::time::Duration::from_millis(20),
                    Some(slow_resolver()),
                )
                .await;
            let frames = collector.await.expect("collector ok");
            assert!(completed && !disconnected && recorded, "{frames:?}");
            let keepalives = frames
                .iter()
                .filter(|f| f.as_str() == ": keep-alive\n\n")
                .count();
            assert!(
                keepalives >= 2,
                "anthropic held terminal must heartbeat: {frames:?}"
            );
            assert!(
                frames.iter().any(|f| f.contains("\"cost_micros\":42")),
                "held message_delta carries recorded cost: {frames:?}"
            );
            assert!(
                frames.iter().any(|f| f.contains("message_stop")),
                "terminal intact: {frames:?}"
            );
        }
        // Responses surface.
        {
            let (_body, ctx) = vibe_router_translate::responses_to_openai_request(
                &serde_json::json!({"model": "m", "input": "hi", "stream": true}),
            )
            .expect("responses request translates");
            let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
            tokio::spawn(async move {
                for chunk in chunks {
                    let _ = etx
                        .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                        .await;
                }
                let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
            let collector = tokio::spawn(async move {
                let mut frames = Vec::new();
                while let Some(bytes) = rx.recv().await {
                    frames.push(String::from_utf8_lossy(&bytes).into_owned());
                }
                frames
            });
            let (completed, disconnected, _usage, recorded, _truncated, ..) =
                responses_stream_task(
                    erx,
                    ctx,
                    tx,
                    std::time::Duration::from_millis(20),
                    Some(slow_resolver()),
                )
                .await;
            let frames = collector.await.expect("collector ok");
            assert!(completed && !disconnected && recorded, "{frames:?}");
            let keepalives = frames
                .iter()
                .filter(|f| f.as_str() == ": keep-alive\n\n")
                .count();
            assert!(
                keepalives >= 2,
                "responses held terminal must heartbeat: {frames:?}"
            );
            assert!(
                frames.iter().any(|f| f.contains("\"cost_micros\":42")),
                "held response.completed carries recorded cost: {frames:?}"
            );
        }
    }

    #[tokio::test]
    async fn post_finish_frames_ignored_booked_usage_is_terminal_shown() {
        // Wave 79 audit: content+finish stop+usage, then
        // more content, finish length+usage 999, Done.
        // Anthropic/Responses dropped the content and
        // showed the first usage but booked (and priced)
        // the last. Post-terminal frames are ignored
        // whole; booked usage equals terminal usage shown.
        let chunks = [
            r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
            r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"POST"},"finish_reason":null}]}"#,
            r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"length"}],"usage":{"prompt_tokens":999,"completion_tokens":999}}"#,
        ];
        // Anthropic surface.
        {
            let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
            tokio::spawn(async move {
                for chunk in chunks {
                    let _ = etx
                        .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                        .await;
                }
                let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
            let collector = tokio::spawn(async move {
                let mut frames = Vec::new();
                while let Some(bytes) = rx.recv().await {
                    frames.push(String::from_utf8_lossy(&bytes).into_owned());
                }
                frames
            });
            let (completed, disconnected, usage, ..) = anthropic_stream_task(
                erx,
                "claude-test",
                Vec::new(),
                tx,
                std::time::Duration::from_millis(20),
                None,
            )
            .await;
            let frames = collector.await.expect("collector ok");
            assert!(completed && !disconnected, "{frames:?}");
            assert_eq!(usage, vibe_router_core::Usage::reported(3, 1));
            assert!(
                !frames
                    .iter()
                    .any(|f| f.contains("POST") || f.contains("999")),
                "{frames:?}"
            );
        }
        // Responses surface.
        {
            let (_body, ctx) = vibe_router_translate::responses_to_openai_request(
                &serde_json::json!({"model": "m", "input": "hi", "stream": true}),
            )
            .expect("responses request translates");
            let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
            tokio::spawn(async move {
                for chunk in chunks {
                    let _ = etx
                        .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                        .await;
                }
                let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
            let collector = tokio::spawn(async move {
                let mut frames = Vec::new();
                while let Some(bytes) = rx.recv().await {
                    frames.push(String::from_utf8_lossy(&bytes).into_owned());
                }
                frames
            });
            let (completed, disconnected, usage, ..) =
                responses_stream_task(erx, ctx, tx, std::time::Duration::from_millis(20), None)
                    .await;
            let frames = collector.await.expect("collector ok");
            assert!(completed && !disconnected, "{frames:?}");
            assert_eq!(usage, vibe_router_core::Usage::reported(3, 1));
            assert!(
                !frames
                    .iter()
                    .any(|f| f.contains("POST") || f.contains("999")),
                "{frames:?}"
            );
        }
    }

    #[tokio::test]
    async fn anthropic_error_after_finish_is_not_a_clean_completion() {
        // Wave 76 hostile hunt: content, finish, usage, then
        // a typed error. The translator had already finished,
        // so the error vanished and the stream booked a clean
        // completion (the OpenAI relay books the error). The
        // held terminal must not present a clean end, and
        // the verdict must be failure.
        let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
        tokio::spawn(async move {
            for chunk in [
                r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
                r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
                r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
            ] {
                let _ = etx
                    .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                    .await;
            }
            let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            frames
        });
        let resolver: sse::CostResolver = Box::new(|_info| Box::pin(async move { Some(42) }));
        let (completed, disconnected, _usage, _recorded, _truncated, ..) = anthropic_stream_task(
            erx,
            "claude-test",
            Vec::new(),
            tx,
            std::time::Duration::from_millis(20),
            Some(resolver),
        )
        .await;
        let frames = collector.await.expect("collector ok");
        assert!(
            !completed,
            "error after finish must not complete: {frames:?}"
        );
        assert!(!disconnected, "{frames:?}");
        assert!(
            frames.iter().any(|f| f.contains("rate_limit_error")),
            "client sees the typed error, not a clean end: {frames:?}"
        );
    }

    #[tokio::test]
    async fn responses_error_after_finish_is_not_a_clean_completion() {
        // Responses parity with the Anthropic case above:
        // finish + usage held, then a typed error must
        // terminate as response.failed, not response.completed.
        let (_body, ctx) = vibe_router_translate::responses_to_openai_request(
            &serde_json::json!({"model": "m", "input": "hi", "stream": true}),
        )
        .expect("responses request translates");
        let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
        tokio::spawn(async move {
            for chunk in [
                r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
                r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
                r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
            ] {
                let _ = etx
                    .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                    .await;
            }
            let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            frames
        });
        let resolver: sse::CostResolver = Box::new(|_info| Box::pin(async move { Some(42) }));
        let (completed, disconnected, _usage, _recorded, _truncated, error_status) =
            responses_stream_task(
                erx,
                ctx,
                tx,
                std::time::Duration::from_millis(20),
                Some(resolver),
            )
            .await;
        let frames = collector.await.expect("collector ok");
        assert!(
            !completed,
            "error after finish must not complete: {frames:?}"
        );
        assert!(!disconnected, "{frames:?}");
        assert_eq!(error_status, Some(429));
        assert!(
            frames.iter().any(|f| f.contains("response.failed")),
            "client sees the failure terminal: {frames:?}"
        );
        assert!(
            !frames.iter().any(|f| f.contains("response.completed")),
            "no clean terminal after a typed error: {frames:?}"
        );
    }

    #[tokio::test]
    async fn anthropic_idle_disconnect_terminates_promptly() {
        let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(16);
        let producer = tokio::spawn(async move {
            let chunk = r#"{"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#;
            let _ = etx
                .send(vibe_router_core::StreamEvent::Chunk(chunk.into()))
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(etx);
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let task = tokio::spawn(async move {
            anthropic_stream_task(
                erx,
                "claude-test",
                Vec::new(),
                tx,
                std::time::Duration::from_millis(20),
                None,
            )
            .await
        });
        let _first = rx.recv().await.expect("first frame");
        drop(rx);
        let (completed, disconnected, _usage, _recorded, _truncated, ..) =
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .expect("task must terminate promptly on idle disconnect")
                .expect("task ok");
        producer.abort();
        assert!(!completed);
        assert!(disconnected, "idle hang-up books as client_disconnected");
    }

    #[test]
    fn stream_status_distinguishes_client_disconnect() {
        assert_eq!(stream_status(true, false, None), 200);
        assert_eq!(stream_status(true, true, None), 200);
        assert_eq!(stream_status(false, true, Some(429)), 499);
        assert_eq!(stream_status(false, false, None), 502);
        // Wave 76 audit: a typed mid-stream error books its
        // own status, not the generic 502.
        assert_eq!(stream_status(false, false, Some(429)), 429);
        assert_eq!(stream_status(false, false, Some(401)), 401);
    }

    #[test]
    fn sse_headers_disable_proxy_buffering() {
        let mut resp = Response::new(Body::empty());
        attach_sse_headers(&mut resp, "text/event-stream");
        assert_eq!(resp.headers()["x-accel-buffering"], "no");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/event-stream");
    }
}

#[cfg(test)]
mod early_commit_guard_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn dropping_the_guard_aborts_the_route_task() {
        // Regression: dropping a bare JoinHandle detaches the
        // task, so a disconnect during the grace left routing
        // running for a gone client. The guard must abort it.
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let task: RouteTask = tokio::spawn(async move {
            let _set = SetOnDrop(flag);
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            (Err(RouterError::Internal("unreachable".into())), None)
        });
        let guard = RouteTaskGuard {
            task: Some(task),
            booking: None,
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!dropped.load(Ordering::SeqCst), "task still running");
        drop(guard);
        for _ in 0..100 {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "guard drop aborted the route task instead of detaching it"
        );
    }

    async fn guard_state() -> Arc<AppState> {
        let cfg = vibe_router_config::AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n")
            .expect("fixture config");
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    fn booking(state: &Arc<AppState>) -> DisconnectBooking {
        DisconnectBooking {
            state: state.clone(),
            requested_model: "m".into(),
            role: None,
            started: Instant::now(),
            streamed: false,
            operation: "chat",
            request_id: "vr_0123456789abcdef0123456789abcdef".into(),
            trace_id: None,
            tags: Some(vec!["env=prod".into()]),
        }
    }

    #[tokio::test]
    async fn disconnect_guard_books_exactly_one_499_and_disarm_books_none() {
        let state = guard_state().await;
        // Disarmed (terminal row exists): no 499 beside it.
        let mut guard = HandlerDisconnectGuard::armed(booking(&state));
        guard.disarm();
        drop(guard);
        state
            .drain_deferred_records(std::time::Duration::from_secs(5))
            .await
            .expect("drain");
        assert_eq!(state.totals_cached().await.unwrap().requests, 0);

        // Armed drop (handler cancelled): exactly one 499 row,
        // landed by the time the deferred drain returns.
        drop(HandlerDisconnectGuard::armed(booking(&state)));
        state
            .drain_deferred_records(std::time::Duration::from_secs(5))
            .await
            .expect("drain");
        let totals = state.totals_cached().await.unwrap();
        assert_eq!(totals.requests, 1, "exactly one disconnect row");
        assert_eq!(totals.succeeded, 0, "the row is the 499, not a success");
        let rows = state.store.recent(1).unwrap();
        assert_eq!(
            rows[0].record.tags.as_deref(),
            Some(["env=prod".to_string()].as_slice()),
            "the 499 disconnect row carries the request tags"
        );
    }

    #[tokio::test]
    async fn disconnect_booking_is_bounded_by_the_deferred_record_cap() {
        // Regression: guard drops used to spawn a detached task
        // awaiting `record_usage` directly, so a client cycling
        // disconnects against a wedged store accumulated parked
        // tasks without bound (each disconnect freed its
        // concurrency permit). The 499 must ride the bounded
        // deferred path: at the cap it drops (counted) instead
        // of queueing another parked task.
        let state = guard_state().await;
        let semaphore = state.deferred_records_semaphore();
        let _permits = semaphore
            .clone()
            .acquire_many_owned(semaphore.available_permits() as u32)
            .await
            .unwrap();
        drop(HandlerDisconnectGuard::armed(booking(&state)));
        assert_eq!(
            state.deferred_records_dropped_total(),
            1,
            "disconnect row dropped at the deferred bound, not parked unbounded"
        );
    }
}

#[cfg(test)]
mod anthropic_error_type_tests {
    use super::anthropic_error_type;

    #[test]
    fn status_maps_to_anthropic_vocabulary() {
        assert_eq!(anthropic_error_type(400), "invalid_request_error");
        assert_eq!(anthropic_error_type(401), "authentication_error");
        assert_eq!(anthropic_error_type(403), "permission_error");
        assert_eq!(anthropic_error_type(404), "not_found_error");
        assert_eq!(anthropic_error_type(413), "request_too_large");
        assert_eq!(anthropic_error_type(429), "rate_limit_error");
        assert_eq!(anthropic_error_type(529), "overloaded_error");
        assert_eq!(anthropic_error_type(500), "api_error");
        assert_eq!(anthropic_error_type(503), "api_error");
    }
}

#[cfg(test)]
mod second_pass_audit_tests {
    use super::*;
    use tower::ServiceExt as _;

    async fn state_with_keys(api_keys: Vec<String>, admin_keys: Vec<String>) -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.host = "127.0.0.1".to_string();
        cfg.server.api_keys = api_keys;
        cfg.server.admin_keys = admin_keys;
        cfg.server.auto_discover_proxies = false;
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        host: &str,
        key: Option<&str>,
    ) -> Response {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host);
        if let Some(key) = key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        router(state)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    /// HIGH (second-pass audit): admin keys configured but
    /// inference open on a loopback bind. The admin key must not
    /// disable the rebinding guard for the still-open surfaces:
    /// `/v1/*` and the dashboard stay Host-guarded, while keyed
    /// `/api/*` is exempt (the key is its boundary).
    #[tokio::test]
    async fn admin_keys_open_inference_host_guard_is_per_surface() {
        let state = state_with_keys(Vec::new(), vec!["admin-secret".to_string()]).await;

        // Open inference + dashboard under a rebound hostname: 403.
        for path in ["/v1/models", "/v1/assignment", "/", "/app.js"] {
            let resp = request(state.clone(), "GET", path, "evil.example", None).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            let v = body_json(resp).await;
            assert_eq!(v["error"]["code"], "host_not_allowed", "{path}: {v}");
        }
        // Keyed admin surface under the same hostname: the key is
        // the boundary, so it serves (and 401s without the key,
        // not 403).
        let resp = request(
            state.clone(),
            "GET",
            "/api/status",
            "evil.example",
            Some("admin-secret"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "/api/* with admin key");
        let resp = request(state.clone(), "GET", "/api/status", "evil.example", None).await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "/api/* without key"
        );
        // Loopback Host still serves the open surfaces.
        let resp = request(state, "GET", "/v1/models", "127.0.0.1:20140", None).await;
        assert_eq!(resp.status(), StatusCode::OK, "loopback /v1/models");
    }

    /// Query-string credentials in provider/proxy URLs must not
    /// echo on any admin surface (status, providers, proxies,
    /// provider-save echo) — userinfo redaction alone left
    /// `?api_key=...` in the clear.
    #[tokio::test]
    async fn query_string_secrets_not_echoed_on_admin_surface() {
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\n\
             base_url = \"https://user:pass@93.184.216.34/v1?api_key=SECRETQ#frag\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state
            .registry
            .proxies()
            .add(vibe_router_providers::ProxyEntry {
                id: "px".to_string(),
                url: "http://user:pass@93.184.216.35:8080/?api_key=SECRETQ".to_string(),
                tag: vibe_router_providers::ProxyTag::Direct,
                enabled: true,
                weight: 1,
                origin: vibe_router_providers::ProxyOrigin::Stored,
            });
        for resp in [
            api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
            api_providers(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
            api_proxies_list(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
        ] {
            let body = body_json(resp).await;
            let text = body.to_string();
            assert!(!text.contains("SECRETQ"), "query secret echoed: {text}");
            // `api_key=` in query form: the bare word is a
            // legitimate guardrails counter key in status.
            assert!(!text.contains("api_key="), "query echoed: {text}");
            assert!(!text.contains("pass@"), "userinfo echoed: {text}");
        }
        // The provider-save echo takes the same redaction.
        let rp: vibe_router_storage::RuntimeProvider = serde_json::from_value(json!({
            "id": "dyn",
            "base_url": "https://93.184.216.34/v1?api_key=SECRETQ",
        }))
        .expect("runtime provider fixture");
        let echo = provider_echo(&rp, true);
        assert!(
            !echo.to_string().contains("SECRETQ"),
            "provider echo leaked query secret: {echo}"
        );
    }

    /// A malformed query string is an enveloped admin 400, not
    /// axum's plain-text extractor rejection. The production
    /// handler's `HashMap` query is lossy and rarely rejects, so
    /// pin the wrapper itself with a typed query that does.
    #[tokio::test]
    async fn query_extractor_rejection_is_enveloped() {
        #[derive(serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            limit: u32,
        }
        async fn probe(EnvelopeQuery(_): EnvelopeQuery<Probe>) -> &'static str {
            "ok"
        }
        let app = Router::new().route("/api/probe", get(probe));
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/probe?limit=abc&api_key=SECRETQ")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v = body_json(resp).await;
        assert_eq!(v["error"]["code"], "invalid_request", "{v}");
        assert!(
            !v.to_string().contains("SECRETQ"),
            "query must not echo: {v}"
        );

        // And the real endpoint's malformed limit stays enveloped.
        let state = state_with_keys(Vec::new(), Vec::new()).await;
        let resp = request(
            state,
            "GET",
            "/api/usage/recent?limit=%FF",
            "127.0.0.1:20140",
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v = body_json(resp).await;
        assert_eq!(v["error"]["code"], "invalid_request", "{v}");
    }

    /// Percent-encoded lookalikes get the same auth verdict and
    /// envelope as their decoded surface: `/%61pi/...` is an
    /// admin attempt (401 unauthenticated, admin 404 with a key,
    /// never routed), `/%76%31/...` an OpenAI one.
    #[tokio::test]
    async fn percent_encoded_lookalikes_match_surface_verdict() {
        let state = state_with_keys(vec!["secret-key".to_string()], Vec::new()).await;
        for (method, path) in [
            ("GET", "/%61pi/status"),
            ("POST", "/%61pi/cache/purge"),
            ("GET", "//api/status"),
            ("POST", "//api/cache/purge"),
        ] {
            let resp = request(state.clone(), method, path, "127.0.0.1:20140", None).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path} unauthenticated"
            );
        }
        // With a key the lookalike is still not routed: admin 404.
        let resp = request(
            state.clone(),
            "GET",
            "/%61pi/status",
            "127.0.0.1:20140",
            Some("secret-key"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let v = body_json(resp).await;
        assert_eq!(v["error"]["code"], "not_found", "{v}");
        // Encoded /v1 lookalike: OpenAI envelope (param present).
        let resp = request(state, "GET", "/%76%31/nope", "127.0.0.1:20140", None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let v = body_json(resp).await;
        assert_eq!(v["error"]["code"], "not_found", "{v}");
        assert!(v["error"].get("param").is_some(), "openai envelope: {v}");
    }

    /// A client that stops reading must not pin the Anthropic
    /// stream task (and its concurrency permit) forever: the
    /// relay send deadline terminates it as a disconnect.
    #[tokio::test]
    async fn anthropic_stalled_client_terminates_stream_task() {
        let (etx, erx) = tokio::sync::mpsc::channel::<vibe_router_core::StreamEvent>(64);
        tokio::spawn(async move {
            for i in 0..50 {
                let chunk = format!(
                    r#"{{"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{{"index":0,"delta":{{"content":"c{i}"}},"finish_reason":null}}]}}"#
                );
                if etx
                    .send(vibe_router_core::StreamEvent::Chunk(chunk))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = etx.send(vibe_router_core::StreamEvent::Done).await;
        });
        // Capacity 1 and the receiver is held but never read.
        let (tx, _rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let task = tokio::spawn(async move {
            anthropic_stream_task(
                erx,
                "claude-test",
                Vec::new(),
                tx,
                std::time::Duration::from_millis(20),
                None,
            )
            .await
        });
        let (completed, disconnected, _usage, _recorded, _truncated, ..) =
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .expect("stalled client must terminate the stream task")
                .expect("task ok");
        assert!(!completed);
        assert!(disconnected, "stall books as client_disconnected");
    }
}

#[cfg(test)]
mod wave24_admin_tests {
    use super::*;

    async fn state_from(toml: &str) -> Arc<AppState> {
        let cfg = vibe_router_config::AppConfig::parse_str(toml).expect("fixture config");
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    const EMPTY: &str = "[storage]\nsqlite_path = \"\"\n";
    const WITH_MODEL: &str = "[storage]\nsqlite_path = \"\"\n\
        [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
        [[providers.models]]\nid = \"m\"\n";

    async fn post_provider(state: &Arc<AppState>, case: Value) -> Response {
        let input: ProviderInput = serde_json::from_value(case).unwrap();
        api_provider_create(State(state.clone()), AdminJson(input)).await
    }

    /// Wave 24 #2: `BEARER` / ` Bearer ` used to validate (trim +
    /// case-fold) but persist raw, so `provider_from_runtime`
    /// built a custom `BEARER` header and the secret went out
    /// raw with no `Authorization`. The scheme is normalized
    /// before persist; a genuine custom header name is trimmed
    /// but otherwise kept.
    #[tokio::test]
    async fn auth_scheme_bearer_spellings_normalize_before_persist() {
        let state = state_from(EMPTY).await;
        for (id, scheme) in [("p1", "BEARER"), ("p2", " Bearer "), ("p3", "bearer")] {
            let resp = post_provider(
                &state,
                json!({"id": id, "base_url": "https://93.184.216.34/v1",
                       "auth_scheme": scheme, "api_keys": ["k"],
                       "models": [{"id": "m"}]}),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::CREATED, "{scheme:?}");
            let body = body_json(resp).await;
            assert_eq!(
                body["provider"]["auth_scheme"], "Bearer",
                "{scheme:?}: {body}"
            );
            let stored = state.store.list_providers().unwrap();
            let rp = stored.iter().find(|p| p.id == id).unwrap();
            assert_eq!(rp.auth_scheme.as_deref(), Some("Bearer"), "{scheme:?}");
            let serving = state.registry.provider(id).expect("registered");
            assert!(
                matches!(serving.auth, vibe_router_core::Auth::Bearer { .. }),
                "{scheme:?} must serve as Bearer, got {:?}",
                serving.auth
            );
        }
        // Genuine custom header: trimmed, case kept, Header auth.
        let resp = post_provider(
            &state,
            json!({"id": "p4", "base_url": "https://93.184.216.34/v1",
                   "auth_scheme": " X-Api-Key ", "api_keys": ["k"],
                   "models": [{"id": "m"}]}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["provider"]["auth_scheme"], "X-Api-Key", "{body}");
        let serving = state.registry.provider("p4").expect("registered");
        assert!(
            matches!(&serving.auth, vibe_router_core::Auth::Header { name, .. } if name == "X-Api-Key"),
            "custom header kept: {:?}",
            serving.auth
        );
    }

    /// Wave 24 #3: provider-create parity — empty/whitespace/
    /// duplicate keys, empty `auth_secret`, duplicate/reserved/
    /// auth-colliding headers, and over-cap `price_micros` are
    /// 400s, like the config loader. A pinned `Authorization`
    /// header with NO credential stays valid (it IS the
    /// credential mechanism, config parity).
    #[tokio::test]
    async fn provider_create_rejects_bad_keys_headers_and_prices() {
        let state = state_from(EMPTY).await;
        let base = "https://93.184.216.34/v1";
        let over = vibe_router_storage::MAX_RATE_MICROS + 1;
        let cases: Vec<Value> = vec![
            json!({"id": "p", "base_url": base, "api_keys": [""]}),
            json!({"id": "p", "base_url": base, "api_keys": ["  "]}),
            json!({"id": "p", "base_url": base, "api_keys": ["k", "k"]}),
            json!({"id": "p", "base_url": base, "api_keys": ["k", " k "]}),
            json!({"id": "p", "base_url": base, "auth_secret": ""}),
            json!({"id": "p", "base_url": base, "auth_secret": "  "}),
            json!({"id": "p", "base_url": base, "auth_secret": "k", "api_keys": ["k"]}),
            json!({"id": "p", "base_url": base,
                   "headers": [["x-a", "1"], ["X-A", "2"]]}),
            json!({"id": "p", "base_url": base,
                   "headers": [["Content-Type", "application/json"]]}),
            json!({"id": "p", "base_url": base, "headers": [["Host", "x.test"]]}),
            json!({"id": "p", "base_url": base, "headers": [["Content-Length", "3"]]}),
            json!({"id": "p", "base_url": base, "api_keys": ["k"],
                   "headers": [["Authorization", "Bearer pinned"]]}),
            json!({"id": "p", "base_url": base, "auth_scheme": "x-api-key",
                   "api_keys": ["k"], "headers": [["X-Api-Key", "pinned"]]}),
            json!({"id": "p", "base_url": base,
                   "models": [{"id": "m", "price_micros": {"prompt": over, "completion": 1}}]}),
            json!({"id": "p", "base_url": base,
                   "models": [{"id": "m", "price_micros": {"prompt": 1, "completion": over}}]}),
        ];
        for case in cases {
            let resp = post_provider(&state, case.clone()).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {case}");
        }
        // No credential: a pinned Authorization header is the
        // credential mechanism and stays valid (config parity).
        let resp = post_provider(
            &state,
            json!({"id": "pinned", "base_url": base,
                   "headers": [["Authorization", "Bearer pinned"]],
                   "models": [{"id": "m"}]}),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::CREATED,
            "pinned auth header, no key"
        );
    }

    /// Wave 24 #3 (echo): `key_count` is pool-derived, so the
    /// create echo agrees with `GET /api/providers` even when
    /// the stored pool carries entries the pool dedups/drops
    /// (legacy rows: empties, duplicates, `auth_secret` equal
    /// to a pool key echoed 5 for a real pool of 1).
    #[tokio::test]
    async fn provider_echo_key_count_matches_providers_list() {
        let state = state_from(EMPTY).await;
        let resp = post_provider(
            &state,
            json!({"id": "dyn", "base_url": "https://93.184.216.34/v1",
                   "auth_secret": "k1", "api_keys": ["k2", "k3"],
                   "models": [{"id": "m"}]}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        let list = body_json(
            api_providers(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
        )
        .await;
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "dyn")
            .expect("listed");
        assert_eq!(
            body["provider"]["key_count"], listed["key_count"],
            "{body} vs {list}"
        );
        assert_eq!(body["provider"]["key_count"], 3);
        // Pool-derived, not raw: a directly-built echo over a
        // legacy-shaped record counts the real pool.
        let legacy = vibe_router_storage::RuntimeProvider {
            id: "legacy".into(),
            display_name: None,
            base_url: "https://93.184.216.34/v1".into(),
            format: None,
            auth_scheme: None,
            auth_secret: Some("k".into()),
            api_keys: vec!["".into(), " ".into(), "k".into(), "k".into()],
            key_strategy: None,
            headers: Vec::new(),
            models: Vec::new(),
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(true),
            last_health_check: None,
        };
        assert_eq!(provider_echo(&legacy, true)["key_count"], 1);
    }

    /// Wave 24 #5: persistence detail (paths, rusqlite text)
    /// stays off the inference surface; the admin surface keeps
    /// it for the operator.
    #[tokio::test]
    async fn openai_persistence_error_hides_storage_detail() {
        let detail = "/home/op/.local/share/vibe-router.db: rusqlite error: no such table: rates";
        let body = body_json(openai_persistence_error(detail)).await;
        let text = body.to_string();
        assert!(!text.contains("/home/op"), "path leaked: {text}");
        assert!(!text.contains("rusqlite"), "sqlite detail leaked: {text}");
        assert!(!text.contains("no such table"), "sql detail leaked: {text}");
        assert_eq!(body["error"]["code"], "persistence_failed", "{body}");
        // Admin surface may keep the detail.
        let admin = body_json(persistence_error(detail)).await;
        assert!(admin.to_string().contains("rusqlite"), "{admin}");
    }

    /// Wave 24 #6: combo update without `description`
    /// preserves the stored one; explicit `null` clears;
    /// a value replaces.
    #[tokio::test]
    async fn combo_update_preserves_description_on_omit() {
        let state = state_from(WITH_MODEL).await;
        let post = |case: Value| {
            let state = state.clone();
            async move {
                let input: ComboInput = serde_json::from_value(case).unwrap();
                api_combo_create(State(state), AdminJson(input)).await
            }
        };
        let resp = post(json!({"name": "c", "description": "keep me", "models": ["p/m"]})).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        // Omitted: preserved in echo, storage, and registry.
        let resp = post(json!({"name": "c", "models": ["p/m"]})).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["description"], "keep me", "{body}");
        let stored = state.store.list_combos().unwrap();
        assert_eq!(
            stored
                .iter()
                .find(|c| c.name == "c")
                .unwrap()
                .description
                .as_deref(),
            Some("keep me")
        );
        assert_eq!(
            state.registry.combo("c").unwrap().description.as_deref(),
            Some("keep me")
        );
        // Explicit null clears.
        let resp = post(json!({"name": "c", "description": null, "models": ["p/m"]})).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["description"], Value::Null, "{body}");
        // A value replaces.
        let resp = post(json!({"name": "c", "description": "new", "models": ["p/m"]})).await;
        let body = body_json(resp).await;
        assert_eq!(body["description"], "new", "{body}");
    }

    /// Wave 24 #8: `/api/health` zeroes `rpm_used` for
    /// untracked (no configured limit) models, like
    /// `/api/status` and `/v1/models`.
    #[tokio::test]
    async fn api_health_zeroes_rpm_used_without_limit() {
        let state = state_from(WITH_MODEL).await;
        // Unbounded reserve: raw tracker count is 1, limit 0.
        let _ = state.health.reserve("p/m");
        let body =
            body_json(api_health(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        let entry = body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model"] == "p/m")
            .expect("tracked model");
        assert_eq!(entry["rpm_used"], 0, "{entry}");
        assert_eq!(entry["rpm_limit"], Value::Null, "{entry}");
    }

    /// Wave 24 #9 (admin half): control characters in alias /
    /// proxy / combo names and ids are 400s, and the reserved
    /// catalog names cannot be taken by an alias.
    #[tokio::test]
    async fn admin_creates_reject_control_chars_and_reserved_aliases() {
        let state = state_from(WITH_MODEL).await;
        for case in [
            json!({"alias": "evil\u{1b}[2J", "target": "p/m"}),
            json!({"alias": "evil\nname", "target": "p/m"}),
            json!({"alias": "ok", "target": "p/m\u{1b}"}),
            json!({"alias": "daily-free", "target": "p/m"}),
            json!({"alias": "free", "target": "p/m"}),
        ] {
            let input: AliasInput = serde_json::from_value(case.clone()).unwrap();
            let resp = api_alias_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {case}");
        }
        for case in [
            json!({"id": "evil\u{1b}[2J", "url": "https://93.184.216.34", "tag": "direct"}),
            json!({"id": "evil\nname", "url": "https://93.184.216.34", "tag": "direct"}),
        ] {
            let input: ProxyInput = serde_json::from_value(case.clone()).unwrap();
            let resp = api_proxy_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {case}");
        }
        for case in [
            json!({"name": "evil\u{1b}[2J", "models": ["p/m"]}),
            json!({"name": "evil\nname", "models": ["p/m"]}),
        ] {
            let input: ComboInput = serde_json::from_value(case.clone()).unwrap();
            let resp = api_combo_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {case}");
        }
    }

    /// Wave 28: `auto` is reserved for the generated auto models
    /// at every admin write boundary — new provider/combo/alias
    /// named `auto` and combo members naming any of the five are
    /// 400s; deleting the generated `auto` combo is a 409; a
    /// pre-existing stored provider named `auto` can still be
    /// disabled (it owns the name, generation yields).
    #[tokio::test]
    async fn auto_name_reserved_at_admin_boundaries() {
        let state = state_from(WITH_MODEL).await;
        // New provider named `auto`.
        let input: ProviderInput = serde_json::from_value(json!({
            "id": "auto",
            "base_url": "https://93.184.216.34/v1",
            "models": [{"id": "coding"}]
        }))
        .unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("reserved"),
            "{body}"
        );
        // New combo named `auto`, and members naming the five.
        for case in [
            json!({"name": "auto", "models": ["p/m"]}),
            json!({"name": "mine", "models": ["auto"]}),
            json!({"name": "mine", "models": ["auto/coding"]}),
            json!({"name": "mine", "models": ["auto/fast"]}),
            json!({"name": "mine", "models": ["auto/cheap"]}),
            json!({"name": "mine", "models": ["auto/tiered"]}),
            json!({"name": "auto/tiered", "models": ["p/m"]}),
        ] {
            let input: ComboInput = serde_json::from_value(case.clone()).unwrap();
            let resp = api_combo_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "must reject {case}");
        }
        // New alias named `auto`.
        let input: AliasInput =
            serde_json::from_value(json!({"alias": "auto", "target": "p/m"})).unwrap();
        let resp = api_alias_create(State(state.clone()), AdminJson(input)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // The generated `auto` combo is listed as auto-origin and
        // deleting it is a 409 (it would regenerate).
        let combos =
            body_json(api_combos(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        let auto = combos
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "auto")
            .expect("generated auto listed");
        assert_eq!(auto["auto"], true, "{auto}");
        assert_eq!(auto["origin"], "auto", "{auto}");
        assert_eq!(auto["models"], json!(["p/m"]), "{auto}");
        let resp = api_combo_delete(State(state.clone()), EnvelopePath("auto".into())).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // Pre-existing stored provider `auto` (seeded directly,
        // as legacy data): disable-only update still works.
        state
            .store
            .upsert_provider(&vibe_router_storage::RuntimeProvider {
                id: "auto".into(),
                display_name: None,
                base_url: "https://93.184.216.34/v1".into(),
                format: None,
                auth_scheme: None,
                auth_secret: None,
                api_keys: vec![],
                key_strategy: None,
                headers: vec![],
                models: vec![],
                passthrough: true,
                billing: None,
                data_policy: None,
                enabled: Some(true),
                last_health_check: None,
            })
            .unwrap();
        let input: ProviderInput =
            serde_json::from_value(json!({"id": "auto", "enabled": false})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
        assert_eq!(
            resp.status(),
            StatusCode::CREATED,
            "legacy `auto` provider stays disable-able"
        );
    }

    /// Wave 24 #1 (server half): proxy create reports whether
    /// it created, updated, or left the stored record unchanged,
    /// and an omitted enabled/weight preserves the stored pair
    /// (the dashboard now omits both).
    #[tokio::test]
    async fn proxy_create_reports_outcome_and_preserves_flags() {
        let state = state_from(EMPTY).await;
        let post = |case: Value| {
            let state = state.clone();
            async move {
                let input: ProxyInput = serde_json::from_value(case).unwrap();
                api_proxy_create(State(state), AdminJson(input)).await
            }
        };
        let resp = post(json!({"id": "px", "url": "https://93.184.216.34:8443",
                               "tag": "direct", "enabled": false, "weight": 7}))
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert_eq!(body["outcome"], "created", "{body}");
        // Re-post identical (flags omitted = preserved): unchanged,
        // still disabled at weight 7 — never silently re-enabled.
        let resp = post(json!({"id": "px", "url": "https://93.184.216.34:8443",
                               "tag": "direct"}))
        .await;
        let body = body_json(resp).await;
        assert_eq!(body["outcome"], "unchanged", "{body}");
        assert_eq!(body["proxy"]["enabled"], false, "{body}");
        assert_eq!(body["proxy"]["weight"], 7, "{body}");
        // A changed URL is an update, flags still preserved.
        let resp = post(json!({"id": "px", "url": "https://93.184.216.35:8443",
                               "tag": "direct"}))
        .await;
        let body = body_json(resp).await;
        assert_eq!(body["outcome"], "updated", "{body}");
        assert_eq!(body["proxy"]["enabled"], false, "{body}");
        assert_eq!(body["proxy"]["weight"], 7, "{body}");
    }

    /// Wave 78 batch C: proxy create/delete change routing
    /// (which egress a cached answer was produced through),
    /// so they purge the cache bracketed like provider /
    /// combo / alias / rate mutations. Generation bumps are
    /// the observable purge signal.
    #[tokio::test]
    async fn proxy_create_and_delete_purge_cache() {
        let state = state_from(EMPTY).await;
        let before = state.cache.generation();
        let input: ProxyInput = serde_json::from_value(
            json!({"id": "px", "url": "https://93.184.216.34:8443", "tag": "direct"}),
        )
        .unwrap();
        let resp = api_proxy_create(State(state.clone()), AdminJson(input)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert!(
            state.cache.generation() > before,
            "proxy create must purge the cache"
        );
        let before = state.cache.generation();
        let resp = api_proxy_delete(State(state.clone()), EnvelopePath("px".into())).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(
            state.cache.generation() > before,
            "proxy delete must purge the cache"
        );
    }

    /// Wave 78 batch C: file-managed delete errors name the
    /// actual config file the server loaded, not a hardcoded
    /// `vibe-router.toml` the operator may not have.
    #[tokio::test]
    async fn file_managed_delete_names_actual_config_path() {
        let cfg = vibe_router_config::AppConfig::parse_str(WITH_MODEL).unwrap();
        let state = Arc::new(
            AppState::build(&cfg, None)
                .await
                .unwrap()
                .with_config_path(Some("/srv/router/custom.toml".to_string())),
        );
        let resp = api_provider_delete(State(state.clone()), EnvelopePath("p".into())).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_json(resp).await;
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("/srv/router/custom.toml"), "{body}");
        assert!(!msg.contains("vibe-router.toml"), "{body}");
        // No config path known: generic wording, still no
        // invented filename.
        let state = state_from(WITH_MODEL).await;
        let resp = api_provider_delete(State(state), EnvelopePath("p".into())).await;
        let body = body_json(resp).await;
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("the config file"), "{body}");
        assert!(!msg.contains("vibe-router.toml"), "{body}");
    }

    /// Wave 65 batch B: `days` bounds are loud, never
    /// clamped or defaulted past a typo.
    #[test]
    fn usage_daily_days_parse_is_bounded_and_loud() {
        let pairs = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(k, val)| (k.to_string(), val.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(parse_usage_daily_days(&pairs(&[])).unwrap(), 30);
        assert_eq!(parse_usage_daily_days(&pairs(&[("days", "1")])).unwrap(), 1);
        assert_eq!(
            parse_usage_daily_days(&pairs(&[("days", "366")])).unwrap(),
            366
        );
        for bad in [
            "0",
            "367",
            "-1",
            "abc",
            "1.5",
            "",
            " 7",
            "99999999999999999999",
        ] {
            assert!(
                parse_usage_daily_days(&pairs(&[("days", bad)])).is_err(),
                "days={bad:?} must be a loud error"
            );
        }
        assert!(parse_usage_daily_days(&pairs(&[("days", "7"), ("days", "7")])).is_err());
        assert!(parse_usage_daily_days(&pairs(&[("day", "7")])).is_err());
    }

    #[test]
    fn utc_date_label_is_exact_across_leap_rules() {
        assert_eq!(utc_date_label(0), "1970-01-01");
        assert_eq!(utc_date_label(-86_400), "1969-12-31");
        assert_eq!(utc_date_label(951_782_400), "2000-02-29", "leap day");
        assert_eq!(utc_date_label(1_700_006_400), "2023-11-15");
        assert_eq!(utc_date_label(4_102_444_800), "2100-01-01", "2100 not leap");
    }

    #[test]
    fn usage_daily_series_zero_fills_and_flags_partial_and_floor() {
        let today = 1_700_006_400;
        let sparse = vec![vibe_router_storage::DailyUsage {
            day_start_ts: today,
            requests: 3,
            succeeded: 2,
            failed: 1,
            prompt_tokens: 10,
            completion_tokens: 5,
            estimated_rows: 1,
            cost_micros: 0,
            unpriced_rows: 2,
        }];
        let series = usage_daily_series(3, today, &sparse);
        assert_eq!(series.len(), 3);
        assert_eq!(series[0]["date"], "2023-11-13");
        assert_eq!(series[0]["requests"], 0, "explicit zero day, no gap");
        assert_eq!(series[0]["partial"], false);
        assert_eq!(series[0]["cost_is_floor"], false);
        assert_eq!(series[1]["date"], "2023-11-14");
        assert_eq!(series[2]["date"], "2023-11-15");
        assert_eq!(series[2]["partial"], true, "today is still accumulating");
        assert_eq!(series[2]["total_tokens"], 15);
        assert_eq!(
            series[2]["cost_is_floor"], true,
            "unpriced rows make the priced sum a floor"
        );
    }

    #[tokio::test]
    async fn usage_daily_handler_serves_zero_filled_series_and_400s() {
        let state = state_from(EMPTY).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        state.store.append(vibe_router_storage::UsageRecord {
            status: 200,
            prompt_tokens: 10,
            completion_tokens: 5,
            cost_micros: 700,
            ts: now,
            ..Default::default()
        });
        state.store.append(vibe_router_storage::UsageRecord {
            status: 500,
            ts: now - 2 * 86_400,
            unpriced: true,
            ..Default::default()
        });

        let resp = api_usage_daily(
            State(state.clone()),
            EnvelopeQuery(vec![("days".to_string(), "3".to_string())]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["days"], 3);
        assert_eq!(body["timezone"], "UTC");
        assert_eq!(body["today_partial"], true);
        let series = body["series"].as_array().expect("series array");
        assert_eq!(series.len(), 3);
        assert_eq!(series[0]["requests"], 1);
        assert_eq!(series[0]["failed"], 1);
        assert_eq!(series[0]["unpriced_rows"], 1);
        assert_eq!(series[1]["requests"], 0, "gap day is an explicit zero");
        assert_eq!(series[2]["requests"], 1);
        assert_eq!(series[2]["succeeded"], 1);
        assert_eq!(series[2]["cost_micros"], 700);
        assert_eq!(series[2]["partial"], true);

        // Default window and loud invalid values.
        let resp = api_usage_daily(State(state.clone()), EnvelopeQuery(vec![])).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            body_json(resp).await["series"].as_array().unwrap().len(),
            30
        );
        let resp = api_usage_daily(
            State(state),
            EnvelopeQuery(vec![("days".to_string(), "367".to_string())]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Wave 24 optional: unknown `usage/recent` query params
    /// are a 400, not silently ignored.
    #[tokio::test]
    async fn usage_recent_rejects_unknown_params() {
        let state = state_from(EMPTY).await;
        let params = vec![("limt".to_string(), "5".to_string())];
        let resp = api_usage_recent(State(state.clone()), EnvelopeQuery(params)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let params = vec![("limit".to_string(), "5".to_string())];
        let resp = api_usage_recent(State(state), EnvelopeQuery(params)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

#[cfg(test)]
mod wave28_quota_tests {
    use super::*;
    use std::time::Duration;

    async fn state_from(toml: &str) -> Arc<AppState> {
        let cfg = vibe_router_config::AppConfig::parse_str(toml).expect("fixture config");
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    fn find<'a>(rows: &'a Value, key: &str, want: &str) -> &'a Value {
        rows.as_array()
            .expect("array")
            .iter()
            .find(|r| r[key] == want)
            .unwrap_or_else(|| panic!("no row {key}={want} in {rows}"))
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    const WITH_PROVIDERS: &str = "[storage]\nsqlite_path = \"\"\n\
        [limits.rate_limits.\"p/m1\"]\nscope = \"RequestsPerMinute\"\nlimit = 10\nsafety_margin_pct = 100\n\
        [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\napi_keys = [\"k1\", \"k2\"]\n\
        [[providers.models]]\nid = \"m1\"\n\
        [[providers.models]]\nid = \"m2\"\n\
        [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
        [[providers.models]]\nid = \"n\"\n";

    /// Wave 28 batch 2: per-model health fields and the
    /// providers[] rollup — lowest reported quota (never
    /// summed), key cooldowns, circuit null vs closed, and
    /// unknown measured/quota as nulls, not zeros.
    #[tokio::test]
    async fn health_fields_and_provider_rollup_lowest_not_sum() {
        let state = state_from(WITH_PROVIDERS).await;
        // m1: one RPM slot booked, attempt still in flight, no
        // success observed yet.
        let _ = state.health.reserve("p/m1");
        // m2: success observed, then an observed pacing window.
        state
            .health
            .record("p/m2", vibe_router_core::Outcome::Success);
        state
            .health
            .apply_observed_cooldown("p/m2", Duration::from_secs(30));
        // Quota reports: m1 has 40/100 left resetting in 90s;
        // m2 has 7/50 left with an over-ceiling reset hint.
        let observed = |limit: &str, remaining: &str, reset: &str| {
            vibe_router_health::ObservedLimit::from_headers(
                [
                    ("x-ratelimit-limit-requests", limit),
                    ("x-ratelimit-remaining-requests", remaining),
                    ("x-ratelimit-reset-requests", reset),
                ],
                now_ms(),
            )
            .expect("observed limit parses")
        };
        state
            .health
            .record_observed_limit("p/m1", observed("100", "40", "90"));
        state
            .health
            .record_observed_limit("p/m2", observed("50", "7", "3600"));
        // One of p's two keys cooling.
        state
            .registry
            .provider("p")
            .expect("provider p")
            .key_pool
            .mark_cooldown(0, Some(Duration::from_secs(60)));

        let resp = api_health(State(state.clone()), OriginalUri(Uri::from_static("/"))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["measured_window_secs"], 86_400, "{body}");
        assert_eq!(body["measured_available"], true, "{body}");

        // Per-model fields.
        let m1 = find(&body["models"], "model", "p/m1");
        assert_eq!(m1["provider"], "p", "{m1}");
        assert_eq!(m1["cooling"], false);
        assert_eq!(m1["cooling_until_ms"], Value::Null);
        assert_eq!(m1["in_flight"], 1, "{m1}");
        assert_eq!(
            m1["last_success_age_secs"],
            Value::Null,
            "never observed succeeding is null, not 0: {m1}"
        );
        assert_eq!(m1["rpm_limit"], 10);
        assert_eq!(m1["rpm_used"], 1);
        assert_eq!(m1["rpm_remaining"], 9, "{m1}");
        let rpm_reset = m1["rpm_reset_after_ms"].as_u64().expect("rpm reset");
        assert!(rpm_reset > 0 && rpm_reset <= 60_000, "{m1}");
        assert_eq!(m1["measured"], Value::Null, "no rows yet: {m1}");
        let reset_in = m1["observed_limit"]["reset_in_ms"]
            .as_u64()
            .expect("server-computed reset_in_ms");
        assert!(reset_in > 80_000 && reset_in <= 90_000, "{m1}");
        assert!(
            m1["observed_limit"]["age_ms"].as_u64().expect("age_ms") < 5_000,
            "{m1}"
        );
        assert!(
            m1["observed_limit"].get("reset_clamped").is_none(),
            "unclamped hint omits the flag: {m1}"
        );

        let m2 = find(&body["models"], "model", "p/m2");
        assert_eq!(m2["cooling"], true, "{m2}");
        let cooling = m2["cooling_until_ms"].as_u64().expect("cooling ms");
        assert!(cooling > 0 && cooling <= 30_000, "{m2}");
        assert!(
            m2["last_success_age_secs"].as_u64().expect("success age") <= 1,
            "{m2}"
        );
        assert_eq!(
            m2["rpm_remaining"],
            Value::Null,
            "no configured limit: remaining unknown, not zero: {m2}"
        );
        assert_eq!(m2["observed_limit"]["reset_clamped"], true, "{m2}");

        // Provider rollup: lowest reported (7), never the sum (47).
        let p = find(&body["providers"], "id", "p");
        assert_eq!(p["enabled"], true, "{p}");
        assert_eq!(p["circuit"]["state"], "closed", "{p}");
        assert_eq!(p["keys"]["healthy"], 1, "{p}");
        assert_eq!(p["keys"]["total"], 2, "{p}");
        let earliest = p["keys"]["earliest_cooldown_ms"]
            .as_u64()
            .expect("earliest key cooldown");
        assert!(earliest > 0 && earliest <= 60_000, "{p}");
        assert_eq!(
            p["health_counts"],
            json!({"healthy": 0, "cooling": 1, "degraded": 0, "unknown": 1}),
            "{p}"
        );
        assert_eq!(p["quota"]["models_reporting"], 2, "{p}");
        assert_eq!(p["quota"]["models_declared"], 2, "{p}");
        let lowest = &p["quota"]["lowest_remaining"];
        assert_eq!(lowest["model"], "p/m2", "{p}");
        assert_eq!(
            lowest["remaining_requests"], 7,
            "lowest reported, never summed across models: {p}"
        );
        assert_eq!(lowest["limit_requests"], 50, "{p}");
        assert_eq!(lowest["reset_clamped"], true, "{p}");
        assert!(
            lowest["reset_in_ms"].as_u64().expect("reset_in_ms") <= 600_000,
            "{p}"
        );
        assert_eq!(p["measured"], Value::Null, "no measured rows: {p}");

        // q: nothing observed at all — every unknown stays null.
        let q = find(&body["providers"], "id", "q");
        assert_eq!(q["enabled"], true, "{q}");
        assert_eq!(q["circuit"], Value::Null, "no circuit evidence: {q}");
        assert_eq!(q["keys"]["total"], 0, "{q}");
        assert_eq!(q["keys"]["earliest_cooldown_ms"], Value::Null, "{q}");
        assert_eq!(
            q["health_counts"],
            json!({"healthy": 0, "cooling": 0, "degraded": 0, "unknown": 1}),
            "{q}"
        );
        assert_eq!(q["quota"]["models_reporting"], 0, "{q}");
        assert_eq!(q["quota"]["models_declared"], 1, "{q}");
        assert_eq!(
            q["quota"]["lowest_remaining"],
            Value::Null,
            "no headers seen: quota unknown, not zero: {q}"
        );
        assert_eq!(q["measured"], Value::Null, "{q}");
    }

    /// Measured joins pool served model keys only: combo- and
    /// alias-addressed rows aggregate under both the requested
    /// name and the served `provider/model`, and pooling both
    /// would count one request twice.
    #[tokio::test]
    async fn health_measured_pools_served_keys_only() {
        let state = state_from(WITH_PROVIDERS).await;
        // No rows: measured null everywhere, but available.
        let body =
            body_json(api_health(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        assert_eq!(body["measured_available"], true);
        assert_eq!(find(&body["providers"], "id", "p")["measured"], Value::Null);

        let record = |requested: &str, served: &str, provider: &str, status: u16, ms: u64| {
            let state = state.clone();
            let rec = vibe_router_storage::UsageRecord {
                requested_model: requested.into(),
                served_model: served.into(),
                provider: provider.into(),
                status,
                latency: Duration::from_millis(ms),
                ..Default::default()
            };
            async move { state.record_usage(rec).await }
        };
        // Combo-addressed success served by p/m1, a direct p/m1
        // failure, an alias-addressed success served by p/m2,
        // and one q/n success.
        assert!(record("chain", "p/m1", "p", 200, 100).await.is_some());
        assert!(record("p/m1", "p/m1", "p", 500, 999).await.is_some());
        assert!(record("alias-x", "p/m2", "p", 200, 300).await.is_some());
        assert!(record("q/n", "q/n", "q", 200, 50).await.is_some());
        // Health entries so both p models appear in models[].
        let _ = state.health.reserve("p/m1");
        let _ = state.health.reserve("p/m2");
        state.invalidate_aggregates_cache().await;

        let body =
            body_json(api_health(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        let m1 = find(&body["models"], "model", "p/m1");
        assert_eq!(m1["measured"]["samples"], 2, "{m1}");
        assert_eq!(m1["measured"]["success_samples"], 1, "{m1}");
        assert_eq!(m1["measured"]["success_rate"], 0.5, "{m1}");
        assert_eq!(m1["measured"]["latency_p50_ms"], 100, "{m1}");
        let m2 = find(&body["models"], "model", "p/m2");
        assert_eq!(m2["measured"]["samples"], 1, "{m2}");
        assert_eq!(m2["measured"]["latency_p50_ms"], 300, "{m2}");

        let p = find(&body["providers"], "id", "p");
        assert_eq!(
            p["measured"]["samples"], 3,
            "served keys only: combo/alias keys must not double-count: {p}"
        );
        assert_eq!(p["measured"]["success_samples"], 2, "{p}");
        let rate = p["measured"]["success_rate"].as_f64().expect("rate");
        assert!((rate - 2.0 / 3.0).abs() < 1e-9, "{p}");
        assert!(
            p["measured"].get("latency_p50_ms").is_none(),
            "no pooled provider latency: {p}"
        );
        let q = find(&body["providers"], "id", "q");
        assert_eq!(q["measured"]["samples"], 1, "{q}");
        assert_eq!(q["measured"]["success_rate"], 1.0, "{q}");
    }

    /// A disabled runtime provider still appears in the rollup
    /// (enabled: false, health unknown, quota none) instead of
    /// vanishing with the registry entry.
    #[tokio::test]
    async fn health_rollup_includes_disabled_provider() {
        let state = state_from(WITH_PROVIDERS).await;
        let create: ProviderInput = serde_json::from_value(json!({
            "id": "dyn",
            "base_url": "https://93.184.216.36/v1",
            "api_keys": ["k"],
            "models": [{"id": "d1"}]
        }))
        .unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(create)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let disable: ProviderInput =
            serde_json::from_value(json!({"id": "dyn", "enabled": false})).unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(disable)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert!(state.registry.provider("dyn").is_none(), "not serving");

        let body =
            body_json(api_health(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        let dynp = find(&body["providers"], "id", "dyn");
        assert_eq!(dynp["enabled"], false, "{dynp}");
        assert_eq!(dynp["keys"]["healthy"], 0, "{dynp}");
        assert_eq!(dynp["keys"]["total"], 1, "{dynp}");
        assert_eq!(dynp["keys"]["earliest_cooldown_ms"], Value::Null, "{dynp}");
        assert_eq!(
            dynp["health_counts"],
            json!({"healthy": 0, "cooling": 0, "degraded": 0, "unknown": 1}),
            "{dynp}"
        );
        assert_eq!(dynp["quota"]["models_reporting"], 0, "{dynp}");
        assert_eq!(dynp["quota"]["models_declared"], 1, "{dynp}");
        assert_eq!(dynp["quota"]["lowest_remaining"], Value::Null, "{dynp}");
        assert_eq!(dynp["measured"], Value::Null, "{dynp}");
        // Serving providers are unaffected.
        assert_eq!(find(&body["providers"], "id", "p")["enabled"], true);
    }

    /// `/api/status` daily_budget: null without a cap, unknown
    /// spend with a cap but no cached total (and the poll must
    /// not refresh it into existence), then known figures once
    /// the request-path refresh has run.
    #[tokio::test]
    async fn status_daily_budget_null_unknown_then_known() {
        let state = state_from(WITH_PROVIDERS).await;
        let body =
            body_json(api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        assert_eq!(body["daily_budget"], Value::Null, "no cap: {body}");

        let with_budget = "[storage]\nsqlite_path = \"\"\n\
            [limits]\ndaily_budget_micros = 1000000\n\
            [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
            [[providers.models]]\nid = \"m\"\n";
        let state = state_from(with_budget).await;
        for poll in 0..2 {
            let body = body_json(
                api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await,
            )
            .await;
            let budget = &body["daily_budget"];
            assert_eq!(budget["cap_micros"], 1_000_000, "poll {poll}: {body}");
            assert_eq!(
                budget["spent_today_micros"],
                Value::Null,
                "cap set, no cache: spend unknown, not 0 (poll {poll}): {body}"
            );
            assert_eq!(budget["remaining_micros"], Value::Null, "{body}");
            assert_eq!(budget["spend_as_of_age_ms"], Value::Null, "{body}");
            let reset = budget["reset_in_ms"].as_u64().expect("reset_in_ms");
            assert!(reset > 0 && reset <= 86_400_000, "{body}");
        }

        // The request path refreshes; note_spend folds after it.
        state.budget.refresh(&state.backend).await;
        state.budget.note_spend(250_000);
        let body =
            body_json(api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        let budget = &body["daily_budget"];
        assert_eq!(budget["spent_today_micros"], 250_000, "{body}");
        assert_eq!(budget["remaining_micros"], 750_000, "{body}");
        assert!(budget["spend_as_of_age_ms"].as_u64().is_some(), "{body}");
    }

    /// Wave 54 batch B: `POST /api/alerts/test` is a loud 409
    /// with no webhook configured, queues a `test.ping` when
    /// configured, and `GET /api/status` reports the alerts
    /// shape + counters without the URL or secret.
    #[tokio::test]
    async fn alerts_test_endpoint_and_status_counters() {
        let state = state_from(WITH_PROVIDERS).await;
        let resp = api_alerts_test(State(state.clone())).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body =
            body_json(api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        assert_eq!(body["alerts"]["configured"], false, "{body}");
        assert_eq!(body["alerts"]["queued_total"], 0, "{body}");

        // Configured against a public https target: the ping
        // queues (delivery itself is the alerts module's
        // loopback-mock test; nothing here dials out because
        // the worker's first attempt is not awaited and the
        // test ends first — counters only assert queueing).
        let configured = "[storage]\nsqlite_path = \"\"\n\
            [alerts]\nwebhook_url = \"https://hooks.example.com/vibe?token=SENTINEL_Q\"\n\
            webhook_secret = \"SENTINEL_ALERT_SECRET\"\n\
            [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
            [[providers.models]]\nid = \"m\"\n";
        let state = state_from(configured).await;
        let resp = api_alerts_test(State(state.clone())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let queued = body_json(resp).await;
        assert_eq!(queued["status"], "queued", "{queued}");
        assert_eq!(queued["event"], "test.ping", "{queued}");
        assert!(queued["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("evt_")));
        // Wave 55 audit A4: an immediate second ping is a
        // 429 with Retry-After, not another queued slot.
        let resp = api_alerts_test(State(state.clone())).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().contains_key(header::RETRY_AFTER));
        let body =
            body_json(api_status(State(state.clone()), OriginalUri(Uri::from_static("/"))).await)
                .await;
        assert_eq!(body["alerts"]["configured"], true, "{body}");
        assert_eq!(body["alerts"]["budget_threshold_pct"], 80, "{body}");
        assert_eq!(body["alerts"]["provider_events"], true, "{body}");
        assert_eq!(body["alerts"]["queued_total"], 1, "{body}");
        let text = body.to_string();
        assert!(!text.contains("SENTINEL_ALERT_SECRET"), "{text}");
        assert!(!text.contains("SENTINEL_Q"), "{text}");
        assert!(!text.contains("hooks.example.com"), "{text}");
    }

    /// Wave 40 batch C: `/api/status` data-policy counts for
    /// the dashboard card. Eligibility is judged only when an
    /// operator requirement is set — unrestricted reads null
    /// (not judged), never "everyone eligible"; under a
    /// requirement the counts and the per-provider flag come
    /// from the routing gate's own check, so unknown and
    /// declared-but-failing providers are both ineligible.
    #[tokio::test]
    async fn status_data_policy_counts_judged_only_under_requirement() {
        let providers = "[[providers]]\nid = \"good\"\n\
            base_url = \"https://93.184.216.34/v1\"\n\
            [providers.data_policy]\ntraining = false\nretention = \"zero\"\n\
            [[providers.models]]\nid = \"m\"\n\
            [[providers]]\nid = \"trains\"\n\
            base_url = \"https://93.184.216.35/v1\"\n\
            [providers.data_policy]\ntraining = true\n\
            [[providers.models]]\nid = \"m\"\n\
            [[providers]]\nid = \"silent\"\n\
            base_url = \"https://93.184.216.36/v1\"\n\
            [[providers.models]]\nid = \"m\"\n";
        let unrestricted = format!("[storage]\nsqlite_path = \"\"\n{providers}");
        let state = state_from(&unrestricted).await;
        let body =
            body_json(api_status(State(state), OriginalUri(Uri::from_static("/"))).await).await;
        let policy = &body["data_policy"];
        assert_eq!(policy["requirement"], Value::Null, "{body}");
        assert_eq!(policy["providers_declared"], 2, "{body}");
        assert_eq!(policy["providers_unknown"], 1, "{body}");
        assert_eq!(
            policy["providers_eligible"],
            Value::Null,
            "unrestricted is not judged, not all-eligible: {body}"
        );
        assert_eq!(policy["providers_ineligible"], Value::Null, "{body}");
        assert_eq!(
            find(&body["providers"], "id", "good")["data_policy_eligible"],
            Value::Null,
            "{body}"
        );

        let restricted = format!(
            "[storage]\nsqlite_path = \"\"\n\
             [strategy.data_policy]\nrequire_no_training = true\n\
             max_retention = \"zero\"\n{providers}"
        );
        let state = state_from(&restricted).await;
        let body =
            body_json(api_status(State(state), OriginalUri(Uri::from_static("/"))).await).await;
        let policy = &body["data_policy"];
        assert_eq!(policy["requirement"]["require_no_training"], true, "{body}");
        assert_eq!(policy["requirement"]["max_retention"], "zero", "{body}");
        assert_eq!(policy["providers_declared"], 2, "{body}");
        assert_eq!(policy["providers_unknown"], 1, "{body}");
        assert_eq!(policy["providers_eligible"], 1, "{body}");
        assert_eq!(
            policy["providers_ineligible"], 2,
            "trains + unknown are both ineligible: {body}"
        );
        assert_eq!(
            find(&body["providers"], "id", "good")["data_policy_eligible"],
            true,
            "{body}"
        );
        assert_eq!(
            find(&body["providers"], "id", "trains")["data_policy_eligible"],
            false,
            "{body}"
        );
        assert_eq!(
            find(&body["providers"], "id", "silent")["data_policy_eligible"],
            false,
            "unknown is ineligible under a requirement: {body}"
        );
    }
}

#[cfg(test)]
mod wave77_batch_a_tests {
    use super::*;
    use tower::ServiceExt as _;

    fn anthropic_with_block(block: Value) -> Value {
        json!({"model": "a/m", "max_tokens": 16,
               "messages": [{"role": "user", "content": [
                   {"type": "text", "text": "hi"}, block]}]})
    }

    #[test]
    fn anthropic_image_document_source_wrong_types_are_loud() {
        // Wave 77 batch A: image/document `source` nested
        // wrong types silently dropped or fabricated
        // (`data: 42` became an empty file, a missing
        // media_type became image/png, a url `42` became
        // an empty file_data). Each names its entry,
        // including nested in tool_result.content, in a
        // content-source document, and in system[].
        let valid = json!({
            "model": "a/m", "max_tokens": 16,
            "system": [
                {"type": "text", "text": "be nice"},
                {"type": "document", "title": "sys.pdf", "context": "ctx",
                 "source": {"type": "base64", "media_type": "application/pdf",
                            "data": "AA=="}},
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64",
                        "media_type": "image/png", "data": "AA=="}},
                    {"type": "image", "source": {"type": "url",
                        "url": "https://example.test/i.png"}},
                    {"type": "image", "source": {"type": "file",
                        "file_id": "file_1"}},
                    {"type": "document", "title": "a.pdf", "context": "c",
                     "source": {"type": "text", "data": "hello"}},
                    {"type": "document", "source": {"type": "content",
                        "content": [
                            {"type": "text", "text": "inner"},
                            {"type": "image", "source": {"type": "base64",
                                "media_type": "image/png", "data": "AA=="}},
                        ]}},
                    // A future source type with a sane shape
                    // stays verbatim-preserved, not rejected.
                    {"type": "image", "source": {"type": "hologram",
                        "payload": {"depth": 3}}},
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "shot",
                     "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1",
                     "content": [
                         {"type": "image", "source": {"type": "url",
                             "url": "https://example.test/s.png"}},
                         {"type": "document", "source": {"type": "base64",
                             "media_type": "application/pdf",
                             "data": "AA=="}},
                     ]}]},
            ],
        });
        assert_eq!(validate_anthropic_shape(&valid), None, "{valid}");
        assert_eq!(validate_anthropic_nested(&valid), None, "{valid}");

        for (body, needle) in [
            (
                anthropic_with_block(json!({"type": "image", "source": {
                    "type": "base64", "media_type": "image/png",
                    "data": 42}})),
                "messages[0].content[1].source.data",
            ),
            (
                anthropic_with_block(json!({"type": "image", "source": {
                    "type": "base64", "data": "AA=="}})),
                "messages[0].content[1].source.media_type",
            ),
            (
                anthropic_with_block(json!({"type": "document", "source": {
                    "type": "base64", "media_type": 42, "data": "AA=="}})),
                "messages[0].content[1].source.media_type",
            ),
            (
                anthropic_with_block(json!({"type": "image",
                    "source": "https://example.test/i.png"})),
                "messages[0].content[1].source",
            ),
            (
                anthropic_with_block(json!({"type": "image"})),
                "messages[0].content[1].source",
            ),
            (
                anthropic_with_block(json!({"type": "image", "source": {
                    "type": 42, "data": "AA=="}})),
                "messages[0].content[1].source.type",
            ),
            (
                anthropic_with_block(json!({"type": "image", "source": {
                    "data": "AA=="}})),
                "messages[0].content[1].source.type",
            ),
            (
                anthropic_with_block(json!({"type": "document", "source": {
                    "type": "url", "url": 42}})),
                "messages[0].content[1].source.url",
            ),
            (
                anthropic_with_block(json!({"type": "document", "source": {
                    "type": "url"}})),
                "messages[0].content[1].source.url",
            ),
            (
                anthropic_with_block(json!({"type": "document", "source": {
                    "type": "text", "data": 42}})),
                "messages[0].content[1].source.data",
            ),
            (
                anthropic_with_block(json!({"type": "image", "source": {
                    "type": "file", "file_id": 42}})),
                "messages[0].content[1].source.file_id",
            ),
            (
                anthropic_with_block(json!({"type": "document", "source": {
                    "type": "content", "content": 42}})),
                "messages[0].content[1].source.content",
            ),
            (
                anthropic_with_block(json!({"type": "document", "source": {
                    "type": "content", "content": [
                        {"type": "image", "source": {"type": "base64",
                            "media_type": "image/png", "data": 42}}]}})),
                "messages[0].content[1].source.content[0].source.data",
            ),
            (
                anthropic_with_block(json!({"type": "document", "title": 42,
                    "source": {"type": "text", "data": "x"}})),
                "messages[0].content[1].title",
            ),
            (
                anthropic_with_block(json!({"type": "document",
                    "context": 42,
                    "source": {"type": "text", "data": "x"}})),
                "messages[0].content[1].context",
            ),
            // A future source type does not excuse a
            // wrong-typed known field.
            (
                anthropic_with_block(json!({"type": "image", "source": {
                    "type": "hologram", "data": 42}})),
                "messages[0].content[1].source.data",
            ),
            (
                json!({"model": "a/m", "max_tokens": 16,
                       "messages": [{"role": "user", "content": [
                           {"type": "tool_result", "tool_use_id": "t1",
                            "content": [
                                {"type": "image", "source": {
                                    "type": "url", "url": 42}}]}]}]}),
                "messages[0].content[0].content[0].source.url",
            ),
            (
                json!({"model": "a/m", "max_tokens": 16,
                       "system": [{"type": "document", "source": {
                           "type": "base64",
                           "media_type": "application/pdf", "data": 42}}],
                       "messages": [{"role": "user", "content": "hi"}]}),
                "system[0].source.data",
            ),
        ] {
            let message = validate_anthropic_shape(&body)
                .unwrap_or_else(|| panic!("{needle} wrong type accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
            // count_tokens shares the nested validator.
            let message = validate_anthropic_nested(&body)
                .unwrap_or_else(|| panic!("{needle} accepted by nested: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
    }

    #[tokio::test]
    async fn anthropic_bad_media_source_is_400_on_messages_and_count_tokens() {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let body = anthropic_with_block(json!({"type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": 42}}));
        for path in ["/v1/messages", "/v1/messages/count_tokens"] {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header(header::HOST, "127.0.0.1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router(state.clone()).oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("body");
            let value: Value = serde_json::from_slice(&bytes).expect("json body");
            let message = value["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("messages[0].content[1].source.data"),
                "{path}: {value}"
            );
        }
    }

    #[test]
    fn chat_unknown_or_padded_role_is_loud() {
        // Wave 77 batch A: an unknown/padded/case-variant
        // role demoted to `user` toward Anthropic (and
        // errored only toward Gemini/Ollama). The roles
        // every converter supports keep working.
        for role in [
            "system",
            "developer",
            "user",
            "assistant",
            "tool",
            "function",
        ] {
            let body = json!({"model": "a/m",
                              "messages": [{"role": role, "content": "hi"}]});
            assert_eq!(validate_chat_shape(&body), None, "{role}");
        }
        for role in ["bogus", " user", "user ", "User", "SYSTEM", "model", ""] {
            let body = json!({"model": "a/m",
                              "messages": [{"role": "user", "content": "hi"},
                                           {"role": role, "content": "hi"}]});
            let message =
                validate_chat_shape(&body).unwrap_or_else(|| panic!("role {role:?} accepted"));
            assert!(message.contains("messages[1].role"), "{role:?}: {message}");
        }
    }

    #[test]
    fn chat_known_part_and_legacy_call_wrong_types_are_loud() {
        // Wave 77 batch A: input_text/refusal parts, the
        // legacy function_call, and input_audio format
        // vanished or defaulted toward native upstreams.
        let valid = json!({"model": "a/m", "messages": [
            {"role": "user", "content": [
                {"type": "input_text", "text": "hi"},
                {"type": "input_audio", "input_audio": {
                    "data": "AA==", "format": "wav"}}]},
            {"role": "assistant", "content": [
                {"type": "refusal", "refusal": "no"}],
             "function_call": {"name": "f", "arguments": "{}"}},
        ]});
        assert_eq!(validate_chat_shape(&valid), None, "{valid}");
        for (body, needle) in [
            (
                json!({"model": "a/m", "messages": [{"role": "user",
                    "content": [{"type": "input_text", "text": 42}]}]}),
                "messages[0].content[0].text",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": [{"type": "refusal", "refusal": 42}]}]}),
                "messages[0].content[0].refusal",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": [{"type": "output_text", "text": 42}]}]}),
                "messages[0].content[0].text",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": "x", "refusal": 42}]}),
                "messages[0].refusal",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": null, "function_call": "f"}]}),
                "messages[0].function_call",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": null,
                    "function_call": {"name": 42, "arguments": "{}"}}]}),
                "messages[0].function_call.name",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": null, "function_call": {}}]}),
                "messages[0].function_call.name",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "assistant",
                    "content": null,
                    "function_call": {"name": "f", "arguments": 42}}]}),
                "messages[0].function_call.arguments",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "user",
                    "content": [{"type": "input_audio", "input_audio": {
                        "data": "AA==", "format": 42}}]}]}),
                "messages[0].content[0].input_audio.format",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "user",
                    "content": [{"type": "input_audio", "input_audio": {
                        "data": 42, "format": "wav"}}]}]}),
                "messages[0].content[0].input_audio.data",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "user",
                    "content": [{"type": "input_audio",
                                 "input_audio": "wav"}]}]}),
                "messages[0].content[0].input_audio",
            ),
            (
                json!({"model": "a/m", "messages": [{"role": "user",
                    "content": [{"type": "input_audio", "input_audio": {
                        "data": "AA=="}}]}]}),
                "messages[0].content[0].input_audio.format",
            ),
        ] {
            let message = validate_chat_shape(&body)
                .unwrap_or_else(|| panic!("{needle} wrong type accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
    }

    #[test]
    fn chat_stop_and_response_format_wrong_shapes_are_loud() {
        // Wave 77 batch A: `stop: 42` / `stop: ["END", 42]`
        // dropped toward Anthropic, and a malformed
        // response_format (`type: 42`, `{}`, a json_schema
        // name/strict of the wrong type) vanished toward
        // native upstreams. Valid shapes are unchanged.
        let base = json!({"model": "a/m",
                          "messages": [{"role": "user", "content": "hi"}]});
        for (field, value) in [
            ("stop", json!("END")),
            ("stop", json!(["END", "STOP"])),
            ("stop", json!([])),
            ("stop", Value::Null),
            ("response_format", json!({"type": "text"})),
            ("response_format", json!({"type": "json_object"})),
            (
                "response_format",
                json!({"type": "json_schema", "json_schema": {
                    "name": "r", "description": "d", "strict": true,
                    "schema": {"type": "object"}}}),
            ),
            ("response_format", Value::Null),
        ] {
            let mut body = base.clone();
            body[field] = value;
            assert_eq!(validate_chat_shape(&body), None, "{body}");
        }
        for (field, value, needle) in [
            ("stop", json!(42), "stop"),
            ("stop", json!(true), "stop"),
            ("stop", json!(["END", 42]), "stop[1]"),
            ("response_format", json!(42), "response_format"),
            ("response_format", json!("json"), "response_format"),
            ("response_format", json!({}), "response_format.type"),
            (
                "response_format",
                json!({"type": 42}),
                "response_format.type",
            ),
            (
                "response_format",
                json!({"type": "json_schema", "json_schema": 42}),
                "response_format.json_schema",
            ),
            (
                "response_format",
                json!({"type": "json_schema", "json_schema": {
                    "name": 42, "schema": {"type": "object"}}}),
                "response_format.json_schema.name",
            ),
            (
                "response_format",
                json!({"type": "json_schema", "json_schema": {
                    "name": "r", "strict": "yes",
                    "schema": {"type": "object"}}}),
                "response_format.json_schema.strict",
            ),
            (
                "response_format",
                json!({"type": "json_schema", "json_schema": {
                    "name": "r", "description": 42,
                    "schema": {"type": "object"}}}),
                "response_format.json_schema.description",
            ),
            (
                "response_format",
                json!({"type": "json_schema", "json_schema": {
                    "name": "r", "schema": "object"}}),
                "response_format.json_schema.schema",
            ),
        ] {
            let mut body = base.clone();
            body[field] = value;
            let message = validate_chat_shape(&body)
                .unwrap_or_else(|| panic!("{needle} wrong shape accepted: {body}"));
            assert!(message.contains(needle), "{needle} not named: {message}");
        }
    }

    #[test]
    fn chat_tool_call_arguments_scalar_array_bool_are_loud() {
        // Wave 77 batch A: `arguments: 42` / `[1]` / `true`
        // was wrapped as a fabricated `{"value": …}` input
        // toward native upstreams. String and object
        // (tolerated by design) stay accepted.
        let with_arguments = |arguments: Value| {
            json!({"model": "a/m", "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {
                        "name": "f", "arguments": arguments}}]}]})
        };
        for arguments in [json!("{\"x\":1}"), json!({"x": 1}), Value::Null] {
            let body = with_arguments(arguments);
            assert_eq!(validate_chat_shape(&body), None, "{body}");
        }
        for arguments in [json!(42), json!([1]), json!(true)] {
            let body = with_arguments(arguments);
            let message = validate_chat_shape(&body)
                .unwrap_or_else(|| panic!("arguments wrong type accepted: {body}"));
            assert!(
                message.contains("messages[0].tool_calls[0].function.arguments"),
                "{message}"
            );
        }
    }
}

#[cfg(test)]
mod wave77_batch_b_tests {
    use super::*;
    use tower::ServiceExt as _;

    async fn open_state() -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> Response {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "127.0.0.1");
        let body = if body.is_null() {
            Body::empty()
        } else {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        let mut req = req.body(body).unwrap();
        for (name, value) in headers {
            req.headers_mut().append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        router(state).oneshot(req).await.unwrap()
    }

    async fn request_raw(
        state: Arc<AppState>,
        path: &str,
        content_type: &str,
        body: String,
    ) -> Response {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header(header::HOST, "127.0.0.1")
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        router(state).oneshot(req).await.unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[tokio::test]
    async fn garbage_query_params_on_post_inference_are_loud() {
        // Wave 77 batch B: POST inference endpoints silently
        // ignored query parameters (`?bogus=1` routed as if
        // it meant something). Every JSON and multipart
        // POST surface now names the unknown parameter in
        // its own envelope, after auth; an empty `?` passes.
        let state = open_state().await;
        let chat = json!({"model": "a/m",
                          "messages": [{"role": "user", "content": "hi"}]});
        let anthropic = json!({"model": "a/m", "max_tokens": 16,
                               "messages": [{"role": "user", "content": "hi"}]});
        for (path, body, anthropic_envelope) in [
            ("/v1/chat/completions?bogus=1", chat.clone(), false),
            ("/v1/messages?bogus=1", anthropic.clone(), true),
            ("/v1/messages/count_tokens?bogus=1", anthropic.clone(), true),
            (
                "/v1/responses?bogus=1",
                json!({"model": "a/m", "input": "hi"}),
                false,
            ),
            (
                "/v1/embeddings?bogus=1",
                json!({"model": "a/m", "input": "hi"}),
                false,
            ),
            (
                "/v1/rerank?bogus=1",
                json!({"model": "a/m", "query": "q", "documents": ["d"]}),
                false,
            ),
            (
                "/v1/moderations?bogus=1",
                json!({"model": "a/m", "input": "hi"}),
                false,
            ),
            (
                "/v1/audio/speech?bogus=1",
                json!({"model": "a/m", "input": "hi", "voice": "alloy"}),
                false,
            ),
            (
                "/v1/images/generations?bogus=1",
                json!({"model": "a/m", "prompt": "a cat"}),
                false,
            ),
        ] {
            let resp = request(state.clone(), "POST", path, &[], body).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let body = body_json(resp).await;
            let message = body["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("unknown query parameter") && message.contains("bogus"),
                "{path}: {body}"
            );
            if anthropic_envelope {
                assert_eq!(body["type"], "error", "{path}: {body}");
            } else {
                assert!(body["error"]["param"].is_null(), "{path}: {body}");
            }
        }
        // Multipart POSTs reject the same way, before the
        // form is read.
        let boundary = "----wave77-boundary";
        let form = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\na/m\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"a.mp3\"\r\n\r\nBYTES\r\n--{boundary}--\r\n"
        );
        for path in [
            "/v1/audio/transcriptions?bogus=1",
            "/v1/audio/translations?bogus=1",
            "/v1/images/edits?bogus=1",
        ] {
            let resp = request_raw(
                state.clone(),
                path,
                &format!("multipart/form-data; boundary={boundary}"),
                form.clone(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let body = body_json(resp).await;
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("unknown query parameter"),
                "{path}: {body}"
            );
        }
        // An empty query states no parameter and passes the
        // check (the unknown model then answers as usual).
        let resp = request(state, "POST", "/v1/chat/completions?", &[], chat.clone()).await;
        assert_ne!(resp.status(), StatusCode::BAD_REQUEST, "empty query passes");

        // Auth still answers first: 401 before the query 400.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        cfg.server.api_keys = vec!["sk-test".into()];
        let keyed = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let resp = request(
            keyed.clone(),
            "POST",
            "/v1/chat/completions?bogus=1",
            &[],
            chat.clone(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "401 first");
        let resp = request(
            keyed,
            "POST",
            "/v1/chat/completions?bogus=1",
            &[("authorization", "Bearer sk-test")],
            chat,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "then the query 400");
    }

    #[tokio::test]
    async fn count_tokens_shape_parity_with_messages() {
        // Wave 77 batch B: count_tokens accepted shapes
        // /v1/messages rejects (a string `stream` /
        // `max_tokens` / `temperature`, a bogus
        // `tool_choice`, empty `messages`), so the count
        // described a request the generating surface would
        // never send. `tools: null` / `system: null` spell
        // unset on both surfaces.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nhost = \"127.0.0.1\"\nauto_discover_proxies = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture config");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let plain = json!({"model": "p/m", "max_tokens": 16,
                           "messages": [{"role": "user", "content": "hi"}]});
        for (mut body, needle) in [
            (plain.clone(), "stream"),
            (plain.clone(), "max_tokens"),
            (plain.clone(), "temperature"),
            (plain.clone(), "top_p"),
            (plain.clone(), "top_k"),
            (plain.clone(), "stop_sequences"),
            (plain.clone(), "tool_choice"),
            (plain.clone(), "messages"),
        ] {
            match needle {
                "stream" => body["stream"] = json!("yes"),
                "max_tokens" => body["max_tokens"] = json!("16"),
                "temperature" => body["temperature"] = json!("hot"),
                "top_p" => body["top_p"] = json!("high"),
                "top_k" => body["top_k"] = json!("many"),
                "stop_sequences" => body["stop_sequences"] = json!("STOP"),
                "tool_choice" => body["tool_choice"] = json!({"type": "bogus"}),
                "messages" => body["messages"] = json!([]),
                _ => unreachable!(),
            }
            // The generating surface rejects it...
            assert!(
                validate_anthropic_shape(&body).is_some() || needle == "messages",
                "{needle} fixture must fail the messages shape"
            );
            // ...and so does the count.
            let resp = request(
                state.clone(),
                "POST",
                "/v1/messages/count_tokens",
                &[],
                body,
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{needle}");
            let body = body_json(resp).await;
            assert_eq!(body["type"], "error", "{needle}: {body}");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(needle),
                "{needle}: {body}"
            );
        }
        // Null tools/system are unset on both surfaces.
        let mut nulls = plain.clone();
        nulls["tools"] = Value::Null;
        nulls["system"] = Value::Null;
        assert_eq!(validate_anthropic_shape(&nulls), None, "{nulls}");
        let resp = request(state, "POST", "/v1/messages/count_tokens", &[], nulls).await;
        assert_eq!(resp.status(), StatusCode::OK, "null tools/system count");
    }

    #[test]
    fn side_moderations_multimodal_and_embeddings_token_ids() {
        // Wave 77 batch B: the OpenAI multimodal
        // moderations input (an array of text / image_url
        // parts) was rejected locally, while embeddings
        // accepted float / negative token ids no upstream
        // defines.
        let multimodal = json!({"model": "a/m", "input": [
            {"type": "text", "text": "hello"},
            {"type": "image_url",
             "image_url": {"url": "https://example.test/i.png"}}
        ]});
        assert_eq!(
            validate_side_shape(UpstreamOperation::Moderations, &multimodal),
            None,
            "{multimodal}"
        );
        for bad in [
            json!({"model": "a/m", "input": [{"type": "text"}]}),
            json!({"model": "a/m", "input": [{"type": "text", "text": 42}]}),
            json!({"model": "a/m", "input": [{"type": "image_url"}]}),
            json!({"model": "a/m", "input": [
                {"type": "image_url", "image_url": {"url": 42}}]}),
            json!({"model": "a/m", "input": [{"type": "audio", "data": "AA"}]}),
            json!({"model": "a/m", "input": []}),
        ] {
            assert!(
                validate_side_shape(UpstreamOperation::Moderations, &bad).is_some(),
                "moderations {bad} must be loud"
            );
        }
        for good in [
            json!({"model": "a/m", "input": [1, 2, 3]}),
            json!({"model": "a/m", "input": [[1, 2], [3]]}),
            json!({"model": "a/m", "input": ["hello", "world"]}),
            json!({"model": "a/m", "input": [0]}),
        ] {
            assert_eq!(
                validate_side_shape(UpstreamOperation::Embeddings, &good),
                None,
                "{good}"
            );
        }
        for bad in [
            json!({"model": "a/m", "input": [1.5, 2]}),
            json!({"model": "a/m", "input": [-1]}),
            json!({"model": "a/m", "input": [[1], [-2]]}),
            json!({"model": "a/m", "input": [[1.0]]}),
        ] {
            let message = validate_side_shape(UpstreamOperation::Embeddings, &bad)
                .unwrap_or_else(|| panic!("embeddings {bad} accepted"));
            assert!(message.contains("token"), "{bad}: {message}");
        }
    }

    #[tokio::test]
    async fn header_duplicates_and_garbage_are_loud() {
        // Wave 77 batch B: duplicate Cache-Control lines
        // were first-wins (a `no-store` in a later line
        // never bypassed), garbage / negative / overflowing
        // / duplicate `x-vibe-retry` silently meant no
        // rotation, and duplicate role / affinity / session
        // headers were first-wins. A whitespace-only role
        // was a role named "".
        let mut headers = axum::http::HeaderMap::new();
        headers.append(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("max-age=60"),
        );
        headers.append(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        assert!(
            cache_bypass_requested(&headers),
            "no-store in any Cache-Control line bypasses"
        );

        let state = open_state().await;
        let chat = json!({"model": "a/m",
                          "messages": [{"role": "user", "content": "hi"}]});
        for (case_headers, needle) in [
            (vec![("x-vibe-retry", "banana")], "x-vibe-retry"),
            (vec![("x-vibe-retry", "-1")], "x-vibe-retry"),
            (
                vec![("x-vibe-retry", "99999999999999999999999999999")],
                "x-vibe-retry",
            ),
            (vec![("x-vibe-retry", "")], "x-vibe-retry"),
            (
                vec![("x-vibe-retry", "1"), ("x-vibe-retry", "2")],
                "x-vibe-retry",
            ),
            (
                vec![("x-vibe-role", "boss"), ("x-vibe-role", "code")],
                "x-vibe-role",
            ),
            (vec![("x-vibe-role", "   ")], "x-vibe-role"),
            (
                vec![("x-vibe-affinity", "on"), ("x-vibe-affinity", "off")],
                "x-vibe-affinity",
            ),
            (
                vec![("x-vibe-session", "a"), ("x-vibe-session", "b")],
                "x-vibe-session",
            ),
        ] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/chat/completions",
                &case_headers,
                chat.clone(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{case_headers:?}");
            let body = body_json(resp).await;
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(needle),
                "{case_headers:?}: {body}"
            );
        }
        // Valid single headers behave exactly as before
        // (the unknown model answers, not a header 400).
        for case_headers in [
            vec![("x-vibe-retry", "1")],
            vec![("x-vibe-retry", "0")],
            vec![("x-vibe-retry", "false")],
            vec![("x-vibe-retry", "true")],
            vec![("x-vibe-role", "boss")],
            vec![("x-vibe-session", "sess-1")],
        ] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/chat/completions",
                &case_headers,
                chat.clone(),
            )
            .await;
            assert_ne!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "{case_headers:?} stays valid"
            );
        }
    }

    #[tokio::test]
    async fn trailing_slash_messages_envelope_and_unknown_allow() {
        // Wave 77 batch B: `POST /v1/messages/` answered in
        // the OpenAI envelope, and an unknown `/v1/*` POST
        // 404 advertised `Allow: GET, HEAD` for a path that
        // does not exist.
        let state = open_state().await;
        for path in ["/v1/messages/", "/v1/messages/count_tokens/"] {
            let resp = request(state.clone(), "POST", path, &[], Value::Null).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            assert!(resp.headers().get(header::ALLOW).is_none(), "{path} Allow");
            let body = body_json(resp).await;
            assert_eq!(body["type"], "error", "{path}: {body}");
            assert_eq!(body["error"]["type"], "not_found_error", "{path}: {body}");
        }
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let resp = request(state.clone(), method, "/v1/nope", &[], Value::Null).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} /v1/nope");
            assert!(
                resp.headers().get(header::ALLOW).is_none(),
                "{method} /v1/nope must not advertise Allow"
            );
            let body = body_json(resp).await;
            assert_eq!(body["error"]["code"], "not_found", "{method}: {body}");
        }
    }

    #[tokio::test]
    async fn unknown_provider_key_echo_is_capped() {
        // Wave 77 batch B: an unknown `provider.<key>` was
        // echoed whole into the error body, so a giant key
        // minted a giant error.
        let state = open_state().await;
        let long_key = "k".repeat(500);
        let mut body = json!({"model": "a/m",
                              "messages": [{"role": "user", "content": "hi"}],
                              "provider": {}});
        body["provider"][&long_key] = json!(1);
        let resp = request(state, "POST", "/v1/chat/completions", &[], body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("provider."), "{message}");
        assert!(message.contains('…'), "ellipsis marker: {message}");
        assert!(
            message.chars().count() < 300,
            "bounded echo: {} chars",
            message.chars().count()
        );
    }

    #[tokio::test]
    async fn side_and_count_carrier_discipline_wave78() {
        // Wave 78 batch B: `x-vibe-retry` was inert on side
        // endpoints and count_tokens (garbage/duplicate
        // silently meant no rotation), duplicate
        // affinity/session headers were first-wins there,
        // and garbage/duplicate caveman/RTK were inert on
        // side surfaces while the healing header was loud.
        let state = open_state().await;
        let side = json!({"model": "a/m", "input": "hi"});
        for (case_headers, needle) in [
            (vec![("x-vibe-retry", "banana")], "x-vibe-retry"),
            (vec![("x-vibe-retry", "-1")], "x-vibe-retry"),
            (
                vec![("x-vibe-retry", "1"), ("x-vibe-retry", "2")],
                "x-vibe-retry",
            ),
            (
                vec![("x-vibe-affinity", "on"), ("x-vibe-affinity", "off")],
                "x-vibe-affinity",
            ),
            (
                vec![("x-vibe-session", "a"), ("x-vibe-session", "b")],
                "x-vibe-session",
            ),
            (vec![("x-vibe-caveman", "banana")], "x-vibe-caveman"),
            (
                vec![("x-vibe-caveman", "off"), ("x-vibe-caveman", "full")],
                "x-vibe-caveman",
            ),
            (vec![("x-vibe-rtk", "maybe")], "x-vibe-rtk"),
            (
                vec![("x-vibe-rtk", "off"), ("x-vibe-rtk", "on")],
                "x-vibe-rtk",
            ),
        ] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/embeddings",
                &case_headers,
                side.clone(),
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "side {case_headers:?}"
            );
            let body = body_json(resp).await;
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(needle),
                "side {case_headers:?}: {body}"
            );
        }
        // Valid carriers stay valid on side (affinity inert
        // by design; the unknown model answers, not a 400).
        for case_headers in [
            vec![("x-vibe-retry", "1")],
            vec![("x-vibe-affinity", "on")],
            vec![("x-vibe-session", "sess-1")],
            vec![("x-vibe-caveman", "full")],
            vec![("x-vibe-rtk", "on")],
        ] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/embeddings",
                &case_headers,
                side.clone(),
            )
            .await;
            assert_ne!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "side {case_headers:?} stays valid"
            );
        }
        let count = json!({"model": "a/m", "max_tokens": 16,
                           "messages": [{"role": "user", "content": "hi"}]});
        for (case_headers, needle) in [
            (vec![("x-vibe-retry", "banana")], "x-vibe-retry"),
            (
                vec![("x-vibe-retry", "1"), ("x-vibe-retry", "2")],
                "x-vibe-retry",
            ),
            (
                vec![("x-vibe-affinity", "on"), ("x-vibe-affinity", "off")],
                "x-vibe-affinity",
            ),
            (
                vec![("x-vibe-session", "a"), ("x-vibe-session", "b")],
                "x-vibe-session",
            ),
        ] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/messages/count_tokens",
                &case_headers,
                count.clone(),
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "count {case_headers:?}"
            );
            let body = body_json(resp).await;
            assert_eq!(body["type"], "error", "count {case_headers:?}: {body}");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(needle),
                "count {case_headers:?}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn count_tokens_retry_rotates_head_wave78() {
        // Wave 78 batch B: a judge retry on count_tokens
        // must count against the candidate a generating
        // retry call would try first.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nhost = \"127.0.0.1\"\nauto_discover_proxies = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m1\"\n\
             [[providers.models]]\nid = \"m2\"\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m1\", \"p/m2\"]\n",
        )
        .expect("fixture config");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let body = json!({"model": "chain", "max_tokens": 16,
                          "messages": [{"role": "user", "content": "hi"}]});
        for (case_headers, served) in [
            (vec![], "p/m1"),
            (vec![("x-vibe-retry", "1")], "p/m2"),
            (vec![("x-vibe-retry", "true")], "p/m2"),
            (vec![("x-vibe-retry", "2")], "p/m1"),
            (vec![("x-vibe-affinity", "on")], "p/m1"),
        ] {
            let resp = request(
                state.clone(),
                "POST",
                "/v1/messages/count_tokens",
                &case_headers,
                body.clone(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{case_headers:?}");
            assert_eq!(
                resp.headers()
                    .get("x-vibe-router-served-model")
                    .and_then(|v| v.to_str().ok()),
                Some(served),
                "{case_headers:?} head"
            );
        }
    }

    #[test]
    fn sampling_ranges_and_chat_n_wave78() {
        // Wave 78 batch B: sampling validators were
        // type-only, so out-of-dialect values clamped
        // silently toward Anthropic or forwarded raw to
        // burn attempts elsewhere; chat `n` was unchecked.
        let chat = |extra: Value| {
            let mut body = json!({"model": "a/m",
                                  "messages": [{"role": "user", "content": "hi"}]});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };
        for (extra, needle) in [
            (json!({"temperature": -5}), "temperature"),
            (json!({"temperature": 999}), "temperature"),
            (json!({"temperature": 2.5}), "temperature"),
            (json!({"top_p": 7}), "top_p"),
            (json!({"top_p": -1}), "top_p"),
            (json!({"presence_penalty": 2.5}), "presence_penalty"),
            (json!({"presence_penalty": -2.5}), "presence_penalty"),
            (json!({"frequency_penalty": 3}), "frequency_penalty"),
            (json!({"frequency_penalty": -3}), "frequency_penalty"),
            (json!({"n": 0}), "`n`"),
            (json!({"n": -1}), "`n`"),
            (json!({"n": "2"}), "`n`"),
            (json!({"n": 1.5}), "`n`"),
        ] {
            let message = validate_chat_shape(&chat(extra.clone()))
                .unwrap_or_else(|| panic!("chat {extra} accepted"));
            assert!(message.contains(needle), "chat {extra}: {message}");
        }
        for extra in [
            json!({"temperature": 0}),
            json!({"temperature": 2}),
            json!({"temperature": 1.5}),
            json!({"top_p": 0}),
            json!({"top_p": 1}),
            json!({"presence_penalty": -2}),
            json!({"frequency_penalty": 2}),
            json!({"n": 1}),
            json!({"n": 3}),
            json!({"n": null}),
            json!({"temperature": null}),
        ] {
            assert_eq!(
                validate_chat_shape(&chat(extra.clone())),
                None,
                "chat {extra}"
            );
        }
        let anthropic = |extra: Value| {
            let mut body = json!({"model": "a/m", "max_tokens": 16,
                                  "messages": [{"role": "user", "content": "hi"}]});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };
        for (extra, needle) in [
            (json!({"temperature": -0.1}), "temperature"),
            (json!({"temperature": 1.5}), "temperature"),
            (json!({"top_p": 1.1}), "top_p"),
            (json!({"top_p": -0.1}), "top_p"),
            (json!({"top_k": -1}), "top_k"),
            (json!({"top_k": 1.5}), "top_k"),
        ] {
            let message = validate_anthropic_shape(&anthropic(extra.clone()))
                .unwrap_or_else(|| panic!("anthropic {extra} accepted"));
            assert!(message.contains(needle), "anthropic {extra}: {message}");
        }
        for extra in [
            json!({"temperature": 0}),
            json!({"temperature": 1}),
            json!({"top_p": 1}),
            json!({"top_k": 0}),
            json!({"top_k": 40}),
        ] {
            assert_eq!(
                validate_anthropic_shape(&anthropic(extra.clone())),
                None,
                "anthropic {extra}"
            );
        }
        let responses = |extra: Value| {
            let mut body = json!({"model": "a/m", "input": "hi"});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };
        for (extra, needle) in [
            (json!({"temperature": -1}), "temperature"),
            (json!({"temperature": 2.5}), "temperature"),
            (json!({"top_p": 7}), "top_p"),
            (json!({"top_p": -1}), "top_p"),
        ] {
            let (message, _) = validate_responses_shape(&responses(extra.clone()))
                .unwrap_or_else(|| panic!("responses {extra} accepted"));
            assert!(message.contains(needle), "responses {extra}: {message}");
        }
        for extra in [json!({"temperature": 2}), json!({"top_p": 1})] {
            assert_eq!(
                validate_responses_shape(&responses(extra.clone())),
                None,
                "responses {extra}"
            );
        }
    }

    #[test]
    fn multipart_temperature_range_wave78() {
        // Wave 78 batch B: the transcription temperature
        // part was never parsed, so garbage/out-of-range
        // forwarded for the upstream to reject.
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        for value in ["banana", "-1", "1.5", "nan", "inf", ""] {
            let parts = vec![
                part("model", None, "a/m"),
                part("file", Some("a.wav"), "WAV"),
                part("temperature", None, value),
            ];
            let message = validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts)
                .unwrap_or_else(|| panic!("temperature {value:?} accepted"));
            assert!(message.contains("temperature"), "{value:?}: {message}");
        }
        for value in ["0", "0.5", "1", " 0.25 "] {
            let parts = vec![
                part("model", None, "a/m"),
                part("file", Some("a.wav"), "WAV"),
                part("temperature", None, value),
            ];
            assert_eq!(
                validate_multipart_shape(UpstreamOperation::AudioTranscriptions, &parts),
                None,
                "temperature {value:?}"
            );
        }
    }

    #[test]
    fn multipart_part_duplicates_rfc5987_and_cte_wave78() {
        // Wave 78 batch B: duplicate disposition lines /
        // name / filename / content-type merged last-wins,
        // a parameter without `=` was skipped,
        // `filename*`/`name*` were dropped, and a base64
        // Content-Transfer-Encoding forwarded encoded
        // bytes as the file.
        for header in [
            "Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Disposition: form-data; name=\"other\"",
            "Content-Disposition: form-data; name=\"file\"; name=\"other\"",
            "Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"; filename=\"b.wav\"",
            "Content-Disposition: form-data; name=\"file\"\r\n\
             Content-Type: audio/wav\r\nContent-Type: text/plain",
            "Content-Disposition: form-data; name=\"file\"; stray",
            "Content-Disposition: form-data; name=\"file\"; filename*=caf%C3%A9.png",
            "Content-Disposition: form-data; name=\"file\"; filename*=UTF-8''caf%ZZ.png",
            "Content-Disposition: form-data; name=\"file\"; filename*=UTF-8''%FF.png",
            "Content-Disposition: form-data; name=\"file\"; filename*=KOI8-R''abc.png",
            "Content-Disposition: form-data; name*=UTF-8''file; name*=UTF-8''a; name*=UTF-8''b",
            "Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Transfer-Encoding: base64",
            "Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Transfer-Encoding: quoted-printable",
            "Content-Disposition: form-data; name=\"file\"\r\n\
             Content-Transfer-Encoding: binary\r\nContent-Transfer-Encoding: binary",
        ] {
            assert!(
                parse_multipart_part(header, b"DATA".to_vec()).is_err(),
                "must reject: {header:?}"
            );
        }
        // Only-filename* decodes; both spellings prefer the
        // decoded real name.
        let part = parse_multipart_part(
            "Content-Disposition: form-data; name=\"image\"; \
             filename*=UTF-8''caf%C3%A9.png",
            b"PNG".to_vec(),
        )
        .expect("filename* parses");
        assert_eq!(part.filename.as_deref(), Some("café.png"));
        let part = parse_multipart_part(
            "Content-Disposition: form-data; name=\"image\"; filename=\"cafe.png\"; \
             filename*=UTF-8'en'caf%C3%A9.png",
            b"PNG".to_vec(),
        )
        .expect("both spellings parse");
        assert_eq!(part.filename.as_deref(), Some("café.png"));
        // name* likewise.
        let part = parse_multipart_part(
            "Content-Disposition: form-data; name*=UTF-8''prom%70t",
            b"hi".to_vec(),
        )
        .expect("name* parses");
        assert_eq!(part.name, "prompt");
        // Identity transfer encodings stay accepted.
        for cte in ["7bit", "8bit", "binary", "BINARY"] {
            let header = format!(
                "Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
                 Content-Transfer-Encoding: {cte}"
            );
            assert!(
                parse_multipart_part(&header, b"WAV".to_vec()).is_ok(),
                "identity CTE {cte}"
            );
        }
    }

    #[tokio::test]
    async fn duplicate_content_type_is_loud_wave78() {
        // Wave 78 batch B: duplicate top-level
        // Content-Type was first-wins at JSON and
        // multipart ingress (wave-77 discipline: a
        // duplicate is loud even when identical).
        let state = open_state().await;
        let raw = |path: &'static str, content_types: Vec<&'static str>, body: &'static str| {
            let state = state.clone();
            async move {
                let mut req = axum::http::Request::builder()
                    .method("POST")
                    .uri(path)
                    .header(header::HOST, "127.0.0.1");
                for content_type in content_types {
                    req = req.header(header::CONTENT_TYPE, content_type);
                }
                router(state)
                    .oneshot(req.body(Body::from(body)).unwrap())
                    .await
                    .unwrap()
            }
        };
        let chat = r#"{"model":"a/m","messages":[{"role":"user","content":"hi"}]}"#;
        for content_types in [
            vec!["application/json", "application/json"],
            vec!["application/json", "text/plain"],
            vec!["text/plain", "application/json"],
        ] {
            let resp = raw("/v1/chat/completions", content_types.clone(), chat).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{content_types:?}");
            let body = body_json(resp).await;
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Content-Type"),
                "{content_types:?}: {body}"
            );
        }
        let form = "--abc\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n\
                    a/m\r\n--abc\r\nContent-Disposition: form-data; name=\"file\"; \
                    filename=\"a.wav\"\r\n\r\nWAV\r\n--abc--\r\n";
        let resp = raw(
            "/v1/audio/transcriptions",
            vec![
                "multipart/form-data; boundary=abc",
                "multipart/form-data; boundary=abc",
            ],
            form,
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "multipart duplicate CT"
        );
        let body = body_json(resp).await;
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Content-Type"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn null_means_unset_wave78() {
        // Wave 78 batch B: `stream: null` was a 400 on
        // chat/Anthropic/side but unset on Responses;
        // Anthropic sampling/tool_choice nulls and images
        // `n: null` were 400s while missing was fine.
        assert_eq!(
            validate_chat_shape(&json!({"model": "a/m", "stream": null,
                "messages": [{"role": "user", "content": "hi"}]})),
            None
        );
        assert_eq!(
            validate_anthropic_shape(&json!({"model": "a/m", "stream": null,
                "max_tokens": null, "temperature": null, "top_p": null,
                "top_k": null, "stop_sequences": null, "tool_choice": null,
                "messages": [{"role": "user", "content": "hi"}]})),
            None
        );
        assert_eq!(
            validate_side_shape(
                UpstreamOperation::Embeddings,
                &json!({"model": "a/m", "input": "hi", "stream": null}),
            ),
            None
        );
        assert_eq!(
            validate_side_shape(
                UpstreamOperation::ImagesGenerations,
                &json!({"model": "a/m", "prompt": "a cat", "n": null, "stream": null}),
            ),
            None
        );
        // A count carrying those nulls counts (and strips
        // them from any native forward, like tools/system).
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nhost = \"127.0.0.1\"\nauto_discover_proxies = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture config");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let resp = request(
            state,
            "POST",
            "/v1/messages/count_tokens",
            &[],
            json!({"model": "p/m", "stream": null, "max_tokens": null,
                   "temperature": null, "top_p": null, "top_k": null,
                   "stop_sequences": null, "tool_choice": null,
                   "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "null count fields");
    }

    #[test]
    fn moderations_bare_number_rejected_wave78() {
        // Wave 78 batch B: `input: [123]` was accepted
        // and forwarded while `input: 123` was rejected
        // and the error message itself said strings or
        // parts.
        for bad in [
            json!({"model": "a/m", "input": [123]}),
            json!({"model": "a/m", "input": ["hi", 123]}),
            json!({"model": "a/m", "input": 123}),
        ] {
            assert!(
                validate_side_shape(UpstreamOperation::Moderations, &bad).is_some(),
                "moderations {bad} must be loud"
            );
        }
        for good in [
            json!({"model": "a/m", "input": "hi"}),
            json!({"model": "a/m", "input": ["hi", "there"]}),
            json!({"model": "a/m", "input": [{"type": "text", "text": "hi"}]}),
        ] {
            assert_eq!(
                validate_side_shape(UpstreamOperation::Moderations, &good),
                None,
                "moderations {good}"
            );
        }
    }
}

#[cfg(test)]
mod wave79_batch_c_tests {
    use super::*;
    use tower::ServiceExt as _;

    async fn open_state() -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> Response {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "127.0.0.1");
        let body = if body.is_null() {
            Body::empty()
        } else {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        let mut req = req.body(body).unwrap();
        for (name, value) in headers {
            req.headers_mut().append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        router(state).oneshot(req).await.unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    fn stored_ref_provider() -> vibe_router_storage::RuntimeProvider {
        // A provider the operator seeded locally (CLI/store)
        // whose secrets are host references: the admin API
        // must never be able to repoint where the resolved
        // secret is delivered while preserving the reference.
        vibe_router_storage::RuntimeProvider {
            id: "seeded".into(),
            display_name: None,
            base_url: "https://93.184.216.34/v1".into(),
            format: None,
            auth_scheme: None,
            auth_secret: Some("env:VR_WAVE79_HOST_SECRET".into()),
            api_keys: vec![],
            key_strategy: None,
            headers: vec![("x-tenant".into(), "file:/tmp/vr-wave79-tenant".into())],
            models: vec![vibe_router_storage::RuntimeModel {
                id: "m1".into(),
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
                capabilities: Vec::new(),
            }],
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(true),
            last_health_check: None,
        }
    }

    #[tokio::test]
    async fn admin_repoint_with_preserved_env_file_refs_is_refused() {
        // Wave 79 batch C (HIGH): repointing base_url (or
        // changing auth_scheme/headers) while preserved
        // env:/file: references exist delivered the resolved
        // host secret to the new destination. Refuse unless
        // every reference-bearing field is re-supplied or
        // cleared in the same request.
        let state = open_state().await;
        state.store.upsert_provider(&stored_ref_provider()).unwrap();

        for update in [
            json!({"id": "seeded", "base_url": "https://93.184.216.35/v1"}),
            json!({"id": "seeded", "auth_scheme": "x-api-key"}),
            json!({"id": "seeded", "headers": [["x-other", "literal"]]}),
            // Re-supplying only the auth secret still leaves
            // the preserved header file: reference.
            json!({"id": "seeded", "base_url": "https://93.184.216.35/v1",
                   "auth_secret": "sk-literal-new"}),
        ] {
            let input: ProviderInput = serde_json::from_value(update.clone()).unwrap();
            let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "repoint must refuse: {update}"
            );
            let body = body_json(resp).await;
            assert!(
                body.to_string().contains("env:"),
                "error names the boundary: {body}"
            );
        }
        // Nothing moved.
        let stored = state.store.list_providers().unwrap();
        let rp = stored.iter().find(|p| p.id == "seeded").unwrap();
        assert_eq!(rp.base_url, "https://93.184.216.34/v1");

        // A no-op resave (same base_url) and a disable-only
        // update stay allowed: nothing is repointed.
        for update in [
            json!({"id": "seeded", "base_url": "https://93.184.216.34/v1"}),
            json!({"id": "seeded", "enabled": false}),
            json!({"id": "seeded", "enabled": true}),
        ] {
            let input: ProviderInput = serde_json::from_value(update.clone()).unwrap();
            let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
            assert_eq!(resp.status(), StatusCode::CREATED, "allowed: {update}");
        }

        // Re-supplying every reference-bearing field in the
        // same request makes the repoint the admin's own
        // literal secret: allowed.
        let input: ProviderInput = serde_json::from_value(json!({
            "id": "seeded",
            "base_url": "https://93.184.216.35/v1",
            "auth_secret": "sk-literal-new",
            "headers": [["x-tenant", "literal-tenant"]],
        }))
        .unwrap();
        let resp = api_provider_create(State(state.clone()), AdminJson(input)).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let stored = state.store.list_providers().unwrap();
        let rp = stored.iter().find(|p| p.id == "seeded").unwrap();
        assert_eq!(rp.base_url, "https://93.184.216.35/v1");
    }

    #[tokio::test]
    async fn duplicate_authorization_and_x_api_key_are_loud_400() {
        // Wave 79 batch C: duplicate Authorization / x-api-key
        // headers were first-wins silently, unlike x-vibe-*.
        // A conflicting Bearer + x-api-key pair keeps the
        // documented Bearer-first precedence.
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        cfg.server.api_keys = vec!["sk-inference".into()];
        cfg.server.admin_keys = vec!["sk-admin".into()];
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let chat = json!({"model": "a/m",
                          "messages": [{"role": "user", "content": "hi"}]});

        for (path, headers, body) in [
            (
                "/v1/chat/completions",
                vec![
                    ("authorization", "Bearer sk-inference"),
                    ("authorization", "Bearer sk-inference"),
                ],
                chat.clone(),
            ),
            (
                "/v1/chat/completions",
                vec![("x-api-key", "sk-inference"), ("x-api-key", "sk-inference")],
                chat.clone(),
            ),
            (
                "/v1/models",
                vec![
                    ("authorization", "Bearer sk-inference"),
                    ("authorization", "Bearer other"),
                ],
                Value::Null,
            ),
            (
                "/api/status",
                vec![
                    ("authorization", "Bearer sk-admin"),
                    ("authorization", "Bearer sk-admin"),
                ],
                Value::Null,
            ),
            (
                "/v1/messages",
                vec![("x-api-key", "sk-inference"), ("x-api-key", "sk-inference")],
                json!({"model": "a/m", "max_tokens": 16,
                       "messages": [{"role": "user", "content": "hi"}]}),
            ),
        ] {
            let method = if body.is_null() { "GET" } else { "POST" };
            let resp = request(state.clone(), method, path, &headers, body).await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "duplicate auth header on {path} must be a loud 400"
            );
            let body = body_json(resp).await;
            assert!(body.to_string().contains("exactly once"), "{path}: {body}");
        }

        // Conflicting pair: Bearer wins (documented), so a
        // valid Bearer + wrong x-api-key authenticates (the
        // request then fails routing, not auth), and a wrong
        // Bearer + valid x-api-key is a 401.
        let resp = request(
            state.clone(),
            "GET",
            "/v1/models",
            &[
                ("authorization", "Bearer sk-inference"),
                ("x-api-key", "wrong"),
            ],
            Value::Null,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "Bearer-first precedence");
        let resp = request(
            state.clone(),
            "GET",
            "/v1/models",
            &[
                ("authorization", "Bearer wrong"),
                ("x-api-key", "sk-inference"),
            ],
            Value::Null,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}
