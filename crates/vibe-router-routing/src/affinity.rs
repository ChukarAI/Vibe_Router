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
use std::sync::atomic::{AtomicU64, Ordering};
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
/// * `Hit` — a prior pin existed, already stood at the
///   front of its capability tier (or served after a wait),
///   and served.
/// * `Promoted` — a prior pin was moved to the front of its
///   capability tier and served.
/// * `Failed` — a prior pin was contacted and failed this
///   request (wave 37 audit: this used to report hit/
///   promoted, inflating the warm-cache success rate). The
///   pin is overwritten by whoever served, if anyone; the
///   served-model header says who that was.
/// * `Miss` — no usable prior pin (none recorded, expired, or
///   the pinned model is no longer in the chain).
/// * `Blocked` — a prior pin exists in the chain but could
///   not be honoured this request: cooling down / rate
///   limited, removed by the daily-budget gate, or demoted
///   behind capable candidates by the capability filter. The
///   pin is kept, not overwritten, so the session returns to
///   it once it can serve again.
/// * `Spilled` — a prefix-derived pin was deliberately
///   demoted one position behind an eligible neighbour
///   because the pinned model was herding (many unrelated
///   sessions share one stable prefix, hence one pin), and
///   that neighbour served. The original pin is kept and
///   refreshed, exactly like a blocked pin: spill is load
///   relief, not a re-pin. Explicit session/cache-key pins
///   never spill — that identity is the client's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityOutcome {
    Hit,
    Promoted,
    Failed,
    Miss,
    Blocked,
    Spilled,
}

impl AffinityOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Promoted => "promoted",
            Self::Failed => "failed",
            Self::Miss => "miss",
            Self::Blocked => "blocked",
            Self::Spilled => "spilled",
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
    pub failed: u64,
    pub misses: u64,
    pub blocked: u64,
    pub spilled: u64,
    /// Pins written (first record or overwrite/refresh).
    pub records: u64,
    /// Entries dropped for capacity (LRU) or expiry.
    pub evictions: u64,
}

/// A pin's total age cap, as a multiple of the TTL: pinned
/// serves and blocked outcomes refresh `expires_at` only up
/// to `created_at + AFFINITY_MAX_AGE_TTLS * ttl`, so a
/// session cannot stay pinned to one member forever without
/// a re-probe (the first request after the cap routes
/// unpromoted and re-pins whoever serves).
pub const AFFINITY_MAX_AGE_TTLS: u32 = 4;

struct Entry {
    model: String,
    /// First record of this pin (reset when the pinned model
    /// changes or an expired entry is overwritten): the
    /// anchor for the total-age cap.
    created_at: Instant,
    /// Last record/refresh of this pin: the anchor a TTL
    /// shrink re-clamps from (`refreshed_at + ttl`, wave 39
    /// audit M2), so a pin refreshed just before the shrink
    /// keeps at most one new TTL from that refresh.
    refreshed_at: Instant,
    expires_at: Instant,
    /// LRU sequence of the last lookup/record touching this
    /// entry; the `order` index is keyed by it.
    seq: u64,
    /// Per-pin spill ticket counter: only requests that meet
    /// every spill condition draw a ticket, and only ticket
    /// `0 mod 4` spills, bounding spill to one request in
    /// four per pin however hard the herd presses. Atomic
    /// so the draw is a single fetch-add with no ordering
    /// assumptions beyond the store lock that guards the
    /// entry's existence. Reset when the pinned model
    /// changes (a new pin is a new herd).
    spill_counter: AtomicU64,
}

/// `now + ttl`, bounded by the total-age cap
/// `created_at + AFFINITY_MAX_AGE_TTLS * ttl`. Overflow on
/// either side falls back to the uncapped expiry (config
/// bounds ttl to a day, so this is only for direct callers).
fn capped_expiry(created_at: Instant, ttl: Duration, now: Instant) -> Instant {
    let uncapped = now.checked_add(ttl).unwrap_or(now);
    match ttl
        .checked_mul(AFFINITY_MAX_AGE_TTLS)
        .and_then(|age| created_at.checked_add(age))
    {
        Some(cap) => uncapped.min(cap),
        None => uncapped,
    }
}

