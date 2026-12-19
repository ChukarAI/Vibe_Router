//! Cache-aware session affinity: remember which concrete
//! `provider/model` last served a session so the next request
//! of that session can be promoted back to it, keeping the
//! provider-side prompt/KV cache warm instead of paying a cold
//! prefill on whichever member chain order or latency ordering
//! would have picked.
//!
//! Privacy shape: the store is keyed by a 16-byte truncated
//! SHA-256 the server derives from the session identity (see
//! `vibe-router-cache`'s fingerprint); the session id, prompt
//! text, and full hash never reach this crate, are never
//! stored, and are never logged. Entries hold only the served
//! model id and an expiry. There is deliberately no entry
//! listing — aggregate counters only.
//!
//! In-memory only: a restart forgets every pin (the provider
//! caches are cold by then anyway), and a config reload keeps
//! the store (it is a fact about recent traffic, like health),
//! resizing its capacity live.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How the session identity was derived, as a stable code for
/// the route explanation. The identity value itself is never
/// recorded anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinitySource {
    /// The client's `x-vibe-session` header.
    SessionHeader,
    /// The body's `prompt_cache_key`.
    PromptCacheKey,
    /// A fingerprint of the stable prompt prefix (leading
    /// system/developer text + tools + first user message).
    Prefix,
}

impl AffinitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionHeader => "session_header",
            Self::PromptCacheKey => "prompt_cache_key",
            Self::Prefix => "prefix",
        }
    }

    /// Parse the source code carried in the internal
    /// `_vibe_affinity` transport marker.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "session_header" => Some(Self::SessionHeader),
            "prompt_cache_key" => Some(Self::PromptCacheKey),
            "prefix" => Some(Self::Prefix),
            _ => None,
        }
    }
}

/// What affinity did on one request, as a stable code for the
/// response header and the route explanation.
///
/// * `Hit` — a prior pin existed and already stood at the
///   front of its capability tier (or served after a wait).
/// * `Promoted` — a prior pin was moved to the front of its
///   capability tier. The pinned candidate may still have
///   failed on contact; the served-model header says who
///   actually served.
/// * `Miss` — no usable prior pin (none recorded, expired, or
///   the pinned model is no longer in the chain).
/// * `Blocked` — a prior pin exists in the chain but could
///   not be honoured this request: cooling down / rate
///   limited, removed by the daily-budget gate, or demoted
///   behind capable candidates by the capability filter. The
///   pin is kept, not overwritten, so the session returns to
///   it once it can serve again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityOutcome {
    Hit,
    Promoted,
    Miss,
    Blocked,
}

impl AffinityOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Promoted => "promoted",
            Self::Miss => "miss",
            Self::Blocked => "blocked",
        }
    }
}

/// The affinity section of a route explanation: codes and a
/// count only — never the session identity or its hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AffinityExplanation {
    pub outcome: AffinityOutcome,
    pub source: AffinitySource,
    /// Position the pinned candidate stood at before promotion
    /// (in the post-budget, post-latency-ordering candidate
    /// list); `None` when nothing moved.
    pub promoted_from_index: Option<usize>,
}

/// Aggregate affinity counters since process start. Counts
/// only — no per-entry or per-session breakdown exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AffinityCounters {
    /// Live entries right now (expired entries are reaped on
    /// lookup/record, so this can briefly include an entry
    /// whose TTL lapsed since the last touch).
    pub entries: usize,
    /// Configured capacity (`strategy.affinity.max_entries`).
    pub capacity: usize,
    pub hits: u64,
    pub promoted: u64,
    pub misses: u64,
    pub blocked: u64,
    /// Pins written (first record or overwrite/refresh).
    pub records: u64,
    /// Entries dropped for capacity (LRU) or expiry.
    pub evictions: u64,
}

struct Entry {
    model: String,
    expires_at: Instant,
    /// LRU sequence of the last lookup/record touching this
    /// entry; the `order` index is keyed by it.
    seq: u64,
}

struct Inner {
    map: HashMap<[u8; 16], Entry>,
    /// `(seq, key)` in ascending last-touch order: the first
    /// element is the eviction victim. Kept in lockstep with
    /// `map` so eviction and resize are O(log n) per entry
    /// instead of a scan at capacity 65536.
    order: BTreeMap<(u64, [u8; 16]), ()>,
    capacity: usize,
    next_seq: u64,
    hits: u64,
    promoted: u64,
    misses: u64,
    blocked: u64,
    records: u64,
    evictions: u64,
}

