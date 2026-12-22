//! In-memory LRU prompt and response cache for Vibe Router.
//!
//! Features:
//!   * Key hashing: SHA-256 over the effective model id and the whole
//!     request body minus a small cosmetic denylist (see
//!     `NON_SHAPING_FIELDS`), so any field forwarded upstream keys.
//!   * Bounded memory consumption with LRU eviction (default 256MB).
//!   * Time-to-live (TTL) expiration per cached item.
//!   * Real-time metrics: hits, misses, evictions, memory_bytes, hit rate.
//!   * Zero-cost purging and thread-safe concurrent access.
//!   * Opt-in Stream Caching: Cleanly stores completed SSE stream frames.
//!
//! Semantics worth knowing: combo answers key on the ordered
//! member list (a reorder misses; latency-ordered combos skip
//! the cache in the server), an opt-in caller partition
//! (`cache.partition_by_client_key`, default off) keys entries
//! per presenting client key so one caller's answer never
//! replays to another, streams cache only with a real
//! terminal marker (`[DONE]` / finish_reason — content-then-EOF
//! may be truncated), and weak 200s (empty/error-finished
//! choices) are refused. Known residuals, accepted: the
//! cosmetic denylist can stale a field that secretly shapes
//! answers, the 75/25 partition split is fixed, concurrent
//! identical misses stampede upstream, and replays keep the
//! original response id/`created`.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vibe_router_core::{
    body_has_top_level_error, openai_choice_usable, FinishLockedChoice, Usage, WireFormat,
};

/// Request fields that do NOT shape the response and are excluded
/// from the cache key. Everything else in the body is hashed: the
/// body is forwarded verbatim upstream, so an allowlist of shaping
/// fields silently collides on every field it forgot (modalities,
/// top_k, provider routing, future fields). A denylist fails safe —
/// an unknown field costs a miss, never a wrong replay.
///
/// `stream` is excluded because streaming and non-streaming entries
/// live in separate LRU maps; `_vibe_retry` and `_vibe_affinity`
/// are router-internal markers. `_vibe_data_policy` is
/// deliberately NOT excluded: it carries the effective
/// data-policy requirement, and a cached answer produced by a
/// provider ineligible under that requirement must never
/// serve a constrained request — the requirement is part of
/// the cached answer's identity. `_vibe_max_price` is likewise NOT
/// excluded: it carries the effective price ceiling, and a
/// cached answer produced by an over-ceiling provider must
/// never serve a capped request. `_vibe_models` (the client
/// `models[]` fallback list, wave 48) is likewise NOT
/// excluded: a different fallback list is a different
/// routing request, and its answer must not replay for
/// another list (or a plain `model` request).
/// `_vibe_anthropic_beta` / `_vibe_anthropic_version` /
/// `_vibe_openai_beta` (wave 87 batch A)
/// likewise stay IN: beta flags and the stated API
/// version can shape an Anthropic upstream's answer
/// (wave 83 batch A; a config pin overriding the client
/// version merely costs a miss, never a wrong replay).
/// `stream_options` stays IN the key: `include_usage: false`
/// vs `true` produce different streams, and absent vs explicit
/// `true` merely miss against each other (the transport injects
/// `true` when absent), which is acceptable.
const NON_SHAPING_FIELDS: &[&str] = &[
    "user",
    "metadata",
    "store",
    "safety_identifier",
    "prompt_cache_key",
    "stream",
    "_vibe_retry",
    "_vibe_affinity",
];

/// Write `value` into `hasher` in canonical form: object keys sorted
/// at every level, so field order never affects the hash (and the
/// result does not depend on serde_json's map representation).
fn hash_canonical(hasher: &mut Sha256, value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            hasher.update(b"{");
            for key in keys {
                hasher.update(serde_json::to_string(key).unwrap_or_default().as_bytes());
                hasher.update(b":");
                hash_canonical(hasher, &map[key]);
                hasher.update(b",");
            }
            hasher.update(b"}");
        }
        serde_json::Value::Array(items) => {
            hasher.update(b"[");
            for item in items {
                hash_canonical(hasher, item);
                hasher.update(b",");
            }
            hasher.update(b"]");
        }
        scalar => {
            hasher.update(serde_json::to_string(scalar).unwrap_or_default().as_bytes());
        }
    }
}

/// Canonical cache key over a request body. `model_id` must be the
/// *effective* model (post alias/combo resolution), not the name the
/// client sent: retargeting an alias must not replay the old
/// target's answer. `echo_model` is the name the cached body
/// echoes back (the requested name): it must key too, because the
/// two surfaces build different bodies for the same echo — the
/// Anthropic route keys the translated body whose `model` is the
/// effective target while the stored body echoes the alias, so
/// without the echo an OpenAI client asking for the target
/// directly (identical body) would be served the alias's name
/// verbatim. Entries still share across surfaces when both the
/// effective model and the echo agree.
///
/// `caller` is the opt-in caller partition
/// (`cache.partition_by_client_key`, wave 57 batch C): `None`
/// (the default, partition off, and open mode) hashes exactly
/// as before this parameter existed, byte-identical, so the
/// shared cache is unchanged. `Some(salt)` domain-prefixes
/// `caller:<salt hex>` into the hash, so each presenting
/// client key gets its own entries and one caller's answer
/// never replays to another. The salt is the truncated hash
/// of the presented key material ([`affinity_client_salt`]);
/// the raw key never enters the hash or any stored state.
/// Key material is an interim identity, not a named client:
/// rotating a key cold-starts that caller's cache (the new
/// material is a new partition; the old entries expire
/// unused), duplicate configured keys share one partition
/// (same material), and a key-list reorder keeps partitions
/// (material, not slot). When named clients land, the
/// partition migrates to the client name and rotation stops
/// cold-starting. The self-asserted `x-vibe-role` header is
/// deliberately NOT a partition axis: any caller can claim
/// any role, so it separates nothing.
pub fn compute_request_cache_key(
    model_id: &str,
    echo_model: &str,
    body: &serde_json::Value,
    caller: Option<&[u8; 16]>,
) -> String {
    compute_request_cache_key_inner(model_id, echo_model, body, None, caller)
}

/// Cache key for a combo resolution: additionally hashes the
/// combo's *ordered* member list. A combo answer is produced by
/// whichever member served first, so the member order is part of
/// the answer's identity — when auto-combo regeneration (or an
/// operator edit that reaches the registry without a purge)
/// reorders members, the old first member's answer must not
/// replay under the new order for the rest of the TTL. A reorder
/// is simply a different key; the stale entry expires unused.
/// (Latency ordering reorders per request inside the driver,
/// beyond this key's reach — the server skips combo caching
/// entirely while it is enabled.)
pub fn compute_combo_request_cache_key(
    model_id: &str,
    echo_model: &str,
    body: &serde_json::Value,
    ordered_members: &[String],
    caller: Option<&[u8; 16]>,
) -> String {
    compute_request_cache_key_inner(model_id, echo_model, body, Some(ordered_members), caller)
}

fn compute_request_cache_key_inner(
    model_id: &str,
    echo_model: &str,
    body: &serde_json::Value,
    ordered_members: Option<&[String]>,
    caller: Option<&[u8; 16]>,
) -> String {
    let mut hasher = Sha256::new();
    // JSON-quoted so a `|` inside either name cannot shift the
    // boundary between them.
    hasher.update(
        serde_json::to_string(model_id)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update(b"|");
    hasher.update(
        serde_json::to_string(echo_model)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update(b"|");
    if let Some(salt) = caller {
        // Caller partition (see `compute_request_cache_key`):
        // domain-prefixed salt hex. `None` writes nothing, so
        // the unpartitioned key is byte-identical to the
        // pre-partition hash; a partitioned key can never
        // collide with a shared or combo key (`caller:` vs
        // `{` / `combo:` after the echo boundary).
        hasher.update(b"caller:");
        for byte in salt {
            use std::fmt::Write;
            let mut hex = String::with_capacity(2);
            let _ = write!(hex, "{byte:02x}");
            hasher.update(hex.as_bytes());
        }
        hasher.update(b"|");
    }
    if let Some(members) = ordered_members {
        // Ordered member fingerprint (see
        // `compute_combo_request_cache_key`); JSON-quoted so
        // member names cannot shift boundaries.
        hasher.update(b"combo:");
        for member in members {
            hasher.update(serde_json::to_string(member).unwrap_or_default().as_bytes());
            hasher.update(b",");
        }
        hasher.update(b"|");
    }
    match body.as_object() {
        Some(map) => {
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|k| !NON_SHAPING_FIELDS.contains(&k.as_str()))
                .collect();
            keys.sort();
            hasher.update(b"{");
            for key in keys {
                hasher.update(serde_json::to_string(key).unwrap_or_default().as_bytes());
                hasher.update(b":");
                hash_canonical(&mut hasher, &map[key]);
                hasher.update(b",");
            }
            hasher.update(b"}");
        }
        None => hash_canonical(&mut hasher, body),
    }
    let hash = hasher.finalize();
    hash.iter().fold(String::with_capacity(64), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    })
}

// ---------------------------------------------------------------------------
// Session-affinity fingerprint
// ---------------------------------------------------------------------------

/// How a session identity was derived for affinity. Mirrors
/// the routing crate's source code; the two crates do not
/// depend on each other, so the server translates through
/// the transport marker's string form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityIdentitySource {
    SessionHeader,
    PromptCacheKey,
    Prefix,
}

impl AffinityIdentitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionHeader => "session_header",
            Self::PromptCacheKey => "prompt_cache_key",
            Self::Prefix => "prefix",
        }
    }
}

/// A derived session-affinity key: the first 16 bytes of
/// SHA-256(domain || tier || salt || identity). The identity
/// (session id, prompt_cache_key, prompt prefix) is hashed
/// here and never stored or logged; `Debug` deliberately
/// omits the key bytes so even the truncated hash does not
/// leak into a log line through a stray `{:?}`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AffinityFingerprint {
    key: [u8; 16],
    pub source: AffinityIdentitySource,
}

impl std::fmt::Debug for AffinityFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AffinityFingerprint")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl AffinityFingerprint {
    /// The internal transport marker the server injects as
    /// `_vibe_affinity` and the driver parses back:
    /// `"<hex32>:<source>:<tier>"`. The source rides along
    /// because the route explanation reports it and the
    /// driver sees nothing else of the identity; the tier is
    /// the effective model/combo the pin is scoped to. The
    /// driver strips the marker before any upstream send.
    pub fn marker(&self, tier: &str) -> String {
        let mut hex = String::with_capacity(32);
        for byte in self.key {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        format!("{hex}:{}:{tier}", self.source.as_str())
    }
}

/// Minimum canonical size of the prompt prefix for a
/// prefix-derived identity. Below this the prefix is too
/// generic to pin on (a bare "hi" would herd unrelated
/// sessions onto one member) and too small for a provider
/// prompt cache to be worth preserving; the request simply
/// gets no affinity.
pub const AFFINITY_PREFIX_MIN_CANONICAL_BYTES: usize = 1024;

/// Cap on the `x-vibe-session` header value, enforced by the
/// server as a 400 and re-checked here defensively. The
/// body's `prompt_cache_key` and the stated-user salt are
/// capped at the same size here (oversize values fall
/// through / read as absent, never pin).
pub const AFFINITY_SESSION_MAX_BYTES: usize = 128;

/// Stable affinity salt for one presenting client key: the
/// first 16 bytes of a domain-separated SHA-256 of the key
/// material. The raw key is hashed by the caller at auth
/// time and never stored; the truncated hash is all that
/// travels. Keying the salt to the material (not the key's
/// slot index in config) means pins survive a key-list
/// reorder, a rotated key re-pins naturally under its new
/// salt, and a different client who later occupies the old
/// slot inherits nothing.
pub fn affinity_client_salt(presented_key: &str) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"vibe-router-affinity-client-v1");
    hasher.update((presented_key.len() as u64).to_le_bytes());
    hasher.update(presented_key.as_bytes());
    let digest = hasher.finalize();
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&digest[..16]);
    salt
}

