//! End-to-end request-id correlation (wave 60 batch B).
//!
//! Every inference request is minted a server-generated id at
//! ingress — `vr_` + 32 lowercase hex chars — before auth,
//! permits, body parsing, or routing, so *every* outcome
//! carries it: success, stream, early-commit, cache hit,
//! routed error, and pre-routing rejection (401/400/413/415/
//! 408/503, wrong method, even a caught panic 500). The id
//! rides the response on both `x-vibe-request-id` and the
//! conventional `x-request-id` alias, and the same value is
//! stored on the request's usage row (`usage.request_id`,
//! schema v7), so a client holding a header can find exactly
//! its row via `GET /api/usage/recent?request_id=` or the
//! usage export.
//!
//! The id is always server-generated. An inbound
//! `x-request-id` / `x-vibe-request-id` is never adopted,
//! never stored, and never forwarded upstream: the
//! middleware strips both from the request head so no
//! downstream code can accidentally honour or relay a
//! client-minted value (a spoofed id must not let one
//! client squat another's correlation slot or smuggle a
//! string into the usage log). It is likewise never part
//! of the prompt-cache key — the key hashes body/model/
//! caller only — so two identical requests mint two ids
//! and the second still hits the first's cache entry.
//!
//! The same ingress also owns W3C trace-context
//! propagation (wave 71 batch B, `[trace_context]`, on by
//! default): a valid inbound `traceparent` is validated
//! strictly (any failure ignores the header — tracing never
//! breaks inference, never a 400), stripped from the
//! request head with `tracestate`/`baggage`, and carried as
//! a [`TraceContext`] extension the handlers thread to the
//! transport and the usage row. Every inference outcome
//! then echoes `x-vibe-trace-id` and the outbound
//! `traceparent` (`00-<trace-id>-<gateway-span>-<01|00>`),
//! overwriting any handler/upstream value; absent, invalid,
//! or disabled means neither header — a trace id is never
//! fabricated. `baggage` is never forwarded or stored
//! (deliberate non-goal). This propagates context and
//! records the trace id; it does not create, store, or
//! export spans, and the gateway span id is a hop identity
//! only — no span appears in any backend until an exporter
//! exists.
//!
//! The same ingress also owns the client deadline header
//! (`x-vibe-deadline-ms`, wave 72 batch B,
//! `strategy.allow_client_deadline`, on by default): one
//! positive-integer millisecond value, resolved once
//! against the ingress router snapshot's operator budget
//! (`min(request_budget_ms, header)`, tighten-only — a
//! larger value clamps, never extends) and carried as a
//! typed [`ClientDeadline`] extension the handlers thread
//! to the routing driver. The raw header is stripped from
//! the request head, so it is never forwarded upstream
//! and never enters the prompt-cache key. Every inference
//! outcome echoes `x-vibe-deadline-ms: <effective>` —
//! success, stream, early-commit, cache hit, routed
//! error, pre-routing rejection — overwriting any
//! handler/upstream value; the echo is the effective cap,
//! not remaining time. A malformed value (zero, negative,
//! non-integer, duplicate/multiple values) or a header
//! while the operator switch is off is a loud 400 in the
//! surface envelope, answered by the handler from the
//! extension's `Err` (auth and body parsing keep their
//! existing precedence, like every other `x-vibe-*`
//! header) with zero upstream contact and no echo — a
//! rejected deadline was never accepted, so echoing one
//! would claim a bound that does not apply. Accepted
//! headers book the status counters once the request is
//! known to be an authenticated inference outcome (wave
//! 74 audit: ingress counting let unauthenticated and
//! wrong-method presentations move them); the trace
//! counters share that scope. Echoes keep their
//! every-outcome scope either way.
//!
//! The same ingress also stamps the gateway-own
//! rate-limit headers (wave 73 batch B): when
//! `limits.per_api_key.requests_per_minute` is configured,
//! an authenticated inference response carries the
//! presenting key's exact fixed-window state in the
//! surface's conventional spelling —
//! `x-ratelimit-limit-requests` /
//! `x-ratelimit-remaining-requests` /
//! `x-ratelimit-reset-requests` (a duration, OpenAI-style)
//! on the OpenAI surfaces, `anthropic-ratelimit-requests-
//! limit` / `-remaining` / `-reset` (an RFC 3339 instant)
//! on `/v1/messages` and `count_tokens`. The permit
//! extractor identifies the presenting key's window
//! (after this request is booked, or as-is on a
//! pre-booking concurrency rejection; `remaining` 0 on
//! the RPM 429 itself) through a [`RateLimitReport`]
//! cell, and the figures are re-read from that window
//! when the headers are stamped (wave 74 audit: booking-
//! time figures stamped at response time overstated both
//! `remaining` and the reset wait on any slow request),
//! so
//! success, stream, early-commit, cache hit, routed
//! error, and permit rejections all carry it, while an
//! unauthenticated request (identity never verified), open
//! mode, an unconfigured cap, a wrong method, and a
//! preflight carry none — absent means no gateway per-key
//! cap applies to this caller, never zero and never
//! infinite. There are deliberately no token headers: no
//! per-key TPM cap exists to report, and inventing one
//! from upstream quota would mix scopes. For the same
//! reason every rate-limit name (both spellings, requests
//! and tokens, plus the generic trio) is stripped or
//! overwritten here on every inference outcome: the
//! numbers a client reads always describe this gateway's
//! own per-key cap, never a relayed upstream quota (which
//! under failover may belong to a model the next request
//! never touches, and is shared with other clients
//! besides). `remaining` is the state at response-header
//! time; concurrent requests on the same key may consume
//! more before the client acts, and the fixed window
//! refills in full at the reset, not gradually.
//!
//! The same ingress also owns client-stated request tags
//! (wave 74 batch B, `usage.record_request_tags`, on by
//! default): `x-vibe-tags` (comma-separated, with
//! `x-litellm-tags` as a migration alias; both present and
//! differing is a loud 400) is validated and stripped at
//! ingress, never forwarded upstream and never part of
//! the prompt-cache key. Body `metadata.tags` on the JSON
//! surfaces is the second spelling (header wins; the body
//! spelling is still validated loud, and the body itself
//! is forwarded exactly as it arrived, so body tags reach
//! the upstream inside `metadata`). Handlers resolve the
//! two spellings through the [`InferenceTags`] extension
//! before any cache lookup or upstream contact; the
//! canonical sorted set rides the usage row and echoes on
//! `x-vibe-router-tags` on every inference outcome that
//! carried valid tags (success, stream, early-commit,
//! cache hit, routed error, pre-routing rejection after
//! validation), overwriting any handler/upstream value,
//! and is absent when untagged or rejected. The echo is
//! stamped from a report cell the handler fills at
//! resolution (pre-filled at ingress for header tags, so
//! extractor rejections echo too); a body-tagged request
//! rejected before the handler could validate the body
//! (auth, wrong method) echoes nothing, because its tags
//! were never validated. Malformed tags, a differing
//! alias pair, or tags while the operator switch is off
//! are a loud 400 in the surface envelope with zero
//! upstream contact and no echo. Tags are self-asserted
//! and untrusted: an attribution label, never an
//! identity, never used for auth, routing, affinity,
//! rate limiting, budgets, or the cache key. The tagged
//! counter books authenticated inference outcomes only,
//! like the deadline/trace counters.
//!
//! Generation is zero-dependency: a per-process seed
//! (32 bytes from `/dev/urandom` where available, mixed
//! with the process start time and pid) hashed once with
//! SHA-256, then each id is the first 16 bytes of
//! SHA-256(seed || atomic counter). The counter makes ids
//! unique within the process under any concurrency; the
//! seed makes them unguessable and distinct across
//! restarts, so an id from a previous run cannot collide
//! with a row this run books.

