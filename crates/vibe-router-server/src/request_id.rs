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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use sha2::{Digest, Sha256};
use vibe_router_core::TraceContext;

use crate::state::AppState;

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
        return next.run(req).await;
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
            state.record_trace_context(parsed.is_some());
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
    let mut resp = next.run(req).await;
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