/// Derive the session-affinity fingerprint for one canonical
/// chat body, or `None` when no identity is available.
///
/// Identity priority: the `x-vibe-session` header value
/// (`session`, already length-validated by the server), then
/// the body's `prompt_cache_key`, then a fingerprint of the
/// stable prompt prefix (leading system/developer text +
/// tools + first user message, `cache_control` stripped
/// recursively so moving a cache breakpoint does not change
/// the session, at least
/// [`AFFINITY_PREFIX_MIN_CANONICAL_BYTES`] canonical bytes).
/// A session header and a `prompt_cache_key` carrying the
/// same value are the same identity, so a client that sends
/// one on some turns and the other on the rest keeps its pin.
///
/// The key is salted with the presenting client key's
/// stable material hash ([`affinity_client_salt`];
/// `client_salt`, `None` in open mode — open-auth requests
/// deliberately share one namespace, there being no client
/// identity to separate) and the body's stated user
/// (`metadata.user_id`, else `metadata.user`, else
/// top-level `user`, each capped at
/// [`AFFINITY_SESSION_MAX_BYTES`]) when present, and scoped
/// to `tier` (the effective model/combo), so two tenants,
/// two users, or two combos never share a pin by accident.
/// `safety_identifier` is deliberately not read: it is a
/// safety-attribution id, not a session id, and reusing it
/// for routing would couple the two.
///
/// Call this on the body as it will go upstream (after
/// Caveman/RTK/guardrails), so the prefix fingerprint matches
/// the prefix the provider actually caches.
pub fn affinity_fingerprint(
    body: &serde_json::Value,
    session: Option<&str>,
    tier: &str,
    client_salt: Option<&[u8; 16]>,
) -> Option<AffinityFingerprint> {
    let (identity, source): (Vec<u8>, AffinityIdentitySource) = match session
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= AFFINITY_SESSION_MAX_BYTES)
    {
        Some(value) => (
            value.as_bytes().to_vec(),
            AffinityIdentitySource::SessionHeader,
        ),
        // Trimmed and capped like the session header, so the
        // same value via either carrier is one identity and
        // a whitespace-only or oversize key falls through to
        // the prefix instead of pinning on padding.
        None => match body
            .get("prompt_cache_key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.len() <= AFFINITY_SESSION_MAX_BYTES)
        {
            Some(value) => (
                value.as_bytes().to_vec(),
                AffinityIdentitySource::PromptCacheKey,
            ),
            None => {
                let prefix = affinity_prefix(body)?;
                let mut hasher = Sha256::new();
                hash_canonical(&mut hasher, &prefix);
                let digest = hasher.finalize();
                let mut identity = b"prefix:".to_vec();
                identity.extend_from_slice(&digest);
                (identity, AffinityIdentitySource::Prefix)
            }
        },
    };

    // Length-prefixed parts so no value can shift a boundary
    // into the next part.
    let mut hasher = Sha256::new();
    let mut part = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    part(b"vibe-router-affinity-v2");
    part(tier.as_bytes());
    match client_salt {
        Some(salt) => {
            let mut keyed = b"key-hash:".to_vec();
            keyed.extend_from_slice(salt);
            part(&keyed);
        }
        // Open mode: one shared namespace by design.
        None => part(b"key:none"),
    }
    match affinity_user_salt(body) {
        Some(user) => part(format!("user:{user}").as_bytes()),
        None => part(b"user:none"),
    }
    part(&identity);
    let digest = hasher.finalize();
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    Some(AffinityFingerprint { key, source })
}

/// The stated user for salting: `metadata.user_id` (the
/// Anthropic shape), else `metadata.user`, else the OpenAI
/// top-level `user`. Non-string, empty, or oversize
/// (> [`AFFINITY_SESSION_MAX_BYTES`]) values are absent and
/// the next carrier is tried, like an empty value.
/// `safety_identifier` is never consulted.
fn affinity_user_salt(body: &serde_json::Value) -> Option<&str> {
    let usable = |v: &&str| !v.is_empty() && v.len() <= AFFINITY_SESSION_MAX_BYTES;
    let metadata = body.get("metadata");
    metadata
        .and_then(|m| m.get("user_id"))
        .and_then(serde_json::Value::as_str)
        .filter(usable)
        .or_else(|| {
            metadata
                .and_then(|m| m.get("user"))
                .and_then(serde_json::Value::as_str)
                .filter(usable)
        })
        .or_else(|| {
            body.get("user")
                .and_then(serde_json::Value::as_str)
                .filter(usable)
        })
}

/// The stable prompt prefix as a canonical-JSON value, or
/// `None` when it is under the size floor: leading
/// system/developer message text (the run at the head of
/// `messages`, before the first other role), the declared
/// `tools` (and legacy `functions`), and the first user
/// message whole. `cache_control` is stripped recursively
/// from tools/first-user: where the client puts its cache
/// breakpoint is exactly what affinity is trying to make
/// irrelevant, and clients move it as the conversation
/// grows.
fn affinity_prefix(body: &serde_json::Value) -> Option<serde_json::Value> {
    let messages = body.get("messages").and_then(serde_json::Value::as_array);
    let mut system_text: Vec<String> = Vec::new();
    let mut first_user = serde_json::Value::Null;
    if let Some(messages) = messages {
        // The leading run: system/developer messages before
        // the first other role. A system message injected
        // mid-history is conversation content, not the
        // stable prefix.
        let mut leading = true;
        for message in messages {
            match message.get("role").and_then(serde_json::Value::as_str) {
                Some("system" | "developer") if leading => {
                    collect_message_text(message, &mut system_text);
                }
                Some("user") if first_user.is_null() => {
                    leading = false;
                    first_user = strip_cache_control(message);
                }
                _ => leading = false,
            }
        }
    }
    let prefix = serde_json::json!({
        "system": system_text,
        "tools": body.get("tools").map(strip_cache_control).unwrap_or(serde_json::Value::Null),
        "functions": body.get("functions").map(strip_cache_control).unwrap_or(serde_json::Value::Null),
        "first_user": first_user,
    });
    (canonical_len(&prefix) >= AFFINITY_PREFIX_MIN_CANONICAL_BYTES).then_some(prefix)
}

/// Collect a message's text: the string content, or the
/// `text` of each content part that carries one.
fn collect_message_text(message: &serde_json::Value, out: &mut Vec<String>) {
    match message.get("content") {
        Some(serde_json::Value::String(text)) => out.push(text.clone()),
        Some(serde_json::Value::Array(parts)) => {
            for part in parts {
                if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                    out.push(text.to_string());
                }
            }
        }
        _ => {}
    }
}

/// Clone `value` with every `cache_control` key removed, at
/// any depth.
fn strip_cache_control(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "cache_control")
                .map(|(key, value)| (key.clone(), strip_cache_control(value)))
                .collect(),
        ),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(strip_cache_control).collect())
        }
        scalar => scalar.clone(),
    }
}

/// Byte length of `value` in the canonical form
/// [`hash_canonical`] writes, without building it. Mirrors
/// that function exactly: sorted quoted keys, `:` and `,`
/// separators, braces/brackets, JSON scalars.
fn canonical_len(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            2 + map
                .iter()
                .map(|(key, value)| {
                    serde_json::to_string(key).unwrap_or_default().len()
                        + 1
                        + canonical_len(value)
                        + 1
                })
                .sum::<usize>()
        }
        serde_json::Value::Array(items) => {
            2 + items
                .iter()
                .map(|item| canonical_len(item) + 1)
                .sum::<usize>()
        }
        scalar => serde_json::to_string(scalar).unwrap_or_default().len(),
    }
}

/// Per-entry heap overhead beyond key + payload: LRU node, hash
/// map slot, allocator rounding. Calibrated against the wave-8
/// RSS soak so accounted bytes track real bytes.
const ENTRY_OVERHEAD_BYTES: usize = 512;

/// Per-frame heap allowance beyond the frame's capacity and its
/// outer-Vec slot: malloc header + size-class rounding for the
/// frame allocation itself. Uncounted, a stream of tiny frames
/// retained ~1.75x its accounted bytes; with this allowance
/// accounted bytes cover realistic retained heap.
const FRAME_OVERHEAD_BYTES: usize = 32;

/// A cached prompt completion response (non-streaming JSON).
///
/// The body is stored serialized, not as a `serde_json::Value`
/// tree: a Value tree costs several times its serialized length
/// in heap (measured ~7x undercounted RSS in the wave-8 soak —
/// a 32 MiB accounted cache plateaued at ~209 MB RSS), which
/// made `max_memory_bytes` a fiction. Serialized storage makes
/// the accounting honest; the one consumer that needs a Value
/// (Anthropic translation on a hit) parses on demand.
#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub body: String,
    pub usage: Option<Usage>,
    /// The stored body's terminal label was promoted from
    /// `stop` to `tool_calls` at store time (wave 57 batch
    /// B), so a replay can signal
    /// `x-vibe-finish-reason-normalized` even though the
    /// stored body itself is already normalized.
    pub finish_reason_normalized: bool,
    /// Choices whose terminal label was finish-locked at
    /// store time (wave 60 audit, identity wave 61): the
    /// stored body carries no lock marker, so a hit
    /// reapplies the lock from this metadata before
    /// normalizing/converting — otherwise the replay
    /// re-promoted a blocked/failed turn to callable.
    pub finish_locked_choices: Vec<FinishLockedChoice>,
    /// Fields translation dropped toward the serving
    /// candidate on the miss (wave 79 audit). Wave 83
    /// batch D: a hit does not replay this list whole —
    /// the non-shaping fields excluded from the cache key
    /// differ per request, so the hit recomputes from
    /// `served_format` for its own body and keeps only
    /// the stored entries that cannot vary per request
    /// (e.g. an effort strip).
    pub dropped_fields: Vec<String>,
    /// Wire format that served the miss (wave 83 batch
    /// D), for the hit-side dropped-fields recomputation.
    pub served_format: Option<WireFormat>,
    /// The serving provider's Ollama client-options
    /// allowance, part of the same recomputation.
    pub served_allow_ollama_client_options: bool,
    pub created_at: Instant,
    pub approx_bytes: usize,
}

/// A cached SSE stream response (opt-in stream caching).
#[derive(Debug, Clone)]
pub struct CachedStream {
    pub frames: Vec<Vec<u8>>,
    pub usage: Option<Usage>,
    /// See [`CachedResponse::finish_reason_normalized`].
    pub finish_reason_normalized: bool,
    /// See [`CachedResponse::finish_locked_choices`]: the
    /// recorded frames carry no lock marker, so a replay
    /// seeds its normalizer from this metadata.
    pub finish_locked_choices: Vec<FinishLockedChoice>,
    /// See [`CachedResponse::dropped_fields`].
    pub dropped_fields: Vec<String>,
    /// See [`CachedResponse::served_format`].
    pub served_format: Option<WireFormat>,
    /// See [`CachedResponse::served_allow_ollama_client_options`].
    pub served_allow_ollama_client_options: bool,
    pub created_at: Instant,
    pub approx_bytes: usize,
}

/// Live cache statistics.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub stream_hits: u64,
    pub memory_bytes: usize,
    pub max_memory_bytes: usize,
    pub cached_prompts: usize,
    pub cached_streams: usize,
    pub hit_rate: f64,
}

struct Node<T> {
    key: String,
    value: T,
    approx_bytes: usize,
    created_at: Instant,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Old LRU containers handed back by `take_all` for the caller
/// to drop after unlocking.
type TakenContainers<T> = (HashMap<String, usize>, Vec<Option<Node<T>>>, Vec<usize>);

struct LRUInner<T> {
    map: HashMap<String, usize>,
    nodes: Vec<Option<Node<T>>>,
    free_indices: Vec<usize>,
    head: Option<usize>, // Most recently used
    tail: Option<usize>, // Least recently used
    current_memory_bytes: usize,
    max_memory_bytes: usize,
    ttl: Duration,
    /// Last expired-entry sweep from a pressured put. Sweeps
    /// scan every node, so they run at most once per
    /// `PRUNE_INTERVAL` per map. `None` until the first sweep,
    /// so the first trigger always sweeps.
    last_prune: Option<Instant>,
    /// Last sweep from a stats read, throttled separately: a
    /// dashboard poll must not stamp the put path's throttle —
    /// a pressured put inside that window would skip reclaiming
    /// expired entries and evict a live tail entry instead.
    last_stats_prune: Option<Instant>,
}

/// Minimum spacing between expired-entry sweeps of one map.
const PRUNE_INTERVAL: Duration = Duration::from_secs(1);

impl<T: Clone> LRUInner<T> {
    fn new(max_memory_bytes: usize, ttl: Duration) -> Self {
        Self {
            map: HashMap::new(),
            nodes: Vec::new(),
            free_indices: Vec::new(),
            head: None,
            tail: None,
            current_memory_bytes: 0,
            max_memory_bytes,
            ttl,
            last_prune: None,
            last_stats_prune: None,
        }
    }