/// Entries one prune pass may reap (wave 83 batch B):
/// pruning at capacity used to scan the whole map under
/// the mutex (65536 entries) on every record that found
/// the store full. With the expiry index a pass examines
/// only the earliest-expiring entries, and this bound
/// caps even that; capacity eviction still reaps expired
/// entries before live LRU victims (see
/// `Inner::evict_to_capacity`), so the bound never trades
/// a live pin for an expired one.
const PRUNE_BOUND: usize = 64;

struct Inner {
    map: HashMap<[u8; 16], Entry>,
    /// `(seq, key)` in ascending last-touch order: the first
    /// element is the eviction victim. Kept in lockstep with
    /// `map` so eviction and resize are O(log n) per entry
    /// instead of a scan at capacity 65536.
    order: BTreeMap<(u64, [u8; 16]), ()>,
    /// `(expires_at, key)` in ascending expiry order, kept
    /// in lockstep with `map` (wave 83 batch B): expired
    /// entries reap from the front in O(log n) each instead
    /// of a full-map scan under the mutex at capacity.
    expiry: BTreeMap<(Instant, [u8; 16]), ()>,
    capacity: usize,
    /// The TTL from the latest reload (`set_ttl`), if any:
    /// records/refreshes clamp to it, so an in-flight request
    /// still carrying a pre-shrink policy TTL cannot
    /// re-extend a pin past the shrunk TTL (wave 39 audit
    /// M2). `None` until the first reload — until then every
    /// caller carries the built policy's TTL.
    ttl: Option<Duration>,
    next_seq: u64,
    hits: u64,
    promoted: u64,
    failed: u64,
    misses: u64,
    blocked: u64,
    spilled: u64,
    records: u64,
    evictions: u64,
}

