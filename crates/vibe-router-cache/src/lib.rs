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

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vibe_router_core::Usage;

/// Compute deterministic cache key over `(model_id, temperature,
/// top_p, tools, messages)`. Floats key by exact bit pattern —
/// the old `"{:.4}"` formatting collapsed distinct temperatures
/// (0.70001 vs 0.70004) onto one entry — and tools/messages hash
/// canonically, so object key order never splits an entry.
pub fn compute_cache_key(
    model_id: &str,
    temperature: Option<f64>,
    top_p: Option<f64>,
    tools: Option<&serde_json::Value>,
    messages: &serde_json::Value,
) -> String {
    fn float_bits(v: Option<f64>) -> serde_json::Value {
        match v {
            Some(f) => serde_json::Value::String(format!("{:016x}", f.to_bits())),
            None => serde_json::Value::Null,
        }
    }
    let shape = serde_json::json!([
        model_id,
        float_bits(temperature),
        float_bits(top_p),
        tools.is_some(),
        tools.cloned().unwrap_or(serde_json::Value::Null),
        messages,
    ]);
    let mut hasher = Sha256::new();
    hash_canonical(&mut hasher, &shape);
    let hash = hasher.finalize();
    hash.iter().fold(String::with_capacity(64), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Convenience helper for simple prompts without tools or top_p.
pub fn compute_simple_cache_key(
    model_id: &str,
    temperature: Option<f64>,
    messages: &serde_json::Value,
) -> String {
    compute_cache_key(model_id, temperature, None, None, messages)
}

/// Request fields that do NOT shape the response and are excluded
/// from the cache key. Everything else in the body is hashed: the
/// body is forwarded verbatim upstream, so an allowlist of shaping
/// fields silently collides on every field it forgot (modalities,
/// top_k, provider routing, future fields). A denylist fails safe —
/// an unknown field costs a miss, never a wrong replay.
///
/// `stream` is excluded because streaming and non-streaming entries
/// live in separate LRU maps; `_vibe_retry` is a router-internal
/// marker. `stream_options` stays IN the key: `include_usage: false`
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
pub fn compute_request_cache_key(
    model_id: &str,
    echo_model: &str,
    body: &serde_json::Value,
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

/// Per-entry heap overhead beyond key + payload: LRU node, hash
/// map slot, allocator rounding. Calibrated against the wave-8
/// RSS soak so accounted bytes track real bytes.
const ENTRY_OVERHEAD_BYTES: usize = 512;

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
    pub created_at: Instant,
    pub approx_bytes: usize,
}

/// A cached SSE stream response (opt-in stream caching).
#[derive(Debug, Clone)]
pub struct CachedStream {
    pub frames: Vec<Vec<u8>>,
    pub usage: Option<Usage>,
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

struct LRUInner<T> {
    map: HashMap<String, usize>,
    nodes: Vec<Option<Node<T>>>,
    free_indices: Vec<usize>,
    head: Option<usize>, // Most recently used
    tail: Option<usize>, // Least recently used
    current_memory_bytes: usize,
    max_memory_bytes: usize,
    ttl: Duration,
    /// Last expired-entry sweep. Sweeps scan every node, so
    /// they run at most once per `PRUNE_INTERVAL` per map —
    /// triggered by a pressured put or a stats read, whichever
    /// comes first. `None` until the first sweep, so the first
    /// trigger always sweeps.
    last_prune: Option<Instant>,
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
        }
    }

    /// Drop every expired entry, wherever it sits in the LRU
    /// order. Without this, an entry promoted by a hit and
    /// then left to expire keeps its memory (and its place in
    /// stats) indefinitely, and a pressured put evicts a live
    /// tail entry instead of reclaiming the dead one.
    /// Throttled by `PRUNE_INTERVAL`; returns entries dropped.
    fn prune_expired(&mut self, evictions: &AtomicU64) -> usize {
        if let Some(last) = self.last_prune {
            if last.elapsed() < PRUNE_INTERVAL {
                return 0;
            }
        }
        self.last_prune = Some(Instant::now());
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
            self.detach_and_delete(idx);
        }
        if dropped > 0 {
            evictions.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        dropped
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

    fn get(&mut self, key: &str, evictions: &AtomicU64) -> Option<T> {
        let &idx = self.map.get(key)?;
        let is_expired = {
            let node = self.nodes[idx].as_ref().expect("valid index");
            node.created_at.elapsed() > self.ttl
        };

        if is_expired {
            self.detach_and_delete(idx);
            evictions.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        self.remove_node(idx);
        self.push_front(idx);

        Some(self.nodes[idx].as_ref().unwrap().value.clone())
    }

    /// Insert; returns whether the entry was stored (false
    /// only when it exceeds the whole partition).
    fn put(&mut self, key: String, value: T, approx_bytes: usize, evictions: &AtomicU64) -> bool {
        if approx_bytes > self.max_memory_bytes {
            // Too big to store — but a stale entry under this key must
            // not survive either: it would keep serving the previous
            // response for a request whose fresh answer was oversized.
            if let Some(&old_idx) = self.map.get(&key) {
                self.detach_and_delete(old_idx);
                evictions.fetch_add(1, Ordering::Relaxed);
            }
            return false;
        }

        if let Some(&old_idx) = self.map.get(&key) {
            self.detach_and_delete(old_idx);
        }

        // Reclaim expired entries before evicting live ones.
        if self.current_memory_bytes.saturating_add(approx_bytes) > self.max_memory_bytes {
            self.prune_expired(evictions);
        }

        while self.current_memory_bytes.saturating_add(approx_bytes) > self.max_memory_bytes {
            if let Some(tail_idx) = self.tail {
                self.detach_and_delete(tail_idx);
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

    fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free_indices.clear();
        self.head = None;
        self.tail = None;
        self.current_memory_bytes = 0;
    }
}

struct CacheInner {
    json: LRUInner<CachedResponse>,
    stream: LRUInner<CachedStream>,
    /// Purge generation. A request captures it before routing
    /// and puts only if it is unchanged at completion: an
    /// in-flight request that finishes after a purge (identity
    /// change, admin mutation, manual purge) must not re-put an
    /// answer produced under the old identity. Guarded by the
    /// same lock as both maps so check-and-put is atomic
    /// against purge's bump-and-clear.
    generation: u64,
}

/// Thread-safe in-memory LRU prompt cache supporting non-streaming and opt-in streaming.
#[derive(Clone)]
pub struct PromptCache {
    inner: Arc<Mutex<CacheInner>>,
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
                generation: 0,
            })),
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
        self.inner.lock().generation
    }

    /// Retrieve a cached response if present and unexpired.
    pub fn get(&self, key: &str) -> Option<CachedResponse> {
        let mut g = self.inner.lock();
        if let Some(hit) = g.json.get(key, &self.evictions) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(hit)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    fn response_item(
        key: &str,
        body: serde_json::Value,
        usage: Option<Usage>,
    ) -> (CachedResponse, usize) {
        let body_str = serde_json::to_string(&body).unwrap_or_default();
        // Key + serialized body (capacity: spare heap is retained
        // too) + node/map/allocator overhead.
        let approx_bytes = key
            .len()
            .saturating_add(body_str.capacity())
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        let item = CachedResponse {
            body: body_str,
            usage,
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
        let (item, approx_bytes) = Self::response_item(&key, body, usage);
        self.inner
            .lock()
            .json
            .put(key, item, approx_bytes, &self.evictions)
    }

    /// Insert only if no purge has landed since `generation`
    /// was captured. Returns whether the entry was stored —
    /// false on a purge race and on an oversized body alike.
    pub fn put_if_generation(
        &self,
        generation: u64,
        key: String,
        body: serde_json::Value,
        usage: Option<Usage>,
    ) -> bool {
        let (item, approx_bytes) = Self::response_item(&key, body, usage);
        let mut g = self.inner.lock();
        if g.generation != generation {
            return false;
        }
        g.json.put(key, item, approx_bytes, &self.evictions)
    }

    /// Retrieve a cached SSE stream if present and unexpired.
    pub fn get_stream(&self, key: &str) -> Option<CachedStream> {
        let mut g = self.inner.lock();
        if let Some(hit) = g.stream.get(key, &self.evictions) {
            self.stream_hits.fetch_add(1, Ordering::Relaxed);
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(hit)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    fn stream_item(key: &str, frames: Vec<Vec<u8>>, usage: Option<Usage>) -> (CachedStream, usize) {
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
            .saturating_add(ENTRY_OVERHEAD_BYTES);
        let item = CachedStream {
            frames,
            usage,
            created_at: Instant::now(),
            approx_bytes,
        };
        (item, approx_bytes)
    }

    /// Cache a clean, completed SSE stream, unconditionally
    /// (see [`Self::put`]). Returns whether it was stored.
    pub fn put_stream(&self, key: String, frames: Vec<Vec<u8>>, usage: Option<Usage>) -> bool {
        let (item, approx_bytes) = Self::stream_item(&key, frames, usage);
        self.inner
            .lock()
            .stream
            .put(key, item, approx_bytes, &self.evictions)
    }

    /// Stream twin of [`Self::put_if_generation`].
    pub fn put_stream_if_generation(
        &self,
        generation: u64,
        key: String,
        frames: Vec<Vec<u8>>,
        usage: Option<Usage>,
    ) -> bool {
        let (item, approx_bytes) = Self::stream_item(&key, frames, usage);
        let mut g = self.inner.lock();
        if g.generation != generation {
            return false;
        }
        g.stream.put(key, item, approx_bytes, &self.evictions)
    }

    /// Clear all cached items (both non-streaming and streaming)
    /// and bump the purge generation, invalidating puts from
    /// requests that started before the purge.
    pub fn purge(&self) {
        let mut g = self.inner.lock();
        g.generation = g.generation.wrapping_add(1);
        g.json.clear();
        g.stream.clear();
    }

    /// Collect current cache statistics. Sweeps expired
    /// entries first (throttled, see `PRUNE_INTERVAL`) so the
    /// counts never include entries already past TTL that
    /// nobody happened to access again.
    pub fn stats(&self) -> CacheStats {
        let mut g = self.inner.lock();
        g.json.prune_expired(&self.evictions);
        g.stream.prune_expired(&self.evictions);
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

        CacheStats {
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
        }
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
        let msgs1 = serde_json::json!([{"role": "user", "content": "hello"}]);
        let msgs2 = serde_json::json!([{"role": "user", "content": "hello"}]);
        let msgs3 = serde_json::json!([{"role": "user", "content": "world"}]);

        let k1 = compute_simple_cache_key("gpt-4", Some(0.7), &msgs1);
        let k2 = compute_simple_cache_key("gpt-4", Some(0.7), &msgs2);
        let k3 = compute_simple_cache_key("gpt-4", Some(0.7), &msgs3);
        let k4 = compute_simple_cache_key("gpt-4", Some(0.0), &msgs1);
        let k5 = compute_simple_cache_key("gpt-3.5", Some(0.7), &msgs1);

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

        let k_plain = compute_cache_key("gpt-4o", Some(0.7), Some(0.9), None, &msgs);
        let k_tools1 = compute_cache_key("gpt-4o", Some(0.7), Some(0.9), Some(&tools1), &msgs);
        let k_tools2 = compute_cache_key("gpt-4o", Some(0.7), Some(0.9), Some(&tools2), &msgs);
        let k_top_p2 = compute_cache_key("gpt-4o", Some(0.7), Some(0.95), None, &msgs);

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
    fn canonical_request_key_covers_all_shaping_fields() {
        let base = serde_json::json!({
            "messages": [{"role":"user","content":"hi"}],
            "max_tokens": 5
        });
        let k_base = compute_request_cache_key("m", "m", &base);

        // Identical body -> identical key.
        assert_eq!(k_base, compute_request_cache_key("m", "m", &base.clone()));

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
                compute_request_cache_key("m", "m", &v),
                "field must affect key: {v}"
            );
        }

        // Object key order does not matter (deterministic serialization).
        let a = serde_json::json!({"messages":[{"role":"user","content":"hi"}],"temperature":0.2,"top_p":0.9});
        let b = serde_json::json!({"top_p":0.9,"temperature":0.2,"messages":[{"content":"hi","role":"user"}]});
        assert_eq!(
            compute_request_cache_key("m", "m", &a),
            compute_request_cache_key("m", "m", &b)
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
            compute_request_cache_key("m", "m", &low),
            compute_request_cache_key("m", "m", &high),
            "reasoning_effort must affect the cache key"
        );
        let plain = serde_json::json!({"messages": msgs});
        let with_logprobs =
            serde_json::json!({"messages": msgs, "logprobs": true, "top_logprobs": 3});
        assert_ne!(
            compute_request_cache_key("m", "m", &plain),
            compute_request_cache_key("m", "m", &with_logprobs),
            "logprobs must affect the cache key"
        );
        let serial = serde_json::json!({"messages": msgs, "parallel_tool_calls": true});
        let parallel = serde_json::json!({"messages": msgs, "parallel_tool_calls": false});
        assert_ne!(
            compute_request_cache_key("m", "m", &serial),
            compute_request_cache_key("m", "m", &parallel),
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
        let k1 = compute_simple_cache_key(
            "m1",
            None,
            &serde_json::json!([{"role":"user","content":"A"}]),
        );
        let k2 = compute_simple_cache_key(
            "m1",
            None,
            &serde_json::json!([{"role":"user","content":"B"}]),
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
        assert!(!cache.put_if_generation(generation, "k".into(), test_body("old identity"), None));
        assert!(cache.get("k").is_none());
        assert!(!cache.put_stream_if_generation(
            generation,
            "s".into(),
            vec![b"frame".to_vec()],
            None
        ));
        assert!(cache.get_stream("s").is_none());
        // A request starting after the purge puts normally.
        let generation = cache.generation();
        assert!(cache.put_if_generation(generation, "k".into(), test_body("new"), None));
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
        let k_base = compute_request_cache_key("m", "m", &base);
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
                compute_request_cache_key("m", "m", &variant),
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
            compute_request_cache_key("m", "m", &no_usage),
            compute_request_cache_key("m", "m", &with_usage)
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
                compute_request_cache_key("m", "m", &variant),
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
            compute_request_cache_key("m", "m", &absent),
            compute_request_cache_key("m", "m", &null_temp),
            "absent field and explicit null must not collide"
        );
        let low = serde_json::json!({"messages": msgs, "verbosity": "low"});
        let high = serde_json::json!({"messages": msgs, "verbosity": "high"});
        assert_ne!(
            compute_request_cache_key("m", "m", &low),
            compute_request_cache_key("m", "m", &high),
            "verbosity must affect the cache key"
        );
        let reasoning = serde_json::json!({"messages": msgs, "reasoning": {"effort": "high"}});
        assert_ne!(
            compute_request_cache_key("m", "m", &absent),
            compute_request_cache_key("m", "m", &reasoning),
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
        let anthropic_key = compute_request_cache_key("prov/m", "claude-x", &body);
        let openai_key = compute_request_cache_key("prov/m", "prov/m", &body);
        assert_ne!(
            anthropic_key, openai_key,
            "entries echoing different model names must not share a key"
        );
        // Same effective model AND same echo still shares across
        // surfaces (the Anthropic hit re-echoes the requested
        // name during translation, so sharing is sound there).
        assert_eq!(
            anthropic_key,
            compute_request_cache_key("prov/m", "claude-x", &body)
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
            None
        ));
        assert!(cache.get("k").is_none());
        // Stream twin: stream partition is 350 bytes here.
        assert!(!cache.put_stream_if_generation(
            generation,
            "s".into(),
            vec![vec![b'x'; 1000]],
            None
        ));
        assert!(cache.get_stream("s").is_none());
    }

    #[test]
    fn huge_capacity_does_not_overflow() {
        // (max * 3) / 4 overflows for max > usize::MAX / 3:
        // panic in debug, a wrapped tiny capacity in release.
        let cache = PromptCache::new(usize::MAX, Duration::from_secs(60));
        assert_eq!(cache.stats().max_memory_bytes, usize::MAX);
    }

    #[test]
    fn legacy_key_temperature_is_exact() {
        // "{:.4}" formatting collapsed distinct temperatures
        // onto one key: a 0.70004 answer replayed for 0.70001.
        let msgs = serde_json::json!([{"role": "user", "content": "hi"}]);
        assert_ne!(
            compute_simple_cache_key("m", Some(0.70001), &msgs),
            compute_simple_cache_key("m", Some(0.70004), &msgs),
            "distinct temperatures must not share a legacy key"
        );
        assert_ne!(
            compute_cache_key("m", None, Some(0.90001), None, &msgs),
            compute_cache_key("m", None, Some(0.90004), None, &msgs),
            "distinct top_p values must not share a legacy key"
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
}