    /// Drop every expired entry, wherever it sits in the LRU
    /// order. Without this, an entry promoted by a hit and
    /// then left to expire keeps its memory (and its place in
    /// stats) indefinitely, and a pressured put evicts a live
    /// tail entry instead of reclaiming the dead one.
    /// Throttled by `PRUNE_INTERVAL`; returns entries dropped.
    fn prune_expired(
        &mut self,
        evictions: &AtomicU64,
        graveyard: &mut Vec<T>,
        from_stats: bool,
    ) -> usize {
        let stamp = if from_stats {
            &mut self.last_stats_prune
        } else {
            &mut self.last_prune
        };
        if let Some(last) = *stamp {
            if last.elapsed() < PRUNE_INTERVAL {
                return 0;
            }
        }
        *stamp = Some(Instant::now());
        let expired: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                node.as_ref()
                    .is_some_and(|n| n.created_at.elapsed() > self.ttl)
            })
            .map(|(idx, _)| idx)
            .collect();
        let dropped = expired.len();
        for idx in expired {
            graveyard.push(self.detach_and_delete(idx));
        }
        if dropped > 0 {
            evictions.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        self.release_peak_capacity();
        dropped
    }

    /// Release container capacity retained from a past peak.
    /// Expiry/eviction free entries but not the containers: the
    /// map kept its peak bucket array, `nodes` kept every slot
    /// ever allocated (dead slots ride the free list), so a
    /// one-off fill pinned that heap for the life of the process
    /// while stats read near-empty — only `purge` released it.
    /// When live entries fall well below the retained size,
    /// shrink the map/free-list and compact `nodes`, remapping
    /// every index (map values, prev/next, head/tail). Runs from
    /// the throttled prune sweep, so the O(slots) compaction is
    /// bounded like the sweep itself and only fires on a real
    /// collapse (live < a quarter of retained, past a floor so
    /// small caches never thrash).
    fn release_peak_capacity(&mut self) {
        const FLOOR: usize = 64;
        let live = self.map.len();
        if self.nodes.len() > FLOOR && live.saturating_mul(4) < self.nodes.len() {
            let mut remap = vec![usize::MAX; self.nodes.len()];
            let mut nodes: Vec<Option<Node<T>>> = Vec::with_capacity(live);
            for (old_idx, slot) in self.nodes.iter_mut().enumerate() {
                if let Some(node) = slot.take() {
                    remap[old_idx] = nodes.len();
                    nodes.push(Some(node));
                }
            }
            for node in nodes.iter_mut().flatten() {
                node.prev = node.prev.map(|i| remap[i]);
                node.next = node.next.map(|i| remap[i]);
            }
            self.head = self.head.map(|i| remap[i]);
            self.tail = self.tail.map(|i| remap[i]);
            for idx in self.map.values_mut() {
                *idx = remap[*idx];
            }
            self.nodes = nodes;
            self.free_indices.clear();
            self.free_indices.shrink_to_fit();
        }
        if self.map.capacity() > FLOOR && live.saturating_mul(4) < self.map.capacity() {
            self.map.shrink_to_fit();
        }
        if self.free_indices.capacity() > FLOOR
            && self.free_indices.len().saturating_mul(4) < self.free_indices.capacity()
        {
            self.free_indices.shrink_to_fit();
        }
    }

    fn remove_node(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_ref().expect("node exists");
            (node.prev, node.next)
        };