use std::io::Read as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use sha2::{Digest, Sha256};
use vibe_router_core::{ClientDeadline, RequestTags, TraceContext};

use crate::state::{AppState, ClientRateLimit, PerKeyGate};

/// The correlation id minted for one inference request,
/// inserted as a request extension by [`request_id_layer`]
/// and read by the inference handlers (via the
/// `InferenceRequestId` extractor in `routes`) to thread
/// into the usage row.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

/// Inference paths that mint an id. Exact matches only:
/// `/v1/models` and `/v1/assignment` are reads, not
/// inference, and mint nothing; an unknown `/v1/*` path is
/// a 404 for a surface that does not exist, not an
/// inference request. A wrong method on a known inference
/// path still mints (the path is the surface, whatever the
/// verb). `count_tokens` mints and answers the headers but
/// books no usage row, so its id correlates to nothing
/// stored — header-only, by design.
const INFERENCE_PATHS: [&str; 12] = [
    "/v1/chat/completions",
    "/v1/messages",
    "/v1/messages/count_tokens",
    "/v1/responses",
    "/v1/embeddings",
    "/v1/rerank",
    "/v1/moderations",
    "/v1/audio/speech",
    "/v1/audio/transcriptions",
    "/v1/audio/translations",
    "/v1/images/generations",
    "/v1/images/edits",
];

fn is_inference_path(path: &str) -> bool {
    INFERENCE_PATHS.contains(&path)
}

