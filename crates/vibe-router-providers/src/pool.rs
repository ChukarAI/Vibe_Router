//! Multi-key pool rotation, health tracking, and 429 auto-cooldown.
//!
//! Supports:
//!   * Round-Robin and Least-Loaded selection strategies.
//!   * Automatic 429 rate limit cooldown per key (default 60s).
//!   * Instant retry with the next available healthy key in the pool.
//!   * Dynamic key addition via API or CLI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use vibe_router_core::{KeySelectionStrategy, SecretRef};

/// Process-wide key-pool readiness generation (wave 94
/// batch B): bumped whenever any pool's cooldown state
/// moves, so a cached assignment payload can tell a
/// whole-pool cooldown started inside its TTL and
/// refuse to serve a stale `ready`. Process-wide, not
/// per-pool: the assignment token needs one cheap
/// counter, and a spurious bump only costs one
/// recompute. (Tests share the process; same trade.)
static KEY_POOL_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Current [`KEY_POOL_GENERATION`].
pub fn key_pool_generation() -> u64 {
    KEY_POOL_GENERATION.load(Ordering::Relaxed)
}

fn bump_key_pool_generation() {
    KEY_POOL_GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// State of an individual API key in the provider pool.
#[derive(Debug, Clone)]
pub struct KeySlot {
    pub secret_ref: SecretRef,
    pub cooldown_until: Option<Instant>,
    /// When `cooldown_until` was recorded, so a success from an
    /// attempt that started before a concurrent 429/auth verdict
    /// cannot clear that newer cooldown (see `mark_success_since`).
    pub cooldown_recorded_at: Option<Instant>,
    /// Proactive pacing window (upstream said `remaining == 0` until a
    /// reset, or a stream died mid-flight). Kept separate from
    /// `cooldown_until` on purpose, mirroring health's observed slot:
    /// `mark_success` clears failure cooldowns, but pacing is
    /// information about the provider's window — a stream that opens
    /// exhausted and then completes successfully must leave the key
    /// paced until the reset, not erase the pacing at completion.
    /// Selection respects the later of the two slots.
    pub pacing_until: Option<Instant>,
    pub in_flight: usize,
    pub total_calls: u64,
    pub total_429s: u64,
    pub weight: u32,
    pub consecutive_429s: u32,
}

impl KeySlot {
    /// The later of the failure-cooldown and pacing slots, if either
    /// is set (expired or not — callers compare against `now`).
    pub fn blocked_until(&self) -> Option<Instant> {
        [self.cooldown_until, self.pacing_until]
            .into_iter()
            .flatten()
            .max()
    }

    /// True while either slot is still in the future.
    pub fn is_blocked(&self, now: Instant) -> bool {
        self.blocked_until().is_some_and(|t| t > now)
    }
}

/// RAII owner of one key's `in_flight` slot, taken at selection time.
///
/// The slot used to be released by hand — and only on the paths the
/// author remembered: a streaming request that failed before the
/// stream opened (429/401, header timeout, connect error) never
/// spawned the pump that owned the release, so `in_flight` inflated
/// forever and LeastLoaded progressively avoided exactly the keys
/// that had failed. Cancellation and panics leaked the same way.
/// Now the guard is the slot: whoever holds it owns the count, and
/// dropping it — early return, cancellation, panic unwind, pump
/// exit — releases exactly once. Ownership moves to the stream pump
/// on a successful stream open, so LeastLoaded still sees live
/// streams.
pub struct InFlightGuard {
    pool: Arc<ProviderKeyPool>,
    idx: usize,
}

impl InFlightGuard {
    pub fn new(pool: Arc<ProviderKeyPool>, idx: usize) -> Self {
        Self { pool, idx }
    }

    pub fn idx(&self) -> usize {
        self.idx
    }

    pub fn pool(&self) -> &Arc<ProviderKeyPool> {
        &self.pool
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.pool.release_in_flight(self.idx);
    }
}

/// Thread-safe manager for a provider's collection of API keys.
#[derive(Debug)]
pub struct ProviderKeyPool {
    slots: Mutex<Vec<KeySlot>>,
    strategy: KeySelectionStrategy,
    rr_counter: AtomicUsize,
    default_cooldown: Duration,
    /// Long cooldown for a key that returned an auth fault (401/403). A dead
    /// key is retired for this long so it is not retried on every request.
    /// Behind a mutex so a config reload that carries this pool over
    /// (unchanged key set) can still apply a changed configured value
    /// to the shared pool in-flight requests are using.
    auth_cooldown: Mutex<Duration>,
}

/// Default auth-fault key cooldown: 30 minutes.
pub const DEFAULT_AUTH_COOLDOWN: Duration = Duration::from_secs(1_800);

/// How long a file-secret resolvability *verdict* may be
/// reused (wave 91 batch B). Readiness/healthy probes run
/// per assignment/dashboard poll and re-read every secret
/// file each time; the verdict (never the value) is cached
/// per path for about a second. Rotation lag, stated
/// plainly: a file created, rotated to an unpresentable
/// value, or deleted flips the readiness verdict at most
/// this long late, plus one background refresh read
/// (wave 93 batch B stale-while-revalidate: an expired
/// verdict answers immediately while a detached thread
/// re-reads, so a slow filesystem never parks the
/// assignment poll that noticed the expiry). The request
/// path is unaffected — it still resolves the fresh
/// value on every attempt (a secret *value* cache is
/// deliberately deferred).
const SECRET_VERDICT_TTL: Duration = Duration::from_secs(1);
/// Bound on cached verdict paths; past it expired entries
/// are pruned, and a still-full cache is cleared rather
/// than growing with operator-authored paths without bound.
const SECRET_VERDICT_CACHE_CAP: usize = 1024;
/// Cap on one claimed verdict refresh (wave 107 batch
/// B): a refresh wedged on a hung filesystem held its
/// per-path claim forever, so the stale verdict (or
/// cold unknown) stood for the process lifetime even
/// after the filesystem healed and the secret rotated
/// or was deleted. Past this cap a later caller
/// re-claims; the abandoned read landing late
/// discards its verdict. Generous beside the 1s TTL
/// and 2s cold wait, so a merely slow filesystem
/// still lands inside its claim.
const SECRET_VERDICT_REFRESH_CAP: Duration = Duration::from_secs(60);
/// Bound on cap-abandoned refresh reads still running
/// per path (wave 107 batch B, mirroring the flight
/// abandoned-pile bounds): at this bound no re-claim
/// starts until an abandoned read actually completes,
/// so a permanently wedged mount leaks at most this
/// many threads per path, never one per cap window.
const MAX_ABANDONED_SECRET_REFRESHES: usize = 2;

/// One path's cached verdicts plus its refresh claim
/// (wave 92 batch B). `verdict` is
/// `(judged_at, auth, header)`; the two judgements differ
/// (a header value may carry inner spaces an auth key
/// may not), so they cache side by side from one read
/// and never answer for each other. `refreshing` is the
/// per-path in-flight claim: exactly one caller re-reads
/// the file at TTL expiry while concurrent callers serve
/// the stale verdict (or wait bounded when none stands)
/// instead of herding onto the same file read. The
/// claim carries an id and its start (wave 107 batch
/// B): past [`SECRET_VERDICT_REFRESH_CAP`] it is
/// reclaimable, and only the current claim's landing
/// may store a verdict or clear the claim.
#[derive(Default)]
struct SecretVerdictEntry {
    verdict: Option<(Instant, bool, bool)>,
    refreshing: Option<(u64, Instant)>,
    /// Cap-abandoned refresh reads still running.
    abandoned: usize,
}

impl SecretVerdictEntry {
    /// A claim still inside its cap, or an expired
    /// claim at the abandoned-pile bound: either way
    /// no new read may start for this path.
    fn claim_blocks(&self, cap: Duration) -> bool {
        match self.refreshing {
            Some((_, started)) => {
                started.elapsed() < cap || self.abandoned >= MAX_ABANDONED_SECRET_REFRESHES
            }
            None => false,
        }
    }
}

struct SecretVerdictCache {
    entries: Mutex<HashMap<String, SecretVerdictEntry>>,
    done: Condvar,
    next_claim: AtomicU64,
}

fn secret_verdict_cache() -> &'static SecretVerdictCache {
    static CACHE: std::sync::OnceLock<SecretVerdictCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| SecretVerdictCache {
        entries: Mutex::new(HashMap::new()),
        done: Condvar::new(),
        next_claim: AtomicU64::new(0),
    })
}

/// How long a caller with no stale verdict waits for the
/// claimer's read before answering unresolvable. The
/// read itself is a bounded regular-file read (FIFO/
/// device refused by the core reader); the bound covers
/// a wedged filesystem, and answering false flips
/// readiness red briefly rather than parking probes.
const SECRET_VERDICT_WAIT: Duration = Duration::from_secs(2);

/// Clears a path's refresh claim if the claimer panics
/// mid-read, waking waiters so one can re-claim instead
/// of the claim wedging the path forever.
struct SecretVerdictClaimGuard {
    path: String,
    claim_id: u64,
    armed: bool,
}

impl Drop for SecretVerdictClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            {
                let mut entries = secret_verdict_cache().entries.lock();
                if let Some(entry) = entries.get_mut(&self.path) {
                    if matches!(entry.refreshing, Some((id, _)) if id == self.claim_id) {
                        entry.refreshing = None;
                    } else {
                        // Cap-abandoned claim dying: count
                        // it down, never clear the
                        // recovery claim beside it.
                        entry.abandoned = entry.abandoned.saturating_sub(1);
                    }
                }
            }
            secret_verdict_cache().done.notify_all();
        }
    }
}

/// Cached file-secret verdict: `header` selects the
/// header-presentability judgement, else the auth-key
/// one. A miss reads the file once, judges both ways,
/// and caches only the two booleans — the value itself
/// is dropped here and never stored or logged.
fn file_secret_resolvable(path: &str, header: bool) -> bool {
    let owned = path.to_string();
    file_secret_resolvable_with(path, header, move || {
        vibe_router_core::read_secret_file(&owned).ok()
    })
}

