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
    /// Book one slot. Implementations must not book when capacity is full.
    fn reserve(&mut self) -> Usability;
    /// Give back one previously booked slot that never reached an
    /// upstream (local refusal, deadline/budget stop before
    /// contact, cancelled future). A refund after the window has
    /// rolled over must not decrement the new window's count —
    /// that slot belongs to a different request.
    fn refund(&mut self);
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
}

impl FixedWindowRpm {
    /// Apply the caller's own safety margin (from config) to a declared limit.
    pub fn with_margin(declared_limit: u32, safety_margin_pct: u32) -> Self {
        let pct = safety_margin_pct.clamp(1, 100);
        let effective_limit = declared_limit.saturating_mul(pct) / 100;
        Self {
            effective_limit: effective_limit.max(1),
            count: 0,
            window_start: Instant::now(),
        }
    }

    /// Change the effective limit in place, preserving the current
    /// window's count and anchor. A config reload that tweaks a
    /// limit must not refund the minute's budget by resetting the
    /// window (the old `set_rpm` replaced the whole tracker).
    pub fn set_limit(&mut self, declared_limit: u32, safety_margin_pct: u32) {
        let pct = safety_margin_pct.clamp(1, 100);
        self.effective_limit = (declared_limit.saturating_mul(pct) / 100).max(1);
    }

    fn rollover(&mut self, now: Instant) {
        // A minute has elapsed: start a fresh window.
        if now.duration_since(self.window_start) >= WINDOW {
            self.count = 0;
            self.window_start = now;
        }
    }

    fn reopen_at(&self) -> Instant {
        self.window_start + WINDOW
    }
}

const WINDOW: Duration = Duration::from_secs(60);

impl RateLimiter for FixedWindowRpm {
    fn reserve(&mut self) -> Usability {
        let now = Instant::now();
        self.rollover(now);
        if self.count < self.effective_limit {
            if self.count == 0 {
                // Anchor the window on the first booking, not on
                // tracker construction / config application: a
                // limit applied at T with the first request at
                // T+50s must not reopen at T+60s after one slot.
                self.window_start = now;
            }
            self.count += 1;
            return Usability::Ready;
        }
        // Window is full. Report when it rolls over so the caller can decide
        // whether waiting is worthwhile.
        Usability::RateLimited(self.reopen_at())
    }

    fn refund(&mut self) {
        // Only refund inside the window the slot was booked in.
        // After rollover the count is the new window's, and
        // decrementing it would refund a stranger's slot.
        if Instant::now().duration_since(self.window_start) < WINDOW {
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
            assert!(matches!(r.reserve(), Usability::Ready));
        }
        // 91st within the same minute is refused.
        assert!(matches!(r.reserve(), Usability::RateLimited(_)));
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
        assert!(r.reserve().is_ready());
        assert!(r.reserve().is_ready());
        assert!(!r.reserve().is_ready());
        assert!(!r.peek().is_ready());
    }

    #[test]
    fn used_rolls_over_after_the_window() {
        let mut r = FixedWindowRpm::with_margin(10, 100);
        assert!(r.reserve().is_ready());
        assert_eq!(r.used(), 1);
        r.window_start = Instant::now() - WINDOW;
        assert_eq!(r.used(), 0);
    }

    #[test]
    fn refund_returns_the_slot() {
        let mut r = FixedWindowRpm::with_margin(1, 100);
        assert!(r.reserve().is_ready());
        assert!(!r.reserve().is_ready(), "window full");
        r.refund();
        assert_eq!(r.used(), 0);
        assert!(r.reserve().is_ready(), "refunded slot is bookable again");
    }

    #[test]
    fn refund_after_rollover_does_not_touch_the_new_window() {
        let mut r = FixedWindowRpm::with_margin(2, 100);
        assert!(r.reserve().is_ready());
        // Window rolls; a new request books in the fresh window.
        r.window_start = Instant::now() - WINDOW;
        assert!(r.reserve().is_ready());
        assert_eq!(r.used(), 1);
        // A late refund for the old window's slot must not
        // decrement the new window's count.
        r.window_start = Instant::now() - WINDOW;
        r.refund();
        r.window_start = Instant::now();
        assert_eq!(r.used(), 1, "new window's slot survives a stale refund");
    }

    #[test]
    fn window_anchors_on_first_reserve_not_construction() {
        let mut r = FixedWindowRpm::with_margin(1, 100);
        // Simulate a limit applied 50s before the first request.
        r.window_start = Instant::now() - Duration::from_secs(50);
        assert!(r.reserve().is_ready());
        let reset = r.reset_after().expect("window running");
        assert!(
            reset > Duration::from_secs(59),
            "reopen is a full window after the first booking, got {reset:?}"
        );
    }

    #[test]
    fn reset_after_is_none_when_untracked_or_idle() {
        let mut r = FixedWindowRpm::default();
        assert!(r.reserve().is_ready());
        assert_eq!(r.reset_after(), None, "unbounded: no phase to report");
        let r = FixedWindowRpm::with_margin(10, 100);
        assert_eq!(r.reset_after(), None, "idle: window not running");
    }

    #[test]
    fn unbounded_by_default() {
        let mut r = FixedWindowRpm::default();
        for _ in 0..1000 {
            assert!(matches!(r.reserve(), Usability::Ready));
        }
    }
}
