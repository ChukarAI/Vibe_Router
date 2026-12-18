//! Rate limiting.
//!
//! v0.1 implements exactly one mechanism: fixed-window RPM with a configurable
//! safety margin. The trait is written so that RPD, TPM, TPD, concurrency,
//! provider-reported limits and per-model margins can be added later as
//! additional implementations — none of them exist yet, and the enum below is
//! deliberately exhaustive so adding a dimension is a compile-driven audit of
//! every accounting site rather than a silent default.
//!
//! Policy: when a window is full we *wait* rather than provoking a 429, if
//! waiting can succeed within the request budget. Only when the wait would
//! exceed the budget do we fall back to the next candidate.

use std::time::{Duration, Instant};

/// Whether a candidate may be used right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usability {
    /// Good to go.
    Ready,
    /// In cooldown until this instant; try another candidate.
    Cooldown(Instant),
    /// Rate-limit window is full until this instant.
    RateLimited(Instant),
}

impl Usability {
    pub fn is_ready(&self) -> bool {
        matches!(self, Usability::Ready)
    }

    /// Time until this candidate becomes usable again, if not ready.
    pub fn wait_for(&self) -> Option<Duration> {
        match self {
            Usability::Ready => None,
            Usability::Cooldown(t) | Usability::RateLimited(t) => {
                t.checked_duration_since(Instant::now())
            }
        }
    }
}

/// A rate-limit accounting strategy for one model.
///
/// Extension point for future dimensions. v0.1 has one implementor.
pub trait RateLimiter: Send + Sync {
    /// Book one slot. Implementations must not book when capacity
    /// is full. On success also returns the window-generation
    /// token identifying the window the slot was booked in; the
    /// caller carries it into [`Self::refund`] so a stale refund
    /// can never decrement a later window's count. `None` when
    /// nothing was booked.
    fn reserve(&mut self) -> (Usability, Option<u64>);
    /// Give back one previously booked slot that never reached an
    /// upstream (local refusal, deadline/budget stop before
    /// contact, cancelled future). Applies only when `generation`
    /// is the current window's: a refund arriving after the
    /// window rolled over must not decrement the new window's
    /// count — that slot belongs to a different request. (A
    /// time-based check alone cannot tell: the new window is
    /// also "within its minute" when the stale refund lands.)
    fn refund(&mut self, generation: u64);
    /// Read usability without booking (for honest `Retry-After`).
    fn peek(&self) -> Usability;
    fn used(&self) -> u32;
    fn limit(&self) -> u32;
    /// Time until the current window resets, when a window is
    /// actually running (a slot is booked and the limit is
    /// finite). `None` when untracked or idle: there is no phase
    /// to report.
    fn reset_after(&self) -> Option<Duration>;
}

/// Fixed-window requests-per-minute.
///
/// Chosen over sliding-window because it needs no retained request history —
/// one counter per model, which is the whole RAM story we care about on a VPS.
#[derive(Debug, Clone)]
pub struct FixedWindowRpm {
    /// Effective limit after the safety margin was applied.
    effective_limit: u32,
    /// Requests started in the current minute.
    count: u32,
    /// Start of the current minute.
    window_start: Instant,
    /// Identity of the current window, bumped on every rollover
    /// (and re-anchor). Bookings carry it; refunds must match it.
    generation: u64,
}

/// Effective limit for a declared limit at a safety margin.
/// Computed in u64: u32 `saturating_mul` clamped every declared
/// limit above ~42.9M at 100% margin down to ~42.9M, and a
/// declared `u32::MAX` collided with the unbounded sentinel
/// (`u32::MAX`), so a finite limit reported as "no limit" and
/// lost its reset phase. The result is capped at
/// `u32::MAX - 1`, below the sentinel.
fn effective_limit(declared_limit: u32, safety_margin_pct: u32) -> u32 {
    let pct = u64::from(safety_margin_pct.clamp(1, 100));
    let effective = u64::from(declared_limit) * pct / 100;
    (effective.min(u64::from(u32::MAX - 1)) as u32).max(1)
}

impl FixedWindowRpm {
    /// Apply the caller's own safety margin (from config) to a declared limit.
    pub fn with_margin(declared_limit: u32, safety_margin_pct: u32) -> Self {
        Self {
            effective_limit: effective_limit(declared_limit, safety_margin_pct),
            count: 0,
            window_start: Instant::now(),
            generation: 0,
        }
    }

    /// Change the effective limit in place, preserving the current
    /// window's count and anchor. A config reload that tweaks a
    /// limit must not refund the minute's budget by resetting the
    /// window (the old `set_rpm` replaced the whole tracker).
    pub fn set_limit(&mut self, declared_limit: u32, safety_margin_pct: u32) {
        self.effective_limit = effective_limit(declared_limit, safety_margin_pct);
    }