impl Inner {
    /// The TTL a record/refresh actually applies: the
    /// caller's, clamped to the latest reload's TTL when one
    /// is known (see `Inner::ttl`).
    fn effective_ttl(&self, ttl: Duration) -> Duration {
        self.ttl.map_or(ttl, |cap| ttl.min(cap))
    }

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
        self.expiry.remove(&(entry.expires_at, *key));
        Some(entry)
    }

    /// Move one entry's expiry, keeping the expiry index
    /// in lockstep. No-op for an absent key.
    fn set_expiry(&mut self, key: [u8; 16], expires_at: Instant) {
        if let Some(entry) = self.map.get_mut(&key) {
            self.expiry.remove(&(entry.expires_at, key));
            entry.expires_at = expires_at;
            self.expiry.insert((expires_at, key), ());
        }
    }

    /// Drop expired entries, counting them as evictions,
    /// examining only the earliest-expiring entries from
    /// the expiry index and reaping at most
    /// [`PRUNE_BOUND`] per pass (wave 83 batch B: bounded,
    /// amortized work under the mutex — each entry is
    /// examined as the earliest at most once before it is
    /// reaped or refreshed past the front). Returns the
    /// number of index entries examined, the bounded-work
    /// proof tests assert on. Called when capacity
    /// pressure makes reaping pay for itself (a full
    /// store, a shrink), never per lookup.
    fn prune_expired(&mut self, now: Instant) -> usize {
        let mut examined = 0;
        while examined < PRUNE_BOUND {
            let Some((&(expires_at, key), _)) = self.expiry.iter().next() else {
                break;
            };
            examined += 1;
            if expires_at > now {
                break;
            }
            if self.remove(&key).is_some() {
                self.evictions = self.evictions.saturating_add(1);
            } else {
                break;
            }
        }
        examined
    }

    /// Evict entries until the store fits `capacity`:
    /// expired entries first (earliest expiry, from the
    /// index), then least-recently-touched live entries.
    /// Each eviction is O(log n); a record at capacity
    /// evicts at most one.
    fn evict_to_capacity(&mut self, now: Instant) {
        while self.map.len() > self.capacity {
            let expired_key = self
                .expiry
                .iter()
                .next()
                .and_then(|(&(expires_at, key), _)| (expires_at <= now).then_some(key));
            let key = match expired_key {
                Some(key) => key,
                None => match self.order.iter().next() {
                    Some((&(_, key), _)) => key,
                    None => break,
                },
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
                expiry: BTreeMap::new(),
                // Config validation bounds this to
                // 16..=65536; clamp anyway so no caller can
                // build a store that evicts every pin on
                // insert.
                capacity: capacity.max(1),
                ttl: None,
                next_seq: 0,
                hits: 0,
                promoted: 0,
                failed: 0,
                misses: 0,
                blocked: 0,
                spilled: 0,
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
    /// runs from the last record/refresh, bounded by the
    /// total-age cap, so no outcome keeps a pin alive
    /// forever without a re-probe.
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
    /// any prior pin. Re-recording the same live pin (the
    /// pinned member served again) refreshes the TTL only up
    /// to the total-age cap ([`AFFINITY_MAX_AGE_TTLS`]×ttl
    /// from `created_at`); a different model, or overwriting
    /// an expired entry, starts a fresh pin age. At capacity,
    /// expired entries are reaped first, then the
    /// least-recently-touched live entry is evicted.
    pub fn record(&self, key: [u8; 16], model: &str, ttl: Duration, now: Instant) {
        let mut inner = self.lock();
        let ttl = inner.effective_ttl(ttl);
        inner.records = inner.records.saturating_add(1);
        if inner.map.contains_key(&key) {
            let expires_at = {
                let entry = inner.map.get_mut(&key).expect("checked present");
                let expires_at = if entry.model == model && entry.expires_at > now {
                    capped_expiry(entry.created_at, ttl, now)
                } else {
                    entry.model = model.to_string();
                    entry.created_at = now;
                    entry.spill_counter.store(0, Ordering::Relaxed);
                    now.checked_add(ttl).unwrap_or(now)
                };
                entry.refreshed_at = now;
                expires_at
            };
            inner.set_expiry(key, expires_at);
            inner.touch(key);
            return;
        }
        if inner.map.len() >= inner.capacity {
            inner.prune_expired(now);
        }
        let expires_at = now.checked_add(ttl).unwrap_or(now);
        inner.map.insert(
            key,
            Entry {
                model: model.to_string(),
                created_at: now,
                refreshed_at: now,
                expires_at,
                seq: 0,
                spill_counter: AtomicU64::new(0),
            },
        );
        inner.expiry.insert((expires_at, key), ());
        inner.touch(key);
        inner.evict_to_capacity(now);
    }

    /// Refresh a merely-blocked pin's TTL (the pin could not
    /// be honoured this request — cooling down,
    /// budget-skipped, capability-demoted — and is kept, not
    /// overwritten): expiry extends to `now + ttl`, still
    /// bounded by the total-age cap, so a long-blocked pin
    /// survives its block but not forever. A missing or
    /// already-expired entry is left alone (reaped on
    /// lookup); the model never changes here.
    pub fn refresh_blocked(&self, key: &[u8; 16], ttl: Duration, now: Instant) {
        let mut inner = self.lock();
        let ttl = inner.effective_ttl(ttl);
        let expires_at = match inner.map.get_mut(key) {
            Some(entry) if entry.expires_at > now => {
                entry.refreshed_at = now;
                Some(capped_expiry(entry.created_at, ttl, now))
            }
            _ => None,
        };
        if let Some(expires_at) = expires_at {
            inner.set_expiry(*key, expires_at);
            inner.touch(*key);
        }
    }

    /// Draw the next spill ticket for the pin at `key`:
    /// `Some(n)` with `n` counting up from 0 per pin, or
    /// `None` when no live pin exists (nothing to spill
    /// from). The driver draws only when every spill
    /// condition already holds and spills only on
    /// `n % 4 == 0`, so at most one request in four per pin
    /// is diverted and the sequence is deterministic for a
    /// given pin. Drawing does not refresh the TTL or the
    /// LRU position — the lookup that found the pin already
    /// touched it, and a spilled serve refreshes the pin
    /// through the blocked-refresh path.
    pub fn next_spill_ticket(&self, key: &[u8; 16], now: Instant) -> Option<u64> {
        let inner = self.lock();
        let entry = inner.map.get(key)?;
        if entry.expires_at <= now {
            return None;
        }
        Some(entry.spill_counter.fetch_add(1, Ordering::Relaxed))
    }

    /// Resize live (config reload): shrinking evicts
    /// least-recently-touched entries down to the new
    /// capacity (expired first); growing only raises the cap.
    pub fn set_capacity(&self, capacity: usize, now: Instant) {
        let mut inner = self.lock();
        inner.capacity = capacity.max(1);
        if inner.map.len() > inner.capacity {
            inner.prune_expired(now);
            inner.evict_to_capacity(now);
        }
    }

    /// Apply a reloaded TTL to live pins (config reload,
    /// wave 39 audit M2): every entry's expiry re-clamps to
    /// `min(expires_at, created_at + AFFINITY_MAX_AGE_TTLS*ttl,
    /// refreshed_at + ttl)`. A shrink therefore takes effect
    /// on pins recorded under the old TTL — they keep at most
    /// one new TTL from their last refresh and never outlive
    /// the new age cap — instead of keeping the old expiry
    /// until a refresh under the new TTL jumped it into the
    /// past. A grow (or an unchanged TTL) is a no-op for live
    /// pins: the clamp only ever moves expiry earlier, and a
    /// pin recorded under the same TTL already satisfies it.
    /// The TTL is also remembered, so records/refreshes from
    /// in-flight pre-reload requests clamp to it. Entries the
    /// clamp expires are reaped here, counted as evictions.
    pub fn set_ttl(&self, ttl: Duration, now: Instant) {
        let mut inner = self.lock();
        inner.ttl = Some(ttl);
        for entry in inner.map.values_mut() {
            let mut expiry = entry.expires_at;
            if let Some(cap) = ttl
                .checked_mul(AFFINITY_MAX_AGE_TTLS)
                .and_then(|age| entry.created_at.checked_add(age))
            {
                expiry = expiry.min(cap);
            }
            if let Some(cap) = entry.refreshed_at.checked_add(ttl) {
                expiry = expiry.min(cap);
            }
            entry.expires_at = expiry;
        }
        // Rebuild the expiry index under the clamped
        // expiries (reload path; the request path never
        // pays this).
        inner.expiry = inner
            .map
            .iter()
            .map(|(key, entry)| ((entry.expires_at, *key), ()))
            .collect();
        inner.prune_expired(now);
    }

    /// Book one request's final affinity outcome into the
    /// aggregate counters.
    pub fn note_outcome(&self, outcome: AffinityOutcome) {
        let mut inner = self.lock();
        let counter = match outcome {
            AffinityOutcome::Hit => &mut inner.hits,
            AffinityOutcome::Promoted => &mut inner.promoted,
            AffinityOutcome::Failed => &mut inner.failed,
            AffinityOutcome::Miss => &mut inner.misses,
            AffinityOutcome::Blocked => &mut inner.blocked,
            AffinityOutcome::Spilled => &mut inner.spilled,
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
            failed: inner.failed,
            misses: inner.misses,
            blocked: inner.blocked,
            spilled: inner.spilled,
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
    fn pin_total_age_capped_at_four_ttls() {
        // Pinned serves refresh the TTL, but never past
        // created_at + 4*ttl: the session must re-probe.
        let store = AffinityStore::new(4);
        let ttl = Duration::from_secs(60);
        let now = Instant::now();
        store.record(key(1), "a/x", ttl, now);
        // Pinned serves keep refreshing within each TTL
        // window; the last refresh would expire at 290s
        // uncapped, the cap holds it at 240s (4 TTLs).
        for at in [50, 100, 150, 200, 230] {
            store.record(key(1), "a/x", ttl, now + Duration::from_secs(at));
        }
        assert_eq!(
            store
                .lookup(&key(1), now + Duration::from_secs(239))
                .as_deref(),
            Some("a/x")
        );
        assert_eq!(
            store.lookup(&key(1), now + Duration::from_secs(240)),
            None,
            "age cap reached: pin expires despite the refresh"
        );
        // Re-recording after expiry starts a fresh age.
        let reprobe = now + Duration::from_secs(240);
        store.record(key(1), "a/x", ttl, reprobe);
        assert_eq!(
            store
                .lookup(&key(1), reprobe + Duration::from_secs(59))
                .as_deref(),
            Some("a/x")
        );
        // A model change resets the age too.
        let changed = reprobe + Duration::from_secs(30);
        store.record(key(1), "b/y", ttl, changed);
        for at in [50, 100, 150, 200, 230] {
            store.record(key(1), "b/y", ttl, changed + Duration::from_secs(at));
        }
        assert_eq!(
            store
                .lookup(&key(1), changed + Duration::from_secs(239))
                .as_deref(),
            Some("b/y"),
            "cap anchors at the model change, not the first pin"
        );
    }

    #[test]
    fn blocked_refresh_extends_ttl_up_to_age_cap() {
        let store = AffinityStore::new(4);
        let ttl = Duration::from_secs(60);
        let now = Instant::now();
        store.record(key(1), "a/x", ttl, now);
        // Blocked at 50s: TTL extends to 110s, model kept.
        store.refresh_blocked(&key(1), ttl, now + Duration::from_secs(50));
        assert_eq!(
            store
                .lookup(&key(1), now + Duration::from_secs(109))
                .as_deref(),
            Some("a/x")
        );
        // Repeated blocked refreshes (each while live) still
        // stop at 4*ttl.
        store.refresh_blocked(&key(1), ttl, now + Duration::from_secs(100));
        store.refresh_blocked(&key(1), ttl, now + Duration::from_secs(150));
        store.refresh_blocked(&key(1), ttl, now + Duration::from_secs(200));
        assert_eq!(
            store
                .lookup(&key(1), now + Duration::from_secs(239))
                .as_deref(),
            Some("a/x")
        );
        assert_eq!(store.lookup(&key(1), now + Duration::from_secs(240)), None);
        // Refresh never resurrects an expired or absent pin.
        store.refresh_blocked(&key(1), ttl, now + Duration::from_secs(300));
        assert_eq!(store.lookup(&key(1), now + Duration::from_secs(300)), None);
        store.refresh_blocked(&key(9), ttl, now);
        assert_eq!(store.lookup(&key(9), now), None);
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
    fn ttl_shrink_reclamps_live_pins() {
        // Wave 39 audit M2: a reload shrinking
        // `strategy.affinity.ttl_seconds` did not apply to
        // live pins — they kept the old expiry, and the first
        // refresh under the new TTL then jumped expiry into
        // the past (age cap anchored at `created_at`),
        // killing the pin instantly. `set_ttl` re-clamps
        // every live pin to
        // `min(expires_at, created_at + 4*ttl, refreshed_at + ttl)`.
        let store = AffinityStore::new(4);
        let now = Instant::now();
        store.record(key(1), "a/x", Duration::from_secs(86_400), now);
        store.set_ttl(Duration::from_secs(60), now);
        assert_eq!(
            store
                .lookup(&key(1), now + Duration::from_secs(59))
                .as_deref(),
            Some("a/x")
        );
        assert_eq!(
            store.lookup(&key(1), now + Duration::from_secs(61)),
            None,
            "shrunk TTL applies to the live pin"
        );

        // Growing the TTL never extends a live pin.
        let store = AffinityStore::new(4);
        store.record(key(1), "a/x", Duration::from_secs(60), now);
        store.set_ttl(Duration::from_secs(86_400), now);
        assert_eq!(store.lookup(&key(1), now + Duration::from_secs(61)), None);

        // A pin already older than the new age cap
        // (4 * 60s) dies at the shrink, however recently it
        // refreshed under the old TTL: the re-probe is
        // overdue under the new policy, and it dies at
        // reload — consistently — not on its next refresh.
        let store = AffinityStore::new(4);
        store.record(key(1), "a/x", Duration::from_secs(86_400), now);
        let later = now + Duration::from_secs(3600);
        store.record(key(1), "a/x", Duration::from_secs(86_400), later);
        store.set_ttl(Duration::from_secs(60), later);
        assert_eq!(store.lookup(&key(1), later), None);
    }

    #[test]
    fn refresh_after_ttl_shrink_never_lands_in_the_past() {
        // The other half of wave 39 audit M2: after a shrink,
        // a blocked refresh (or pinned re-record) extends
        // from `now` under the new TTL, bounded by the age
        // cap — never to an expiry already past. An in-flight
        // request still carrying the old policy's TTL cannot
        // re-extend past the shrunk TTL either.
        let store = AffinityStore::new(4);
        let now = Instant::now();
        store.record(key(1), "a/x", Duration::from_secs(86_400), now);
        store.set_ttl(Duration::from_secs(60), now);
        // Blocked refresh at +30s under the new TTL: expiry
        // moves to +90s, in the future.
        store.refresh_blocked(
            &key(1),
            Duration::from_secs(60),
            now + Duration::from_secs(30),
        );
        assert_eq!(
            store
                .lookup(&key(1), now + Duration::from_secs(89))
                .as_deref(),
            Some("a/x"),
            "refresh after shrink keeps the pin live"
        );
        // Pinned re-record at +80s carrying the OLD ttl
        // (in-flight pre-reload request): clamped to the
        // shrunk TTL, expiry +140s — not +80s + a day.
        store.record(
            key(1),
            "a/x",
            Duration::from_secs(86_400),
            now + Duration::from_secs(80),
        );
        assert_eq!(
            store
                .lookup(&key(1), now + Duration::from_secs(139))
                .as_deref(),
            Some("a/x")
        );
        assert_eq!(
            store.lookup(&key(1), now + Duration::from_secs(141)),
            None,
            "old-TTL record cannot re-extend past the shrink"
        );
    }

    fn key32(n: u32) -> [u8; 16] {
        let mut key = [0u8; 16];
        key[..4].copy_from_slice(&n.to_be_bytes());
        key
    }

    #[test]
    fn prune_is_bounded_and_expired_reap_before_live_lru() {
        // Wave 83 batch B: prune at capacity scanned the
        // whole map under the mutex. The expiry index +
        // bound cap one pass's examined entries, and
        // capacity eviction still reaps expired entries
        // before live LRU victims past that bound.
        let now = Instant::now();
        let store = AffinityStore::new(20_000);
        for n in 0..10_000u32 {
            store.record(key32(n), "a/x", Duration::from_secs(60), now);
        }
        let later = now + Duration::from_secs(61);
        let examined = store.lock().prune_expired(later);
        assert!(
            examined <= PRUNE_BOUND,
            "one prune pass examined {examined} of 10000 expired entries"
        );
        assert_eq!(store.counters().entries, 10_000 - PRUNE_BOUND);

        // Shrink far past the prune bound: every eviction
        // takes an expired entry, never the live LRU pin.
        let store = AffinityStore::new(200);
        store.record(key(1), "live/x", Duration::from_secs(600), now);
        for n in 0..199u32 {
            store.record(key32(n + 10), "a/x", Duration::from_secs(60), now);
        }
        // Live pin is the least-recently touched.
        store.set_capacity(50, later);
        assert_eq!(store.counters().entries, 50);
        assert_eq!(
            store.lookup(&key(1), later).as_deref(),
            Some("live/x"),
            "expired entries reaped before the live LRU pin"
        );

        // A refresh moves the expiry index entry: the pin
        // is not reaped at its original expiry.
        let store = AffinityStore::new(4);
        store.record(key(1), "a/x", Duration::from_secs(60), now);
        store.record(key(2), "b/y", Duration::from_secs(600), now);
        store.refresh_blocked(&key(1), Duration::from_secs(600), now);
        let examined = store.lock().prune_expired(now + Duration::from_secs(61));
        assert_eq!(examined, 1, "only the earliest (live) expiry examined");
        assert_eq!(store.counters().entries, 2, "refreshed pin not reaped");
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
        store.note_outcome(AffinityOutcome::Failed);
        let counters = store.counters();
        assert_eq!(
            (
                counters.hits,
                counters.promoted,
                counters.misses,
                counters.blocked,
                counters.failed
            ),
            (1, 1, 1, 1, 1)
        );
        let debug = format!("{store:?}");
        assert!(!debug.contains("secret-model"), "{debug}");
        assert!(!debug.contains("070707"), "{debug}");
    }
    #[test]
    fn spill_tickets_are_per_pin_bounded_and_reset_on_repin() {
        let store = AffinityStore::new(4);
        let now = Instant::now();
        // No pin: no ticket.
        assert_eq!(store.next_spill_ticket(&key(1), now), None);
        store.record(key(1), "a/x", Duration::from_secs(600), now);
        store.record(key(2), "a/x", Duration::from_secs(600), now);
        // Tickets count up per pin, independently: the
        // driver spills only on 0 mod 4 (one in four).
        let tickets: Vec<u64> = (0..8)
            .map(|_| store.next_spill_ticket(&key(1), now).unwrap())
            .collect();
        assert_eq!(tickets, vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(store.next_spill_ticket(&key(2), now), Some(0));
        // A same-model refresh keeps the sequence (same herd).
        store.record(key(1), "a/x", Duration::from_secs(600), now);
        assert_eq!(store.next_spill_ticket(&key(1), now), Some(8));
        // A model change is a new pin: sequence restarts.
        store.record(key(1), "b/y", Duration::from_secs(600), now);
        assert_eq!(store.next_spill_ticket(&key(1), now), Some(0));
        // An expired pin draws nothing.
        let later = now + Duration::from_secs(601);
        assert_eq!(store.next_spill_ticket(&key(1), later), None);
        // Spilled outcomes count like the others.
        store.note_outcome(AffinityOutcome::Spilled);
        assert_eq!(store.counters().spilled, 1);
        assert_eq!(AffinityOutcome::Spilled.as_str(), "spilled");
    }
}
