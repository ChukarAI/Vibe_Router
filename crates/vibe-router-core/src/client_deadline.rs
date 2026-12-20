//! Client deadline header (`x-vibe-deadline-ms`, wave 72
//! batch B): a tighten-only per-request routing bound.
//!
//! A client may state how long it is willing to wait for
//! routing to produce an answer (time to first byte across
//! attempts, retry sleeps, and blocked-candidate waits —
//! exactly the scope of the operator's
//! `strategy.request_budget_ms`). The effective bound is
//! `min(operator budget, client value)`: the header can
//! only ever shorten the wait, never extend it past what
//! the operator configured, and a value above the operator
//! budget is clamped, not rejected — the response echo
//! (`x-vibe-deadline-ms: <effective>`) states the bound
//! that actually applied.
//!
//! Honesty bounds, stated here once because every surface
//! inherits them:
//!
//! * This is a routing bound, not a completion guarantee.
//!   A stream that opens before the deadline is never
//!   killed by it (the operator-only
//!   `strategy.stream_total_timeout_ms` remains the only
//!   total-stream cap), so an opened stream may outlive
//!   the deadline by design.
//! * The deadline caps *waiting*, not spend. An attempt
//!   contacted before the deadline may still bill upstream
//!   after the client stops waiting.
//! * The echo is the effective cap, not remaining time.
//!
//! There is deliberately no body-field spelling: a body
//! field would enter the prompt-cache key and split
//! entries by a value that does not shape the answer. The
//! header likewise never enters the cache key, is never
//! forwarded upstream, and is carried from ingress to the
//! routing driver as this typed value, never through the
//! body.

/// Which bound produced the effective deadline: the
/// client's header (`client`, the header value was at or
/// below the operator budget) or the operator's
/// `strategy.request_budget_ms` (`operator`, the header
/// asked for more than the operator allows and was
/// clamped). Serialized into the route explanation only
/// when the client set a deadline at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineSource {
    Client,
    Operator,
}

impl DeadlineSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Operator => "operator",
        }
    }
}

/// One request's resolved client deadline: what the client
/// asked for, the effective bound after clamping to the
/// operator budget, and which side bound it. Constructed
/// only through [`ClientDeadline::resolve`], so the
/// tighten-only invariant (`effective <= operator`,
/// `effective <= requested`) holds by construction wherever
/// the value travels — the routing driver applies
/// `effective_ms` as the request budget verbatim, so the
/// echo the client read at ingress is the bound routing
/// used, even if a config reload lands mid-request (the
/// ingress snapshot governs the whole request, like every
/// other in-flight snapshot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientDeadline {
    requested_ms: u64,
    effective_ms: u64,
    source: DeadlineSource,
}

impl ClientDeadline {
    /// Resolve a validated header value against the
    /// operator budget: effective is the minimum, and the
    /// source is `client` when the header bound it (at or
    /// below the operator budget — an exactly-equal header
    /// binds jointly and reads as the client's, since the
    /// client stated the same bound the operator did),
    /// `operator` when the header was clamped.
    pub fn resolve(requested_ms: u64, operator_budget_ms: u64) -> Self {
        let effective_ms = requested_ms.min(operator_budget_ms);
        let source = if requested_ms <= operator_budget_ms {
            DeadlineSource::Client
        } else {
            DeadlineSource::Operator
        };
        Self {
            requested_ms,
            effective_ms,
            source,
        }
    }

    /// What the client asked for, before clamping.
    pub fn requested_ms(&self) -> u64 {
        self.requested_ms
    }

    /// The bound routing actually applies and the response
    /// echoes: `min(requested, operator budget)`.
    pub fn effective_ms(&self) -> u64 {
        self.effective_ms
    }

    pub fn source(&self) -> DeadlineSource {
        self.source
    }

    /// The header asked for more than the operator allows
    /// and was clamped down to the operator budget.
    pub fn clamped(&self) -> bool {
        self.source == DeadlineSource::Operator
    }

    /// The client's bound is the binding one (not clamped):
    /// a deadline exhaustion under it is attributable to
    /// the client deadline in terminal detail and counters.
    pub fn client_binding(&self) -> bool {
        self.source == DeadlineSource::Client
    }