    /// Restart accounting under a new limit (config applied to a
    /// previously untracked model): fresh count and anchor, and
    /// a new generation so refunds booked against the old
    /// tracker state cannot decrement the new window.
    pub fn restart_with_limit(&mut self, declared_limit: u32, safety_margin_pct: u32) {
        self.effective_limit = effective_limit(declared_limit, safety_margin_pct);
        self.count = 0;
        self.window_start = Instant::now();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Stop enforcing a limit (removed from config): unbounded,
    /// fresh count, new generation — a refund booked while the
    /// limit existed must not decrement post-removal bookings.
    pub fn reset_unbounded(&mut self) {
        self.effective_limit = u32::MAX;
        self.count = 0;
        self.window_start = Instant::now();
        self.generation = self.generation.wrapping_add(1);
    }

    fn rollover(&mut self, now: Instant) {
        // A minute has elapsed: start a fresh window. The new
        // window is a new generation, so refunds booked against
        // the old one become no-ops instead of decrementing this
        // window's count.
        if now.duration_since(self.window_start) >= WINDOW {
            self.count = 0;
            self.window_start = now;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn reopen_at(&self) -> Instant {
        self.window_start + WINDOW
    }
}

const WINDOW: Duration = Duration::from_secs(60);

impl RateLimiter for FixedWindowRpm {
    fn reserve(&mut self) -> (Usability, Option<u64>) {
        let now = Instant::now();
        self.rollover(now);
        if self.count < self.effective_limit {
            if self.count == 0 {
                // Anchor the window on the first booking, not on
                // tracker construction / config application: a
                // limit applied at T with the first request at
                // T+50s must not reopen at T+60s after one slot.
                // Re-anchoring starts a new window identity too:
                // a refund booked against the pre-anchor window
                // must not decrement this one. (When the anchor
                // is the very first booking the bump is harmless
                // — no refund can carry the old generation.)
                self.window_start = now;
                self.generation = self.generation.wrapping_add(1);
            }
            self.count += 1;
            return (Usability::Ready, Some(self.generation));
        }
        // Window is full. Report when it rolls over so the caller can decide
        // whether waiting is worthwhile.
        (Usability::RateLimited(self.reopen_at()), None)
    }

    fn refund(&mut self, generation: u64) {
        // Only refund inside the window the slot was booked in,
        // identified by generation — not by elapsed time, which
        // the *new* window also satisfies. The elapsed check
        // stays for the window that expired without a successor:
        // its count is dead and must not be decremented either
        // (the next reserve resets it anyway).
        if generation == self.generation
            && Instant::now().duration_since(self.window_start) < WINDOW
        {
            self.count = self.count.saturating_sub(1);
        }
    }

    fn peek(&self) -> Usability {
        let now = Instant::now();
        if now.duration_since(self.window_start) >= WINDOW {
            return Usability::Ready; // the window would roll over on use
        }
        if self.count < self.effective_limit {
            Usability::Ready
        } else {
            Usability::RateLimited(self.reopen_at())
        }
    }

    fn used(&self) -> u32 {
        // A snapshot after the window elapsed must not report last
        // minute's count as current usage.
        if Instant::now().duration_since(self.window_start) >= WINDOW {
            0
        } else {
            self.count
        }
    }

    fn limit(&self) -> u32 {
        self.effective_limit
    }

    fn reset_after(&self) -> Option<Duration> {
        if self.effective_limit == u32::MAX || self.count == 0 {
            return None;
        }
        self.reopen_at().checked_duration_since(Instant::now())
    }
}

impl Default for FixedWindowRpm {
    fn default() -> Self {
        // Unbounded by default: no configured limit means no accounting.
        Self {
            effective_limit: u32::MAX,
            count: 0,
            window_start: Instant::now(),
            generation: 0,
        }
    }
}

// Provider-reported limits observed at runtime live in
// `crate::ObservedLimit` (see `observed.rs`): the configured limit stays
// the floor and header observations refine pacing and cooldowns.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_until_effective_limit_then_blocks() {
        let mut r = FixedWindowRpm::with_margin(100, 90);
        assert_eq!(r.limit(), 90);
        for _ in 0..90 {
            assert!(matches!(r.reserve().0, Usability::Ready));
        }
        // 91st within the same minute is refused.
        assert!(matches!(r.reserve().0, Usability::RateLimited(_)));
    }

    #[test]
    fn margin_never_yields_zero_capacity() {
        // A limit of 1 at 1% margin would be 0.01 -> clamp to at least 1.
        let r = FixedWindowRpm::with_margin(1, 1);
        assert_eq!(r.limit(), 1);
    }

    #[test]
    fn peek_does_not_consume() {
        let mut r = FixedWindowRpm::with_margin(2, 100);
        assert!(r.peek().is_ready());
        assert!(r.reserve().0.is_ready());
        assert!(r.reserve().0.is_ready());
        assert!(!r.reserve().0.is_ready());
        assert!(!r.peek().is_ready());
    }

    #[test]
    fn used_rolls_over_after_the_window() {
        let mut r = FixedWindowRpm::with_margin(10, 100);
        assert!(r.reserve().0.is_ready());
        assert_eq!(r.used(), 1);
        r.window_start = Instant::now() - WINDOW;
        assert_eq!(r.used(), 0);
    }

    #[test]
    fn refund_returns_the_slot() {
        let mut r = FixedWindowRpm::with_margin(1, 100);
        let (u, gen) = r.reserve();
        assert!(u.is_ready());
        assert!(!r.reserve().0.is_ready(), "window full");
        r.refund(gen.expect("booked slot carries its generation"));
        assert_eq!(r.used(), 0);
        assert!(r.reserve().0.is_ready(), "refunded slot is bookable again");
    }

    #[test]
    fn stale_refund_does_not_decrement_the_new_window() {
        // Regression: reserve in window A, let it roll, book in
        // window B, then A's refund arrives. B is well within
        // its own minute, so a time-based check alone decrements
        // B's count — refunding a stranger's slot and admitting
        // one send over the limit. The generation token is what
        // tells the windows apart.
        let mut r = FixedWindowRpm::with_margin(2, 100);
        let (u, gen_a) = r.reserve();
        assert!(u.is_ready());
        let gen_a = gen_a.expect("generation token");
        // Window A expires; a new request books in window B.
        r.window_start = Instant::now() - WINDOW;
        let (u, gen_b) = r.reserve();
        assert!(u.is_ready());
        let gen_b = gen_b.expect("generation token");
        assert_ne!(gen_a, gen_b, "rollover mints a new generation");
        assert_eq!(r.used(), 1);
        // A's late refund must be a no-op in window B.
        r.refund(gen_a);
        assert_eq!(r.used(), 1, "new window's slot survives a stale refund");
        // B's own refund still works.
        r.refund(gen_b);
        assert_eq!(r.used(), 0, "current-generation refund applies");
    }

    #[test]
    fn refund_after_expiry_without_successor_is_noop() {
        let mut r = FixedWindowRpm::with_margin(2, 100);
        let (_, gen) = r.reserve();
        r.window_start = Instant::now() - WINDOW;
        r.refund(gen.expect("generation token"));
        assert_eq!(r.used(), 0);
        // And the next booking starts a clean window.
        assert!(r.reserve().0.is_ready());
        assert_eq!(r.used(), 1);
    }

    #[test]
    fn window_anchors_on_first_reserve_not_construction() {
        let mut r = FixedWindowRpm::with_margin(1, 100);
        // Simulate a limit applied 50s before the first request.
        r.window_start = Instant::now() - Duration::from_secs(50);
        assert!(r.reserve().0.is_ready());
        let reset = r.reset_after().expect("window running");
        assert!(
            reset > Duration::from_secs(59),
            "reopen is a full window after the first booking, got {reset:?}"
        );
    }

    #[test]
    fn reset_after_is_none_when_untracked_or_idle() {
        let mut r = FixedWindowRpm::default();
        assert!(r.reserve().0.is_ready());
        assert_eq!(r.reset_after(), None, "unbounded: no phase to report");
        let r = FixedWindowRpm::with_margin(10, 100);
        assert_eq!(r.reset_after(), None, "idle: window not running");
    }

    #[test]
    fn unbounded_by_default() {
        let mut r = FixedWindowRpm::default();
        for _ in 0..1000 {
            assert!(matches!(r.reserve().0, Usability::Ready));
        }
    }

    #[test]
    fn margin_math_does_not_clamp_large_declared_limits() {
        // u32 saturating_mul clamped every declared limit above
        // ~42.9M at 100% margin (and u32::MAX itself collided
        // with the unbounded sentinel). u64 math, capped below
        // the sentinel.
        assert_eq!(
            FixedWindowRpm::with_margin(100_000_000, 100).limit(),
            100_000_000
        );
        assert_eq!(
            FixedWindowRpm::with_margin(50_000_000, 90).limit(),
            45_000_000
        );
        assert_eq!(
            FixedWindowRpm::with_margin(u32::MAX, 100).limit(),
            u32::MAX - 1,
            "finite limit must not collide with the unbounded sentinel"
        );
        let mut r = FixedWindowRpm::with_margin(10, 100);
        r.set_limit(100_000_000, 100);
        assert_eq!(r.limit(), 100_000_000);
        r.restart_with_limit(u32::MAX, 100);
        assert_eq!(r.limit(), u32::MAX - 1);
    }
}