/// Spawn the claimed refresh on a detached thread (wave
/// 93 batch B): the read is filesystem IO that can park
/// for seconds on a wedged mount, and it used to run
/// inline on whichever tokio worker first noticed the
/// expiry — sequentially per provider in an assignment
/// snapshot scan, so N slow secret files stacked N
/// parks on the request path. The thread judges both
/// ways, stores only the booleans, clears the claim,
/// and wakes cold waiters. A spawn failure runs the
/// read inline rather than dropping the refresh (the
/// pre-wave-93 behaviour, bounded by the reader).
fn spawn_secret_verdict_refresh(
    path: String,
    claim_id: u64,
    read: impl FnOnce() -> Option<String> + Send + 'static,
) {
    let claim_path = path.clone();
    let refresh = move || {
        let mut guard = SecretVerdictClaimGuard {
            path: path.clone(),
            claim_id,
            armed: true,
        };
        let contents = read();
        let auth = contents
            .as_deref()
            .is_some_and(vibe_router_config::presentable_server_key);
        let header_verdict = contents.as_deref().is_some_and(header_presentable);
        {
            let mut entries = secret_verdict_cache().entries.lock();
            let entry = entries.entry(path).or_default();
            if matches!(entry.refreshing, Some((id, _)) if id == claim_id) {
                entry.verdict = Some((Instant::now(), auth, header_verdict));
                entry.refreshing = None;
            } else {
                // Cap-abandoned read landing late: its
                // verdict predates the recovery claim
                // and must not overwrite it.
                entry.abandoned = entry.abandoned.saturating_sub(1);
            }
            drop(entries);
            secret_verdict_cache().done.notify_all();
        }
        guard.armed = false;
    };
    if std::thread::Builder::new()
        .name("secret-verdict-refresh".to_string())
        .spawn(refresh)
        .is_err()
    {
        // No thread available: the claim would wedge the
        // path, so clear it and wake waiters to re-claim
        // (their bounded wait then answers honestly).
        // `refresh` was consumed by the failed spawn, so
        // there is no read left to run inline.
        let mut entries = secret_verdict_cache().entries.lock();
        if let Some(entry) = entries.get_mut(&claim_path) {
            if matches!(entry.refreshing, Some((id, _)) if id == claim_id) {
                entry.refreshing = None;
            }
        }
        drop(entries);
        secret_verdict_cache().done.notify_all();
    }
}

/// [`file_secret_resolvable`] with the read injected, so
/// the herd/stale behaviour is testable without a slow
/// filesystem. `read` runs at most once per TTL window
/// per path, however many callers arrive together, and
/// always on the detached refresh thread — never on a
/// caller's thread (wave 93 batch B):
/// - fresh verdict: answers immediately;
/// - expired verdict: stale-while-revalidate — answers
///   the standing verdict immediately, one caller claims
///   the background refresh, nobody parks;
/// - cold (no verdict ever): one caller claims the
///   background refresh and every caller waits bounded
///   ([`SECRET_VERDICT_WAIT`]) for it, answering
///   unresolvable past the bound while the refresh
///   lands for the next poll.
fn file_secret_resolvable_with(
    path: &str,
    header: bool,
    read: impl FnOnce() -> Option<String> + Send + 'static,
) -> bool {
    file_secret_resolvable_bounded(path, header, SECRET_VERDICT_WAIT, read).unwrap_or(false)
}

/// Non-parking [`file_secret_resolvable_with`] (wave 101
/// batch B): fresh/stale verdicts answer exactly as the
/// bounded form, but a cold verdict claims the background
/// refresh and answers unresolvable immediately instead
/// of condvar-parking the caller for
/// [`SECRET_VERDICT_WAIT`]. The member-cap alternative
/// check and the count_tokens head walk run on tokio
/// workers per request; a cold file-secret tail parked
/// one worker up to 2s per distinct provider, serially,
/// so a herd after a restart (or a runtime provider add)
/// could park every worker on secret files and stall
/// health/assignment behind them. Unknown is not proven
/// servable, so the caller treats the candidate as no
/// proven alternative (primary stays uncapped, count
/// estimates or skips) while the refresh lands for the
/// next request.
fn file_secret_resolvable_nonblocking_with(
    path: &str,
    header: bool,
    read: impl FnOnce() -> Option<String> + Send + 'static,
) -> bool {
    file_secret_resolvable_bounded(path, header, Duration::ZERO, read).unwrap_or(false)
}

/// Known-verdict form of
/// [`file_secret_resolvable_nonblocking`] (wave 103
/// batch B): `None` when the verdict is cold/unknown
/// (refresh claimed, nobody parked), `Some` for a
/// fresh or stale standing verdict. Callers that must
/// not fabricate a verdict from unknown (the pool
/// exhaustion event) judge this; counters that only
/// report proven-healthy keys map `None` to not
/// counted.
fn file_secret_resolvable_known_nonblocking(path: &str, header: bool) -> Option<bool> {
    let owned = path.to_string();
    file_secret_resolvable_bounded(path, header, Duration::ZERO, move || {
        vibe_router_core::read_secret_file(&owned).ok()
    })
}

fn file_secret_resolvable_nonblocking(path: &str, header: bool) -> bool {
    let owned = path.to_string();
    file_secret_resolvable_nonblocking_with(path, header, move || {
        vibe_router_core::read_secret_file(&owned).ok()
    })
}

/// [`file_secret_resolvable_with`] with the cold wait
/// injected, so the bound is testable without waiting
/// out the production bound. `None` = cold verdict
/// unknown at the bound (wave 103 batch B); the bool
/// wrappers answer unresolvable for it, exactly as
/// before.
fn file_secret_resolvable_bounded(
    path: &str,
    header: bool,
    cold_wait: Duration,
    read: impl FnOnce() -> Option<String> + Send + 'static,
) -> Option<bool> {
    file_secret_resolvable_bounded_cap(path, header, cold_wait, SECRET_VERDICT_REFRESH_CAP, read)
}

/// [`file_secret_resolvable_bounded`] with the refresh
/// claim cap injected (wave 107 batch B), so claim
/// expiry/recovery is testable without waiting out
/// the production cap.
fn file_secret_resolvable_bounded_cap(
    path: &str,
    header: bool,
    cold_wait: Duration,
    claim_cap: Duration,
    read: impl FnOnce() -> Option<String> + Send + 'static,
) -> Option<bool> {
    let pick = |auth: bool, header_verdict: bool| {
        if header {
            header_verdict
        } else {
            auth
        }
    };
    let deadline = Instant::now() + cold_wait;
    let mut read = Some(read);
    let mut cache = secret_verdict_cache().entries.lock();
    loop {
        match cache.get(path) {
            Some(entry) => {
                if let Some((at, auth, header_verdict)) = entry.verdict {
                    if at.elapsed() < SECRET_VERDICT_TTL {
                        return Some(pick(auth, header_verdict));
                    }
                    if entry.claim_blocks(claim_cap) {
                        // Stale-while-revalidate: the
                        // background refresh owns the
                        // re-read; answer the standing
                        // verdict now, however old, rather
                        // than parking on the filesystem.
                        return Some(pick(auth, header_verdict));
                    }
                    // Expired, unclaimed (or the standing
                    // claim wedged past its cap, wave 107
                    // batch B): claim the background
                    // refresh and serve stale. An expired
                    // claim counts against the abandoned
                    // pile bound before the new claim
                    // publishes.
                    let claim_id = secret_verdict_cache()
                        .next_claim
                        .fetch_add(1, Ordering::Relaxed);
                    let entry = cache.get_mut(path).expect("entry checked above");
                    if entry.refreshing.is_some() {
                        entry.abandoned += 1;
                    }
                    entry.refreshing = Some((claim_id, Instant::now()));
                    let read = read.take().expect("claimer holds the read");
                    drop(cache);
                    spawn_secret_verdict_refresh(path.to_string(), claim_id, read);
                    return Some(pick(auth, header_verdict));
                }
                if entry.claim_blocks(claim_cap) {
                    // Cold path, refresh reading: wait
                    // bounded for its verdict. An expired
                    // wedged claim below the abandoned
                    // bound falls through to the re-claim
                    // below instead (wave 107 batch B).
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    let _ = secret_verdict_cache().done.wait_for(&mut cache, remaining);
                    continue;
                }
            }
            None => {
                if cache.len() >= SECRET_VERDICT_CACHE_CAP {
                    cache.retain(|_, entry| {
                        entry.refreshing.is_some()
                            || entry.abandoned > 0
                            || entry
                                .verdict
                                .is_some_and(|(at, _, _)| at.elapsed() < SECRET_VERDICT_TTL)
                    });
                    if cache.len() >= SECRET_VERDICT_CACHE_CAP {
                        cache.retain(|_, entry| entry.refreshing.is_some() || entry.abandoned > 0);
                    }
                    if cache.len() >= SECRET_VERDICT_CACHE_CAP {
                        if cold_wait.is_zero() {
                            // Non-parking form (wave 101
                            // batch B): no slot to claim
                            // and no inline read on the
                            // caller's worker; unknown
                            // answers unresolvable.
                            return None;
                        }
                        // Every slot is a live claim:
                        // read uncached rather than grow
                        // past the cap or wait on a path
                        // this caller does not own.
                        drop(cache);
                        let contents = read.take().expect("uncached read")();
                        return Some(pick(
                            contents
                                .as_deref()
                                .is_some_and(vibe_router_config::presentable_server_key),
                            contents.as_deref().is_some_and(header_presentable),
                        ));
                    }
                }
            }
        }
        // Cold claim: background refresh, then this
        // caller waits bounded like every other cold
        // caller (the loop re-checks the verdict). A
        // caller whose own claim already expired past
        // the cap while it waited has no read left to
        // re-claim with: it answers unknown at its
        // bound like any cold waiter, and the next
        // caller re-claims.
        let Some(read) = read.take() else {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let _ = secret_verdict_cache().done.wait_for(&mut cache, remaining);
            continue;
        };
        let claim_id = secret_verdict_cache()
            .next_claim
            .fetch_add(1, Ordering::Relaxed);
        let entry = cache.entry(path.to_string()).or_default();
        if entry.refreshing.is_some() {
            // Re-claiming over a cap-expired wedged
            // claim: count it abandoned first.
            entry.abandoned += 1;
        }
        entry.refreshing = Some((claim_id, Instant::now()));
        drop(cache);
        spawn_secret_verdict_refresh(path.to_string(), claim_id, read);
        cache = secret_verdict_cache().entries.lock();
    }
}

/// Header-presentable: non-empty after trim, visible ASCII
/// plus interior space/tab (a beta-flag pin may carry
/// spaces, unlike an auth key).
fn header_presentable(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b) || b == b'\t')
}

/// Whether a secret reference would resolve right now,
/// mirroring the transport's `resolve_secret` verdict
/// (present and presentable in an auth header — wave 81
/// batch C: a value with an inner space/newline counted
/// healthy while every attempt failed on an invalid
/// header; a secret file readable, non-empty, within the
/// same 64 KiB cap) without returning or logging the
/// value. The shared core reader refuses a FIFO/device
/// before open (wave 80 batch C), so the probe never
/// blocks.
pub(crate) fn secret_resolvable(secret: &SecretRef) -> bool {
    secret_resolvable_impl(secret, false)
}

/// Non-parking [`secret_resolvable`] (wave 101 batch B):
/// a cold file verdict answers unresolvable while its
/// background refresh lands, never condvar-parking a
/// tokio worker. Env/literal verdicts are instant and
/// identical.
pub(crate) fn secret_resolvable_nonblocking(secret: &SecretRef) -> bool {
    secret_resolvable_impl(secret, true)
}

/// Known-verdict non-parking resolvability (wave 103
/// batch B): `None` only for a cold file verdict;
/// env/literal/empty verdicts are instant and known.
pub(crate) fn secret_resolvable_known_nonblocking(secret: &SecretRef) -> Option<bool> {
    match secret {
        SecretRef::File(path) => file_secret_resolvable_known_nonblocking(path, false),
        _ => Some(secret_resolvable_impl(secret, true)),
    }
}