impl Inner {
    fn touch(&mut self, key: [u8; 16]) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if let Some(entry) = self.map.get_mut(&key) {
            self.order.remove(&(entry.seq, key));
            entry.seq = seq;
        }
        self.order.insert((seq, key), ());
        seq
    }

    fn remove(&mut self, key: &[u8; 16]) -> Option<Entry> {
        let entry = self.map.remove(key)?;
        self.order.remove(&(entry.seq, *key));
        Some(entry)
    }

    /// Drop expired entries, counting them as evictions.
    /// Called when capacity pressure makes the scan pay for
    /// itself (a full store, a shrink), never per lookup.
    fn prune_expired(&mut self, now: Instant) {
        let expired: Vec<[u8; 16]> = self
            .map
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            if self.remove(&key).is_some() {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    /// Evict least-recently-touched entries until the store
    /// fits `capacity`.
    fn evict_to_capacity(&mut self) {
        while self.map.len() > self.capacity {
            let Some((&(_, key), _)) = self.order.iter().next() else {
                break;
            };
            if self.remove(&key).is_some() {
                self.evictions = self.evictions.saturating_add(1);
            } else {
                // Index/map divergence cannot happen (every
                // mutation maintains both); break rather than
                // spin if it ever did.
                break;
            }
        }
    }
}

/// The session-affinity store: one pin per session key,
/// TTL-bound and capacity-bound with LRU eviction. Shared
/// across router generations (`Arc` in the server state) so a
/// config reload does not cold-start every session.
pub struct AffinityStore {
    inner: Mutex<Inner>,
}

impl AffinityStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                order: BTreeMap::new(),
                // Config validation bounds this to
                // 16..=65536; clamp anyway so no caller can
                // build a store that evicts every pin on
                // insert.
                capacity: capacity.max(1),
                next_seq: 0,
                hits: 0,
                promoted: 0,
                misses: 0,
                blocked: 0,
                records: 0,
                evictions: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock must not poison every
        // later request: the map is plain data with no
        // invariant a panic could leave half-applied beyond a
        // lost touch, so recover the guard.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The pinned model for `key`, if a live entry exists.
    /// An expired entry is reaped and reads as absent. A hit
    /// refreshes the LRU position but not the TTL — the TTL
    /// runs from the last record (the last time the pin
    /// actually served or was written), so a session that
    /// keeps failing over to a blocked pin does not keep it
    /// alive forever.
    pub fn lookup(&self, key: &[u8; 16], now: Instant) -> Option<String> {
        let mut inner = self.lock();
        let entry = inner.map.get(key)?;
        if entry.expires_at <= now {
            inner.remove(key);
            inner.evictions = inner.evictions.saturating_add(1);
            return None;
        }
        let model = entry.model.clone();
        inner.touch(*key);
        Some(model)
    }

    /// Pin `key` to `model` for `ttl` from `now`, overwriting
    /// any prior pin. At capacity, expired entries are reaped
    /// first, then the least-recently-touched live entry is
    /// evicted.
    pub fn record(&self, key: [u8; 16], model: &str, ttl: Duration, now: Instant) {
        let mut inner = self.lock();
        inner.records = inner.records.saturating_add(1);
        let expires_at = now.checked_add(ttl).unwrap_or(now);
        if let Some(entry) = inner.map.get_mut(&key) {
            entry.model = model.to_string();
            entry.expires_at = expires_at;
            inner.touch(key);
            return;
        }
        if inner.map.len() >= inner.capacity {
            inner.prune_expired(now);
        }
        inner.map.insert(
            key,
            Entry {
                model: model.to_string(),
                expires_at,
                seq: 0,
            },
        );
        inner.touch(key);
        inner.evict_to_capacity();
    }

    /// Resize live (config reload): shrinking evicts
    /// least-recently-touched entries down to the new
    /// capacity (expired first); growing only raises the cap.
    pub fn set_capacity(&self, capacity: usize, now: Instant) {
        let mut inner = self.lock();
        inner.capacity = capacity.max(1);
        if inner.map.len() > inner.capacity {
            inner.prune_expired(now);
            inner.evict_to_capacity();
        }
    }

    /// Book one request's final affinity outcome into the
    /// aggregate counters.
    pub fn note_outcome(&self, outcome: AffinityOutcome) {
        let mut inner = self.lock();
        let counter = match outcome {
            AffinityOutcome::Hit => &mut inner.hits,
            AffinityOutcome::Promoted => &mut inner.promoted,
            AffinityOutcome::Miss => &mut inner.misses,
            AffinityOutcome::Blocked => &mut inner.blocked,
        };
        *counter = counter.saturating_add(1);
    }

    pub fn counters(&self) -> AffinityCounters {
        let inner = self.lock();
        AffinityCounters {
            entries: inner.map.len(),
            capacity: inner.capacity,
            hits: inner.hits,
            promoted: inner.promoted,
            misses: inner.misses,
            blocked: inner.blocked,
            records: inner.records,
            evictions: inner.evictions,
        }
    }
}