    /// Terminal detail naming the client deadline, for the
    /// request-budget-exhaustion shape when the client
    /// bound is what ran out and no better upstream error
    /// exists.
    pub fn exhausted_detail(&self) -> String {
        format!(
            "client deadline exhausted (x-vibe-deadline-ms: {} ms)",
            self.effective_ms
        )
    }
}

/// Parse one `x-vibe-deadline-ms` header value: a positive
/// integer number of milliseconds, digits only (leading
/// zeros are the same integer). Zero, negatives, signs,
/// decimals, units, embedded whitespace, and values beyond
/// `u64` are all a loud `Err(message)` for the caller's
/// surface 400 — never silently ignored, rounded, or
/// clamped into a different bound than the client stated.
/// Duplicate/multiple header values are the caller's check
/// (the header map owns multiplicity); this parses exactly
/// one value.
pub fn parse_client_deadline_ms(raw: &str) -> Result<u64, String> {
    let value = raw.trim();
    let invalid = || {
        "`x-vibe-deadline-ms` header must be a positive integer \
         number of milliseconds"
            .to_string()
    };
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    // Digits only, so the only parse failure left is range.
    let parsed: u64 = value.parse().map_err(|_| {
        "`x-vibe-deadline-ms` header value is too large to be a \
         millisecond deadline"
            .to_string()
    })?;
    if parsed == 0 {
        return Err("`x-vibe-deadline-ms` header must be at least 1 (a zero \
             deadline can never be met; omit the header for the \
             operator budget)"
            .to_string());
    }
    Ok(parsed)
}

/// The loud refusal when the operator disabled client
/// deadlines (`strategy.allow_client_deadline = false`)
/// and a request carries the header anyway: naming the
/// switch beats silently ignoring a bound the client
/// believes applies.
pub const CLIENT_DEADLINE_DISABLED_MESSAGE: &str =
    "`x-vibe-deadline-ms` is disabled by the operator \
     (`strategy.allow_client_deadline` is off); omit the header, \
     or ask the operator to enable client deadlines";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_positive_integers() {
        assert_eq!(parse_client_deadline_ms("1"), Ok(1));
        assert_eq!(parse_client_deadline_ms("5000"), Ok(5000));
        assert_eq!(parse_client_deadline_ms(" 250 "), Ok(250));
        assert_eq!(parse_client_deadline_ms("007"), Ok(7));
        assert_eq!(
            parse_client_deadline_ms(&u64::MAX.to_string()),
            Ok(u64::MAX)
        );
    }

    #[test]
    fn parse_rejects_zero_negative_and_non_integers() {
        for raw in [
            "0", "00", "-1", "+5", "1.5", "5s", "5 ms", "", " ", "abc", "1e3", "0x10", "5,000",
        ] {
            let err = parse_client_deadline_ms(raw).expect_err(raw);
            assert!(err.contains("x-vibe-deadline-ms"), "{raw}: {err}");
        }
        // Beyond u64: digits, but not a representable deadline.
        let huge = "9".repeat(30);
        assert!(parse_client_deadline_ms(&huge).is_err());
    }

    #[test]
    fn resolve_clamps_and_names_the_source() {
        let under = ClientDeadline::resolve(5_000, 180_000);
        assert_eq!(under.effective_ms(), 5_000);
        assert_eq!(under.source(), DeadlineSource::Client);
        assert!(under.client_binding());
        assert!(!under.clamped());

        let over = ClientDeadline::resolve(999_999, 180_000);
        assert_eq!(over.effective_ms(), 180_000, "clamped, not rejected");
        assert_eq!(over.requested_ms(), 999_999);
        assert_eq!(over.source(), DeadlineSource::Operator);
        assert!(over.clamped());
        assert!(!over.client_binding());

        let equal = ClientDeadline::resolve(180_000, 180_000);
        assert_eq!(equal.effective_ms(), 180_000);
        assert_eq!(equal.source(), DeadlineSource::Client);
        assert!(!equal.clamped());
    }
}