fn secret_resolvable_impl(secret: &SecretRef, nonblocking: bool) -> bool {
    match secret {
        // The safe lookup: an invalid name (`env:A=B` in a
        // stored/code-built pool) is unresolvable, never a
        // `std::env::var` call with a name it rejects
        // (wave 88 batch A).
        SecretRef::Env(name) => vibe_router_core::lookup_env_var(name)
            .is_some_and(|v| vibe_router_config::presentable_server_key(&v)),
        SecretRef::File(path) if nonblocking => file_secret_resolvable_nonblocking(path, false),
        SecretRef::File(path) => file_secret_resolvable(path, false),
        SecretRef::Literal(value) => vibe_router_config::presentable_server_key(value),
        SecretRef::Empty => false,
    }
}

/// The credential value a secret reference resolves to
/// right now, trimmed and presentable, mirroring the
/// transport's `resolve_secret` verdict (wave 99 batch
/// A). Used only to judge resolved-duplicate twins at
/// mark time and in pool identity (wave 101 batch A);
/// the value is compared and dropped, never stored or
/// logged.
pub(crate) fn resolved_secret_value(secret: &SecretRef) -> Option<String> {
    let value = match secret {
        SecretRef::Env(name) => vibe_router_core::lookup_env_var(name)?,
        SecretRef::File(path) => vibe_router_core::read_secret_file(path).ok()?,
        SecretRef::Literal(value) => value.clone(),
        SecretRef::Empty => return None,
    };
    let value = value.trim().to_string();
    vibe_router_config::presentable_server_key(&value).then_some(value)
}