/// Per-process seed: SHA-256 over a domain string, the
/// process start time (first-mint time, nanosecond
/// resolution), the pid, and 32 bytes of OS randomness
/// where the platform offers `/dev/urandom`. The time+pid
/// pair alone already separates restarts on one host; the
/// OS bytes make the seed unguessable even to a client
/// that knows both.
fn process_seed() -> &'static [u8; 32] {
    static SEED: OnceLock<[u8; 32]> = OnceLock::new();
    SEED.get_or_init(|| {
        let mut hasher = Sha256::new();
        hasher.update(b"vibe-router/request-id/v1");
        let start_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.update(start_nanos.to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        let mut os_bytes = [0u8; 32];
        if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
            let _ = file.read_exact(&mut os_bytes);
        }
        hasher.update(os_bytes);
        hasher.finalize().into()
    })
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Mint the next request id: `vr_` + hex of the first 16
/// bytes of SHA-256(seed || counter). The atomic counter
/// is the uniqueness guarantee (no two mints in this
/// process share a counter value, however concurrent);
/// 128 bits of hash output keep accidental collision
/// across processes/restarts negligible.
pub fn generate() -> String {
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(process_seed());
    hasher.update(counter.to_le_bytes());
    let digest = hasher.finalize();
    let mut id = String::with_capacity(35);
    id.push_str("vr_");
    for byte in &digest[..16] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

/// The validated trace context for one inference request,
/// inserted as a request extension by
/// [`request_id_layer`] when the client sent a valid
/// `traceparent` and propagation is enabled. Absent
/// otherwise — handlers read `Option<TraceContext>` and an
/// absent extension means no forwarding, no echo, and a
/// NULL `usage.trace_id`.
#[derive(Debug, Clone)]
pub struct InferenceTrace(pub TraceContext);

/// The resolved client deadline for one inference
/// request, inserted as a request extension by
/// [`request_id_layer`] whenever the client presented
/// `x-vibe-deadline-ms`: `Ok(Some(deadline))` for an
/// accepted header (already clamped to the operator
/// budget, already counted, already echoed by the
/// middleware), `Err(message)` for a loud surface 400
/// (malformed value, duplicate/multiple values, or the
/// operator switch off). Absent extension = no header =
/// the operator budget alone. Handlers read it through
/// the `InferenceDeadline` extractor in `routes` and
/// thread the `Some` value to the routing driver; the
/// raw header was stripped at ingress, so this extension
/// is the only deadline state a handler can see.
#[derive(Debug, Clone)]
pub struct InferenceDeadline(pub Result<Option<ClientDeadline>, String>);

/// The echo/counter cell for one request's resolved tags
/// (wave 74 batch B), shared between the ingress
/// middleware and the handler through [`InferenceTags`]:
/// pre-filled at ingress when valid header tags arrived
/// (so extractor rejections and wrong-method outcomes
/// echo), filled or cleared by the handler when it
/// resolves the header/body spellings (body tags are
/// only known after the body parses; a validation
/// failure clears it, so a rejected tag set never echoes
/// as if recorded). The middleware stamps
/// `x-vibe-router-tags` from the final value and books
/// the tagged counter from it, so echo, counter, and the
/// usage row all state the same canonical set.
#[derive(Clone, Default)]
pub struct TagsReport(pub Arc<parking_lot::Mutex<Option<RequestTags>>>);

impl TagsReport {
    fn record(&self, tags: Option<RequestTags>) {
        *self.0.lock() = tags;
    }

    fn snapshot(&self) -> Option<RequestTags> {
        self.0.lock().clone()
    }
}

/// The client-stated request tags for one inference
/// request (wave 74 batch B), inserted as a request
/// extension by [`request_id_layer`] on every inference
/// request: the validated header spelling (`None` when
/// neither header arrived, `Err(message)` for a loud
/// surface 400), the ingress snapshot of
/// `usage.record_request_tags` (one request never splits
/// across a reload), and the echo report cell. Handlers
/// read it through the `InferenceTags` extractor in
/// `routes` and call [`InferenceTags::resolve`] (JSON
/// surfaces) or [`InferenceTags::resolve_header_only`]
/// (multipart) before any cache lookup or upstream
/// contact. The raw headers were stripped at ingress, so
/// this extension is the only header-tag state a handler
/// can see.
#[derive(Clone)]
pub struct InferenceTags {
    header: Option<Result<RequestTags, String>>,
    enabled: bool,
    report: TagsReport,
}

impl InferenceTags {
    /// Direct-handler-call fallback (tests outside the
    /// production layer stack): no header tags, recording
    /// enabled, a private report cell no middleware will
    /// stamp. Production always carries the middleware's
    /// extension.
    pub fn absent() -> Self {
        Self {
            header: None,
            enabled: true,
            report: TagsReport::default(),
        }
    }

    /// Resolve the header and body spellings for a JSON
    /// surface: header wins, the body spelling
    /// (`metadata.tags`, read-only extraction; the body
    /// is forwarded exactly as it arrived) is validated
    /// either way, and tags while recording is disabled
    /// are a loud 400 naming the switch. On success the
    /// canonical set is recorded for the echo/counter
    /// and returned as the usage-row shape; on failure
    /// the report is cleared (no echo) and the message
    /// is the handler's surface 400.
    pub fn resolve(&self, body: &serde_json::Value) -> Result<Option<Vec<String>>, String> {
        let body_tags = vibe_router_core::extract_body_request_tags(body);
        self.resolve_spellings(body_tags)
    }

    /// Resolve for a surface with no JSON body spelling
    /// (multipart): the header spelling alone, same
    /// validation, disabled-switch, and echo rules.
    pub fn resolve_header_only(&self) -> Result<Option<Vec<String>>, String> {
        self.resolve_spellings(Ok(None))
    }

    fn resolve_spellings(
        &self,
        body_tags: Result<Option<RequestTags>, String>,
    ) -> Result<Option<Vec<String>>, String> {
        let resolved = (|| {
            let header = match &self.header {
                None => None,
                Some(Ok(tags)) => Some(tags.clone()),
                Some(Err(message)) => return Err(message.clone()),
            };
            let body = body_tags?;
            let chosen = header.or(body);
            if chosen.is_some() && !self.enabled {
                return Err(vibe_router_core::REQUEST_TAGS_DISABLED_MESSAGE.to_string());
            }
            Ok(chosen)
        })();
        match resolved {
            Ok(chosen) => {
                self.report.record(chosen.clone());
                Ok(chosen.map(RequestTags::into_vec))
            }
            Err(message) => {
                self.report.record(None);
                Err(message)
            }
        }
    }
}

/// Read one tags header spelling from the request head:
/// `None` when absent, the canonical set when present
/// and valid, `Err(message)` when present and malformed
/// (including a non-UTF8 value). Multiple values of the
/// one name join with commas, the HTTP list convention,
/// before validation.
fn read_tags_header(req: &Request, name: &str) -> Option<Result<RequestTags, String>> {
    let values: Vec<Option<String>> = req
        .headers()
        .get_all(name)
        .iter()
        .map(|value| value.to_str().ok().map(str::to_string))
        .collect();
    match values.as_slice() {
        [] => None,
        _ if values.iter().any(Option::is_none) => {
            Some(Err(format!("`{name}` header must be valid UTF-8")))
        }
        _ => {
            let joined = values
                .into_iter()
                .map(Option::unwrap_or_default)
                .collect::<Vec<_>>()
                .join(",");
            Some(vibe_router_core::parse_request_tags_header(&joined, name))
        }
    }
}

/// The gateway-own rate-limit report cell for one
/// inference request (wave 73 batch B), inserted empty by
/// [`request_id_layer`] and filled by the permit
/// extractor once the presenting key is authenticated and
/// its RPM window is known (booked, or read as-is on a
/// pre-booking rejection). It carries the window's
/// identity — the gate generation that booked this
/// request plus the key slot — not booking-time figures:
/// the middleware re-reads the window when it stamps the
/// headers after the handler returns (wave 74 audit), so
/// `remaining` and the reset describe response-header
/// time, including bookings other requests on the same
/// key made while this one ran and a window that rolled
/// over meanwhile. Every outcome the permit stage
/// reached carries them, extractor rejections included.
/// Still empty (unauthenticated, open mode, no RPM cap
/// configured at booking, wrong method) means no
/// headers: the absence is the honest signal, and the
/// middleware strips the names so nothing downstream can
/// invent them. A cap removed by reload mid-request
/// re-reads as absent, the current truth; a cap added
/// mid-request never appears, because this request was
/// never booked against it.
/// The booked window's identity: gate generation + key slot.
type RateLimitSource = (Arc<PerKeyGate>, Option<usize>);

#[derive(Clone, Default)]
pub struct RateLimitReport(pub Arc<parking_lot::Mutex<Option<RateLimitSource>>>);

impl RateLimitReport {
    /// Record the presenting key's window identity.
    /// Called once, by the permit extractor; records
    /// nothing when no RPM cap applied to this request.
    pub fn record(&self, gate: Option<Arc<PerKeyGate>>, key: Option<usize>) {
        let source = gate.filter(|gate| gate.rpm_snapshot(key).is_some());
        *self.0.lock() = source.map(|gate| (gate, key));
    }

    /// The window's state right now, at stamp time.
    fn snapshot(&self) -> Option<ClientRateLimit> {
        let source = self.0.lock().clone()?;
        source.0.rpm_snapshot(source.1)
    }
}

/// Authenticated-inference marker for one request (wave
/// 74 audit), inserted unset by [`request_id_layer`] and
/// set by the auth extractors when they pass (open mode
/// passes: it is the configured auth verdict). The
/// middleware books the deadline/trace status counters
/// only when this is set after the handler returns, so
/// unauthenticated, wrong-method, preflight, and
/// guard-rejected presentations — none of which reach an
/// auth extractor — never move them. Direct handler
/// calls without the middleware carry no marker and book
/// nothing, matching the rate-limit cell.
#[derive(Clone, Default)]
pub struct AuthenticatedInference(pub Arc<AtomicBool>);

impl AuthenticatedInference {
    pub fn mark(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn is_marked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Every rate-limit header name this gateway owns on
/// inference responses, both surface spellings, requests
/// and tokens, plus the generic trio some providers send.
/// All are stripped or overwritten by the middleware on
/// every inference outcome (see module docs): a client
/// must never read an upstream quota, a token figure this
/// gateway does not cap, or another scope's numbers as
/// its own gateway cap.
const RATE_LIMIT_HEADER_NAMES: [&str; 21] = [
    "x-ratelimit-limit-requests",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-reset-requests",
    "x-ratelimit-limit-tokens",
    "x-ratelimit-remaining-tokens",
    "x-ratelimit-reset-tokens",
    "x-ratelimit-limit",
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
    "anthropic-ratelimit-requests-limit",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-requests-reset",
    "anthropic-ratelimit-tokens-limit",
    "anthropic-ratelimit-tokens-remaining",
    "anthropic-ratelimit-tokens-reset",
    "anthropic-ratelimit-input-tokens-limit",
    "anthropic-ratelimit-input-tokens-remaining",
    "anthropic-ratelimit-input-tokens-reset",
    "anthropic-ratelimit-output-tokens-limit",
    "anthropic-ratelimit-output-tokens-remaining",
    "anthropic-ratelimit-output-tokens-reset",
];

/// The Anthropic-spelled surfaces; every other inference
/// path takes the OpenAI spelling, mirroring the error
/// envelopes.
fn is_anthropic_path(path: &str) -> bool {
    matches!(path, "/v1/messages" | "/v1/messages/count_tokens")
}

/// OpenAI-style reset duration (`59s`, `1m0s`): whole
/// seconds, rounded up, so the stated wait never promises
/// a refill before the window actually rolls. The window
/// is 60 s, so this never exceeds `1m0s` in practice; the
/// minute form exists for exactness at the boundary.
fn format_reset_duration(reset_after: std::time::Duration) -> String {
    let secs = reset_after.as_secs() + u64::from(reset_after.subsec_nanos() > 0);
    let secs = secs.max(1);
    if secs >= 60 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Anthropic-style reset instant: RFC 3339 UTC for
/// `now + reset_after`, rounded up to whole seconds for
/// the same never-early reason as
/// [`format_reset_duration`]. Civil-from-days conversion
/// inline — no date crate for one header.
fn format_reset_rfc3339(now: SystemTime, reset_after: std::time::Duration) -> Option<String> {
    let target = now.checked_add(reset_after)?;
    let epoch = target.duration_since(UNIX_EPOCH).ok()?;
    let secs = epoch.as_secs() + u64::from(epoch.subsec_nanos() > 0);
    let days = i64::try_from(secs / 86_400).ok()?;
    let day_secs = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    Some(format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        day_secs / 3600,
        (day_secs % 3600) / 60,
        day_secs % 60
    ))
}

/// Stamp (or strip) the gateway-own rate-limit headers on
/// one inference response. A snapshot stamps the surface
/// spelling and strips every other name; no snapshot
/// strips all of them. The reset header rides only while
/// a window is running — an idle window has no reset
/// phase to state.
fn stamp_rate_limit_headers(resp: &mut Response, path: &str, snapshot: Option<ClientRateLimit>) {
    for name in RATE_LIMIT_HEADER_NAMES {
        resp.headers_mut().remove(name);
    }
    let Some(snapshot) = snapshot else {
        return;
    };
    let (limit_name, remaining_name, reset_name, reset_value) = if is_anthropic_path(path) {
        (
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
            snapshot
                .reset_after
                .and_then(|d| format_reset_rfc3339(SystemTime::now(), d)),
        )
    } else {
        (
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
            snapshot.reset_after.map(format_reset_duration),
        )
    };
    for (name, value) in [
        (limit_name, snapshot.limit.to_string()),
        (remaining_name, snapshot.remaining.to_string()),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value) {
            resp.headers_mut().insert(name, value);
        }
    }
    if let Some(reset) = reset_value {
        if let Ok(value) = HeaderValue::from_str(&reset) {
            resp.headers_mut().insert(reset_name, value);
        }
    }
}

/// Derive this hop's gateway span id from the minted
/// request id: first 8 bytes of SHA-256(domain || request
/// id), hex. One span per client request, reused on every
/// upstream attempt (rotation/retry/failover share one
/// parent), stable for the request and distinct across
/// requests because request ids are. The all-zero span id
/// is invalid in W3C, so a zero derivation rehashes with a
/// counter until nonzero (a 2^-64 event, handled anyway).
pub fn derive_gateway_span_id(request_id: &str) -> String {
    let mut counter = 0u64;
    loop {
        let mut hasher = Sha256::new();
        hasher.update(b"vibe-router/trace-context/gateway-span/v1");
        hasher.update(request_id.as_bytes());
        if counter > 0 {
            hasher.update(counter.to_le_bytes());
        }
        let digest = hasher.finalize();
        if digest[..8].iter().any(|b| *b != 0) {
            let mut span = String::with_capacity(16);
            for byte in &digest[..8] {
                span.push_str(&format!("{byte:02x}"));
            }
            return span;
        }
        counter += 1;
    }
}

/// Ingress middleware: mint, strip any inbound id headers,
/// expose the id to handlers as an extension, and stamp
/// both response headers on whatever comes back — handler
/// response, extractor rejection, guard rejection, 405,
/// or the panic guard's 500 (this layer sits outside
/// `catch_panics` and the host guard, inside CORS so a
/// preflight — not an inference request — mints nothing).
/// Handler-set values are overwritten: the header the
/// client reads is always the id the row stores.
///
/// A CORS preflight (`OPTIONS` +
/// `Access-Control-Request-Method`) mints nothing (wave
/// 62 audit): an allowlisted preflight is answered by the
/// CORS layer before this one, but a refused preflight
/// (foreign origin, or CORS disabled) fell through and
/// minted correlation headers for a request that is not
/// inference. Plain `OPTIONS` without the preflight
/// header is an ordinary wrong-method verdict and still
/// mints.
pub async fn request_id_layer(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    if !is_inference_path(req.uri().path()) {
        return next.run(req).await;
    }
    if req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        // Still never adopt or forward a client-minted id,
        // and a preflight propagates no trace context.
        req.headers_mut().remove("x-request-id");
        req.headers_mut().remove("x-vibe-request-id");
        strip_trace_headers(&mut req);
        req.headers_mut().remove("x-vibe-deadline-ms");
        req.headers_mut().remove("x-vibe-tags");
        req.headers_mut().remove("x-litellm-tags");
        let path = req.uri().path().to_string();
        let mut resp = next.run(req).await;
        // A preflight books nothing and verifies no
        // identity: no rate-limit headers, and none may be
        // invented downstream either.
        stamp_rate_limit_headers(&mut resp, &path, None);
        // A preflight states no tags: nothing echoes.
        resp.headers_mut().remove("x-vibe-router-tags");
        return resp;
    }
    let id = generate();
    // Never adopt or forward a client-minted id.
    req.headers_mut().remove("x-request-id");
    req.headers_mut().remove("x-vibe-request-id");
    req.extensions_mut().insert(RequestId(id.clone()));
    // W3C trace context (wave 71 batch B): read the raw
    // headers exactly once, then strip them from the head
    // either way — downstream code only ever sees the
    // validated extension, never a client string it could
    // relay by accident. Exactly one `traceparent` value
    // is required (multiple values are invalid, never
    // first-wins); a non-UTF8 value is invalid. While
    // disabled the headers are stripped unread: nothing is
    // forwarded, echoed, stored, or counted.
    // Counter scope (wave 74 audit): presentations are
    // remembered here and booked after the handler
    // returns, only for an authenticated inference
    // outcome (see [`AuthenticatedInference`]).
    let authenticated = AuthenticatedInference::default();
    req.extensions_mut().insert(authenticated.clone());
    let mut trace_presented: Option<bool> = None;
    let trace = if state.trace_context_enabled() {
        let presented: Vec<&str> = req
            .headers()
            .get_all("traceparent")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        let presented_count = req.headers().get_all("traceparent").iter().count();
        let parsed = if presented_count == 1 && presented.len() == 1 {
            vibe_router_core::parse_traceparent(presented[0])
        } else {
            None
        };
        if presented_count > 0 {
            trace_presented = Some(parsed.is_some());
        }
        parsed.map(|parsed| {
            // `tracestate` forwards verbatim only as a
            // single value; multiple values drop it alone.
            let tracestate_values: Vec<&str> = req
                .headers()
                .get_all("tracestate")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .collect();
            let tracestate_count = req.headers().get_all("tracestate").iter().count();
            let tracestate = if tracestate_count == 1 && tracestate_values.len() == 1 {
                Some(tracestate_values[0])
            } else {
                None
            };
            TraceContext::new(parsed, tracestate, derive_gateway_span_id(&id))
        })
    } else {
        None
    };
    strip_trace_headers(&mut req);
    if let Some(trace) = &trace {
        req.extensions_mut().insert(InferenceTrace(trace.clone()));
    }
    // Client deadline (wave 72 batch B): read the raw
    // header exactly once, then strip it from the head
    // either way — downstream code only ever sees the
    // resolved extension, never a client string it could
    // relay upstream or key a cache entry by. Exactly one
    // value is required: duplicates/multiple values are a
    // loud 400, never first-wins or min-of-many (two
    // stated bounds are a client bug, and silently picking
    // one would apply a bound nobody stated). Resolution
    // is against the ingress snapshot's policy, so the
    // echo, the counters (booked below, authenticated
    // outcomes only), and the bound routing applies all
    // describe the same snapshot even if a reload lands
    // mid-request.
    let deadline_values: Vec<Option<String>> = req
        .headers()
        .get_all("x-vibe-deadline-ms")
        .iter()
        .map(|value| value.to_str().ok().map(str::to_string))
        .collect();
    req.headers_mut().remove("x-vibe-deadline-ms");
    let deadline: Option<Result<Option<ClientDeadline>, String>> =
        match deadline_values.as_slice() {
            [] => None,
            [Some(raw)] => Some(
                vibe_router_core::parse_client_deadline_ms(raw).and_then(|requested| {
                    let router = state.router();
                    let policy = router.policy();
                    if !policy.allow_client_deadline {
                        return Err(
                            vibe_router_core::CLIENT_DEADLINE_DISABLED_MESSAGE.to_string()
                        );
                    }
                    let operator_ms =
                        u64::try_from(policy.request_budget.as_millis()).unwrap_or(u64::MAX);
                    let resolved = ClientDeadline::resolve(requested, operator_ms);
                    Ok(Some(resolved))
                }),
            ),
            [_] => Some(Err(
                "`x-vibe-deadline-ms` header must be valid UTF-8".to_string(),
            )),
            _ => Some(Err(
                "`x-vibe-deadline-ms` header must appear exactly once;                  duplicate or multiple values are not merged"
                    .to_string(),
            )),
        };
    if let Some(deadline) = &deadline {
        req.extensions_mut()
            .insert(InferenceDeadline(deadline.clone()));
    }
    // Client-stated request tags (wave 74 batch B): read
    // both header spellings exactly once, then strip them
    // from the head either way, so header tags are never
    // forwarded upstream and never enter the cache key.
    // Both spellings present must state the identical
    // canonical set; differing sets are a loud 400 (two
    // stated label sets are a client bug, and silently
    // picking one would attribute spend to labels nobody
    // chose). While recording is disabled a stated header
    // is refused loud naming the switch, after syntax
    // validation (the deadline precedent). The extension
    // is inserted on every inference request, header or
    // not: body tags resolve through it too.
    let vibe_tags = read_tags_header(&req, "x-vibe-tags");
    let litellm_tags = read_tags_header(&req, "x-litellm-tags");
    req.headers_mut().remove("x-vibe-tags");
    req.headers_mut().remove("x-litellm-tags");
    let tags_enabled = state.record_request_tags();
    let header_tags: Option<Result<RequestTags, String>> = match (vibe_tags, litellm_tags) {
        (None, None) => None,
        (Some(result), None) | (None, Some(result)) => Some(result),
        (Some(Err(message)), _) | (_, Some(Err(message))) => Some(Err(message)),
        (Some(Ok(vibe)), Some(Ok(litellm))) => {
            if vibe == litellm {
                Some(Ok(vibe))
            } else {
                Some(Err(
                    "`x-vibe-tags` and `x-litellm-tags` state different tag sets; \
                     send only one spelling, or identical sets in both"
                        .to_string(),
                ))
            }
        }
    }
    .map(|result| {
        result.and_then(|tags| {
            if tags_enabled {
                Ok(tags)
            } else {
                Err(vibe_router_core::REQUEST_TAGS_DISABLED_MESSAGE.to_string())
            }
        })
    });
    let tags_report = TagsReport::default();
    if let Some(Ok(tags)) = &header_tags {
        // Pre-fill the echo cell: an extractor rejection
        // or wrong-method outcome still echoes the valid
        // stated tags. The handler's resolution may
        // replace or clear it (body validation failure).
        tags_report.record(Some(tags.clone()));
    }
    req.extensions_mut().insert(InferenceTags {
        header: header_tags,
        enabled: tags_enabled,
        report: tags_report.clone(),
    });
    // Gateway-own rate-limit headers (wave 73 batch B):
    // the permit extractor fills this cell once the key is
    // authenticated and booked (or rejected); the stamp
    // below runs on whatever comes back, extractor
    // rejections included.
    let rate_limit_report = RateLimitReport::default();
    req.extensions_mut().insert(rate_limit_report.clone());
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;
    // Deadline/trace counters (wave 74 audit): only an
    // authenticated inference outcome books them. The
    // echoes below keep their every-outcome scope.
    if authenticated.is_marked() {
        if let Some(valid) = trace_presented {
            state.record_trace_context(valid);
        }
        if let Some(Ok(Some(resolved))) = &deadline {
            state.record_client_deadline(resolved.clamped());
        }
        if tags_report.snapshot().is_some() {
            state.record_tagged_request();
        }
    }
    stamp_rate_limit_headers(&mut resp, &path, rate_limit_report.snapshot());
    if let Ok(value) = HeaderValue::from_str(&id) {
        resp.headers_mut()
            .insert("x-vibe-request-id", value.clone());
        resp.headers_mut().insert("x-request-id", value);
    }
    // Trace echo on every inference outcome, overwriting
    // any handler/upstream value: the headers the client
    // reads are always this hop's, never a relayed
    // upstream span. Absent/invalid/disabled strips both
    // names instead, so a handler cannot invent one.
    match &trace {
        Some(trace) => {
            if let Ok(value) = HeaderValue::from_str(trace.trace_id()) {
                resp.headers_mut().insert("x-vibe-trace-id", value);
            }
            if let Ok(value) = HeaderValue::from_str(&trace.outbound_traceparent()) {
                resp.headers_mut().insert("traceparent", value);
            }
        }
        None => {
            resp.headers_mut().remove("x-vibe-trace-id");
            resp.headers_mut().remove("traceparent");
        }
    }
    // Deadline echo on every inference outcome,
    // overwriting any handler/upstream value: the header
    // the client reads is the effective cap routing
    // applied (or would have, on a pre-routing rejection
    // or cache hit). Absent or rejected strips the name
    // instead, so a handler/upstream cannot invent one
    // and a refused deadline never echoes as if accepted.
    match &deadline {
        Some(Ok(Some(resolved))) => {
            if let Ok(value) = HeaderValue::from_str(&resolved.effective_ms().to_string()) {
                resp.headers_mut().insert("x-vibe-deadline-ms", value);
            }
        }
        _ => {
            resp.headers_mut().remove("x-vibe-deadline-ms");
        }
    }
    // Tags echo on every inference outcome that carried
    // valid tags, overwriting any handler/upstream value:
    // the header the client reads is the canonical set
    // the usage row records (or would have, on a
    // pre-routing rejection or cache hit; count_tokens
    // books no row and stores nothing). Untagged or
    // rejected strips the name instead, so nothing can
    // invent a label set the request never stated.
    match tags_report.snapshot() {
        Some(tags) => {
            if let Ok(value) = HeaderValue::from_str(&tags.canonical_header()) {
                resp.headers_mut().insert("x-vibe-router-tags", value);
            }
        }
        None => {
            resp.headers_mut().remove("x-vibe-router-tags");
        }
    }
    resp
}

/// Remove the raw trace headers from the request head:
/// `traceparent`/`tracestate` are consumed into the
/// validated extension (or ignored), and `baggage` is a
/// deliberate non-goal — stripped here, never forwarded,
/// never stored (it routinely carries user/session ids).
fn strip_trace_headers(req: &mut Request) {
    req.headers_mut().remove("traceparent");
    req.headers_mut().remove("tracestate");
    req.headers_mut().remove("baggage");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn generated_ids_are_well_formed() {
        for _ in 0..100 {
            let id = generate();
            assert!(vibe_router_storage::is_valid_request_id(&id), "{id}");
            assert_eq!(id.len(), 35);
        }
    }

    #[test]
    fn concurrent_mints_never_collide() {
        let threads: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| (0..500).map(|_| generate()).collect::<Vec<_>>()))
            .collect();
        let mut seen = HashSet::new();
        for thread in threads {
            for id in thread.join().unwrap() {
                assert!(seen.insert(id), "duplicate id minted");
            }
        }
        assert_eq!(seen.len(), 4000);
    }

    #[test]
    fn gateway_span_derivation_is_stable_distinct_nonzero() {
        let a = derive_gateway_span_id("vr_0123456789abcdef0123456789abcdef");
        let again = derive_gateway_span_id("vr_0123456789abcdef0123456789abcdef");
        let b = derive_gateway_span_id("vr_fedcba9876543210fedcba9876543210");
        assert_eq!(a, again, "same request id, same span");
        assert_ne!(a, b, "distinct requests, distinct spans");
        for span in [&a, &b] {
            assert_eq!(span.len(), 16);
            assert!(
                span.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                "lowercase hex: {span}"
            );
            assert!(span.bytes().any(|c| c != b'0'), "nonzero: {span}");
        }
        // Every minted id derives a nonzero span.
        for _ in 0..100 {
            let span = derive_gateway_span_id(&generate());
            assert!(span.bytes().any(|c| c != b'0'), "{span}");
        }
    }

    #[test]
    fn reset_duration_rounds_up_never_early() {
        use std::time::Duration;
        assert_eq!(format_reset_duration(Duration::from_millis(1)), "1s");
        assert_eq!(format_reset_duration(Duration::from_secs(59)), "59s");
        assert_eq!(
            format_reset_duration(Duration::from_millis(59_001)),
            "1m0s",
            "ceil, never a refill promised early"
        );
        assert_eq!(format_reset_duration(Duration::from_secs(60)), "1m0s");
    }

    #[test]
    fn reset_rfc3339_is_exact_and_rounds_up() {
        use std::time::Duration;
        // 2026-12-20T00:00:00Z = 1797724800.
        let now = UNIX_EPOCH + Duration::from_secs(1_797_724_800);
        assert_eq!(
            format_reset_rfc3339(now, Duration::from_secs(90)).unwrap(),
            "2026-12-20T00:01:30Z"
        );
        assert_eq!(
            format_reset_rfc3339(now, Duration::from_millis(1)).unwrap(),
            "2026-12-20T00:00:01Z",
            "sub-second remainder ceils to the next second"
        );
        // Leap day + year rollover through the civil math.
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_164_800); // 2024-02-29T00:00:00Z
        assert_eq!(
            format_reset_rfc3339(leap, Duration::from_secs(86_400)).unwrap(),
            "2024-03-01T00:00:00Z"
        );
        let year_end = UNIX_EPOCH + Duration::from_secs(1_798_761_599); // 2026-12-31T23:59:59Z
        assert_eq!(
            format_reset_rfc3339(year_end, Duration::from_secs(1)).unwrap(),
            "2027-01-01T00:00:00Z"
        );
    }

    #[test]
    fn stamp_uses_surface_spelling_and_strips_everything_else() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        let snapshot = ClientRateLimit {
            limit: 10,
            remaining: 7,
            reset_after: Some(std::time::Duration::from_secs(42)),
        };
        // OpenAI surface: x-ratelimit-* stamped, planted
        // upstream/token/anthropic values stripped.
        let mut resp = StatusCode::OK.into_response();
        for name in RATE_LIMIT_HEADER_NAMES {
            resp.headers_mut()
                .insert(name, HeaderValue::from_static("999"));
        }
        stamp_rate_limit_headers(&mut resp, "/v1/chat/completions", Some(snapshot));
        let h = resp.headers();
        assert_eq!(h["x-ratelimit-limit-requests"], "10");
        assert_eq!(h["x-ratelimit-remaining-requests"], "7");
        assert_eq!(h["x-ratelimit-reset-requests"], "42s");
        for name in [
            "x-ratelimit-limit-tokens",
            "x-ratelimit-remaining-tokens",
            "x-ratelimit-reset-tokens",
            "x-ratelimit-limit",
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-input-tokens-remaining",
        ] {
            assert!(!h.contains_key(name), "{name} must be stripped");
        }
        // Anthropic surface: anthropic-* stamped with an
        // RFC 3339 reset, OpenAI spelling stripped.
        let mut resp = StatusCode::OK.into_response();
        resp.headers_mut().insert(
            "x-ratelimit-remaining-requests",
            HeaderValue::from_static("999"),
        );
        stamp_rate_limit_headers(&mut resp, "/v1/messages", Some(snapshot));
        let h = resp.headers();
        assert_eq!(h["anthropic-ratelimit-requests-limit"], "10");
        assert_eq!(h["anthropic-ratelimit-requests-remaining"], "7");
        let reset = h["anthropic-ratelimit-requests-reset"].to_str().unwrap();
        assert!(
            reset.len() == 20 && reset.ends_with('Z') && reset.contains('T'),
            "RFC 3339 instant: {reset}"
        );
        assert!(!h.contains_key("x-ratelimit-remaining-requests"));
        // Idle window: limit + remaining, no reset phase
        // invented. No snapshot: everything stripped.
        let idle = ClientRateLimit {
            reset_after: None,
            ..snapshot
        };
        let mut resp = StatusCode::OK.into_response();
        stamp_rate_limit_headers(&mut resp, "/v1/responses", Some(idle));
        assert_eq!(resp.headers()["x-ratelimit-remaining-requests"], "7");
        assert!(!resp.headers().contains_key("x-ratelimit-reset-requests"));
        let mut resp = StatusCode::OK.into_response();
        resp.headers_mut().insert(
            "x-ratelimit-remaining-requests",
            HeaderValue::from_static("999"),
        );
        stamp_rate_limit_headers(&mut resp, "/v1/responses", None);
        assert!(resp.headers().is_empty(), "no snapshot, no headers");
    }

    #[test]
    fn inference_paths_are_exact() {
        for path in INFERENCE_PATHS {
            assert!(is_inference_path(path), "{path}");
        }
        for path in [
            "/v1/models",
            "/v1/assignment",
            "/v1/chat",
            "/v1/chat/completions/",
            "/V1/chat/completions",
            "/api/usage/recent",
            "/",
        ] {
            assert!(!is_inference_path(path), "{path}");
        }
    }
}
