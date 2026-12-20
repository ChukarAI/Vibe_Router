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

use axum::extract::Request;
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use sha2::{Digest, Sha256};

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
pub async fn request_id_layer(mut req: Request, next: Next) -> Response {
    if !is_inference_path(req.uri().path()) {
        return next.run(req).await;
    }
    if req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        // Still never adopt or forward a client-minted id.
        req.headers_mut().remove("x-request-id");
        req.headers_mut().remove("x-vibe-request-id");
        return next.run(req).await;
    }
    let id = generate();
    // Never adopt or forward a client-minted id.
    req.headers_mut().remove("x-request-id");
    req.headers_mut().remove("x-vibe-request-id");
    req.extensions_mut().insert(RequestId(id.clone()));
    let mut resp = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&id) {
        resp.headers_mut()
            .insert("x-vibe-request-id", value.clone());
        resp.headers_mut().insert("x-request-id", value);
    }
    resp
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