        if let Some(p) = prev {
            if let Some(n) = self.nodes[p].as_mut() {
                n.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(n) = next {
            if let Some(node) = self.nodes[n].as_mut() {
                node.prev = prev;
            }
        } else {
            self.tail = prev;
        }

        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(node) = self.nodes[h].as_mut() {
                node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn detach_and_delete(&mut self, idx: usize) -> T {
        self.remove_node(idx);
        let node = self.nodes[idx].take().expect("node exists");
        self.map.remove(&node.key);
        self.current_memory_bytes = self.current_memory_bytes.saturating_sub(node.approx_bytes);
        self.free_indices.push(idx);
        node.value
    }

    fn get(&mut self, key: &str, evictions: &AtomicU64, graveyard: &mut Vec<T>) -> Option<T> {
        let &idx = self.map.get(key)?;
        let is_expired = {
            let node = self.nodes[idx].as_ref().expect("valid index");
            node.created_at.elapsed() > self.ttl
        };

        if is_expired {
            graveyard.push(self.detach_and_delete(idx));
            evictions.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        self.remove_node(idx);
        self.push_front(idx);

        Some(self.nodes[idx].as_ref().unwrap().value.clone())
    }

    /// Insert; returns whether the entry was stored (false
    /// only when it exceeds the whole partition).
    fn put(
        &mut self,
        key: String,
        value: T,
        approx_bytes: usize,
        evictions: &AtomicU64,
        graveyard: &mut Vec<T>,
    ) -> bool {
        if approx_bytes > self.max_memory_bytes {
            // Too big to store — but a stale entry under this key must
            // not survive either: it would keep serving the previous
            // response for a request whose fresh answer was oversized.
            if let Some(&old_idx) = self.map.get(&key) {
                graveyard.push(self.detach_and_delete(old_idx));
                evictions.fetch_add(1, Ordering::Relaxed);
            }
            // The refused value itself is dropped by the caller,
            // outside the lock.
            graveyard.push(value);
            return false;
        }

        if let Some(&old_idx) = self.map.get(&key) {
            graveyard.push(self.detach_and_delete(old_idx));
        }

        // Reclaim expired entries before evicting live ones.
        if self.current_memory_bytes.saturating_add(approx_bytes) > self.max_memory_bytes {
            self.prune_expired(evictions, graveyard, false);
        }

        while self.current_memory_bytes.saturating_add(approx_bytes) > self.max_memory_bytes {
            if let Some(tail_idx) = self.tail {
                graveyard.push(self.detach_and_delete(tail_idx));
                evictions.fetch_add(1, Ordering::Relaxed);
            } else {
                break;
            }
        }

        let node = Node {
            key: key.clone(),
            value,
            approx_bytes,
            created_at: Instant::now(),
            prev: None,
            next: None,
        };

        let idx = if let Some(free_idx) = self.free_indices.pop() {
            self.nodes[free_idx] = Some(node);
            free_idx
        } else {
            self.nodes.push(Some(node));
            self.nodes.len() - 1
        };

        self.push_front(idx);
        self.current_memory_bytes = self.current_memory_bytes.saturating_add(approx_bytes);
        self.map.insert(key, idx);
        true
    }

    /// Remove one entry by key, if present.
    fn remove(&mut self, key: &str, graveyard: &mut Vec<T>) -> bool {
        match self.map.get(key) {
            Some(&idx) => {
                graveyard.push(self.detach_and_delete(idx));
                true
            }
            None => false,
        }
    }

    /// Empty the map, returning the old containers for the
    /// caller to drop AFTER unlocking: dropping tens of MB of
    /// cached bodies under the global mutex stalls every
    /// request behind the purge, and merely `clear()`ing the
    /// containers retained their capacity (stats read 0 while
    /// 50-80MB stayed resident at the default size). Fresh
    /// containers release that capacity with the drop. Prune
    /// stamps reset too: a post-purge map must not inherit a
    /// throttle window from before the purge.
    fn take_all(&mut self) -> TakenContainers<T> {
        self.head = None;
        self.tail = None;
        self.current_memory_bytes = 0;
        self.last_prune = None;
        self.last_stats_prune = None;
        (
            std::mem::take(&mut self.map),
            std::mem::take(&mut self.nodes),
            std::mem::take(&mut self.free_indices),
        )
    }
}

/// True when a non-streaming body is a real answer worth
/// replaying. A 200 whose choices are all empty or
/// error-finished is a weak success (a transient upstream
/// hiccup wearing a 200): caching it pins that hiccup for the
/// whole TTL. Guarded: no choices, every choice
/// `finish_reason: "error"`, or every choice empty (no content,
/// refusal, tool calls, or text). A refusal / content-filter
/// finish WITH content is a legitimate deterministic answer and
/// stays cacheable. Bodies without a `choices` array (other
/// shapes this cache may be handed) are not judged here.
fn body_is_cacheable(body: &serde_json::Value) -> bool {
    // A top-level error beside a usable payload is never
    // pinned for the TTL (wave 75 batch A); one
    // error-finished choice beside a good one stays
    // cacheable below.
    if body_has_top_level_error(body) {
        return false;
    }
    let Some(choices) = body.get("choices").and_then(|c| c.as_array()) else {
        return true;
    };
    choices.iter().any(|choice| {
        // Trimmed (wave 72 audit): a padded `" error "` is
        // the error it states; exact-matching pinned and
        // replayed the hiccup for the whole TTL.
        if choice
            .get("finish_reason")
            .and_then(|f| f.as_str())
            .map(str::trim)
            == Some("error")
        {
            return false;
        }
        // The shared usable-payload predicate (core): a nameless
        // tool call or an empty content part is envelope, not an
        // answer worth pinning for the TTL.
        openai_choice_usable(choice)
    })
}

struct CacheInner {
    json: LRUInner<CachedResponse>,
    stream: LRUInner<CachedStream>,
}

/// Thread-safe in-memory LRU prompt cache supporting non-streaming and opt-in streaming.
#[derive(Clone)]
pub struct PromptCache {
    inner: Arc<Mutex<CacheInner>>,
    /// Purge generation. A request captures it before routing
    /// and puts only if it is unchanged at completion: an
    /// in-flight request that finishes after a purge (identity
    /// change, admin mutation, manual purge) must not re-put an
    /// answer produced under the old identity. Atomic so the
    /// per-request capture needs no lock; check-and-put stays
    /// atomic against purge because the put checks under the
    /// map lock and purge bumps (SeqCst) before taking that
    /// lock to clear — a put either completes before the clear
    /// (and is cleared) or observes the bumped generation.
    generation: Arc<AtomicU64>,
    /// Partition caps, fixed at construction: readable without
    /// the lock (the relay sizes its recording cap from the
    /// stream partition).
    json_partition_bytes: usize,
    stream_partition_bytes: usize,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
    evictions: Arc<AtomicU64>,
    stream_hits: Arc<AtomicU64>,
}

impl Default for PromptCache {
    fn default() -> Self {
        // Default 256MB capacity and 30m TTL
        Self::new(256 * 1024 * 1024, Duration::from_secs(1800))
    }
}

/// Accounted bytes for stored dropped-field names:
/// string capacities plus per-entry overhead.
fn dropped_fields_bytes(dropped_fields: &[String]) -> usize {
    dropped_fields
        .iter()
        .map(|field| field.capacity().saturating_add(32))
        .fold(
            dropped_fields.len().saturating_mul(size_of::<String>()),
            usize::saturating_add,
        )
}

impl PromptCache {
    pub fn new(max_memory_bytes: usize, ttl: Duration) -> Self {
        // Split capacity 75% for JSON responses, 25% for streams.
        // Written as max - max/4: (max * 3) / 4 overflows for
        // max > usize::MAX / 3 (panic in debug, wrapped tiny
        // capacity in release).
        let stream_cap = max_memory_bytes / 4;
        let json_cap = max_memory_bytes - stream_cap;
        Self {
            inner: Arc::new(Mutex::new(CacheInner {
                json: LRUInner::new(json_cap, ttl),
                stream: LRUInner::new(stream_cap, ttl),
            })),
            generation: Arc::new(AtomicU64::new(0)),
            json_partition_bytes: json_cap,
            stream_partition_bytes: stream_cap,
            hits: Arc::new(AtomicU64::new(0)),
            misses: Arc::new(AtomicU64::new(0)),
            evictions: Arc::new(AtomicU64::new(0)),
            stream_hits: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Current purge generation. Capture before routing; pass
    /// to `put_if_generation` / `put_stream_if_generation` at
    /// completion so a purge landing mid-request discards the
    /// put instead of resurrecting the old identity's answer.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Byte cap of the stream partition. The relay caps its
    /// recording at this (not a fixed 32MiB): recording more
    /// than the partition can hold is memory spent on a stream
    /// that can never be cached — on a 1MB-partition VPS that
    /// was 32MiB of recording per stream.
    pub fn stream_partition_bytes(&self) -> usize {
        self.stream_partition_bytes
    }

    /// Byte cap of the JSON partition.
    pub fn json_partition_bytes(&self) -> usize {
        self.json_partition_bytes
    }

    /// Retrieve a cached response if present and unexpired.
    pub fn get(&self, key: &str) -> Option<CachedResponse> {
        // Evicted/expired values drop after unlocking, never
        // under the global mutex. (Clone-on-hit still happens
        // under the lock — the payload types are owned Strings /
        // frame Vecs; an Arc payload would change the public
        // shape, so that residual stays.)
        let mut graveyard = Vec::new();
        let hit = self
            .inner
            .lock()
            .json
            .get(key, &self.evictions, &mut graveyard);
        drop(graveyard);
        if hit.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        hit
    }

    #[allow(clippy::too_many_arguments)]
    fn response_item(
        key: &str,
        body: serde_json::Value,
        usage: Option<Usage>,
        finish_reason_normalized: bool,
        finish_locked_choices: Vec<FinishLockedChoice>,
        dropped_fields: Vec<String>,
        served_format: Option<WireFormat>,
        served_allow_ollama_client_options: bool,
    ) -> (CachedResponse, usize) {
        let body_str = serde_json::to_string(&body).unwrap_or_default();
        // Key + serialized body (capacity: spare heap is retained
        // too) + lock metadata + node/map/allocator overhead.
        let approx_bytes = key
            .len()
            .saturating_add(body_str.capacity())
            .saturating_add(
                finish_locked_choices
                    .capacity()
                    .saturating_mul(size_of::<FinishLockedChoice>()),
            )
            .saturating_add(dropped_fields_bytes(&dropped_fields))
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        let item = CachedResponse {
            body: body_str,
            usage,
            finish_reason_normalized,
            finish_locked_choices,
            dropped_fields,
            served_format,
            served_allow_ollama_client_options,
            created_at: Instant::now(),
            approx_bytes,
        };
        (item, approx_bytes)
    }

    /// Insert or update a cached response, unconditionally
    /// (a racing purge does not discard it — that guard is
    /// [`Self::put_if_generation`]'s contract, for request
    /// completions). Returns whether the entry was stored.
    pub fn put(&self, key: String, body: serde_json::Value, usage: Option<Usage>) -> bool {
        if !body_is_cacheable(&body) {
            // Weak success: refuse, and evict any stale entry —
            // it must not keep serving as this request's answer.
            let mut graveyard = Vec::new();
            self.inner.lock().json.remove(&key, &mut graveyard);
            drop(graveyard);
            return false;
        }
        let (item, approx_bytes) = Self::response_item(
            &key,
            body,
            usage,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false,
        );
        let mut graveyard = Vec::new();
        let stored =
            self.inner
                .lock()
                .json
                .put(key, item, approx_bytes, &self.evictions, &mut graveyard);
        drop(graveyard);
        stored
    }

    /// Insert only if no purge has landed since `generation`
    /// was captured. Returns whether the entry was stored —
    /// false on a purge race and on an oversized body alike.
    #[allow(clippy::too_many_arguments)]
    pub fn put_if_generation(
        &self,
        generation: u64,
        key: String,
        body: serde_json::Value,
        usage: Option<Usage>,
        finish_reason_normalized: bool,
        finish_locked_choices: Vec<FinishLockedChoice>,
        dropped_fields: Vec<String>,
        served_format: Option<WireFormat>,
        served_allow_ollama_client_options: bool,
    ) -> bool {
        if !body_is_cacheable(&body) {
            let mut graveyard = Vec::new();
            {
                let mut g = self.inner.lock();
                if self.generation.load(Ordering::SeqCst) == generation {
                    g.json.remove(&key, &mut graveyard);
                }
            }
            drop(graveyard);
            return false;
        }
        let (item, approx_bytes) = Self::response_item(
            &key,
            body,
            usage,
            finish_reason_normalized,
            finish_locked_choices,
            dropped_fields,
            served_format,
            served_allow_ollama_client_options,
        );
        let mut graveyard = Vec::new();
        let stored = {
            let mut g = self.inner.lock();
            if self.generation.load(Ordering::SeqCst) != generation {
                false
            } else {
                g.json
                    .put(key, item, approx_bytes, &self.evictions, &mut graveyard)
            }
        };
        drop(graveyard);
        stored
    }

    /// Retrieve a cached SSE stream if present and unexpired.
    pub fn get_stream(&self, key: &str) -> Option<CachedStream> {
        let mut graveyard = Vec::new();
        let hit = self
            .inner
            .lock()
            .stream
            .get(key, &self.evictions, &mut graveyard);
        drop(graveyard);
        if hit.is_some() {
            self.stream_hits.fetch_add(1, Ordering::Relaxed);
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        hit
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_item(
        key: &str,
        frames: Vec<Vec<u8>>,
        usage: Option<Usage>,
        finish_reason_normalized: bool,
        finish_locked_choices: Vec<FinishLockedChoice>,
        dropped_fields: Vec<String>,
        served_format: Option<WireFormat>,
        served_allow_ollama_client_options: bool,
    ) -> (CachedStream, usize) {
        // Capacity, not length: a frame Vec's spare capacity is
        // heap the cache retains, and counting only len let one
        // entry hold far more than its accounted bytes. The
        // outer Vec's spare slots count the same way.
        let frame_bytes: usize = frames
            .iter()
            .map(|f| f.capacity())
            .fold(0usize, usize::saturating_add);
        let approx_bytes = key
            .len()
            .saturating_add(frame_bytes)
            .saturating_add(frames.capacity().saturating_mul(size_of::<Vec<u8>>()))
            // Per-frame allocation overhead (see
            // FRAME_OVERHEAD_BYTES): tiny frames otherwise
            // retain far more than they account.
            .saturating_add(frames.len().saturating_mul(FRAME_OVERHEAD_BYTES))
            .saturating_add(
                finish_locked_choices
                    .capacity()
                    .saturating_mul(size_of::<FinishLockedChoice>()),
            )
            .saturating_add(dropped_fields_bytes(&dropped_fields))
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        let item = CachedStream {
            frames,
            usage,
            finish_reason_normalized,
            finish_locked_choices,
            dropped_fields,
            served_format,
            served_allow_ollama_client_options,
            created_at: Instant::now(),
            approx_bytes,
        };
        (item, approx_bytes)
    }

    /// Cache a clean, completed SSE stream, unconditionally
    /// (see [`Self::put`]). Returns whether it was stored.
    pub fn put_stream(&self, key: String, frames: Vec<Vec<u8>>, usage: Option<Usage>) -> bool {
        let (item, approx_bytes) = Self::stream_item(
            &key,
            frames,
            usage,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false,
        );
        let mut graveyard = Vec::new();
        let stored =
            self.inner
                .lock()
                .stream
                .put(key, item, approx_bytes, &self.evictions, &mut graveyard);
        drop(graveyard);
        stored
    }

    /// Stream twin of [`Self::put_if_generation`].
    #[allow(clippy::too_many_arguments)]
    pub fn put_stream_if_generation(
        &self,
        generation: u64,
        key: String,
        frames: Vec<Vec<u8>>,
        usage: Option<Usage>,
        finish_reason_normalized: bool,
        finish_locked_choices: Vec<FinishLockedChoice>,
        dropped_fields: Vec<String>,
        served_format: Option<WireFormat>,
        served_allow_ollama_client_options: bool,
    ) -> bool {
        let (item, approx_bytes) = Self::stream_item(
            &key,
            frames,
            usage,
            finish_reason_normalized,
            finish_locked_choices,
            dropped_fields,
            served_format,
            served_allow_ollama_client_options,
        );
        let mut graveyard = Vec::new();
        let stored = {
            let mut g = self.inner.lock();
            if self.generation.load(Ordering::SeqCst) != generation {
                // Refused item drops with the graveyard, outside
                // the lock.
                graveyard.push(item);
                false
            } else {
                g.stream
                    .put(key, item, approx_bytes, &self.evictions, &mut graveyard)
            }
        };
        drop(graveyard);
        stored
    }

    /// Clear all cached items (both non-streaming and streaming)
    /// and bump the purge generation, invalidating puts from
    /// requests that started before the purge.
    pub fn purge(&self) {
        // Bump BEFORE taking the lock (see `generation`): a put
        // that checks after this either sees the new generation
        // or completed before the clear below and is cleared.
        self.generation.fetch_add(1, Ordering::SeqCst);
        let (json_old, stream_old) = {
            let mut g = self.inner.lock();
            (g.json.take_all(), g.stream.take_all())
        };
        // Old containers (and every cached body in them) drop
        // here, after unlocking — and their capacity is
        // released, not retained behind a `clear()`.
        drop(json_old);
        drop(stream_old);
    }

    /// Collect current cache statistics. Sweeps expired
    /// entries first (throttled, see `PRUNE_INTERVAL`) so the
    /// counts never include entries already past TTL that
    /// nobody happened to access again.
    pub fn stats(&self) -> CacheStats {
        let mut graveyard_json = Vec::new();
        let mut graveyard_stream = Vec::new();
        let mut g = self.inner.lock();
        g.json
            .prune_expired(&self.evictions, &mut graveyard_json, true);
        g.stream
            .prune_expired(&self.evictions, &mut graveyard_stream, true);
        let g1 = &g.json;
        let g2 = &g.stream;
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let hit_rate = if total > 0 {
            hits as f64 / total as f64
        } else {
            0.0
        };

        let stats = CacheStats {
            hits,
            misses,
            evictions: self.evictions.load(Ordering::Relaxed),
            stream_hits: self.stream_hits.load(Ordering::Relaxed),
            memory_bytes: g1
                .current_memory_bytes
                .saturating_add(g2.current_memory_bytes),
            max_memory_bytes: g1.max_memory_bytes.saturating_add(g2.max_memory_bytes),
            cached_prompts: g1.map.len(),
            cached_streams: g2.map.len(),
            hit_rate,
        };
        drop(g);
        drop(graveyard_json);
        drop(graveyard_stream);
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_body(msg: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "cmpl-1",
            "choices": [{"message": {"role": "assistant", "content": msg}}]
        })
    }

    #[test]
    fn cache_key_determinism() {
        let body = |content: &str, temperature: f64| {
            serde_json::json!({
                "messages": [{"role": "user", "content": content}],
                "temperature": temperature
            })
        };
        let k1 = compute_request_cache_key("gpt-4", "gpt-4", &body("hello", 0.7), None);
        let k2 = compute_request_cache_key("gpt-4", "gpt-4", &body("hello", 0.7), None);
        let k3 = compute_request_cache_key("gpt-4", "gpt-4", &body("world", 0.7), None);
        let k4 = compute_request_cache_key("gpt-4", "gpt-4", &body("hello", 0.0), None);
        let k5 = compute_request_cache_key("gpt-3.5", "gpt-3.5", &body("hello", 0.7), None);

        assert_eq!(k1, k2, "identical inputs produce identical hash");
        assert_ne!(k1, k3, "different messages produce different hash");
        assert_ne!(k1, k4, "different temperature produces different hash");
        assert_ne!(k1, k5, "different model produces different hash");
        assert_eq!(k1.len(), 64, "SHA-256 hex string is 64 characters");
    }

    #[test]
    fn cache_key_tools_and_top_p_differentiation() {
        let msgs = serde_json::json!([{"role": "user", "content": "solve"}]);
        let tools1 = serde_json::json!([{"type": "function", "function": {"name": "calculator"}}]);
        let tools2 = serde_json::json!([{"type": "function", "function": {"name": "search"}}]);
        let body = |top_p: f64, tools: Option<serde_json::Value>| {
            let mut b = serde_json::json!({"messages": msgs, "temperature": 0.7, "top_p": top_p});
            if let Some(t) = tools {
                b["tools"] = t;
            }
            b
        };
        let k_plain = compute_request_cache_key("gpt-4o", "gpt-4o", &body(0.9, None), None);
        let k_tools1 =
            compute_request_cache_key("gpt-4o", "gpt-4o", &body(0.9, Some(tools1)), None);
        let k_tools2 =
            compute_request_cache_key("gpt-4o", "gpt-4o", &body(0.9, Some(tools2)), None);
        let k_top_p2 = compute_request_cache_key("gpt-4o", "gpt-4o", &body(0.95, None), None);

        assert_ne!(
            k_plain, k_tools1,
            "tools vs plain must produce distinct keys"
        );
        assert_ne!(
            k_tools1, k_tools2,
            "different tool lists produce distinct keys"
        );
        assert_ne!(k_plain, k_top_p2, "different top_p produces distinct keys");
    }

    #[test]
    fn combo_key_fingerprints_ordered_members() {
        // M1: the serving member is part of a combo answer's
        // identity; reordering members must change the key.
        let body = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
        let ab = vec!["a/m".to_string(), "b/m".to_string()];
        let ba = vec!["b/m".to_string(), "a/m".to_string()];
        let k_ab = compute_combo_request_cache_key("combo", "combo", &body, &ab, None);
        assert_eq!(
            k_ab,
            compute_combo_request_cache_key("combo", "combo", &body, &ab.clone(), None)
        );
        assert_ne!(
            k_ab,
            compute_combo_request_cache_key("combo", "combo", &body, &ba, None),
            "member reorder must miss, not replay the old first member"
        );
        assert_ne!(
            k_ab,
            compute_request_cache_key("combo", "combo", &body, None),
            "combo and non-combo keys must not collide"
        );
        // Membership change (not just order) also rekeys.
        let abc = vec!["a/m".to_string(), "b/m".to_string(), "c/m".to_string()];
        assert_ne!(
            k_ab,
            compute_combo_request_cache_key("combo", "combo", &body, &abc, None)
        );
    }

    #[test]
    fn caller_partition_keys_per_client_key() {
        // Wave 57 batch C: opt-in caller partition. `None`
        // (partition off / open mode) is byte-identical to the
        // pre-partition key — pinned to the exact hash the old
        // three-argument function produced for this body, so
        // enabling the parameter cannot silently rekey the
        // shared cache.
        let body = serde_json::json!({
            "model": "good/m",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 64
        });
        let shared = compute_request_cache_key("good/m", "good/m", &body, None);
        assert_eq!(
            shared, "7d010accd7c92ecb855041a2e9775d8ffaeaba9d0ed7efe605c484ea65d3c692",
            "None caller must hash byte-identically to before the partition existed"
        );
        // Same key material, same partition; different
        // material, different partition; neither equals the
        // shared key, so other-partition entries miss and
        // toggling needs no purge for correctness (toggling
        // back to `None` recomputes the shared key above, so
        // a still-live shared entry would hit again — the
        // server's reload purge is what starts a toggle cold,
        // not the key space).
        let alice = affinity_client_salt("sk-alice");
        let bob = affinity_client_salt("sk-bob");
        let k_alice = compute_request_cache_key("good/m", "good/m", &body, Some(&alice));
        assert_eq!(
            k_alice,
            compute_request_cache_key("good/m", "good/m", &body, Some(&alice)),
            "same key material keeps its partition (reorder/duplicate keys share)"
        );
        assert_ne!(
            k_alice,
            compute_request_cache_key("good/m", "good/m", &body, Some(&bob)),
            "different client keys must not share an entry"
        );
        assert_ne!(k_alice, shared, "partitioned never equals shared");
        // Rotation is a new partition: the rotated key
        // cold-starts (interim key-material identity).
        let rotated = affinity_client_salt("sk-alice-rotated");
        assert_ne!(
            k_alice,
            compute_request_cache_key("good/m", "good/m", &body, Some(&rotated)),
            "a rotated key cold-starts its caller's cache"
        );
        // Combo keys partition the same way, and a partitioned
        // combo key collides with neither the shared combo key
        // nor a partitioned plain key.
        let members = vec!["a/m".to_string(), "b/m".to_string()];
        let combo_alice =
            compute_combo_request_cache_key("combo", "combo", &body, &members, Some(&alice));
        assert_eq!(
            combo_alice,
            compute_combo_request_cache_key("combo", "combo", &body, &members, Some(&alice))
        );
        assert_ne!(
            combo_alice,
            compute_combo_request_cache_key("combo", "combo", &body, &members, Some(&bob)),
            "combo entries partition per caller too"
        );
        assert_ne!(
            combo_alice,
            compute_combo_request_cache_key("combo", "combo", &body, &members, None),
            "partitioned combo never equals shared combo"
        );
        assert_ne!(
            combo_alice,
            compute_request_cache_key("combo", "combo", &body, Some(&alice)),
            "partitioned combo and plain keys must not collide"
        );
    }

    #[test]
    fn partition_caps_are_exposed() {
        // M3: the relay sizes its recording cap from the stream
        // partition; a 1MiB cache must not record 32MiB.
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        assert_eq!(cache.stream_partition_bytes(), 256 * 1024);
        assert_eq!(cache.json_partition_bytes(), 768 * 1024);
    }

    #[test]
    fn purge_releases_container_capacity_and_prune_stamps() {
        // M6/L1: purge must release retained container capacity
        // (stats 0 with 50-80MB resident) and reset prune stamps.
        let cache = PromptCache::new(64 * 1024 * 1024, Duration::from_secs(60));
        for i in 0..2000 {
            cache.put(format!("key-{i:064}"), test_body("small"), None);
        }
        let _ = cache.stats();
        cache.purge();
        let g = cache.inner.lock();
        assert_eq!(
            g.json.map.capacity(),
            0,
            "map capacity retained after purge"
        );
        assert_eq!(g.json.nodes.capacity(), 0, "nodes capacity retained");
        assert_eq!(g.json.free_indices.capacity(), 0);
        assert!(g.json.last_prune.is_none(), "prune stamp not reset");
        assert!(g.json.last_stats_prune.is_none(), "stats stamp not reset");
        assert!(g.stream.last_prune.is_none());
        assert_eq!(g.json.current_memory_bytes, 0);
    }

    #[test]
    fn prune_expired_releases_peak_container_capacity() {
        // Batch C audit: expiry left the map/nodes/free-list at
        // peak capacity forever (only purge released it), so a
        // one-off fill pinned its container heap for the life of
        // the process while stats read near-empty.
        let cache = PromptCache::new(64 * 1024 * 1024, Duration::from_secs(60));
        for i in 0..2000 {
            cache.put(format!("key-{i:064}"), test_body("small"), None);
        }
        let (peak_map, peak_nodes) = {
            let mut g = cache.inner.lock();
            let peak = (g.json.map.capacity(), g.json.nodes.capacity());
            // Expire everything except three survivors.
            let old = Instant::now()
                .checked_sub(Duration::from_secs(120))
                .expect("monotonic clock past 120s");
            for node in g.json.nodes.iter_mut().flatten() {
                if !matches!(
                    node.key.as_str(),
                    k if k == format!("key-{:064}", 0)
                        || k == format!("key-{:064}", 1)
                        || k == format!("key-{:064}", 2)
                ) {
                    node.created_at = old;
                }
            }
            peak
        };
        assert!(peak_map >= 2000 && peak_nodes >= 2000, "filled to peak");

        let stats = cache.stats(); // sweeps expired entries
        assert_eq!(stats.cached_prompts, 3);
        {
            let g = cache.inner.lock();
            assert!(
                g.json.map.capacity() < peak_map / 4,
                "map capacity {} retained near peak {peak_map}",
                g.json.map.capacity()
            );
            assert!(
                g.json.nodes.capacity() <= 16,
                "nodes capacity {} retained near peak {peak_nodes}",
                g.json.nodes.capacity()
            );
            assert!(
                g.json.free_indices.capacity() <= 16,
                "free-list capacity {} retained",
                g.json.free_indices.capacity()
            );
        }
        // Survivors still resolve after the collapse (indices
        // remapped consistently), expired entries miss.
        for i in 0..3 {
            assert!(
                cache.get(&format!("key-{i:064}")).is_some(),
                "survivor {i} lost"
            );
        }
        assert!(cache.get(&format!("key-{:064}", 1999)).is_none());
    }

    #[test]
    fn canonical_request_key_covers_all_shaping_fields() {
        let base = serde_json::json!({
            "messages": [{"role":"user","content":"hi"}],
            "max_tokens": 5
        });
        let k_base = compute_request_cache_key("m", "m", &base, None);

        // Identical body -> identical key.
        assert_eq!(
            k_base,
            compute_request_cache_key("m", "m", &base.clone(), None)
        );

        // Each response-shaping field changes the key.
        let variants = [
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":2000}),
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":5,"temperature":0.9}),
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":5,"seed":42}),
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":5,"stop":["x"]}),
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":5,"tool_choice":"required"}),
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":5,"presence_penalty":0.5}),
            serde_json::json!({"messages":[{"role":"user","content":"hi"}],"max_tokens":5,"n":2}),
        ];
        for v in variants {
            assert_ne!(
                k_base,
                compute_request_cache_key("m", "m", &v, None),
                "field must affect key: {v}"
            );
        }

        // Object key order does not matter (deterministic serialization).
        let a = serde_json::json!({"messages":[{"role":"user","content":"hi"}],"temperature":0.2,"top_p":0.9});
        let b = serde_json::json!({"top_p":0.9,"temperature":0.2,"messages":[{"content":"hi","role":"user"}]});
        assert_eq!(
            compute_request_cache_key("m", "m", &a, None),
            compute_request_cache_key("m", "m", &b, None)
        );
    }

    #[test]
    fn request_key_distinguishes_reasoning_effort_and_output_options() {
        // Regression: reasoning_effort was not a response-shaping field,
        // so a cached low-effort answer was served to a high-effort
        // request (and vice versa) — the same collision for logprobs /
        // parallel_tool_calls, which also change the response.
        let msgs = serde_json::json!([{"role": "user", "content": "hi"}]);
        let low = serde_json::json!({"messages": msgs, "reasoning_effort": "low"});
        let high = serde_json::json!({"messages": msgs, "reasoning_effort": "high"});
        assert_ne!(
            compute_request_cache_key("m", "m", &low, None),
            compute_request_cache_key("m", "m", &high, None),
            "reasoning_effort must affect the cache key"
        );
        let plain = serde_json::json!({"messages": msgs});
        let with_logprobs =
            serde_json::json!({"messages": msgs, "logprobs": true, "top_logprobs": 3});
        assert_ne!(
            compute_request_cache_key("m", "m", &plain, None),
            compute_request_cache_key("m", "m", &with_logprobs, None),
            "logprobs must affect the cache key"
        );
        let serial = serde_json::json!({"messages": msgs, "parallel_tool_calls": true});
        let parallel = serde_json::json!({"messages": msgs, "parallel_tool_calls": false});
        assert_ne!(
            compute_request_cache_key("m", "m", &serial, None),
            compute_request_cache_key("m", "m", &parallel, None),
            "parallel_tool_calls must affect the cache key"
        );
    }

    #[test]
    fn exact_hit() {
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let key = "test_key".to_string();
        let body = test_body("hello from cache");

        assert!(cache.get(&key).is_none());
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().hits, 0);

        cache.put(key.clone(), body.clone(), Some(Usage::reported(10, 5)));

        let hit = cache.get(&key);
        assert!(hit.is_some());
        let cached = hit.unwrap();
        assert_eq!(cached.body, serde_json::to_string(&body).unwrap());
        assert_eq!(cached.usage, Some(Usage::reported(10, 5)));
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().cached_prompts, 1);
    }

    #[test]
    fn accounting_bounds_entry_count() {
        // Wave-8 soak regression: accounted bytes must bound how
        // many entries fit, with per-entry overhead included —
        // a 64 KiB cache must not hold thousands of small bodies.
        let cache = PromptCache::new(64 * 1024, Duration::from_secs(60));
        for i in 0..5000 {
            cache.put(
                format!("key-{i:064}"),
                test_body("small"),
                Some(Usage::reported(1, 1)),
            );
        }
        let stats = cache.stats();
        assert!(stats.memory_bytes <= stats.max_memory_bytes);
        // JSON share is 48 KiB; each entry accounts >= 512 B
        // overhead + 68 B key, so at most ~84 entries fit.
        assert!(
            stats.cached_prompts <= 90,
            "cached_prompts={} memory_bytes={}",
            stats.cached_prompts,
            stats.memory_bytes
        );
        assert!(stats.evictions > 0);
    }

    #[test]
    fn stream_caching_round_trip() {
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let key = "stream_key".to_string();
        let frames = vec![
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n".to_vec(),
            b"data: [DONE]\n\n".to_vec(),
        ];

        assert!(cache.get_stream(&key).is_none());
        assert_eq!(cache.stats().misses, 1);

        cache.put_stream(key.clone(), frames.clone(), Some(Usage::reported(5, 5)));

        let hit = cache.get_stream(&key);
        assert!(hit.is_some());
        let cached = hit.unwrap();
        assert_eq!(cached.frames, frames);
        assert_eq!(cached.usage, Some(Usage::reported(5, 5)));
        assert_eq!(cache.stats().stream_hits, 1);
        assert_eq!(cache.stats().cached_streams, 1);
    }

    #[test]
    fn different_prompt_miss() {
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let k1 = compute_request_cache_key(
            "m1",
            "m1",
            &serde_json::json!({"messages": [{"role":"user","content":"A"}]}),
            None,
        );
        let k2 = compute_request_cache_key(
            "m1",
            "m1",
            &serde_json::json!({"messages": [{"role":"user","content":"B"}]}),
            None,
        );

        cache.put(k1.clone(), test_body("answer A"), None);

        assert!(cache.get(&k1).is_some());
        assert!(cache.get(&k2).is_none());
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 1);
    }

    #[tokio::test]
    async fn ttl_expiration() {
        let cache = PromptCache::new(1024 * 1024, Duration::from_millis(40));
        let key = "ttl_key".to_string();
        cache.put(key.clone(), test_body("expiring soon"), None);

        // Immediate check hits
        assert!(cache.get(&key).is_some());
        assert_eq!(cache.stats().hits, 1);

        // Wait past TTL
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Check after expiration misses and evicts
        assert!(cache.get(&key).is_none());
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().evictions, 1);
        assert_eq!(cache.stats().cached_prompts, 0);
    }

    #[test]
    fn size_limit_eviction() {
        // Small cache budget of 1400 bytes (json_cap = 1050 bytes,
        // each item accounts ~630 bytes incl. entry overhead)
        let cache = PromptCache::new(1400, Duration::from_secs(60));

        let k1 = "item_one".to_string();
        let k2 = "item_two".to_string();

        cache.put(k1.clone(), test_body("content 1"), None);
        assert!(cache.get(&k1).is_some());

        // Insert k2 which will exceed budget (~630 * 2 > 1050) and evict LRU (k1)
        cache.put(k2.clone(), test_body("content 2"), None);

        // k1 was evicted, k2 is present
        assert!(cache.get(&k1).is_none());
        assert!(cache.get(&k2).is_some());
        assert!(cache.stats().evictions >= 1);
    }

    #[test]
    fn purge_clears_all() {
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        cache.put("k1".into(), test_body("v1"), None);
        cache.put_stream("k2".into(), vec![b"frame".to_vec()], None);
        assert_eq!(cache.stats().cached_prompts, 1);
        assert_eq!(cache.stats().cached_streams, 1);

        cache.purge();
        assert_eq!(cache.stats().cached_prompts, 0);
        assert_eq!(cache.stats().cached_streams, 0);
        assert_eq!(cache.stats().memory_bytes, 0);
        assert!(cache.get("k1").is_none());
        assert!(cache.get_stream("k2").is_none());
    }
    #[test]
    fn put_from_before_a_purge_is_discarded() {
        // In-flight request captures the generation, a purge
        // lands (identity change), then the request completes:
        // its old-identity answer must not re-enter the cache.
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let generation = cache.generation();
        cache.purge();
        assert!(!cache.put_if_generation(
            generation,
            "k".into(),
            test_body("old identity"),
            None,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false
        ));
        assert!(cache.get("k").is_none());
        assert!(!cache.put_stream_if_generation(
            generation,
            "s".into(),
            vec![b"frame".to_vec()],
            None,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false
        ));
        assert!(cache.get_stream("s").is_none());
        // A request starting after the purge puts normally.
        let generation = cache.generation();
        assert!(cache.put_if_generation(
            generation,
            "k".into(),
            test_body("new"),
            None,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false
        ));
        assert!(cache.get("k").is_some());
    }

    #[test]
    fn oversized_put_evicts_the_stale_entry() {
        // json_cap = 1050 bytes; the small body fits, the huge one does not.
        let cache = PromptCache::new(1400, Duration::from_secs(60));
        cache.put("k".into(), test_body("small"), None);
        assert!(cache.get("k").is_some());
        cache.put("k".into(), test_body(&"x".repeat(1000)), None);
        assert!(
            cache.get("k").is_none(),
            "oversized put must not leave the stale entry serving"
        );
        assert_eq!(cache.stats().cached_prompts, 0);
    }

    #[test]
    fn get_promotes_to_most_recently_used() {
        // Items account ~630 bytes each incl. entry overhead;
        // 2700 total -> 2025 JSON partition fits three but not four.
        let cache = PromptCache::new(2700, Duration::from_secs(60));
        cache.put("k1".into(), test_body("one"), None);
        cache.put("k2".into(), test_body("two"), None);
        cache.put("k3".into(), test_body("three"), None);
        // Promote k1; k2 is now least-recently-used.
        assert!(cache.get("k1").is_some());
        cache.put("k4".into(), test_body("four"), None);
        assert!(cache.get("k1").is_some(), "promoted entry survives");
        assert!(cache.get("k2").is_none(), "LRU entry is evicted");
        assert!(cache.get("k3").is_some());
        assert!(cache.get("k4").is_some());
    }

    #[test]
    fn request_key_hashes_whole_body_minus_cosmetics() {
        // Regression: the key was an allowlist of shaping fields, but
        // the body is forwarded verbatim upstream — every field NOT
        // on the list (modalities, top_k, provider routing, …) still
        // shaped the answer while colliding in the cache. The key
        // must hash the whole body minus a small cosmetic denylist,
        // so future fields fail safe (a miss, never a wrong replay).
        let base = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let k_base = compute_request_cache_key("m", "m", &base, None);
        let shaping_variants = [
            serde_json::json!({"modalities": ["text", "audio"]}),
            serde_json::json!({"audio": {"voice": "alloy", "format": "mp3"}}),
            serde_json::json!({"web_search_options": {"search_context_size": "high"}}),
            serde_json::json!({"functions": [{"name": "f", "parameters": {}}]}),
            serde_json::json!({"function_call": {"name": "f"}}),
            serde_json::json!({"top_k": 40}),
            serde_json::json!({"min_p": 0.05}),
            serde_json::json!({"repetition_penalty": 1.1}),
            serde_json::json!({"provider": {"order": ["a"]}}),
            serde_json::json!({"models": ["m", "other"]}),
            serde_json::json!({"include_reasoning": true}),
            serde_json::json!({"stream_options": {"include_usage": false}}),
            serde_json::json!({"stream_options": {"include_usage": true}}),
            // The client's anthropic-version marker (wave 83
            // batch A): the version can shape the upstream's
            // answer, so it keys like the beta marker.
            serde_json::json!({"_vibe_anthropic_version": "2023-06-01"}),
            serde_json::json!({"_vibe_anthropic_beta": "interleaved-thinking-2025-05-14"}),
            // A field nobody has invented yet must still key.
            serde_json::json!({"some_future_shaping_field": {"x": 1}}),
        ];
        for extra in shaping_variants {
            let mut variant = base.clone();
            for (k, v) in extra.as_object().unwrap() {
                variant[k] = v.clone();
            }
            assert_ne!(
                k_base,
                compute_request_cache_key("m", "m", &variant, None),
                "field must affect key: {extra}"
            );
        }
        // stream_options false vs true must differ from each other,
        // not just from absent.
        let mut no_usage = base.clone();
        no_usage["stream_options"] = serde_json::json!({"include_usage": false});
        let mut with_usage = base.clone();
        with_usage["stream_options"] = serde_json::json!({"include_usage": true});
        assert_ne!(
            compute_request_cache_key("m", "m", &no_usage, None),
            compute_request_cache_key("m", "m", &with_usage, None)
        );

        // Cosmetic / identity-only fields do not shape the answer:
        // differing only in these is the same cache entry.
        for extra in [
            serde_json::json!({"user": "alice"}),
            serde_json::json!({"metadata": {"trace": "1"}}),
            serde_json::json!({"store": true}),
            serde_json::json!({"safety_identifier": "sid-1"}),
            serde_json::json!({"prompt_cache_key": "pck-1"}),
            // Separate LRU maps already split stream vs non-stream,
            // and the retry marker is router-internal.
            serde_json::json!({"stream": true}),
            serde_json::json!({"_vibe_retry": true}),
        ] {
            let mut variant = base.clone();
            for (k, v) in extra.as_object().unwrap() {
                variant[k] = v.clone();
            }
            assert_eq!(
                k_base,
                compute_request_cache_key("m", "m", &variant, None),
                "cosmetic field must not affect key: {extra}"
            );
        }
    }

    #[test]
    fn request_key_distinguishes_absent_from_null_and_verbosity() {
        let msgs = serde_json::json!([{"role": "user", "content": "hi"}]);
        let absent = serde_json::json!({"messages": msgs});
        let null_temp = serde_json::json!({"messages": msgs, "temperature": null});
        assert_ne!(
            compute_request_cache_key("m", "m", &absent, None),
            compute_request_cache_key("m", "m", &null_temp, None),
            "absent field and explicit null must not collide"
        );
        let low = serde_json::json!({"messages": msgs, "verbosity": "low"});
        let high = serde_json::json!({"messages": msgs, "verbosity": "high"});
        assert_ne!(
            compute_request_cache_key("m", "m", &low, None),
            compute_request_cache_key("m", "m", &high, None),
            "verbosity must affect the cache key"
        );
        let reasoning = serde_json::json!({"messages": msgs, "reasoning": {"effort": "high"}});
        assert_ne!(
            compute_request_cache_key("m", "m", &absent, None),
            compute_request_cache_key("m", "m", &reasoning, None),
            "reasoning object must affect the cache key"
        );
    }

    #[test]
    fn cross_surface_key_must_distinguish_model_echo() {
        // Anthropic route: alias "claude-x" -> effective "prov/m";
        // the translated+mutated body carries model="prov/m" and
        // the cached OpenAI body echoes "claude-x". An OpenAI
        // client asking for "prov/m" directly with the same
        // messages/max_tokens produces the identical body — if
        // the keys collide it is served model="claude-x" verbatim.
        let body = serde_json::json!({
            "model": "prov/m",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100
        });
        let anthropic_key = compute_request_cache_key("prov/m", "claude-x", &body, None);
        let openai_key = compute_request_cache_key("prov/m", "prov/m", &body, None);
        assert_ne!(
            anthropic_key, openai_key,
            "entries echoing different model names must not share a key"
        );
        // Same effective model AND same echo still shares across
        // surfaces (the Anthropic hit re-echoes the requested
        // name during translation, so sharing is sound there).
        assert_eq!(
            anthropic_key,
            compute_request_cache_key("prov/m", "claude-x", &body, None)
        );
    }

    #[test]
    fn oversized_put_reports_not_stored() {
        // put_if_generation documents "returns whether the entry
        // was stored" — an oversized body is dropped by the LRU,
        // so it must report false, not true.
        let cache = PromptCache::new(1400, Duration::from_secs(60));
        let generation = cache.generation();
        assert!(!cache.put_if_generation(
            generation,
            "k".into(),
            test_body(&"x".repeat(1000)),
            None,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false
        ));
        assert!(cache.get("k").is_none());
        // Stream twin: stream partition is 350 bytes here.
        assert!(!cache.put_stream_if_generation(
            generation,
            "s".into(),
            vec![vec![b'x'; 1000]],
            None,
            false,
            Vec::new(),
            Vec::new(),
            None,
            false
        ));
        assert!(cache.get_stream("s").is_none());
    }

    #[test]
    fn finish_reason_normalized_provenance_round_trips() {
        // Wave 57 batch B: the entry remembers its terminal
        // label was promoted at store time, so a replay can
        // signal it; plain puts never claim it. Wave 60
        // audit: the entry likewise remembers the
        // finish-locked choice identities as metadata (the
        // stored body/frames carry no lock marker), so a
        // hit/replay reapplies the lock instead of
        // re-promoting a blocked/failed turn.
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let generation = cache.generation();
        assert!(cache.put_if_generation(
            generation,
            "k".into(),
            test_body("answer"),
            None,
            true,
            vec![
                FinishLockedChoice::BodyPosition(0),
                FinishLockedChoice::BodyPosition(2),
            ],
            vec!["store".to_string()],
            Some(WireFormat::Anthropic),
            false
        ));
        let hit = cache.get("k").unwrap();
        assert_eq!(hit.dropped_fields, vec!["store".to_string()]);
        assert_eq!(hit.served_format, Some(WireFormat::Anthropic));
        assert!(hit.finish_reason_normalized);
        assert_eq!(
            hit.finish_locked_choices,
            vec![
                FinishLockedChoice::BodyPosition(0),
                FinishLockedChoice::BodyPosition(2)
            ]
        );
        assert!(cache.put_stream_if_generation(
            generation,
            "s".into(),
            vec![b"frame".to_vec()],
            None,
            true,
            vec![FinishLockedChoice::StreamChoice {
                explicit_index: true,
                value: 1,
            }],
            vec!["custom_ext".to_string()],
            Some(WireFormat::Gemini),
            false
        ));
        let hit = cache.get_stream("s").unwrap();
        assert_eq!(hit.dropped_fields, vec!["custom_ext".to_string()]);
        assert_eq!(hit.served_format, Some(WireFormat::Gemini));
        assert!(hit.finish_reason_normalized);
        assert_eq!(
            hit.finish_locked_choices,
            vec![FinishLockedChoice::StreamChoice {
                explicit_index: true,
                value: 1
            }]
        );
        cache.put("plain".into(), test_body("answer"), None);
        let hit = cache.get("plain").unwrap();
        assert!(!hit.finish_reason_normalized);
        assert!(hit.finish_locked_choices.is_empty());
    }

    #[test]
    fn huge_capacity_does_not_overflow() {
        // (max * 3) / 4 overflows for max > usize::MAX / 3:
        // panic in debug, a wrapped tiny capacity in release.
        let cache = PromptCache::new(usize::MAX, Duration::from_secs(60));
        assert_eq!(cache.stats().max_memory_bytes, usize::MAX);
    }

    #[test]
    fn request_key_temperature_is_exact() {
        // Distinct temperatures must not collapse onto one key:
        // a 0.70004 answer replayed for 0.70001.
        let body = |temperature: f64| {
            serde_json::json!({
                "messages": [{"role": "user", "content": "hi"}],
                "temperature": temperature
            })
        };
        assert_ne!(
            compute_request_cache_key("m", "m", &body(0.70001), None),
            compute_request_cache_key("m", "m", &body(0.70004), None),
            "distinct temperatures must not share a key"
        );
    }

    #[test]
    fn stream_frame_spare_capacity_is_accounted() {
        // A frame Vec with 100 KiB of spare capacity retains
        // that heap while cached; accounting only its length
        // lets one entry blow past the stream partition.
        let cache = PromptCache::new(8192, Duration::from_secs(60));
        let mut frame = Vec::with_capacity(100 * 1024);
        frame.extend_from_slice(b"data: x\n\n");
        cache.put_stream("s".into(), vec![frame], None);
        assert!(
            cache.get_stream("s").is_none(),
            "frame spare capacity must count against the memory cap"
        );
        assert_eq!(cache.stats().memory_bytes, 0);
    }

    #[tokio::test]
    async fn expired_promoted_entry_is_evicted_before_live_tail() {
        // k1 is promoted (head) then expires while k2/k3 (tail
        // side) are still live. A pressured put must reclaim
        // the expired entry, not evict a live one and keep
        // serving memory to a dead entry.
        let cache = PromptCache::new(2700, Duration::from_millis(300));
        cache.put("k1".into(), test_body("one"), None);
        tokio::time::sleep(Duration::from_millis(160)).await;
        cache.put("k2".into(), test_body("two"), None);
        cache.put("k3".into(), test_body("three"), None);
        assert!(cache.get("k1").is_some(), "promote k1 to head");
        tokio::time::sleep(Duration::from_millis(160)).await;
        // k1 age ~320ms (expired), k2/k3 age ~160ms (live).
        cache.put("k4".into(), test_body("four"), None);
        assert!(cache.get("k1").is_none(), "expired entry is gone");
        assert!(cache.get("k2").is_some(), "live tail entry survives");
        assert!(cache.get("k3").is_some(), "live entry survives");
        assert!(cache.get("k4").is_some());
    }

    #[tokio::test]
    async fn stats_do_not_count_expired_entries() {
        // Expired entries nobody accesses must not inflate the
        // dashboard's cached_prompts / memory_bytes forever.
        let cache = PromptCache::new(1024 * 1024, Duration::from_millis(40));
        cache.put("k".into(), test_body("soon dead"), None);
        cache.put_stream("s".into(), vec![b"frame".to_vec()], None);
        tokio::time::sleep(Duration::from_millis(70)).await;
        let stats = cache.stats();
        assert_eq!(stats.cached_prompts, 0);
        assert_eq!(stats.cached_streams, 0);
        assert_eq!(stats.memory_bytes, 0);
    }

    #[test]
    fn weak_success_shapes_are_not_cached() {
        // L6: a 200 with no usable choice (empty choices, an
        // error finish, or an empty message) is a weak success —
        // replaying it for the whole TTL pins a transient upstream
        // hiccup. A refusal is a legitimate deterministic answer
        // and stays cacheable.
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let weak = [
            serde_json::json!({"choices": []}),
            serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "x"}, "finish_reason": "error"}]}),
            // Wave 72 audit: a padded error finish is the error
            // it states; exact-matching pinned and replayed it.
            serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "x"}, "finish_reason": " error "}]}),
            // Wave 72 audit: whitespace-only content is not an
            // answer worth pinning either.
            serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "  \n "}, "finish_reason": "stop"}]}),
            serde_json::json!({"choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}]}),
            serde_json::json!({"choices": [{"message": {"role": "assistant"}, "finish_reason": null}]}),
            serde_json::json!({"choices": [{"text": "", "finish_reason": "stop"}]}),
            // Wave 88 batch C: an id-only tool call is the
            // streaming header, not a completed call.
            serde_json::json!({"choices": [{"message": {"content": null, "tool_calls": [{"id": "t1"}]}, "finish_reason": "tool_calls"}]}),
        ];
        for (i, body) in weak.into_iter().enumerate() {
            let key = format!("weak-{i}");
            assert!(!cache.put(key.clone(), body, None), "weak shape {i} stored");
            assert!(cache.get(&key).is_none(), "weak shape {i} replayed");
        }
        // Refusal / content-filter with actual content: cacheable.
        let refusal = serde_json::json!({"choices": [{"message": {"role": "assistant", "content": null, "refusal": "I can't help with that."}, "finish_reason": "content_filter"}]});
        assert!(cache.put("refusal".into(), refusal, None));
        assert!(cache.get("refusal").is_some());
        // One good choice among bad ones is a real answer.
        let mixed = serde_json::json!({"choices": [
            {"message": {"content": ""}, "finish_reason": "error"},
            {"message": {"content": "real"}, "finish_reason": "stop"}
        ]});
        assert!(cache.put("mixed".into(), mixed, None));
        assert!(cache.get("mixed").is_some());
        // Tool calls with empty content are a real answer.
        let tool = serde_json::json!({"choices": [{"message": {"content": null, "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]});
        assert!(cache.put("tool".into(), tool, None));
        assert!(cache.get("tool").is_some());
        // A weak fresh answer must not leave a stale good one serving.
        cache.put("stale".into(), test_body("good"), None);
        assert!(!cache.put("stale".into(), serde_json::json!({"choices": []}), None));
        assert!(
            cache.get("stale").is_none(),
            "stale entry survived weak put"
        );
    }

    #[test]
    fn top_level_error_bodies_are_not_cached() {
        // Wave 75 batch A: error-plus-usable is never pinned
        // for the TTL, while the tested mixed-choice design
        // (one error-finished choice beside a good one, no
        // top-level error) stays cacheable.
        let cache = PromptCache::new(1024 * 1024, Duration::from_secs(60));
        let body = serde_json::json!({
            "error": {"message": "overloaded", "type": "overloaded_error"},
            "choices": [{"message": {"content": "partial"}, "finish_reason": "stop"}],
        });
        assert!(!cache.put("err".into(), body, None));
        assert!(cache.get("err").is_none());
        let typed = serde_json::json!({
            "type": "error",
            "choices": [{"message": {"content": "partial"}, "finish_reason": "stop"}],
        });
        assert!(!cache.put("typed".into(), typed, None));
        assert!(cache.get("typed").is_none());
        let mixed = serde_json::json!({"choices": [
            {"message": {"content": ""}, "finish_reason": "error"},
            {"message": {"content": "real"}, "finish_reason": "stop"}
        ]});
        assert!(cache.put("mixed".into(), mixed, None));
        assert!(cache.get("mixed").is_some());
    }

    #[test]
    fn tiny_frame_overhead_is_accounted() {
        // M4: per-frame allocator overhead was uncounted, so a
        // stream of tiny frames retained ~1.75x its accounted
        // bytes. Accounted bytes must cover payload + outer slot
        // + a per-frame allocation allowance.
        let cache = PromptCache::new(16 * 1024 * 1024, Duration::from_secs(60));
        let frames: Vec<Vec<u8>> = (0..10_000).map(|_| b"data: x\n\n".to_vec()).collect();
        let payload: usize = frames.iter().map(|f| f.len()).sum();
        assert!(cache.put_stream("s".into(), frames, None));
        let accounted = cache.stats().memory_bytes;
        assert!(
            accounted >= payload + 10_000 * (size_of::<Vec<u8>>() + 32),
            "accounted {accounted} undercounts tiny frames (payload {payload})"
        );
    }

    #[tokio::test]
    async fn stats_sweep_does_not_throttle_pressured_put_prune() {
        // L1: a stats read stamped the shared prune throttle, so a
        // pressured put inside the 1s window skipped reclaiming
        // expired entries and evicted a live tail entry instead.
        let cache = PromptCache::new(2700, Duration::from_millis(300));
        cache.put("k1".into(), test_body("one"), None);
        tokio::time::sleep(Duration::from_millis(160)).await;
        cache.put("k2".into(), test_body("two"), None);
        cache.put("k3".into(), test_body("three"), None);
        assert!(cache.get("k1").is_some(), "promote k1 to head");
        // Stats sweep while nothing is expired yet.
        assert_eq!(cache.stats().cached_prompts, 3);
        tokio::time::sleep(Duration::from_millis(160)).await;
        // k1 expired (~320ms), k2/k3 live (~160ms), and the stats
        // stamp is only ~160ms old — inside the throttle window.
        cache.put("k4".into(), test_body("four"), None);
        assert!(cache.get("k1").is_none(), "expired entry is gone");
        assert!(cache.get("k2").is_some(), "live tail entry survives");
        assert!(cache.get("k3").is_some(), "live entry survives");
        assert!(cache.get("k4").is_some());
    }
    // -- session-affinity fingerprint --------------------------------

    fn long_system_body(system: &str) -> serde_json::Value {
        serde_json::json!({
            "model": "chain",
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": "first question"},
                {"role": "assistant", "content": "first answer"},
                {"role": "user", "content": "follow-up"},
            ],
            "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}],
        })
    }

    #[test]
    fn affinity_identity_priority_header_then_prompt_cache_key_then_prefix() {
        let system = "s".repeat(1200);
        let mut body = long_system_body(&system);
        body["prompt_cache_key"] = serde_json::json!("pck-1");

        let by_header = affinity_fingerprint(&body, Some("sess-1"), "chain", None).unwrap();
        assert_eq!(by_header.source, AffinityIdentitySource::SessionHeader);
        let by_pck = affinity_fingerprint(&body, None, "chain", None).unwrap();
        assert_eq!(by_pck.source, AffinityIdentitySource::PromptCacheKey);
        assert_ne!(by_header, by_pck);

        // Same value via header and prompt_cache_key is the
        // same identity: a client mixing the two keeps its pin.
        let header_same = affinity_fingerprint(&body, Some("pck-1"), "chain", None).unwrap();
        assert_eq!(
            header_same.marker("chain").split(':').next(),
            by_pck.marker("chain").split(':').next()
        );

        body.as_object_mut().unwrap().remove("prompt_cache_key");
        let by_prefix = affinity_fingerprint(&body, None, "chain", None).unwrap();
        assert_eq!(by_prefix.source, AffinityIdentitySource::Prefix);
        // Empty/oversize session values fall through, never pin.
        let empty = affinity_fingerprint(&body, Some("  "), "chain", None).unwrap();
        assert_eq!(empty.source, AffinityIdentitySource::Prefix);
        let oversize = "x".repeat(AFFINITY_SESSION_MAX_BYTES + 1);
        let fell = affinity_fingerprint(&body, Some(&oversize), "chain", None).unwrap();
        assert_eq!(fell.source, AffinityIdentitySource::Prefix);
    }

    #[test]
    fn affinity_prefix_is_stable_across_turns_and_cache_control_moves() {
        let system = "s".repeat(1200);
        let turn1 = serde_json::json!({
            "model": "chain",
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}]},
                {"role": "user", "content": "first question"},
            ],
            "tools": [{"type": "function", "function": {"name": "f"}, "cache_control": {"type": "ephemeral"}}],
        });
        // Later turn: breakpoint moved off the system block
        // onto the last tool / a later message, history grew.
        let turn2 = serde_json::json!({
            "model": "chain",
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": system}]},
                {"role": "user", "content": "first question"},
                {"role": "assistant", "content": "answer"},
                {"role": "user", "content": [{"type": "text", "text": "follow-up", "cache_control": {"type": "ephemeral"}}]},
            ],
            "tools": [{"type": "function", "function": {"name": "f"}}],
        });
        let a = affinity_fingerprint(&turn1, None, "chain", None).unwrap();
        let b = affinity_fingerprint(&turn2, None, "chain", None).unwrap();
        assert_eq!(a, b, "same session prefix, moved breakpoint, same pin key");

        // A different first user message is a different session.
        let mut other = turn2.clone();
        other["messages"][1]["content"] = serde_json::json!("another first question");
        assert_ne!(
            a,
            affinity_fingerprint(&other, None, "chain", None).unwrap()
        );
        // Different tools are a different prefix.
        let mut other_tools = turn2.clone();
        other_tools["tools"][0]["function"]["name"] = serde_json::json!("g");
        assert_ne!(
            a,
            affinity_fingerprint(&other_tools, None, "chain", None).unwrap()
        );
    }

    #[test]
    fn affinity_prefix_floor_and_no_identity() {
        // Short generic prefix: no affinity at all.
        let small = serde_json::json!({
            "model": "chain",
            "messages": [
                {"role": "system", "content": "be helpful"},
                {"role": "user", "content": "hi"},
            ],
        });
        assert!(affinity_fingerprint(&small, None, "chain", None).is_none());
        // Just over the floor pins; just under does not. The
        // canonical prefix wraps the system text, so probe
        // around the boundary rather than assuming an offset.
        let mut boundary = None;
        for len in 700..1100 {
            let body = long_system_body(&"s".repeat(len));
            if affinity_fingerprint(&body, None, "chain", None).is_some() {
                boundary = Some(len);
                break;
            }
        }
        let boundary = boundary.expect("some length crosses the floor");
        assert!(affinity_fingerprint(
            &long_system_body(&"s".repeat(boundary - 1)),
            None,
            "chain",
            None
        )
        .is_none());
        // No messages, no identity fields: none.
        assert!(
            affinity_fingerprint(&serde_json::json!({"model": "chain"}), None, "chain", None)
                .is_none()
        );
    }

    #[test]
    fn affinity_salt_isolation_tier_key_and_user() {
        let body = serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hi"}],
            "metadata": {"user_id": "user-1"},
            "safety_identifier": "sid-1",
        });
        let salt_a = affinity_client_salt("sk-client-a");
        let salt_b = affinity_client_salt("sk-client-b");
        let base = affinity_fingerprint(&body, Some("sess"), "chain", Some(&salt_a)).unwrap();
        // Different tier, client key, or user: different pin.
        assert_ne!(
            base,
            affinity_fingerprint(&body, Some("sess"), "other", Some(&salt_a)).unwrap()
        );
        assert_ne!(
            base,
            affinity_fingerprint(&body, Some("sess"), "chain", Some(&salt_b)).unwrap()
        );
        assert_ne!(
            base,
            affinity_fingerprint(&body, Some("sess"), "chain", None).unwrap()
        );
        let mut other_user = body.clone();
        other_user["metadata"]["user_id"] = serde_json::json!("user-2");
        assert_ne!(
            base,
            affinity_fingerprint(&other_user, Some("sess"), "chain", Some(&salt_a)).unwrap()
        );
        // safety_identifier is never identity or salt.
        let mut other_sid = body.clone();
        other_sid["safety_identifier"] = serde_json::json!("sid-2");
        assert_eq!(
            base,
            affinity_fingerprint(&other_sid, Some("sess"), "chain", Some(&salt_a)).unwrap()
        );
        // Top-level `user` salts the same way when metadata is absent.
        let mut top_user = body.clone();
        top_user.as_object_mut().unwrap().remove("metadata");
        top_user["user"] = serde_json::json!("user-1");
        assert_eq!(
            base,
            affinity_fingerprint(&top_user, Some("sess"), "chain", Some(&salt_a)).unwrap()
        );
        // The salt is a function of the key material alone:
        // the same key derives it again (pins survive a
        // config key-list reorder), a rotated key does not.
        assert_eq!(salt_a, affinity_client_salt("sk-client-a"));
        assert_ne!(salt_a, affinity_client_salt("sk-client-a-rotated"));
    }

    #[test]
    fn affinity_prompt_cache_key_and_user_salt_caps() {
        // prompt_cache_key trims like the session header:
        // padded and bare spellings are one identity, and a
        // whitespace-only value falls through to the prefix.
        let system = "s".repeat(1200);
        let mut body = long_system_body(&system);
        body["prompt_cache_key"] = serde_json::json!("  pck-1  ");
        let padded = affinity_fingerprint(&body, None, "chain", None).unwrap();
        assert_eq!(padded.source, AffinityIdentitySource::PromptCacheKey);
        body["prompt_cache_key"] = serde_json::json!("pck-1");
        assert_eq!(
            padded.marker("chain").split(':').next(),
            affinity_fingerprint(&body, None, "chain", None)
                .unwrap()
                .marker("chain")
                .split(':')
                .next()
        );
        body["prompt_cache_key"] = serde_json::json!("   ");
        assert_eq!(
            affinity_fingerprint(&body, None, "chain", None)
                .unwrap()
                .source,
            AffinityIdentitySource::Prefix,
            "whitespace-only prompt_cache_key falls through"
        );
        // Oversize prompt_cache_key falls through too.
        body["prompt_cache_key"] = serde_json::json!("k".repeat(AFFINITY_SESSION_MAX_BYTES + 1));
        assert_eq!(
            affinity_fingerprint(&body, None, "chain", None)
                .unwrap()
                .source,
            AffinityIdentitySource::Prefix
        );
        // An oversize stated user reads as absent (next
        // carrier tried), never as a giant salt.
        let mut salted = serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hi"}],
            "metadata": {"user_id": "u".repeat(AFFINITY_SESSION_MAX_BYTES + 1)},
            "user": "user-1",
        });
        let mut plain = salted.clone();
        plain.as_object_mut().unwrap().remove("metadata");
        assert_eq!(
            affinity_fingerprint(&salted, Some("sess"), "chain", None).unwrap(),
            affinity_fingerprint(&plain, Some("sess"), "chain", None).unwrap(),
            "oversize user_id falls to the top-level user"
        );
        salted.as_object_mut().unwrap().remove("user");
        plain.as_object_mut().unwrap().remove("user");
        assert_eq!(
            affinity_fingerprint(&salted, Some("sess"), "chain", None).unwrap(),
            affinity_fingerprint(&plain, Some("sess"), "chain", None).unwrap(),
            "oversize user_id alone salts as absent"
        );
    }

    #[test]
    fn affinity_debug_and_marker_shape() {
        let body = long_system_body(&"secret-system-prompt ".repeat(80));
        let fp = affinity_fingerprint(&body, Some("secret-session"), "chain", None).unwrap();
        let debug = format!("{fp:?}");
        assert!(!debug.contains("secret"), "{debug}");
        let marker = fp.marker("chain");
        let mut parts = marker.splitn(3, ':');
        let hex = parts.next().unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(parts.next(), Some("session_header"));
        assert_eq!(parts.next(), Some("chain"));
        // The marker never carries the identity value.
        assert!(!marker.contains("secret"));
    }

    #[test]
    fn data_policy_marker_is_a_cache_shaping_field() {
        // Wave 39 batch B: the effective requirement keys the
        // entry, so an unconstrained cached answer (possibly
        // from an undeclared/training provider) never replays
        // for a no-train/ZDR request, and vice versa.
        let base = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut constrained = base.clone();
        constrained["_vibe_data_policy"] = serde_json::json!("no-train;retention<=zero");
        assert_ne!(
            compute_request_cache_key("m", "m", &base, None),
            compute_request_cache_key("m", "m", &constrained, None)
        );
        let mut other = base.clone();
        other["_vibe_data_policy"] = serde_json::json!("no-train");
        assert_ne!(
            compute_request_cache_key("m", "m", &constrained, None),
            compute_request_cache_key("m", "m", &other, None)
        );
    }

    #[test]
    fn price_ceiling_marker_is_a_cache_shaping_field() {
        // Wave 40 batch B: the effective ceiling keys the
        // entry, so an unconstrained cached answer (possibly
        // from an over-ceiling provider) never replays for a
        // capped request, and different caps key apart.
        let base = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut capped = base.clone();
        capped["_vibe_max_price"] = serde_json::json!("input<=1500000;output<=6000000");
        assert_ne!(
            compute_request_cache_key("m", "m", &base, None),
            compute_request_cache_key("m", "m", &capped, None)
        );
        let mut tighter = base.clone();
        tighter["_vibe_max_price"] = serde_json::json!("input<=1000000;output<=6000000");
        assert_ne!(
            compute_request_cache_key("m", "m", &capped, None),
            compute_request_cache_key("m", "m", &tighter, None)
        );
    }

    #[test]
    fn affinity_marker_is_not_a_cache_shaping_field() {
        let base = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut marked = base.clone();
        marked["_vibe_affinity"] = serde_json::json!("00:prefix:chain");
        assert_eq!(
            compute_request_cache_key("m", "m", &base, None),
            compute_request_cache_key("m", "m", &marked, None)
        );
    }
}
