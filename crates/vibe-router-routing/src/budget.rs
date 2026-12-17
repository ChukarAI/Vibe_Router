//! The daily-budget gate the driver consults before attempting.
//!
//! The routing crate knows nothing about storage or config: the server
//! owns the cap, the recorded-spend cache, and the UTC day boundary,
//! and exposes exactly one synchronous question — "is today's spend
//! at or over the cap right now?" When the answer is yes, the driver
//! restricts the chain to known-free candidates (stated free only)
//! and fails with a budget error rather than silently spending when
//! none remain. The check must be cheap and non-blocking: it runs on
//! every request, so implementations answer from a cached total.

/// Whether the configured daily spend cap has been reached.
pub trait BudgetGate: Send + Sync {
    /// True when today's recorded spend is at or over the cap.
    /// A disabled cap always answers false.
    fn over_budget(&self) -> bool;
}

/// The default gate: no cap configured, routing is unrestricted.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBudget;

impl BudgetGate for NoBudget {
    fn over_budget(&self) -> bool {
        false
    }
}
