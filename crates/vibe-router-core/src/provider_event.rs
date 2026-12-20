//! Provider transition events (wave 56 batch B).
//!
//! The transport is where key-pool facts happen — a key is
//! retired on an auth fault, a mark leaves the pool with no
//! healthy keys — so the transport emits them, through this
//! trait, and the server's alert sink decides whether they
//! become webhook deliveries. The trait lives in core so the
//! dependency direction stays downward: providers depend on
//! core, the server implements the sink, neither names the
//! other.
//!
//! Emission is a side channel, never part of the request
//! path: implementations must not block, must not fail, and
//! must not await. An event carries operator facts only —
//! provider id, the upstream status that caused the mark
//! (when there was one), pool counts, and the earliest
//! reopen. Never a key index, key identity, secret, model,
//! or prompt: nothing here can name which credential failed,
//! only that one did. One kind is not a mark: a configured
//! secret that cannot be resolved at attempt time
//! (`provider.secret_unresolvable`, wave 59) records no pool
//! mark — the key stays nominally healthy — but is the same
//! class of operator fact as an auth retirement, so it rides
//! the same channel with no upstream status.

use std::time::Duration;

/// Which provider transition happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderEventKind {
    /// A pooled key was retired after an upstream auth
    /// fault (401/403 key-fault classification). Emitted
    /// once per retirement mark; pacing repeats is the
    /// sink's job.
    AuthFailed,
    /// A pool mark (auth retirement, 429 cooldown,
    /// proactive pacing, stream-failure pacing) left the
    /// pool with zero healthy keys.
    Exhausted,
    /// A configured secret could not be resolved for one
    /// attempt (missing env var, unreadable/over-cap
    /// secret file, invalid header bytes): a pooled key
    /// rotating to the next key (wave 59), or a pool-less
    /// configured header secret with nowhere to rotate
    /// (wave 60, counts 0/0). No mark is recorded and
    /// `upstream_status` is `None`; pool counts are the
    /// snapshot as-is, so the unresolvable key still counts
    /// healthy. Emitted per unresolvable attempt; pacing
    /// repeats is the sink's job. The payload never names
    /// the env var or file path.
    SecretUnresolvable,
}

impl ProviderEventKind {
    /// Stable wire name for webhook payloads and headers.
    pub fn name(self) -> &'static str {
        match self {
            ProviderEventKind::AuthFailed => "provider.auth_failed",
            ProviderEventKind::Exhausted => "provider.exhausted",
            ProviderEventKind::SecretUnresolvable => "provider.secret_unresolvable",
        }
    }
}

/// One provider transition, as observed by the transport
/// immediately after the mark (or unresolvable-secret
/// attempt) that caused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEvent {
    pub kind: ProviderEventKind,
    /// Provider id as configured (never a credential).
    pub provider_id: String,
    /// The upstream HTTP status that caused the mark, when
    /// the mark came from a response. `None` for a
    /// stream-failure pacing mark, which has no status.
    pub upstream_status: Option<u16>,
    /// Healthy keys in the pool after the mark.
    pub healthy_keys: usize,
    /// Total keys in the pool.
    pub total_keys: usize,
    /// Earliest cooling-key reopen after the mark, when any
    /// key is cooling.
    pub reopen_after: Option<Duration>,
}

/// Non-blocking sink for [`ProviderEvent`]s. Called inline
/// on the request path (and from a stream pump), so an
/// implementation must return promptly, never block on I/O,
/// and never panic or fail the caller: drop and count
/// instead.
pub trait ProviderEventSink: Send + Sync {
    fn provider_event(&self, event: ProviderEvent);
}