/// Whether two secret references state the same
/// credential (wave 101 batch A): identical references,
/// or references resolving to the same presentable
/// value right now (`env:NAME` beside the literal it
/// holds, a secret file beside its contents). Twin
/// identity compared spellings only, so the same dead
/// key under a second provider id kept a separate pool
/// and health identity. An unresolvable reference
/// states no value and matches only itself.
pub(crate) fn same_credential(a: &SecretRef, b: &SecretRef) -> bool {
    a == b
        || match (resolved_secret_value(a), resolved_secret_value(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
}

/// Whether two static-header values state the same
/// presentation (wave 102 batch A): identical spellings,
/// or spellings resolving to the same sendable header
/// value right now (`env:NAME` beside the literal it
/// holds, a secret file beside its contents). Header
/// identity compared spellings only, so the same
/// credential header under a second provider id held a
/// separate pool and health identity and a retirement
/// recorded through one id was bypassed through the
/// twin — the auth-credential twin wave 101 converged,
/// in header clothing. An unresolvable reference states
/// no value and matches only itself; two literals still
/// compare exactly (a padded literal is a different
/// stated value, as before). The resolved value is
/// compared and dropped, never stored or logged.
pub(crate) fn same_header_value(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    fn resolved(value: &str) -> Option<String> {
        let raw = match vibe_router_core::parse_secret_reference(value) {
            Some(SecretRef::Env(name)) => vibe_router_core::lookup_env_var(&name)?,
            Some(SecretRef::File(path)) => vibe_router_core::read_secret_file(&path).ok()?,
            Some(SecretRef::Literal(value)) => value,
            Some(SecretRef::Empty) => return None,
            // A literal beside a reference compares by
            // the value the transport sends, trimmed
            // like a resolved reference.
            None => value.to_string(),
        };
        let raw = raw.trim().to_string();
        header_presentable(&raw).then_some(raw)
    }
    // Only a reference-involved pair converges by
    // resolved value; literal-vs-literal was decided
    // by the exact check above.
    if vibe_router_core::parse_secret_reference(a).is_none()
        && vibe_router_core::parse_secret_reference(b).is_none()
    {
        return false;
    }
    match (resolved(a), resolved(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Whether a static-header secret reference would resolve
/// to a sendable header value right now (wave 90 batch B):
/// present, non-empty after trim, and header-presentable
/// (visible ASCII plus interior space/tab — a beta-flag
/// pin may carry spaces, unlike an auth key). Mirrors
/// `build_request`'s resolve-then-set-header verdict
/// without returning or logging the value.
pub(crate) fn header_secret_resolvable(secret: &SecretRef) -> bool {
    header_secret_resolvable_impl(secret, false)
}

/// Non-parking [`header_secret_resolvable`] (wave 101
/// batch B), same cold-verdict rule as
/// [`secret_resolvable_nonblocking`].
pub(crate) fn header_secret_resolvable_nonblocking(secret: &SecretRef) -> bool {
    header_secret_resolvable_impl(secret, true)
}

/// Known-verdict non-parking header resolvability
/// (wave 104 batch B): `None` only for a cold file
/// verdict, mirroring
/// [`secret_resolvable_known_nonblocking`].
pub(crate) fn header_secret_resolvable_known_nonblocking(secret: &SecretRef) -> Option<bool> {
    match secret {
        SecretRef::File(path) => file_secret_resolvable_known_nonblocking(path, true),
        _ => Some(header_secret_resolvable_impl(secret, true)),
    }
}

fn header_secret_resolvable_impl(secret: &SecretRef, nonblocking: bool) -> bool {
    match secret {
        SecretRef::Env(name) => {
            vibe_router_core::lookup_env_var(name).is_some_and(|v| header_presentable(&v))
        }
        SecretRef::File(path) if nonblocking => file_secret_resolvable_nonblocking(path, true),
        SecretRef::File(path) => file_secret_resolvable(path, true),
        SecretRef::Literal(value) => header_presentable(value),
        SecretRef::Empty => false,
    }
}

/// Whether a provider's credential can serve right now
/// (wave 90 batch B): the readiness/count verdict behind
/// `ConfigProvider::credential_servability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialServability {
    /// A key (or keyless auth) can serve now.
    Servable,
    /// Every resolvable key is cooling/paced; the
    /// earliest reopen among resolvable keys.
    Cooling(Duration),
    /// No credential can serve and no cooldown expiry
    /// fixes it: a credential-required empty pool, every
    /// secret unresolvable, or an unresolvable static
    /// header secret. Operator action (fix the secret),
    /// not waiting, is the remedy.
    Unavailable,
}

impl Default for ProviderKeyPool {
    fn default() -> Self {
        Self::empty()
    }
}

impl ProviderKeyPool {
    pub fn new(keys: Vec<SecretRef>, strategy: KeySelectionStrategy) -> Self {
        let slots = keys
            .into_iter()
            .map(|secret_ref| KeySlot {
                secret_ref,
                cooldown_until: None,
                cooldown_recorded_at: None,
                pacing_until: None,
                in_flight: 0,
                total_calls: 0,
                total_429s: 0,
                weight: 1,
                consecutive_429s: 0,
            })
            .collect();

        Self {
            slots: Mutex::new(slots),
            strategy,
            rr_counter: AtomicUsize::new(0),
            default_cooldown: Duration::from_secs(60),
            auth_cooldown: Mutex::new(DEFAULT_AUTH_COOLDOWN),
        }
    }

    pub fn with_weights(keys: Vec<(SecretRef, u32)>, strategy: KeySelectionStrategy) -> Self {
        let slots = keys
            .into_iter()
            .map(|(secret_ref, weight)| KeySlot {
                secret_ref,
                cooldown_until: None,
                cooldown_recorded_at: None,
                pacing_until: None,
                in_flight: 0,
                total_calls: 0,
                total_429s: 0,
                weight: weight.max(1),
                consecutive_429s: 0,
            })
            .collect();

        Self {
            slots: Mutex::new(slots),
            strategy,
            rr_counter: AtomicUsize::new(0),
            default_cooldown: Duration::from_secs(60),
            auth_cooldown: Mutex::new(DEFAULT_AUTH_COOLDOWN),
        }
    }

    pub fn with_cooldown(
        keys: Vec<SecretRef>,
        strategy: KeySelectionStrategy,
        default_cooldown: Duration,
    ) -> Self {
        let mut pool = Self::new(keys, strategy);
        pool.default_cooldown = default_cooldown;
        pool
    }

    /// Override the auth-fault (401/403) key cooldown.
    pub fn with_auth_cooldown(self, auth_cooldown: Duration) -> Self {
        *self.auth_cooldown.lock() = auth_cooldown;
        self
    }

    /// Update the auth-fault cooldown on a live (shared) pool —
    /// config reload carrying the pool over with a changed value.
    pub fn set_auth_cooldown(&self, auth_cooldown: Duration) {
        *self.auth_cooldown.lock() = auth_cooldown;
    }

    /// The pool's default cooldown window (used for stream-failure pacing).
    pub fn default_cooldown(&self) -> Duration {
        self.default_cooldown
    }

    /// The configured auth-fault cooldown (wave 96 batch
    /// A): twin sharing judges it, because a shared pool
    /// carries one retirement window for both ids.
    pub fn auth_cooldown(&self) -> Duration {
        *self.auth_cooldown.lock()
    }

    /// Whether both pools hold exactly the same slots in
    /// the same order (wave 96 batch A): a pool that
    /// gained a dynamically added key is no longer the
    /// exact twin its config states, and converging it
    /// onto the other pool would drop that key.
    pub fn same_slots(&self, other: &Self) -> bool {
        // Snapshot each pool under its own lock, never
        // both at once: concurrent twin adoptions in
        // opposite directions must not deadlock on lock
        // order.
        let refs = |pool: &Self| -> Vec<SecretRef> {
            pool.slots
                .lock()
                .iter()
                .map(|slot| slot.secret_ref.clone())
                .collect()
        };
        let (mine, theirs) = (refs(self), refs(other));
        mine.len() == theirs.len() && mine.iter().zip(&theirs).all(|(a, b)| same_credential(a, b))
    }

    /// Merge another pool's per-slot state into this one
    /// (wave 96 batch A): exact twins (same endpoint,
    /// same keys in the same order) that held separate
    /// pools converge on one shared pool without losing
    /// either side's marks. Cooldown/pacing take the
    /// later reopen, backoff and lifetime counters the
    /// larger value. In-flight counts do not merge: the
    /// guards that own them release into the pool they
    /// selected from, so copying the count here would
    /// leak it. Slot counts must match (identity
    /// guarantees it); a mismatch merges nothing.
    pub fn absorb_state(&self, other: &Self) {
        if std::ptr::eq(self, other) {
            return;
        }
        let other_slots = other.slots.lock().clone();
        let mut slots = self.slots.lock();
        if slots.len() != other_slots.len()
            || slots.iter().zip(&other_slots).any(|(slot, other_slot)| {
                !same_credential(&slot.secret_ref, &other_slot.secret_ref)
            })
        {
            return;
        }
        let mut changed = false;
        for (slot, other_slot) in slots.iter_mut().zip(&other_slots) {
            if let Some(until) = other_slot.cooldown_until {
                if slot.cooldown_until.is_none_or(|t| t < until) {
                    slot.cooldown_until = Some(until);
                    slot.cooldown_recorded_at = other_slot.cooldown_recorded_at;
                    changed = true;
                }
            }
            if let Some(until) = other_slot.pacing_until {
                if slot.pacing_until.is_none_or(|t| t < until) {
                    slot.pacing_until = Some(until);
                    changed = true;
                }
            }
            if other_slot.consecutive_429s > slot.consecutive_429s {
                slot.consecutive_429s = other_slot.consecutive_429s;
                changed = true;
            }
            slot.total_calls = slot.total_calls.max(other_slot.total_calls);
            slot.total_429s = slot.total_429s.max(other_slot.total_429s);
        }
        drop(slots);
        if changed {
            bump_key_pool_generation();
        }
    }

    pub fn empty() -> Self {
        Self::new(Vec::new(), KeySelectionStrategy::RoundRobin)
    }

    pub fn is_empty(&self) -> bool {
        self.slots.lock().is_empty()
    }

    pub fn total_keys(&self) -> usize {
        self.slots.lock().len()
    }

    /// Proven-healthy keys: not in cooldown/pacing,
    /// with a secret whose resolvability verdict is
    /// known good (wave 75 batch A: an unset `env:`
    /// secret counted healthy on the dashboard while
    /// every attempt failed NoCredential). Never parks
    /// (wave 103 batch B): a cold file-secret verdict
    /// is not counted while its claimed background
    /// refresh lands, instead of condvar-parking the
    /// caller up to the cold wait per key in turn -
    /// the callers are the pool-transition event on a
    /// request worker and the admin/metrics builds
    /// judging every provider sequentially, so cold
    /// verdicts stacked 2s per provider into those
    /// segments. A standing stale verdict answers as
    /// before. Selection is unchanged; only the
    /// reported count is proven-healthy, and it
    /// recovers by itself once the verdict lands.
    pub fn healthy_keys(&self) -> usize {
        self.healthy_keys_verdict().0
    }

    /// [`Self::healthy_keys`] with the unknown leg
    /// stated (wave 103 batch B): `None` when any
    /// unblocked key's file verdict is still cold, so
    /// a caller must not fabricate an exhaustion
    /// verdict from a proven count of zero that may
    /// only be unknown. `Some(n)` is the exact
    /// proven-healthy count.
    pub fn healthy_keys_known(&self) -> Option<usize> {
        let (proven, unknown) = self.healthy_keys_verdict();
        (!unknown).then_some(proven)
    }

    pub(crate) fn healthy_keys_verdict(&self) -> (usize, bool) {
        // Snapshot the unblocked secret refs under the
        // lock, judge them after dropping it (wave 87
        // batch B): holding the pool lock across secret
        // judging stalled every selection/release. The
        // blocked verdict is the snapshot's; a cooldown
        // recorded during judging applies to the next
        // read, exactly as one recorded a moment after
        // this call returned always did.
        let now = Instant::now();
        let candidates: Vec<SecretRef> = self
            .slots
            .lock()
            .iter()
            .filter(|s| !s.is_blocked(now))
            .map(|s| s.secret_ref.clone())
            .collect();
        let mut proven = 0;
        let mut unknown = false;
        for secret in &candidates {
            match secret_resolvable_known_nonblocking(secret) {
                Some(true) => proven += 1,
                Some(false) => {}
                None => unknown = true,
            }
        }
        (proven, unknown)
    }

    /// Select the next healthy key according to strategy, excluding already-attempted keys.
    pub fn select_healthy_except(&self, exclude: &[usize]) -> Option<(usize, SecretRef)> {
        self.select_healthy_except_inner(exclude, false)
    }

    /// Advisory selection (wave 92 batch A): the same
    /// pick `select_healthy_except` would make, without
    /// moving the selection counters (round-robin /
    /// weighted cursor, lifetime `total_calls`). An
    /// advisory `count_tokens` records nothing, so it
    /// must not advance the rotation a generating
    /// request then follows. The in-flight slot is still
    /// taken (and released by the caller's guard):
    /// LeastLoaded must see the live send, and the guard
    /// balance depends on it.
    pub fn select_healthy_except_advisory(&self, exclude: &[usize]) -> Option<(usize, SecretRef)> {
        self.select_healthy_except_inner(exclude, true)
    }

    fn select_healthy_except_inner(
        &self,
        exclude: &[usize],
        advisory: bool,
    ) -> Option<(usize, SecretRef)> {
        let mut slots = self.slots.lock();
        let now = Instant::now();

        let healthy_indices: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                if exclude.contains(&i) {
                    return None;
                }
                if s.is_blocked(now) {
                    None
                } else {
                    Some(i)
                }
            })
            .collect();

        if healthy_indices.is_empty() {
            return None;
        }

        let chosen_idx = match self.strategy {
            KeySelectionStrategy::RoundRobin => {
                let counter = if advisory {
                    self.rr_counter.load(Ordering::Relaxed)
                } else {
                    self.rr_counter.fetch_add(1, Ordering::Relaxed)
                };
                healthy_indices[counter % healthy_indices.len()]
            }
            KeySelectionStrategy::LeastLoaded => *healthy_indices
                .iter()
                .min_by_key(|&&i| (slots[i].in_flight, slots[i].total_calls))
                .expect("non-empty"),
            KeySelectionStrategy::Weighted => {
                let total_weight: u32 = healthy_indices
                    .iter()
                    .map(|&i| slots[i].weight.max(1))
                    .sum();
                if total_weight == 0 {
                    healthy_indices[0]
                } else {
                    let counter = if advisory {
                        self.rr_counter.load(Ordering::Relaxed)
                    } else {
                        self.rr_counter.fetch_add(1, Ordering::Relaxed)
                    };
                    let pick = (counter as u32) % total_weight;
                    let mut acc = 0;
                    let mut chosen = healthy_indices[0];
                    for &idx in &healthy_indices {
                        acc += slots[idx].weight.max(1);
                        if pick < acc {
                            chosen = idx;
                            break;
                        }
                    }
                    chosen
                }
            }
        };

        slots[chosen_idx].in_flight += 1;
        if !advisory {
            slots[chosen_idx].total_calls += 1;
        }
        Some((chosen_idx, slots[chosen_idx].secret_ref.clone()))
    }

    /// Check if any healthy key remains that is not in `exclude`.
    pub fn has_healthy_except(&self, exclude: &[usize]) -> bool {
        let slots = self.slots.lock();
        let now = Instant::now();
        slots
            .iter()
            .enumerate()
            .any(|(i, s)| !exclude.contains(&i) && !s.is_blocked(now))
    }

    /// Release an in-flight request counter for a key.
    pub fn release_in_flight(&self, idx: usize) {
        let mut slots = self.slots.lock();
        if let Some(slot) = slots.get_mut(idx) {
            slot.in_flight = slot.in_flight.saturating_sub(1);
        }
    }

    /// Current in-flight count for one key (monitoring and tests).
    pub fn in_flight(&self, idx: usize) -> usize {
        self.slots.lock().get(idx).map(|s| s.in_flight).unwrap_or(0)
    }

    /// Slots resolving to the same credential value as
    /// `idx` right now, `idx` included (wave 99 batch A):
    /// duplicate resolved credentials (`env:A`/`env:B`
    /// holding one value, a literal beside its env/file
    /// twin) are one credential in several slots, and a
    /// mark on the tried slot alone left its twin
    /// selectable, so rotation re-sent the dead value.
    /// Resolution mirrors the transport (trimmed,
    /// presentable) and runs outside the slots lock —
    /// a `file:` read is filesystem IO. Marks are
    /// failure/pacing-path only, never routine traffic,
    /// so no secret value is cached here (that stays
    /// deferred); an unresolvable tried value twins
    /// with nothing, and a value that later diverges
    /// keeps only the mark it earned while identical.
    fn twin_indices(&self, idx: usize) -> Vec<usize> {
        let refs: Vec<SecretRef> = self
            .slots
            .lock()
            .iter()
            .map(|slot| slot.secret_ref.clone())
            .collect();
        if refs.len() <= 1 || idx >= refs.len() {
            return vec![idx];
        }
        let Some(value) = resolved_secret_value(&refs[idx]) else {
            return vec![idx];
        };
        let twins: Vec<usize> = refs
            .iter()
            .enumerate()
            .filter(|(_, secret)| resolved_secret_value(secret).as_deref() == Some(&value))
            .map(|(i, _)| i)
            .collect();
        if twins.contains(&idx) {
            twins
        } else {
            vec![idx]
        }
    }

    /// Mark a key in cooldown with exponential backoff on repeated HTTP 429s.
    /// The write is max(existing, new): a short 429 backoff never
    /// shrinks a longer auth retirement recorded concurrently,
    /// and vice versa.
    pub fn mark_cooldown(&self, idx: usize, duration: Option<Duration>) {
        let twins = self.twin_indices(idx);
        let mut slots = self.slots.lock();
        if let Some(slot) = slots.get(idx) {
            let base = duration.unwrap_or(self.default_cooldown);
            let consecutive = slot.consecutive_429s.saturating_add(1);
            let shift = (consecutive.saturating_sub(1)).min(6);
            let factor = 1u32 << shift;
            let exp_dur = base.saturating_mul(factor).min(Duration::from_secs(900));
            let until = Instant::now() + exp_dur;
            for twin in twins {
                if let Some(slot) = slots.get_mut(twin) {
                    slot.consecutive_429s = slot.consecutive_429s.saturating_add(1);
                    extend_cooldown(slot, until);
                    slot.total_429s += 1;
                }
            }
        }
        drop(slots);
        // After the mutation (wave 95 batch B): a bump
        // first let an assignment payload claimed in
        // between cache the old key state under the new
        // generation.
        bump_key_pool_generation();
    }

    /// Mark a key in cooldown after a 429, honoring the server's own hint
    /// (`Retry-After` / rate-limit reset) when it asks for a *longer* wait
    /// than our default backoff: the base becomes
    /// `max(default_cooldown, hint)`, repeated 429s still back off
    /// exponentially, and the total is capped at
    /// [`vibe_router_health::MAX_OBSERVED_COOLDOWN_MS`] so a hostile hint
    /// cannot brick the key, and at `operator_max` when stated
    /// (`limits.cooldown.max_ms`, "never longer" — wave 80
    /// audit: the fixed ceiling alone exceeded a smaller
    /// operator max). A missing or shorter hint preserves the
    /// existing behavior exactly, subject to that cap.
    pub fn mark_cooldown_hinted(
        &self,
        idx: usize,
        hint: Option<Duration>,
        operator_max: Option<Duration>,
    ) {
        let cap = Duration::from_millis(vibe_router_health::MAX_OBSERVED_COOLDOWN_MS)
            .min(operator_max.unwrap_or(Duration::MAX));
        self.mark_cooldown_capped(idx, hint, Duration::ZERO, cap);
    }

    /// Quota/clear-account stated-wait cooldown (wave 91
    /// batch A, H2/M3): the account stated its reopen
    /// wait, so the key honours it up to the operator
    /// ceiling instead of the 600s observed-hint cap
    /// (reopening inside a stated 900s quota window was
    /// the bug). Without an operator ceiling the stated
    /// wait itself is already sanity-clamped upstream;
    /// one day bounds it here regardless. `floor` is the
    /// quota/account cooldown floor for the wording
    /// (wave 92 batch A): the mark never drops below it
    /// — a quota verdict stating no wait used to cool
    /// the key for only the 60s default while the model
    /// cooled for the 10-minute quota floor — and the
    /// operator ceiling still caps the floored mark.
    pub fn mark_cooldown_stated(
        &self,
        idx: usize,
        hint: Option<Duration>,
        floor: Duration,
        operator_max: Option<Duration>,
    ) {
        let cap = operator_max.unwrap_or(Duration::from_secs(86_400));
        self.mark_cooldown_capped(idx, hint, floor, cap);
    }

    fn mark_cooldown_capped(
        &self,
        idx: usize,
        hint: Option<Duration>,
        floor: Duration,
        cap: Duration,
    ) {
        let twins = self.twin_indices(idx);
        let mut slots = self.slots.lock();
        if let Some(slot) = slots.get(idx) {
            let base = match hint {
                Some(h) if h > self.default_cooldown => h,
                _ => self.default_cooldown,
            };
            let consecutive = slot.consecutive_429s.saturating_add(1);
            let shift = (consecutive.saturating_sub(1)).min(6);
            let factor = 1u32 << shift;
            let exp_dur = base.saturating_mul(factor).max(floor).min(cap);
            let until = Instant::now() + exp_dur;
            for twin in twins {
                if let Some(slot) = slots.get_mut(twin) {
                    slot.consecutive_429s = slot.consecutive_429s.saturating_add(1);
                    extend_cooldown(slot, until);
                    slot.total_429s += 1;
                }
            }
        }
        drop(slots);
        bump_key_pool_generation();
    }

    /// Proactively cool a key after a *successful* response whose headers
    /// report the provider window is exhausted (`remaining == 0`) until its
    /// stated reset. This is pacing, not punishment: it does not count as a
    /// 429 and does not touch the exponential-backoff state, so the key
    /// returns at full standing when the window resets.
    pub fn mark_proactive_cooldown(
        &self,
        idx: usize,
        duration: Duration,
        operator_max: Option<Duration>,
    ) {
        // The operator max bounds pacing too (wave 80
        // audit), like the hinted 429 cooldown above.
        let duration = duration.min(operator_max.unwrap_or(Duration::MAX));
        if duration.is_zero() {
            return;
        }
        let until = Instant::now() + duration;
        let twins = self.twin_indices(idx);
        let mut slots = self.slots.lock();
        let mut extended = false;
        for twin in twins {
            if let Some(slot) = slots.get_mut(twin) {
                if slot.pacing_until.is_none_or(|t| t < until) {
                    slot.pacing_until = Some(until);
                    extended = true;
                }
            }
        }
        drop(slots);
        if extended {
            bump_key_pool_generation();
        }
    }

    /// Mark a key as succeeded, clearing the failure cooldown and
    /// resetting consecutive 429 backoff. Deliberately does NOT clear
    /// `pacing_until`: the provider's stated window exhaustion is
    /// still true after a successful response inside it.
    pub fn mark_success(&self, idx: usize) {
        self.mark_success_since(idx, None);
    }

    /// `mark_success` for an attempt that selected the key at
    /// `started`: if a concurrent attempt recorded a cooldown
    /// after this attempt started (a 429 backoff, a 30-minute
    /// auth retirement), the late success must not clear it —
    /// only a cooldown that predates the attempt is this
    /// attempt's to clear.
    pub fn mark_success_since(&self, idx: usize, started: Option<Instant>) {
        // Wave 100 batch A: twins share failure marks,
        // so success resets every twin's backoff state.
        // Routine healthy success skips twin resolution
        // (file-secret IO) when nothing stands to reset.
        let needs_twins = self
            .slots
            .lock()
            .get(idx)
            .is_some_and(|slot| slot.cooldown_until.is_some() || slot.consecutive_429s > 0);
        let twins = if needs_twins {
            self.twin_indices(idx)
        } else {
            vec![idx]
        };
        let mut slots = self.slots.lock();
        let mut cleared = false;
        for twin in twins {
            if let Some(slot) = slots.get_mut(twin) {
                let predates = match (started, slot.cooldown_recorded_at) {
                    (Some(s), Some(at)) => at <= s,
                    _ => true,
                };
                if predates {
                    // Transition only (wave 95 batch B): a
                    // routine success on a healthy key changes
                    // no readiness, and bumping for it churned
                    // the assignment generation under traffic.
                    cleared |= slot.cooldown_until.is_some();
                    slot.cooldown_until = None;
                    slot.cooldown_recorded_at = None;
                    slot.consecutive_429s = 0;
                }
            }
        }
        drop(slots);
        if cleared {
            bump_key_pool_generation();
        }
    }

    /// Retire a key that returned an auth fault (401/403) for the long auth
    /// cooldown. Unlike a 429, this is a fixed long lockout (a dead key stays
    /// dead) rather than exponential backoff. Cleared on successful use or when
    /// the pool is rebuilt on config reload.
    pub fn mark_auth_fault(&self, idx: usize) {
        self.mark_auth_fault_capped(idx, None);
    }

    /// [`Self::mark_auth_fault`] bounded by the operator
    /// cooldown ceiling (`limits.cooldown.max_ms`, "never
    /// longer" — wave 88 batch C: auth retirement was the
    /// one key cooldown that ignored it, so a small operator
    /// max still benched a key for the full auth cooldown).
    /// The ceiling wins over an explicit
    /// `auth.auth_cooldown_ms` above it, exactly as it wins
    /// over a provider's stated wait: the schema states the
    /// max as an absolute bound, not a default. `None`
    /// (standalone transport, no health wired) keeps the
    /// configured/default auth cooldown as before.
    pub fn mark_auth_fault_capped(&self, idx: usize, operator_max: Option<Duration>) {
        self.mark_auth_fault_floored(idx, None, operator_max);
    }

    /// [`Self::mark_auth_fault_capped`] with the upstream's
    /// stated wait as a floor (wave 91 batch A, M3): a
    /// generic invalid-key 401/403 stating "retry in 2
    /// hours" retired the key for only the auth cooldown
    /// and reopened inside the stated wait. The operator
    /// ceiling still caps the floored retirement, exactly
    /// as it caps the plain one.
    pub fn mark_auth_fault_floored(
        &self,
        idx: usize,
        stated_wait: Option<Duration>,
        operator_max: Option<Duration>,
    ) {
        let auth_cooldown = (*self.auth_cooldown.lock())
            .max(stated_wait.unwrap_or(Duration::ZERO))
            .min(operator_max.unwrap_or(Duration::MAX));
        let twins = self.twin_indices(idx);
        let until = Instant::now() + auth_cooldown;
        let mut slots = self.slots.lock();
        for twin in twins {
            if let Some(slot) = slots.get_mut(twin) {
                extend_cooldown(slot, until);
            }
        }
        drop(slots);
        bump_key_pool_generation();
    }

    /// Add a new key to the pool if not already present.
    pub fn add_key(&self, secret_ref: SecretRef) {
        self.add_key_with_weight(secret_ref, 1);
    }

    /// Add a new key with explicit weight.
    pub fn add_key_with_weight(&self, secret_ref: SecretRef, weight: u32) {
        let mut slots = self.slots.lock();
        let mut added = false;
        if !slots.iter().any(|s| s.secret_ref == secret_ref) {
            added = true;
            // Join at parity, not at zero: LeastLoaded breaks
            // in-flight ties on lifetime `total_calls`, so a key
            // added at 0 to an established pool won every tie
            // until it had personally served the incumbents'
            // whole history — starving them and hammering the
            // new key. Starting at the pool's current minimum
            // makes it share load from the next selection.
            let parity = slots.iter().map(|s| s.total_calls).min().unwrap_or(0);
            slots.push(KeySlot {
                secret_ref,
                cooldown_until: None,
                cooldown_recorded_at: None,
                pacing_until: None,
                in_flight: 0,
                total_calls: parity,
                total_429s: 0,
                weight: weight.max(1),
                consecutive_429s: 0,
            });
        }
        drop(slots);
        if added {
            // A fresh healthy key can reopen a cooled
            // pool (wave 95 batch B).
            bump_key_pool_generation();
        }
    }

    /// Earliest remaining cooldown duration among keys in cooldown.
    pub fn earliest_cooldown(&self) -> Option<Duration> {
        let slots = self.slots.lock();
        let now = Instant::now();
        slots
            .iter()
            .filter_map(|s| s.blocked_until())
            .filter(|&t| t > now)
            .map(|t| t.duration_since(now))
            .min()
    }

    /// Credential servability of this pool alone (wave 90
    /// batch B): servable when an unblocked key's secret
    /// resolves; cooling when only blocked resolvable keys
    /// remain (earliest reopen among those — an
    /// unresolvable key's expiry proves nothing); else
    /// unavailable (empty pool, or every secret
    /// unresolvable). Secret resolution runs after the
    /// lock drops, like `healthy_keys`.
    pub fn servability(&self) -> CredentialServability {
        self.servability_impl(false)
    }

    /// Non-parking [`Self::servability`] (wave 101 batch
    /// B): cold file verdicts answer unresolvable while
    /// their refresh lands, so a per-request caller on a
    /// tokio worker never condvar-parks on secret files.
    pub fn servability_nonblocking(&self) -> CredentialServability {
        self.servability_impl(true)
    }

    /// Known-verdict non-parking [`Self::servability`]
    /// (wave 104 batch B): `Some` when standing
    /// verdicts decide the answer, `None` when a cold
    /// file verdict could still change it (an unknown
    /// unblocked key might serve; an unknown blocked
    /// key might reopen sooner than the known cooling
    /// verdict). Cold verdicts claim their background
    /// refresh exactly as the nonblocking form does.
    /// Assignment judging uses this to answer warm
    /// providers inline instead of spawning a judge
    /// thread per provider per payload compute.
    pub fn servability_known_nonblocking(&self) -> Option<CredentialServability> {
        let now = Instant::now();
        let slots: Vec<(SecretRef, Option<Instant>)> = self
            .slots
            .lock()
            .iter()
            .map(|s| (s.secret_ref.clone(), s.blocked_until().filter(|t| *t > now)))
            .collect();
        let mut earliest: Option<Duration> = None;
        let mut unknown_could_change = false;
        for (secret, blocked_until) in &slots {
            match secret_resolvable_known_nonblocking(secret) {
                Some(true) => match blocked_until {
                    None => return Some(CredentialServability::Servable),
                    Some(until) => {
                        let remaining = until.duration_since(now);
                        earliest = Some(earliest.map_or(remaining, |e| e.min(remaining)));
                    }
                },
                Some(false) => {}
                None => match blocked_until {
                    // Might serve now: undecided.
                    None => unknown_could_change = true,
                    // Might reopen sooner than the known
                    // cooling verdict: undecided only
                    // then (judged after the loop, when
                    // the earliest known reopen stands).
                    Some(until) => {
                        let remaining = until.duration_since(now);
                        if earliest.is_none_or(|e| remaining < e) {
                            unknown_could_change = true;
                        }
                    }
                },
            }
        }
        if unknown_could_change {
            return None;
        }
        Some(match earliest {
            Some(remaining) => CredentialServability::Cooling(remaining),
            None => CredentialServability::Unavailable,
        })
    }

    fn servability_impl(&self, nonblocking: bool) -> CredentialServability {
        let now = Instant::now();
        let slots: Vec<(SecretRef, Option<Instant>)> = self
            .slots
            .lock()
            .iter()
            .map(|s| (s.secret_ref.clone(), s.blocked_until().filter(|t| *t > now)))
            .collect();
        let mut earliest: Option<Duration> = None;
        for (secret, blocked_until) in &slots {
            let resolvable = if nonblocking {
                secret_resolvable_nonblocking(secret)
            } else {
                secret_resolvable(secret)
            };
            if !resolvable {
                continue;
            }
            match blocked_until {
                None => return CredentialServability::Servable,
                Some(until) => {
                    let remaining = until.duration_since(now);
                    earliest = Some(earliest.map_or(remaining, |e| e.min(remaining)));
                }
            }
        }
        match earliest {
            Some(remaining) => CredentialServability::Cooling(remaining),
            None => CredentialServability::Unavailable,
        }
    }

    /// All secret references currently in the pool.
    pub fn all_keys(&self) -> Vec<SecretRef> {
        self.slots
            .lock()
            .iter()
            .map(|s| s.secret_ref.clone())
            .collect()
    }
}

/// Set a slot's cooldown to the later of existing and `until`,
/// stamping the recording time when the new value wins.
fn extend_cooldown(slot: &mut KeySlot, until: Instant) {
    if slot.cooldown_until.is_none_or(|t| t < until) {
        slot.cooldown_until = Some(until);
        slot.cooldown_recorded_at = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servability_empty_unresolvable_cooling_healthy_wave90() {
        // Wave 90 batch B: pool servability separates
        // cooling (expiry fixes it, earliest resolvable
        // reopen) from unavailable (empty pool / every
        // secret unresolvable — operator action fixes it).
        assert_eq!(
            ProviderKeyPool::empty().servability(),
            CredentialServability::Unavailable
        );
        let unresolvable = ProviderKeyPool::new(
            vec![SecretRef::Env("VIBE_ROUTER_TEST_UNSET_WAVE90_POOL".into())],
            KeySelectionStrategy::RoundRobin,
        );
        assert_eq!(
            unresolvable.servability(),
            CredentialServability::Unavailable
        );
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::Literal("sk-one".into()),
                SecretRef::Literal("sk-two".into()),
            ],
            KeySelectionStrategy::RoundRobin,
        );
        assert_eq!(pool.servability(), CredentialServability::Servable);
        pool.mark_cooldown(0, Some(Duration::from_secs(600)));
        assert_eq!(
            pool.servability(),
            CredentialServability::Servable,
            "healthy second key serves"
        );
        pool.mark_cooldown(1, Some(Duration::from_secs(300)));
        match pool.servability() {
            CredentialServability::Cooling(reopen) => {
                assert!(
                    reopen > Duration::from_secs(240) && reopen <= Duration::from_secs(300),
                    "earliest reopen: {reopen:?}"
                );
            }
            other => panic!("expected cooling, got {other:?}"),
        }
    }

    #[test]
    fn resolved_duplicate_credential_twins_share_key_marks_wave99() {
        // Wave 99 batch A: duplicate resolved credentials
        // (`env:A` and `env:B` holding one value, a literal
        // beside its env twin) were separate pool slots,
        // so a mark on the tried slot left its twin
        // selectable and rotation re-sent the same dead
        // credential. Marks apply to every slot resolving
        // to the tried value; a distinct value is untouched.
        std::env::set_var("VIBE_ROUTER_TEST_TWIN_A_WAVE99", "sk-twin");
        std::env::set_var("VIBE_ROUTER_TEST_TWIN_B_WAVE99", " sk-twin ");
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::Env("VIBE_ROUTER_TEST_TWIN_A_WAVE99".into()),
                SecretRef::Env("VIBE_ROUTER_TEST_TWIN_B_WAVE99".into()),
                SecretRef::Literal("sk-twin".into()),
                SecretRef::Literal("sk-distinct".into()),
            ],
            KeySelectionStrategy::RoundRobin,
        );
        pool.mark_auth_fault(0);
        assert_eq!(
            pool.healthy_keys(),
            1,
            "only the distinct key stays healthy"
        );
        let (idx, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(idx, 3, "selection skips every resolved twin");
        pool.release_in_flight(idx);
        // A 429 mark on the distinct key does not reach
        // back to the twins, and proactive pacing twins
        // share the window.
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::Literal("sk-twin".into()),
                SecretRef::Env("VIBE_ROUTER_TEST_TWIN_A_WAVE99".into()),
                SecretRef::Literal("sk-distinct".into()),
            ],
            KeySelectionStrategy::RoundRobin,
        );
        pool.mark_proactive_cooldown(0, Duration::from_secs(600), None);
        assert_eq!(pool.healthy_keys(), 1, "pacing twins share the window");
        // Wave 100 batch A: success resets the shared
        // consecutive-429 state on every twin, not only
        // the slot that served.
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::Literal("sk-twin".into()),
                SecretRef::Literal("sk-twin".into()),
            ],
            KeySelectionStrategy::RoundRobin,
        );
        pool.mark_cooldown(0, Some(Duration::from_millis(1)));
        std::thread::sleep(Duration::from_millis(5));
        pool.mark_success(0);
        pool.mark_cooldown(1, Some(Duration::from_secs(10)));
        let reopen = pool.slots.lock()[1]
            .cooldown_until
            .unwrap()
            .saturating_duration_since(Instant::now());
        assert!(
            reopen <= Duration::from_secs(10),
            "twin success reset backoff: {reopen:?}"
        );
        pool.mark_cooldown_hinted(2, None, None);
        assert_eq!(pool.healthy_keys(), 0, "distinct key cools on its own mark");
        std::env::remove_var("VIBE_ROUTER_TEST_TWIN_A_WAVE99");
        std::env::remove_var("VIBE_ROUTER_TEST_TWIN_B_WAVE99");
    }

    #[test]
    fn test_rotation_distribution_round_robin() {
        let keys = vec![
            SecretRef::Literal("key-1".into()),
            SecretRef::Literal("key-2".into()),
            SecretRef::Literal("key-3".into()),
        ];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);

        let mut counts = vec![0, 0, 0];
        for _ in 0..12 {
            let (idx, _) = pool.select_healthy_except(&[]).unwrap();
            counts[idx] += 1;
            pool.release_in_flight(idx);
        }

        assert_eq!(
            counts,
            vec![4, 4, 4],
            "each key picked uniformly in round-robin"
        );
    }

    #[test]
    fn healthy_keys_excludes_unresolvable_secrets() {
        // Wave 75 batch A: a key whose env secret is unset
        // counted healthy on the dashboard while every
        // attempt failed NoCredential. It is not healthy;
        // a resolvable key beside it still counts.
        std::env::remove_var("VIBE_ROUTER_TEST_UNSET_HEALTHY_KEY");
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::Env("VIBE_ROUTER_TEST_UNSET_HEALTHY_KEY".into()),
                SecretRef::Literal("sk-ok".into()),
                SecretRef::Empty,
            ],
            KeySelectionStrategy::RoundRobin,
        );
        assert_eq!(pool.total_keys(), 3);
        assert_eq!(pool.healthy_keys(), 1);
    }

    #[test]
    fn invalid_env_secret_name_is_unhealthy_not_panic_wave88() {
        // Wave 88 batch A: the health probe looked up a
        // stored/code-built `env:A=B` by its rejected name.
        assert!(!secret_resolvable(&SecretRef::Env("A=B".into())));
        assert!(!secret_resolvable(&SecretRef::Env("A\0B".into())));
    }

    #[test]
    fn test_429_cooldown_transition() {
        let keys = vec![
            SecretRef::Literal("key-A".into()),
            SecretRef::Literal("key-B".into()),
        ];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);

        // Pick key 0
        let (idx1, _) = pool.select_healthy_except(&[]).unwrap();
        pool.release_in_flight(idx1);

        // Put key 0 in cooldown for 60s
        pool.mark_cooldown(idx1, Some(Duration::from_secs(60)));
        assert_eq!(pool.healthy_keys(), 1);

        // Next 5 requests must only pick key 1
        for _ in 0..5 {
            let (idx, _) = pool.select_healthy_except(&[]).unwrap();
            assert_ne!(idx, idx1, "cooling key must not be selected");
            pool.release_in_flight(idx);
        }
    }

    #[tokio::test]
    async fn test_recovery_after_cooldown() {
        let keys = vec![SecretRef::Literal("key-only".into())];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);

        let (idx, _) = pool.select_healthy_except(&[]).unwrap();
        pool.release_in_flight(idx);

        // Put in short 30ms cooldown
        pool.mark_cooldown(idx, Some(Duration::from_millis(30)));
        assert!(
            pool.select_healthy_except(&[]).is_none(),
            "in cooldown -> None"
        );

        // Wait past cooldown
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Key has recovered!
        assert_eq!(pool.healthy_keys(), 1);
        let (rec_idx, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(rec_idx, idx);
    }

    #[test]
    fn test_least_loaded_strategy() {
        let keys = vec![
            SecretRef::Literal("k1".into()),
            SecretRef::Literal("k2".into()),
        ];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::LeastLoaded);

        // First pick: k1 (in_flight becomes 1)
        let (idx1, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(idx1, 0);

        // Second pick while k1 is still in flight: picks k2!
        let (idx2, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(idx2, 1);

        // Release k1
        pool.release_in_flight(idx1);

        // Third pick: k1 has in_flight=0, k2 has in_flight=1 -> picks k1!
        let (idx3, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(idx3, 0);
    }

    #[test]
    fn test_all_keys_in_cooldown_returns_none() {
        let keys = vec![
            SecretRef::Literal("k1".into()),
            SecretRef::Literal("k2".into()),
        ];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);

        pool.mark_cooldown(0, Some(Duration::from_secs(60)));
        pool.mark_cooldown(1, Some(Duration::from_secs(60)));

        assert_eq!(pool.healthy_keys(), 0);
        assert!(pool.select_healthy_except(&[]).is_none());
        assert!(pool.earliest_cooldown().is_some());
    }

    #[test]
    fn test_weighted_strategy_distribution() {
        let keys = vec![
            (SecretRef::Literal("heavy".into()), 3),
            (SecretRef::Literal("light".into()), 1),
        ];
        let pool = ProviderKeyPool::with_weights(keys, KeySelectionStrategy::Weighted);

        let mut counts = [0, 0];
        for _ in 0..16 {
            let (idx, _) = pool.select_healthy_except(&[]).unwrap();
            counts[idx] += 1;
            pool.release_in_flight(idx);
        }

        // Heavy has weight 3, light has weight 1 -> total weight 4.
        // Over 16 requests: heavy=12, light=4.
        assert_eq!(counts[0], 12);
        assert_eq!(counts[1], 4);
    }

    #[test]
    fn test_hinted_cooldown_honors_longer_server_hint() {
        let keys = vec![SecretRef::Literal("k".into())];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);
        // Default base is 60s; a 300s server hint must win.
        pool.mark_cooldown_hinted(0, Some(Duration::from_secs(300)), None);
        let cd = pool.earliest_cooldown().unwrap().as_secs();
        assert!((295..=300).contains(&cd), "hint respected, got {cd}");
    }

    #[test]
    fn test_hinted_cooldown_ignores_shorter_hint_and_caps() {
        let keys = vec![SecretRef::Literal("k".into())];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);
        // A 1s hint must not shrink the default 60s backoff.
        pool.mark_cooldown_hinted(0, Some(Duration::from_secs(1)), None);
        let cd = pool.earliest_cooldown().unwrap().as_secs();
        assert!((55..=60).contains(&cd), "default floor kept, got {cd}");

        // A 1-hour hint is capped at MAX_OBSERVED_COOLDOWN_MS (600s).
        let pool2 = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        );
        pool2.mark_cooldown_hinted(0, Some(Duration::from_secs(3600)), None);
        let cd = pool2.earliest_cooldown().unwrap().as_secs();
        assert!((595..=600).contains(&cd), "hint capped at 600s, got {cd}");
    }

    #[test]
    fn operator_max_caps_hinted_and_proactive_cooldowns() {
        // Wave 80 audit: the fixed 10-minute ceiling let
        // hinted/proactive key cooldowns exceed a smaller
        // operator max (`limits.cooldown.max_ms`).
        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        );
        pool.mark_cooldown_hinted(
            0,
            Some(Duration::from_secs(600)),
            Some(Duration::from_secs(2)),
        );
        let cd = pool.earliest_cooldown().unwrap();
        assert!(
            cd <= Duration::from_secs(2),
            "hinted {cd:?} over operator max"
        );

        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        );
        pool.mark_proactive_cooldown(0, Duration::from_secs(300), Some(Duration::from_secs(2)));
        let cd = pool.earliest_cooldown().unwrap();
        assert!(
            cd <= Duration::from_secs(2),
            "proactive {cd:?} over operator max"
        );
    }

    #[test]
    fn operator_max_caps_auth_fault_retirement_wave88() {
        // Wave 88 batch C: hinted/proactive cooldowns were
        // capped at `limits.cooldown.max_ms` (wave 80) but
        // auth-fault retirement was not, even when the
        // operator explicitly configured a longer
        // auth_cooldown_ms — the ceiling ("never longer")
        // wins over both the default and the explicit value.
        for auth_cooldown in [None, Some(Duration::from_secs(3600))] {
            let mut pool = ProviderKeyPool::new(
                vec![SecretRef::Literal("k".into())],
                KeySelectionStrategy::RoundRobin,
            );
            if let Some(auth_cooldown) = auth_cooldown {
                pool = pool.with_auth_cooldown(auth_cooldown);
            }
            pool.mark_auth_fault_capped(0, Some(Duration::from_secs(2)));
            let cd = pool.earliest_cooldown().unwrap();
            assert!(
                cd <= Duration::from_secs(2),
                "auth retirement {cd:?} over operator max (explicit {auth_cooldown:?})"
            );
            assert!(cd > Duration::from_secs(1), "still retired: {cd:?}");
        }
        // No ceiling wired: the configured auth cooldown stands.
        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        )
        .with_auth_cooldown(Duration::from_secs(3600));
        pool.mark_auth_fault_capped(0, None);
        assert!(pool.earliest_cooldown().unwrap() > Duration::from_secs(3500));
    }

    #[test]
    fn test_proactive_cooldown_is_not_a_429() {
        let keys = vec![
            SecretRef::Literal("k1".into()),
            SecretRef::Literal("k2".into()),
        ];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);
        pool.mark_proactive_cooldown(0, Duration::from_secs(30), None);
        assert_eq!(pool.healthy_keys(), 1);
        let slot0 = pool.slots.lock()[0].clone();
        assert_eq!(slot0.total_429s, 0, "pacing must not count as a 429");
        assert_eq!(slot0.consecutive_429s, 0);
        // The other key is immediately selectable.
        let (idx, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(idx, 1);
    }

    #[test]
    fn pacing_survives_mark_success() {
        // Stream-open pacing (remaining == 0) used to live in
        // cooldown_until and was erased by the pump's mark_success
        // at completion. It now lives in its own slot.
        let keys = vec![
            SecretRef::Literal("k1".into()),
            SecretRef::Literal("k2".into()),
        ];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);
        pool.mark_proactive_cooldown(0, Duration::from_secs(30), None);
        pool.mark_success(0);
        assert_eq!(pool.healthy_keys(), 1, "pacing must survive success");
        let (idx, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(idx, 1);
        pool.release_in_flight(idx);
        // Failure cooldown still clears on success, independently.
        pool.mark_cooldown(1, Some(Duration::from_secs(30)));
        assert_eq!(pool.healthy_keys(), 0);
        pool.mark_success(1);
        assert_eq!(pool.healthy_keys(), 1, "only the paced key stays out");
    }

    #[test]
    fn in_flight_guard_releases_exactly_once_on_drop() {
        let pool = Arc::new(ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        ));
        let (idx, _) = pool.select_healthy_except(&[]).unwrap();
        assert_eq!(pool.in_flight(idx), 1);
        {
            let _guard = InFlightGuard::new(Arc::clone(&pool), idx);
        }
        assert_eq!(pool.in_flight(idx), 0, "drop releases the slot");
    }

    #[test]
    fn cooldown_writes_never_shrink_a_longer_existing_cooldown() {
        // A 429's short backoff must not overwrite a 30-minute
        // auth retirement, and a short configured auth cooldown
        // must not overwrite a longer hinted 429 cooldown.
        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        );
        pool.mark_auth_fault(0);
        let auth_cd = pool.earliest_cooldown().unwrap();
        assert!(
            auth_cd > Duration::from_secs(1700),
            "auth retirement: {auth_cd:?}"
        );
        pool.mark_cooldown_hinted(0, Some(Duration::from_secs(300)), None);
        pool.mark_cooldown(0, Some(Duration::from_secs(60)));
        let after = pool.earliest_cooldown().unwrap();
        assert!(
            after > Duration::from_secs(1700),
            "429 cooldown shrank the auth retirement: {after:?}"
        );

        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        )
        .with_auth_cooldown(Duration::from_secs(10));
        pool.mark_cooldown_hinted(0, Some(Duration::from_secs(600)), None);
        pool.mark_auth_fault(0);
        let after = pool.earliest_cooldown().unwrap();
        assert!(
            after > Duration::from_secs(500),
            "short auth cooldown shrank the hinted 429 cooldown: {after:?}"
        );
    }

    #[test]
    fn stale_success_does_not_clear_newer_key_cooldown() {
        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("k".into())],
            KeySelectionStrategy::RoundRobin,
        );
        let started = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        pool.mark_auth_fault(0);
        pool.mark_success_since(0, Some(started));
        assert_eq!(
            pool.healthy_keys(),
            0,
            "auth retirement recorded after the attempt started must stand"
        );
        // An attempt that started after the retirement clears it.
        pool.mark_success_since(0, Some(Instant::now()));
        assert_eq!(pool.healthy_keys(), 1);
    }

    #[test]
    fn test_exponential_backoff_cooldown_on_repeated_429() {
        let keys = vec![SecretRef::Literal("k".into())];
        let pool = ProviderKeyPool::new(keys, KeySelectionStrategy::RoundRobin);

        // 1st 429: base 60s
        pool.mark_cooldown(0, Some(Duration::from_secs(10)));
        let cd1 = pool.earliest_cooldown().unwrap().as_secs();
        assert!((9..=10).contains(&cd1));

        // 2nd 429: 10 * 2 = 20s
        pool.mark_cooldown(0, Some(Duration::from_secs(10)));
        let cd2 = pool.earliest_cooldown().unwrap().as_secs();
        assert!((18..=20).contains(&cd2));

        // 3rd 429: 10 * 4 = 40s
        pool.mark_cooldown(0, Some(Duration::from_secs(10)));
        let cd3 = pool.earliest_cooldown().unwrap().as_secs();
        assert!((38..=40).contains(&cd3));

        // Success resets consecutive counter
        pool.mark_success(0);
        assert_eq!(pool.healthy_keys(), 1);

        // Next 429 resets back to base 10s
        pool.mark_cooldown(0, Some(Duration::from_secs(10)));
        let cd4 = pool.earliest_cooldown().unwrap().as_secs();
        assert!((9..=10).contains(&cd4));
    }

    #[test]
    fn least_loaded_never_picks_a_blocked_key_over_a_healthy_one() {
        // Wave 19 deferred sweep (cooldown parity): selection
        // filters blocked keys before any strategy runs, so
        // LeastLoaded must not pick a cooling / paced /
        // auth-retired key even when it is the least loaded by
        // both in_flight and lifetime calls and the only healthy
        // key is heavily loaded. (The provider circuit breaker
        // sits upstream in health, before key selection, so no
        // key strategy can route to a broken provider either.)
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::Literal("cooling".into()),
                SecretRef::Literal("paced".into()),
                SecretRef::Literal("retired".into()),
                SecretRef::Literal("healthy".into()),
            ],
            KeySelectionStrategy::LeastLoaded,
        );
        pool.mark_cooldown(0, Some(Duration::from_secs(60)));
        pool.mark_proactive_cooldown(1, Duration::from_secs(60), None);
        pool.mark_auth_fault(2);
        {
            let mut slots = pool.slots.lock();
            slots[3].in_flight = 5;
            slots[3].total_calls = 100;
        }
        for _ in 0..3 {
            let (idx, _) = pool.select_healthy_except(&[]).unwrap();
            assert_eq!(idx, 3, "blocked key picked over the healthy one");
            pool.release_in_flight(idx);
        }
        // With the healthy key excluded, no blocked key is a
        // fallback either.
        assert!(pool.select_healthy_except(&[3]).is_none());
        assert!(!pool.has_healthy_except(&[3]));
    }

    #[test]
    fn least_loaded_new_key_joins_at_parity_not_at_zero() {
        // The tie-break is lifetime total_calls: a key added to
        // an established pool at 0 won every tie until it had
        // personally served as many calls as the incumbents'
        // whole history, starving them (and hammering the new
        // key). A new key joins at the pool's current minimum.
        let pool = ProviderKeyPool::new(
            vec![SecretRef::Literal("established".into())],
            KeySelectionStrategy::LeastLoaded,
        );
        for _ in 0..10 {
            let (idx, _) = pool.select_healthy_except(&[]).unwrap();
            pool.release_in_flight(idx);
        }
        pool.add_key(SecretRef::Literal("new".into()));
        let mut counts = [0usize; 2];
        for _ in 0..4 {
            let (idx, _) = pool.select_healthy_except(&[]).unwrap();
            counts[idx] += 1;
            pool.release_in_flight(idx);
        }
        assert_eq!(counts, [2, 2], "new key shares load from parity");
    }

    #[test]
    fn unpresentable_secrets_are_not_resolvable() {
        // Wave 81 batch C: a key with an inner space/newline
        // counted healthy while every attempt failed on an
        // invalid auth header.
        assert!(!secret_resolvable(&SecretRef::Literal("sk two".into())));
        assert!(!secret_resolvable(&SecretRef::Literal("sk\nbad".into())));
        assert!(secret_resolvable(&SecretRef::Literal(
            "  sk-padded  ".into()
        )));
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-pool-presentable-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("k.key");
        std::fs::write(&key, "sk two\n").unwrap();
        assert!(!secret_resolvable(&SecretRef::File(
            key.to_string_lossy().into_owned()
        )));
        // A different path: the same path's verdict is
        // TTL-cached (wave 91 batch B), so rewriting it
        // would still read the cached unpresentable verdict.
        let ok_key = dir.join("ok.key");
        std::fs::write(&ok_key, "sk-file-ok\n").unwrap();
        assert!(secret_resolvable(&SecretRef::File(
            ok_key.to_string_lossy().into_owned()
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_secret_verdict_cached_briefly_per_path_wave91() {
        // Wave 91 batch B: readiness/healthy probes re-read
        // every file secret on every call. The verdict (never
        // the value) is cached ~1s per path and verdict kind:
        // rotation/deletion lags the verdict by at most the
        // TTL, while the request path still resolves the
        // fresh value itself (value cache deferred).
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-pool-verdict-cache-wave91-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("k.key");
        let path = key.to_string_lossy().into_owned();
        std::fs::write(&key, "sk-file-ok\n").unwrap();
        assert!(secret_resolvable(&SecretRef::File(path.clone())));
        std::fs::remove_file(&key).unwrap();
        assert!(
            secret_resolvable(&SecretRef::File(path.clone())),
            "within the TTL the cached verdict stands"
        );
        // Header verdict is a different judgement on the same
        // path and must not ride the auth verdict: a value
        // with an inner space is header-presentable only.
        let header_key = dir.join("h.key");
        let header_path = header_key.to_string_lossy().into_owned();
        std::fs::write(&header_key, "beta flag\n").unwrap();
        assert!(!secret_resolvable(&SecretRef::File(header_path.clone())));
        assert!(header_secret_resolvable(&SecretRef::File(header_path)));
        std::thread::sleep(Duration::from_millis(1_100));
        // Wave 93 batch B stale-while-revalidate: the
        // first expired read may still serve the standing
        // verdict while the background refresh re-reads;
        // the deleted file must flip unresolvable once
        // that refresh lands, promptly.
        let deadline = Instant::now() + Duration::from_secs(2);
        while secret_resolvable(&SecretRef::File(path.clone())) {
            assert!(
                Instant::now() < deadline,
                "after the TTL + refresh the deleted file reads unresolvable"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_secret_verdict_herd_reads_once_and_serves_stale_wave92() {
        // Wave 92 batch B: at TTL expiry every concurrent
        // probe missed and re-read the same secret file.
        // Now one claimer reads; cold waiters share its
        // verdict, and callers arriving during a refresh
        // with a stale verdict standing serve stale.
        let path = format!(
            "/nonexistent/wave92-herd-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..16 {
                let reads = reads.clone();
                let path = &path;
                scope.spawn(move || {
                    let ok = file_secret_resolvable_with(path, false, move || {
                        reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(100));
                        Some("sk-herd-ok".to_string())
                    });
                    assert!(ok);
                });
            }
        });
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "one read for the whole herd"
        );
        // Expire the verdict, then hold a refresh open:
        // wave 93 batch B stale-while-revalidate — the
        // claimer itself serves the stale verdict
        // immediately (the re-read runs on a detached
        // thread, never the caller's), and a concurrent
        // caller does the same instead of reading or
        // waiting.
        {
            let mut entries = secret_verdict_cache().entries.lock();
            let entry = entries.get_mut(&path).unwrap();
            entry.verdict = Some((Instant::now() - Duration::from_secs(2), true, true));
        }
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let claimer_path = path.clone();
        let started = Instant::now();
        let claimer = std::thread::spawn(move || {
            file_secret_resolvable_with(&claimer_path, false, move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                None
            })
        });
        started_rx.recv().unwrap();
        assert!(
            claimer.join().unwrap(),
            "claimer serves stale, refresh in background"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "expired verdict never parks the caller: {:?}",
            started.elapsed()
        );
        let stale_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stale_counter = stale_reads.clone();
        let stale = file_secret_resolvable_with(&path, false, move || {
            stale_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        });
        assert!(stale, "stale verdict served during refresh");
        assert_eq!(stale_reads.load(std::sync::atomic::Ordering::Relaxed), 0);
        release_tx.send(()).unwrap();
        // The background refresh lands: file gone.
        let deadline = Instant::now() + Duration::from_secs(2);
        while file_secret_resolvable_with(&path, false, || panic!("fresh verdict must not re-read"))
        {
            assert!(Instant::now() < deadline, "refresh verdict lands");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn file_secret_cold_verdict_bounded_then_lands_wave93() {
        // Wave 93 batch B: a cold verdict on a slow
        // filesystem answers unresolvable at the cold
        // bound instead of parking the caller for the
        // whole read; the background refresh still lands
        // and the next caller reads the real verdict.
        let path = format!(
            "/nonexistent/wave93-cold-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let cold =
            file_secret_resolvable_bounded(&path, false, Duration::from_millis(100), move || {
                let _ = release_rx.recv();
                Some("sk-cold-ok".to_string())
            });
        assert_eq!(cold, None, "cold bound answers unknown");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cold wait bounded: {:?}",
            started.elapsed()
        );
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !file_secret_resolvable_with(&path, false, || {
            panic!("landed verdict must not re-read")
        }) {
            assert!(Instant::now() < deadline, "cold refresh lands");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn file_secret_cold_verdict_nonblocking_never_parks_wave101() {
        // Wave 101 batch B: the member-cap alternative
        // check and count_tokens head walk run on tokio
        // workers; the bounded cold wait parked one
        // worker up to 2s per distinct cold file-secret
        // provider, serially. The non-parking form
        // answers unresolvable immediately (unknown is
        // not proven servable) while the claimed refresh
        // lands for the next caller.
        let path = format!(
            "/nonexistent/wave101-cold-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let cold = file_secret_resolvable_nonblocking_with(&path, false, move || {
            let _ = release_rx.recv();
            Some("sk-cold-ok".to_string())
        });
        assert!(!cold, "cold unknown answers unresolvable");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "non-parking cold verdict must not wait on the read: {:?}",
            started.elapsed()
        );
        // A second cold caller also answers immediately,
        // without claiming a second read.
        let started = Instant::now();
        assert!(!file_secret_resolvable_nonblocking_with(
            &path,
            false,
            || panic!("in-flight refresh must not be duplicated")
        ));
        assert!(started.elapsed() < Duration::from_millis(500));
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !file_secret_resolvable_nonblocking_with(&path, false, || {
            panic!("landed verdict must not re-read")
        }) {
            assert!(Instant::now() < deadline, "cold refresh lands");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn file_secret_wedged_refresh_claim_expires_and_recovers_wave107() {
        // Wave 107 batch B: a secret-verdict refresh
        // wedged on a hung filesystem held its per-path
        // claim forever. The stale verdict (or cold
        // unknown) stood for the process lifetime, even
        // after the filesystem healed and the secret
        // rotated/was deleted: assignment kept judging
        // the pre-wedge verdict. Past the claim cap a
        // later caller re-claims (counted against the
        // abandoned-pile bound); the abandoned read
        // landing late must not overwrite the recovery
        // verdict.
        let path = format!(
            "/nonexistent/wave107-wedged-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let cold = file_secret_resolvable_bounded_cap(
            &path,
            false,
            Duration::from_millis(50),
            Duration::from_millis(100),
            move || {
                let _ = release_rx.recv();
                // Abandoned read eventually lands false;
                // it must not overwrite recovery below.
                None
            },
        );
        assert_eq!(cold, None, "cold bound answers unknown");
        // Past the claim cap: a later caller re-claims
        // instead of serving the wedged claim forever.
        std::thread::sleep(Duration::from_millis(200));
        let recovered = file_secret_resolvable_bounded_cap(
            &path,
            false,
            Duration::from_secs(2),
            Duration::from_millis(100),
            || Some("sk-recovered-ok".to_string()),
        );
        assert_eq!(
            recovered,
            Some(true),
            "expired wedged claim re-reads and recovers"
        );
        release_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let standing = file_secret_resolvable_bounded_cap(
            &path,
            false,
            Duration::ZERO,
            Duration::from_millis(100),
            || panic!("fresh recovery verdict must not re-read"),
        );
        assert_eq!(standing, Some(true), "late abandoned verdict discarded");
    }

    #[test]
    fn healthy_keys_cold_file_verdict_never_parks_wave103() {
        // Wave 103 batch B: healthy_keys judged cold
        // file-secret verdicts with the bounded 2s wait,
        // sequentially per key. Its callers are the
        // pool-transition event on a request worker and
        // the admin/metrics builds judging every
        // provider in turn, so a cold/wedged secret
        // filesystem parked a worker (or stacked 2s per
        // provider into the admin flight segment).
        // The count is proven-healthy keys only: a cold
        // unknown is not counted, its refresh is
        // claimed, and nobody parks.
        let path = format!(
            "/nonexistent/wave103-healthy-{}-{}.key",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        assert!(!file_secret_resolvable_nonblocking_with(
            &path,
            false,
            move || {
                let _ = release_rx.recv();
                Some("sk-cold-ok".to_string())
            }
        ));
        let pool = ProviderKeyPool::new(
            vec![
                SecretRef::File(path.clone()),
                SecretRef::Literal("sk-ok".into()),
            ],
            KeySelectionStrategy::RoundRobin,
        );
        let started = Instant::now();
        assert_eq!(
            pool.healthy_keys(),
            1,
            "cold unknown not counted, proven key counts"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "healthy_keys must not park on a cold verdict: {:?}",
            started.elapsed()
        );
        assert_eq!(
            pool.healthy_keys_known(),
            None,
            "cold unknown stated, never fabricated exhaustion"
        );
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.healthy_keys() != 2 {
            assert!(Instant::now() < deadline, "landed verdict counts");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn fifo_secret_is_not_resolvable_and_does_not_hang() {
        // Wave 80 batch C: the resolvability probe opened a
        // FIFO secret and blocked startup/requests forever.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-pool-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("key.fifo");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        assert!(!secret_resolvable(&SecretRef::File(
            fifo.to_string_lossy().into_owned()
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