impl std::fmt::Debug for AffinityStore {
    /// Counters only: a derived impl would print every key
    /// and pinned model, and the store's whole privacy shape
    /// is that entries are never listed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let counters = self.counters();
        f.debug_struct("AffinityStore")
            .field("entries", &counters.entries)
            .field("capacity", &counters.capacity)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> [u8; 16] {
        [n; 16]
    }

    #[test]
    fn lookup_record_round_trip_and_overwrite() {
        let store = AffinityStore::new(4);
        let now = Instant::now();
        assert_eq!(store.lookup(&key(1), now), None);
        store.record(key(1), "a/x", Duration::from_secs(600), now);
        assert_eq!(store.lookup(&key(1), now).as_deref(), Some("a/x"));
        store.record(key(1), "b/y", Duration::from_secs(600), now);
        assert_eq!(store.lookup(&key(1), now).as_deref(), Some("b/y"));
        let counters = store.counters();
        assert_eq!(counters.entries, 1);
        assert_eq!(counters.records, 2);
    }

    #[test]
    fn ttl_expiry_reaps_and_reads_absent() {
        let store = AffinityStore::new(4);
        let now = Instant::now();
        store.record(key(1), "a/x", Duration::from_secs(60), now);
        let later = now + Duration::from_secs(59);
        assert_eq!(store.lookup(&key(1), later).as_deref(), Some("a/x"));
        // Lookup does not extend the TTL: at the record-time
        // expiry the pin is gone even though it was just read.
        let expired = now + Duration::from_secs(60);
        assert_eq!(store.lookup(&key(1), expired), None);
        assert_eq!(store.counters().entries, 0);
        assert_eq!(store.counters().evictions, 1);
    }

    #[test]
    fn capacity_evicts_least_recently_touched() {
        let store = AffinityStore::new(2);
        let now = Instant::now();
        store.record(key(1), "a/x", Duration::from_secs(600), now);
        store.record(key(2), "b/y", Duration::from_secs(600), now);
        // Touch key(1) so key(2) is the LRU victim.
        assert!(store.lookup(&key(1), now).is_some());
        store.record(key(3), "c/z", Duration::from_secs(600), now);
        assert_eq!(store.lookup(&key(1), now).as_deref(), Some("a/x"));
        assert_eq!(store.lookup(&key(2), now), None, "LRU entry evicted");
        assert_eq!(store.lookup(&key(3), now).as_deref(), Some("c/z"));
        assert_eq!(store.counters().evictions, 1);
    }

    #[test]
    fn expired_entries_reap_before_live_eviction() {
        let store = AffinityStore::new(2);
        let now = Instant::now();
        store.record(key(1), "a/x", Duration::from_secs(60), now);
        store.record(key(2), "b/y", Duration::from_secs(600), now);
        // key(1) is expired but was touched most recently;
        // capacity pressure must reap it, not the live key(2).
        assert!(store.lookup(&key(1), now).is_some());
        let later = now + Duration::from_secs(61);
        store.record(key(3), "c/z", Duration::from_secs(600), later);
        assert_eq!(store.lookup(&key(2), later).as_deref(), Some("b/y"));
        assert_eq!(store.lookup(&key(3), later).as_deref(), Some("c/z"));
        assert_eq!(store.counters().entries, 2);
    }

    #[test]
    fn set_capacity_shrinks_lru_and_grows() {
        let store = AffinityStore::new(4);
        let now = Instant::now();
        for n in 1..=4 {
            store.record(key(n), "a/x", Duration::from_secs(600), now);
        }
        store.set_capacity(2, now);
        assert_eq!(store.counters().entries, 2);
        assert_eq!(store.counters().capacity, 2);
        assert_eq!(store.lookup(&key(1), now), None);
        assert_eq!(store.lookup(&key(2), now), None);
        assert!(store.lookup(&key(4), now).is_some());
        store.set_capacity(8, now);
        assert_eq!(store.counters().capacity, 8);
        assert_eq!(store.counters().entries, 2, "grow keeps entries");
    }

    #[test]
    fn outcome_counters_and_debug_carry_no_entries() {
        let store = AffinityStore::new(4);
        let now = Instant::now();
        store.record(key(7), "secret-model/x", Duration::from_secs(600), now);
        store.note_outcome(AffinityOutcome::Hit);
        store.note_outcome(AffinityOutcome::Promoted);
        store.note_outcome(AffinityOutcome::Miss);
        store.note_outcome(AffinityOutcome::Blocked);
        let counters = store.counters();
        assert_eq!(
            (
                counters.hits,
                counters.promoted,
                counters.misses,
                counters.blocked
            ),
            (1, 1, 1, 1)
        );
        let debug = format!("{store:?}");
        assert!(!debug.contains("secret-model"), "{debug}");
        assert!(!debug.contains("070707"), "{debug}");
    }
}
