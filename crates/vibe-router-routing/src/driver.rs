//! The failover engine.
//!
//! One pass: reserve candidates through health, attempt them in order,
//! interpret failures through the classifier, and either return a response,
//! hand back a client error, or fail over. Rate limiting participates in the
//! same walk: a full window makes a candidate unreservable, and if *only*
//! blocked models remain we wait for the earliest reopen rather than
//! returning 429 — waiting beats provoking — but only up to
//! `strategy.max_blocked_wait_ms` (default 2s): beyond the cap the request
//! fails fast with the terminal 429/503 + `Retry-After` instead of
//! sleeping inside the request for a whole cooldown.
//!
//! Note on model ids: a candidate's `model` is `provider/upstream-model`, and
//! the upstream part may itself contain slashes (`openrouter/anthropic/claude-
//! sonnet-4`). Everything here splits on the **first** slash only.

use std::sync::Arc;
use std::time::Instant;

use tokio::time::sleep;
use vibe_router_core::{
    Candidate, ClientDeadline, ComboStrategy, ContactSignal, DataPolicyExclusion, DeadlineSource,
    ErrorClassifier, ModelRegistry, MultipartPart, Outcome, PriceCeilingExclusion, Resolution,
    RouterError, RouterResult, TraceContext, TransportErrorKind, TtftSignal, UpstreamClient,
    UpstreamErrorFields, UpstreamOperation, UpstreamRequest, UpstreamResponse, Usage,
};
use vibe_router_health::{HealthView, Usability};

use crate::affinity::{AffinityExplanation, AffinityOutcome, AffinitySource, AffinityStore};
use crate::budget::{BudgetGate, NoBudget};
use crate::policy::Policy;
use crate::rotation::ComboRotationStore;

/// A completed route: what to send to the client, and what we learned.
#[derive(Debug)]
pub struct Routed {
    /// The winning candidate (for logging/usage attribution).
    pub candidate: Candidate,
    /// The provider id that served it.
    pub provider: String,
    pub response: UpstreamResponse,
    /// Usage, when the response was non-streaming. Streaming usage is
    /// extracted by the server after the stream drains.
    pub usage: Option<Usage>,
    /// How many candidates were tried before the one that succeeded
    /// (0 = the first candidate served it).
    pub fell_back_past: usize,
    /// Top-level client fields translation dropped toward the
    /// serving candidate's wire format (names only; see
    /// `UpstreamResponse::Json::dropped_fields`). The server
    /// signals them as `x-vibe-dropped-fields`.
    pub dropped_fields: Vec<String>,
    /// Serving candidate's wire format + Ollama options
    /// allowance (wave 83 batch D): stored with a cache
    /// entry so a hit recomputes dropped fields for the
    /// current request instead of replaying the miss's.
    pub served_format: Option<vibe_router_core::WireFormat>,
    pub served_allow_ollama_client_options: bool,
    /// Measured-TTFT cell of the serving send (wave 63 batch
    /// B): the transport stamps it at the first
    /// content-bearing streamed chunk, timed from that
    /// send's dispatch. The server reads it when booking the
    /// usage row; unstamped (non-streaming serve, no content)
    /// books NULL, never zero.
    pub ttft: TtftSignal,
}

/// The answer to a `POST /v1/messages/count_tokens` count:
/// either a counted/estimated input-token figure, or the
/// Anthropic upstream's own client-error verdict passed
/// through verbatim (status + Anthropic error body).
#[derive(Debug)]
pub enum CountTokensOutcome {
    Counted {
        input_tokens: u64,
        /// True when an Anthropic-dialect upstream counted
        /// natively; false for the local estimate.
        native: bool,
        /// The selected candidate (`provider/model`) the
        /// count describes.
        candidate: String,
        /// Beta headers this count did not carry
        /// (wave 87 batch A): `anthropic-beta` on a
        /// local estimate, `openai-beta` on every count
        /// (a count never forwards to an OpenAI-format
        /// upstream), or a client beta a differing
        /// config pin overrode on the native forward.
        /// The server signals them as
        /// `x-vibe-dropped-fields`.
        dropped_fields: Vec<String>,
    },
    UpstreamError {
        status: u16,
        body: serde_json::Value,
    },
}

/// Cap on explained attempt entries per route. Longer trails
/// (64-member chains, repeated blocked wait passes) evict the
/// least informative entries first
/// ([`AttemptOutcomeCode::truncation_rank`], earliest on ties)
/// and set [`RouteExplanation::truncated`] — the terminal
/// served/client-error entry is never the one dropped (wave
/// 33 audit L2); the counts (`chain_len`, `fell_back_past`,
/// `failovers`) stay exact regardless.
pub const MAX_EXPLAINED_ATTEMPTS: usize = 32;

/// Why one candidate did or did not serve, as a stable code.
/// Codes and counts only — an explanation never carries an
/// upstream detail string, URL, or credential material, so it
/// is safe to persist and to show on the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcomeCode {
    Served,
    Failed,
    ClientError,
    ContextOverflow,
    BlockedCooldown,
    BlockedRateLimited,
    DemotedCapability,
    DemotedContext,
    DemotedModality,
    SkippedBudget,
    SkippedCapability,
    SkippedDataPolicy,
    SkippedPriceCeiling,
    SkippedProviderPreference,
    SkippedRequireParameters,
    Malformed,
    FormatMismatch,
    BudgetBlocked,
    NotTriedAttemptCap,
    NotTriedDeadline,
}

impl AttemptOutcomeCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Served => "served",
            Self::Failed => "failed",
            Self::ClientError => "client_error",
            Self::ContextOverflow => "context_overflow",
            Self::BlockedCooldown => "blocked_cooldown",
            Self::BlockedRateLimited => "blocked_rate_limited",
            Self::DemotedCapability => "demoted_capability",
            Self::DemotedContext => "demoted_context",
            Self::DemotedModality => "demoted_modality",
            Self::SkippedBudget => "skipped_budget",
            Self::SkippedCapability => "skipped_capability",
            Self::SkippedDataPolicy => "skipped_data_policy",
            Self::SkippedPriceCeiling => "skipped_price_ceiling",
            Self::SkippedProviderPreference => "skipped_provider_preference",
            Self::SkippedRequireParameters => "skipped_require_parameters",
            Self::Malformed => "malformed",
            Self::FormatMismatch => "format_mismatch",
            Self::BudgetBlocked => "budget_blocked",
            Self::NotTriedAttemptCap => "not_tried_attempt_cap",
            Self::NotTriedDeadline => "not_tried_deadline",
        }
    }

    /// How much trail information this entry carries, for
    /// truncation at the explanation caps (the driver's
    /// attempt cap and the server's byte cap share this
    /// order): lower drops first. Not-tried entries say
    /// nothing `chain_len` does not; local policy skips
    /// (capability/budget) explain less than a blocked
    /// favourite with its reopen time; contacted failures
    /// are the evidence the trail exists for and drop last
    /// (the terminal entry is protected separately).
    pub fn truncation_rank(self) -> u8 {
        match self {
            Self::NotTriedAttemptCap | Self::NotTriedDeadline => 0,
            Self::SkippedCapability
            | Self::DemotedCapability
            | Self::DemotedContext
            | Self::DemotedModality
            | Self::SkippedBudget
            | Self::SkippedDataPolicy
            | Self::SkippedPriceCeiling
            | Self::SkippedProviderPreference
            | Self::SkippedRequireParameters => 1,
            Self::Malformed | Self::FormatMismatch => 2,
            Self::BlockedCooldown | Self::BlockedRateLimited | Self::BudgetBlocked => 3,
            Self::Failed | Self::ClientError | Self::ContextOverflow => 4,
            Self::Served => 5,
        }
    }
}

/// The health verdict booked for a contacted attempt, as a
/// stable code (`None` on entries that booked no verdict:
/// blocked, skipped, demoted, malformed, not tried, local
/// no-contact refusals, and a stream that merely opened —
/// its verdict is the pump's to book when the stream ends,
/// so a `served` stream entry states `outcome: served`
/// (opened) with no verdict, never a premature `success`
/// on a row that may still end 502/499).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictCode {
    Success,
    Fallback,
    ClientError,
    FailoverNoCooldown,
    ContextOverflow,
    TimedOut,
}

impl VerdictCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Fallback => "fallback",
            Self::ClientError => "client_error",
            Self::FailoverNoCooldown => "failover_no_cooldown",
            Self::ContextOverflow => "context_overflow",
            Self::TimedOut => "timed_out",
        }
    }
}

/// One candidate's step in a route explanation. A candidate can
/// appear more than once (demoted then attempted, blocked then
/// served after a wait pass): entries are chronological
/// decisions, not a per-candidate summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptExplanation {
    /// Full `provider/model` candidate id (a malformed member
    /// keeps its stored string).
    pub candidate: String,
    /// Provider half of the candidate id; `None` when the
    /// stored member is not a concrete `provider/model` id.
    pub provider: Option<String>,
    /// Upstream-model half of the candidate id; `None` when
    /// malformed.
    pub model: Option<String>,
    /// Position in the resolved chain (0-based). Side-endpoint
    /// capability removals keep their resolved position;
    /// eligible candidates are restamped after that gate, so a
    /// skipped entry's index can coincide with an eligible one.
    pub index: usize,
    pub outcome: AttemptOutcomeCode,
    /// HTTP status where one honestly exists: the upstream
    /// status for contacted attempts, the terminal class for
    /// malformed (404) / format mismatch (400) / budget block
    /// (429). `None` for blocked, skipped, demoted, and
    /// not-tried entries — no status was ever produced.
    pub status: Option<u16>,
    /// An upstream send was dispatched for this entry.
    pub contacted: bool,
    pub verdict: Option<VerdictCode>,
    /// Classifier-stated cooldown for a fallback verdict;
    /// `None` when the classifier stated none (health then
    /// applies its own default, which is not restated here).
    pub cooldown_ms: Option<u64>,
    /// Known time until a blocked candidate reopens, measured
    /// when the block was observed.
    pub blocked_for_ms: Option<u64>,
    /// Contacted upstream sends for this entry, same-candidate
    /// retries included (multi-key rotation inside one send
    /// counts as that send, like `max_attempts`).
    pub sends: u32,
    /// The opt-in per-member budget
    /// (`strategy.max_member_elapsed_ms` /
    /// `strategy.max_member_attempts`) was the binding
    /// constraint that ended this member's attempt earlier
    /// than the global bounds would have — the member
    /// deadline was reached, a retry sleep would have
    /// overrun it, or the per-member send cap refused a
    /// retry the table and global cap still allowed.
    /// Additive in the explanation JSON: serialized only
    /// when `true`, so trails without it are unchanged.
    pub member_budget_exhausted: bool,
}

/// The route explanation sink filled progressively by
/// [`Router::route_operation`]: present from entry, updated at
/// every decision, and complete on every return — success,
/// client error, terminal failure, and the early returns
/// (missing model, unknown model, empty combo, capability
/// gate, budget gate) alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteExplanation {
    /// Combo the chain came from; `None` for a direct
    /// `provider/model` request (and before resolution).
    pub combo: Option<String>,
    /// The combo's selection strategy when it is not the
    /// default fallback — today only round-robin (with its
    /// sticky batch). `None` for fallback combos, direct
    /// requests, and client `models[]` lists, so existing
    /// trails serialize byte-identically (additive in the
    /// explanation JSON, like `member_budget_exhausted`).
    pub combo_strategy: Option<ComboStrategy>,
    /// Resolved chain length, before capability/budget
    /// filtering removed or demoted anyone.
    pub chain_len: usize,
    /// `provider/model` that served; `None` when nothing did.
    pub served: Option<String>,
    /// Candidates passed over before the serving one — exactly
    /// [`Routed::fell_back_past`]. `None` when nothing served.
    pub fell_back_past: Option<usize>,
    /// Failover transitions: on success `fell_back_past`; on
    /// failure the distinct candidates passed over (failed,
    /// blocked, demoted, budget-skipped, malformed,
    /// format-refused, budget-blocked) minus the terminal one,
    /// floored at 0 — a single direct failure is 0 failovers,
    /// `a` 503 then `b` 503 is 1. Side-endpoint capability
    /// removals and not-tried remainders never count.
    pub failovers: usize,
    /// Chronological attempt entries, capped at
    /// [`MAX_EXPLAINED_ATTEMPTS`].
    pub attempts: Vec<AttemptExplanation>,
    /// Cache-aware session affinity disposition, when affinity
    /// was active for this request (chat surface, identity
    /// present, not a judge retry, not a cost-ladder combo).
    /// Codes and a count only — never the session identity or
    /// its hash. `None` when affinity did not engage.
    pub affinity: Option<AffinityExplanation>,
    /// Client deadline disposition (wave 72 batch B):
    /// present only when the client set
    /// `x-vibe-deadline-ms` — which bound produced the
    /// effective deadline (`client` / `operator` after
    /// clamping) and that effective bound in ms. Additive
    /// in the explanation JSON, so trails without a client
    /// deadline serialize byte-identically.
    pub deadline_source: Option<DeadlineSource>,
    pub deadline_ms: Option<u64>,
    /// The client deadline was the binding constraint that
    /// ended this walk without a serve: the deadline was
    /// reached mid-walk, an attempt was cut at it, or a
    /// retry sleep / blocked-candidate wait was refused
    /// because it would cross it. Only ever `true` when
    /// the client bound (not a clamped operator bound)
    /// applied, and cleared on a serve. The server books
    /// the `client_deadline_exhausted_total` counter from
    /// it on terminal errors; additive in the explanation
    /// JSON, serialized only when `true`.
    pub deadline_exhausted: bool,
    /// Entries were dropped at the cap; counts stay exact.
    pub truncated: bool,
}

impl RouteExplanation {
    fn new() -> Self {
        Self {
            combo: None,
            combo_strategy: None,
            chain_len: 0,
            served: None,
            fell_back_past: None,
            failovers: 0,
            attempts: Vec::new(),
            affinity: None,
            deadline_source: None,
            deadline_ms: None,
            deadline_exhausted: false,
            truncated: false,
        }
    }

    fn push(&mut self, entry: AttemptExplanation) {
        if self.attempts.len() >= MAX_EXPLAINED_ATTEMPTS {
            self.truncated = true;
            // Drop the least informative entry (earliest on
            // ties), not merely the earliest non-contacted:
            // a blocked favourite explains the route, a
            // not-tried tail entry does not.
            let pos = self
                .attempts
                .iter()
                .enumerate()
                .min_by_key(|(_, a)| a.outcome.truncation_rank())
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.attempts.remove(pos);
        }
        self.attempts.push(entry);
    }
}

/// Build one explanation entry for `cand` with the no-contact
/// defaults; callers override the fields their path knows.
fn explain_entry(cand: &Candidate, outcome: AttemptOutcomeCode) -> AttemptExplanation {
    let (provider, model) = match split_model(&cand.model) {
        Some((p, m)) => (Some(p.to_string()), Some(m.to_string())),
        None => (None, None),
    };
    AttemptExplanation {
        candidate: cand.model.clone(),
        provider,
        model,
        index: cand.index,
        outcome,
        status: None,
        contacted: false,
        verdict: None,
        cooldown_ms: None,
        blocked_for_ms: None,
        sends: 0,
        member_budget_exhausted: false,
    }
}

/// Milliseconds until `t`, saturating: a reopen in the past is
/// 0, never a wrapped figure.
fn ms_until(t: Instant) -> u64 {
    u64::try_from(t.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(u64::MAX)
}

/// A failed candidate attempt: the client-facing error plus the *upstream*
/// status that produced it, so the chain can surface an accurate terminal code
/// (429/401/403) rather than the router's 502/503 wrapper.
struct AttemptFailure {
    status: u16,
    // Boxed: unboxed it pushes the attempt result past
    // clippy's large-err bound (wave 81 batch A fields).
    err: Box<RouterError>,
    /// An upstream was actually contacted during this attempt.
    /// Local refusals (vanished provider, SSRF block, all keys
    /// cooling, missing secret) and pre-contact deadline/budget
    /// stops are not contact: they must not suppress the
    /// wait-and-retry pass for genuinely blocked members.
    contacted: bool,
    /// Known reopen instant for a no-contact block (all keys
    /// cooling, or an extra send refused by a full RPM window).
    /// Feeds the wait pass and `Retry-After` like a health
    /// cooldown.
    blocked_until: Option<Instant>,
    /// The daily-budget gate blocked this attempt before contact
    /// (paid candidate, cap reached mid-chain). Terminal
    /// selection surfaces it as `BudgetExceeded`, not a generic
    /// 429, when it is the best failure.
    budget: bool,
    /// Execution refused this candidate locally because the
    /// request requires Anthropic format and the candidate is not
    /// Anthropic-format. Terminal selection surfaces a chain of
    /// only such refusals as a 400, not a 503.
    format_mismatch: bool,
    /// The upstream refused because the request exceeds this
    /// candidate's context window (classifier verdict). The
    /// chain fails over preferring a larger stated window
    /// while one (or an unknown window) remains; with none
    /// left it is the honest terminal 400, like a client
    /// error.
    context_overflow: bool,
    /// Provider-scope quota verdict (wave 89 batch B),
    /// or an all-keys-cooling pool (wave 147 batch A):
    /// the provider cannot serve until this reopen, so
    /// the walk skips later same-provider siblings as
    /// blocked_cooldown without contacting them or
    /// charging the attempt cap. `None` for every
    /// other failure.
    quota_dead_reopen: Option<Instant>,
    /// The upstream's stated wait (`Retry-After` / reset hint)
    /// on a contacted error response, when it sent one.
    /// Terminal selection preserves it for the client.
    retry_after: Option<std::time::Duration>,
    /// The client deadline (`x-vibe-deadline-ms`, wave 72
    /// batch B) bound this attempt's end: it was cut at
    /// the deadline, never contacted because the deadline
    /// had passed, or its retry sleep was refused because
    /// the sleep would cross the deadline. Only when the
    /// client bound (not a clamped operator bound, not a
    /// per-member cap) is what bound it.
    deadline_exhausted: bool,
    /// The upstream's stated code/param/type on a contacted
    /// error response (wave 81 batch A), carried so terminal
    /// selection echoes the winner's fields, not defaults.
    upstream: Box<UpstreamErrorFields>,
    /// This attempt's explanation entry, built where the
    /// verdict/status/sends are known; the driver pushes it
    /// into the sink verbatim.
    // Boxed: the entry carries three owned strings and the
    // failure path is cold; unboxed it bloats every attempt
    // result past clippy's large-err bound.
    explanation: Box<AttemptExplanation>,
}

/// Per-attempt gate state resolved at route time: the canary
/// claim token from health reserve, and the request's stated
/// capability needs for execution-time re-validation.
#[derive(Clone)]
struct AttemptGate {
    claim: Option<u64>,
    /// In-flight ownership from the reservation (wave 83
    /// batch B): false for an ephemeral reservation, whose
    /// record/release must not decrement a sibling's entry.
    in_flight_owned: bool,
    /// RPM window generation of the slot booked by the reserve;
    /// the guard presents it on refund so a stale refund cannot
    /// decrement a later window.
    rpm_generation: Option<u64>,
    needs_tools: bool,
    has_image: bool,
    /// Effective data-policy requirement, carried into
    /// execution-time re-validation (see `UpstreamRequest`).
    data_policy_requirement: vibe_router_core::DataPolicyRequirement,
    /// Effective price ceiling, carried into execution-time
    /// re-validation (see `UpstreamRequest`).
    price_ceiling: vibe_router_core::PriceCeiling,
}

/// One failed attempt, reduced to what terminal-status selection
/// needs. `malformed` marks a stored combo member that is not a
/// concrete `provider/model` id (never contacted an upstream).
struct TerminalFailure {
    status: u16,
    detail: String,
    malformed: bool,
    /// Budget-blocked before contact (see `AttemptFailure`).
    budget: bool,
    /// Anthropic-format refusal (see `AttemptFailure`).
    format_mismatch: bool,
    /// Context-overflow refusal (see `AttemptFailure`): at the
    /// terminal verdict a still-blocked larger/unknown window
    /// outranks this 400 (wave 44 audit B2).
    context_overflow: bool,
    /// When the upstream's stated wait expires, resolved to an
    /// instant at record time so failover time already spent
    /// is not advertised twice.
    retry_after: Option<Instant>,
    /// The upstream's stated code/param/type (see
    /// `AttemptFailure`): the terminal winner keeps its own.
    upstream: UpstreamErrorFields,
}

/// How informative a terminal status is, most first: 429 (the
/// client can act: wait `Retry-After`), then 401/403 (the
/// operator can act: fix the credential), then 402 (the
/// operator can act: pay), then 504/408 (the upstream never
/// answered), then an explicit candidate-scoped 4xx refusal
/// (400 invalid/unknown model, 404 gone model, 413 context
/// overflow, or an operator-rule fallback 4xx — a generic
/// client 4xx stops the chain before terminal selection), then
/// everything else (502/503-class generic, empty/unusable, and
/// local ineligible refusals, where the last failure wins as
/// before). An explicit refusal must never be masked by a
/// later empty/generic/local fallback: it is the only verdict
/// that tells the client/operator what to fix. A malformed
/// member ranks below every real attempt — it only surfaces
/// when *every* attempt was malformed, as a 404.
/// Single-candidate chains are unaffected: the only failure is
/// trivially the best.
fn terminal_rank(f: &TerminalFailure) -> i32 {
    if f.malformed {
        return -1;
    }
    if f.budget || f.format_mismatch {
        // Above malformed, below every real upstream verdict: a
        // free candidate's actual failure is more informative
        // than a paid candidate the gate never let run, and a
        // format refusal (status 400) is a local ineligibility,
        // not an upstream's explicit refusal.
        return 0;
    }
    // Doubled scale: a stated wording verdict ranks
    // just below the same verdict stated as its own
    // status (wave 116 batch A).
    let status_rank = match f.status {
        429 => 10,
        401 | 403 => 8,
        402 => 6,
        504 | 408 => 4,
        // Wave 106 batch A: a 529 overload is an
        // explicit candidate refusal (Anthropic
        // `overloaded_error`), ranked with the explicit
        // 4xx refusals — ranked generic, a later
        // 502/503 replaced it as the terminal verdict
        // and masked the overload signal.
        529 => 2,
        400..=428 | 430..=499 => 2,
        _ => 0,
    };
    // Wave 116 batch A: a stated quota/auth/rate/
    // billing/overload verdict riding a generic
    // envelope (503 rate wording, 400 quota
    // wording, 503 auth wording) ranked by its
    // envelope alone, so a later generic failure
    // replaced it as the terminal verdict and
    // masked the actionable signal the in-stream
    // twin books as 429/401/402/529. The wording
    // verdict ranks just below its own status; a
    // content-only verdict states no such fault
    // and keeps its envelope rank.
    let wording_rank = if vibe_router_core::is_content_filter_only_wording(&f.detail) {
        0
    } else if vibe_router_core::is_quota_wording(&f.detail)
        || vibe_router_core::is_rate_limit_wording(&f.detail)
    {
        9
    } else if vibe_router_core::is_auth_wording(&f.detail)
        || vibe_router_core::is_permission_wording(&f.detail)
    {
        7
    } else if vibe_router_core::is_clear_account_wording(&f.detail)
        || vibe_router_core::is_account_billing_wording(&f.detail)
    {
        5
    } else if vibe_router_core::is_overloaded_wording(&f.detail) {
        2
    } else if vibe_router_core::transient_upstream_status(&f.detail) == Some(504) {
        // Wave 117 batch A: a stated timeout verdict
        // ranks just below its own 504 status, and a
        // stated transient verdict above a generic
        // failure, as the overload wording does.
        3
    } else if vibe_router_core::transient_upstream_status(&f.detail).is_some() {
        1
    } else {
        0
    };
    status_rank.max(wording_rank)
}

/// Fold one failure into the running terminal selection.
fn record_failure(
    best: &mut Option<TerminalFailure>,
    failures: &mut usize,
    all_malformed: &mut bool,
    all_format_mismatch: &mut bool,
    f: TerminalFailure,
) {
    *failures += 1;
    *all_malformed = *all_malformed && f.malformed;
    // A malformed member does not break an otherwise all-format
    // chain: it never could serve, so the format refusal of the
    // concrete members is still the actionable verdict (an
    // all-malformed chain is reported first, as 404).
    *all_format_mismatch = *all_format_mismatch && (f.format_mismatch || f.malformed);
    // The advertised wait is the earliest stated reopen
    // across real failures (wave 49 audit: only a 429 pair
    // merged, so two 504s advertised the longer first wait
    // and a stated 503 wait was lost when a later generic
    // failure replaced its detail). A retry at the earliest
    // reopen may reach the candidate that asked for it,
    // whatever status the terminal verdict carries.
    // Budget/format/malformed failures are neither sources
    // nor targets: their terminal arms do not advertise a
    // stated wait.
    let real = |x: &TerminalFailure| !x.budget && !x.format_mismatch && !x.malformed;
    let earliest_stated = [
        best.as_ref().filter(|b| real(b)),
        Some(&f).filter(|x| real(x)),
    ]
    .into_iter()
    .flatten()
    .filter_map(|x| x.retry_after)
    .min();
    let replace = match best {
        None => true,
        Some(b) => {
            let (new, old) = (terminal_rank(&f), terminal_rank(b));
            // Strictly more informative wins; among equally
            // uninformative (rank 0) failures the last one wins,
            // preserving the previous detail choice there — except
            // a budget block or a format refusal never replaces a
            // real rank-0 failure (a candidate that could serve
            // but failed is more informative than one that could
            // never serve this request), while a budget block does
            // replace a format refusal.
            new > old
                || (new == 0 && old == 0 && !f.budget && !f.format_mismatch)
                || (b.format_mismatch && f.budget)
        }
    };
    if replace {
        *best = Some(f);
    }
    if let Some(b) = best.as_mut() {
        if real(b) {
            b.retry_after = earliest_stated;
        }
    }
}

/// Whole seconds until `t`, rounded *up*, at least 1: flooring
/// 59.9s to 59 invites a retry 0.9s before the block lifts, and
/// a `Retry-After: 0` invites an immediate retry into it.
fn secs_until(t: Instant) -> u32 {
    let d = t.saturating_duration_since(Instant::now());
    let ceil = d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0));
    ceil.clamp(1, u64::from(u32::MAX)) as u32
}

/// `t + d`, saturating instead of panicking on overflow: a
/// config or upstream value near `Duration::MAX` must degrade
/// to "effectively never", not crash the request task. The
/// fallback cap (a year out) is beyond every real budget,
/// cooldown, and retry delay.
fn instant_plus(t: Instant, d: std::time::Duration) -> Instant {
    t.checked_add(d)
        .or_else(|| t.checked_add(std::time::Duration::from_secs(365 * 24 * 60 * 60)))
        .unwrap_or(t)
}

/// Judge-retry ordinal from the internal `_vibe_retry` marker:
/// `true`/`"true"`/`1`/`"1"` mean rotate by one (the original
/// boolean form), a larger number rotates by that many so
/// successive judge retries advance past candidate 2. Anything
/// else (absent, false, 0, garbage) means no rotation. The
/// marker is set only by the server from the `x-vibe-retry`
/// header; client body fields are neutralized there.
fn retry_ordinal(body: &serde_json::Value) -> usize {
    match body.get("_vibe_retry") {
        Some(serde_json::Value::Bool(true)) => 1,
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX)),
        Some(serde_json::Value::String(s)) => match s.trim() {
            "true" => 1,
            other => other.parse::<usize>().unwrap_or(0),
        },
        _ => 0,
    }
}

/// One request's affinity state, resolved at route entry and
/// finalized at whichever exit the route takes. The prior pin
/// is looked up once, before the capability/budget/latency
/// ordering; promotion is applied after those gates (affinity
/// never overrides capability or budget, and wins over
/// latency ordering — a warm prompt cache is worth more than
/// a faster cold prefill).
struct AffinityPlan {
    key: [u8; 16],
    source: AffinitySource,
    /// Pinned model from a previous request of this session.
    prior: Option<String>,
    /// The prior pin was in the resolved chain before any
    /// gate removed anyone.
    prior_in_chain: bool,
    /// The prior pin could not be honoured: budget-skipped,
    /// capability-demoted behind capable candidates, cooling
    /// down / rate limited, or locally blocked (all keys
    /// cooling). A merely-blocked pin is kept, not
    /// overwritten, when another candidate serves.
    prior_blocked: bool,
    /// The prior pin was contacted and failed this request.
    /// That overwrites the pin with whoever served: the
    /// session's cache home is demonstrably not serving.
    prior_contacted_failed: bool,
    /// Pre-promotion position, when promotion moved the pin.
    moved_from: Option<usize>,
    /// The neighbour a prefix pin was spilled behind this
    /// request (see the spill check at promotion). Only a
    /// serve by exactly this candidate reports `spilled`;
    /// if it fails and the pin serves, the outcome is the
    /// usual hit/promoted.
    spilled_to: Option<String>,
}

/// Prefix-herding spill bounds. A prefix pin is shared by
/// every session with the same stable prefix (one system
/// prompt can herd a whole fleet onto one model), unlike an
/// explicit session/cache-key pin, which never spills. The
/// pin must be carrying at least this many in-flight
/// attempts, and at least `4 * alt + 4`, before one request
/// in four (per-pin ticket) is diverted to the neighbour
/// behind it. The ratio keeps spill from merely moving the
/// herd, and the 1-in-4 bound keeps most traffic on the
/// warm cache even while herding persists.
const PREFIX_SPILL_MIN_IN_FLIGHT: u32 = 8;
const PREFIX_SPILL_ALT_MULTIPLIER: u64 = 4;
const PREFIX_SPILL_ALT_MARGIN: u64 = 4;
const PREFIX_SPILL_TICKET_MODULUS: u64 = 4;

impl AffinityPlan {
    fn outcome(&self, served: Option<&str>) -> AffinityOutcome {
        match &self.prior {
            None => AffinityOutcome::Miss,
            Some(prior) if served == Some(prior.as_str()) => {
                if self.moved_from.is_some() {
                    AffinityOutcome::Promoted
                } else {
                    AffinityOutcome::Hit
                }
            }
            // The spill neighbour served: load relief, pin
            // kept. Checked before blocked/failed — a spill
            // serve means the pin was never contacted.
            Some(_) if served.is_some() && self.spilled_to.as_deref() == served => {
                AffinityOutcome::Spilled
            }
            // The pin names a model no longer in this chain
            // (combo edited, direct request for another
            // model): no usable pin, like a miss.
            Some(_) if !self.prior_in_chain => AffinityOutcome::Miss,
            // Contacted and failed: never a hit/promoted,
            // however it was positioned (wave 37 audit).
            Some(_) if self.prior_contacted_failed => AffinityOutcome::Failed,
            Some(_) if self.prior_blocked => AffinityOutcome::Blocked,
            // The walk ended before the pin was reached
            // (attempt cap, deadline, an earlier tier
            // serving): the pin was not honoured and is
            // kept, like a blocked pin — never a hit.
            Some(_) => AffinityOutcome::Blocked,
        }
    }

    /// Whether a success by `served` (re)writes the pin:
    /// first record, the pin itself serving (refresh), a pin
    /// no longer in the chain, or a pin contacted and failed.
    /// Never when the pin was merely blocked — the session
    /// returns to it once it can serve again.
    fn should_record(&self, served: &str) -> bool {
        // A spill serve never re-pins: the original pin is
        // kept and refreshed (like a blocked pin), so the
        // herd returns to its warm cache as load eases.
        if self.spilled_to.as_deref() == Some(served) {
            return false;
        }
        match &self.prior {
            None => true,
            Some(prior) if prior == served => true,
            Some(_) if !self.prior_in_chain => true,
            Some(_) => self.prior_contacted_failed,
        }
    }
}

/// Parse the internal `_vibe_affinity` transport marker:
/// `"<hex32>:<source>:<tier>"` — the truncated session-key
/// hash, the identity source code (the explanation reports
/// it, and the driver sees nothing else of the request's
/// identity), and the effective model/combo the pin is
/// scoped to (which may itself contain colons, hence the
/// bounded split). Set only by the server after fingerprint
/// derivation; client-supplied fields are stripped at
/// ingress on every surface, and anything unparsable here
/// simply means affinity does not engage. The marker is
/// stripped from the upstream body in `attempt`, like
/// `_vibe_retry`, and is never logged.
fn affinity_marker(body: &serde_json::Value) -> Option<([u8; 16], AffinitySource)> {
    let raw = body.get("_vibe_affinity")?.as_str()?;
    let mut parts = raw.splitn(3, ':');
    let hex = parts.next()?;
    let source = AffinitySource::parse(parts.next()?)?;
    let tier = parts.next()?;
    if tier.is_empty() || hex.len() != 32 {
        return None;
    }
    let mut key = [0u8; 16];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some((key, source))
}

/// RAII owner of one attempt's RPM booking(s) and canary claim.
///
/// The initial reserve books one slot before the attempt runs.
/// That slot is *refundable* until a send is actually
/// dispatched to an upstream; each extra send (same-candidate
/// retry) books another refundable slot the same way. The
/// transport marks the pending send's [`ContactSignal`] at
/// dispatch time, so dropping the guard — local refusal,
/// deadline/budget stop before contact, or the whole `route()`
/// future being cancelled mid-await — refunds only a slot
/// whose send never dispatched, and neutrally releases a canary
/// claim no verdict was recorded for, instead of leaking the
/// slot (and stranding the probe until its lease) for a request
/// that never reached the provider. A disconnect *after*
/// dispatch never refunds: the upstream may already be
/// processing (and billing) that send, and refunding it would
/// bypass the per-model RPM limit. The refund also carries the
/// slot's window generation, so it cannot decrement a later
/// window's count. A recorded verdict (or a stream handed to
/// the pump, which owns the claim from there) clears the claim
/// release.
struct ReservationGuard<H: HealthView> {
    health: Arc<H>,
    candidate: Candidate,
    /// Window generation of the pending send's booked slot,
    /// while it is still refundable.
    refundable: Option<u64>,
    /// True when `refundable` is an extra send's slot
    /// (`charge_additional`), which refunds RPM-only: it never
    /// incremented the attempt's in-flight count, so its refund
    /// must not decrement it. False for the initial reserve.
    refundable_is_additional: bool,
    /// Dispatch signal of the pending send, set just before
    /// `execute` and marked by the transport at dispatch.
    contact: Option<ContactSignal>,
    claim: Option<u64>,
    release_claim: bool,
    /// True while this guard owns the attempt's health
    /// `in_flight` count: cleared when a verdict is recorded
    /// (the record decrements) or a stream is handed to the
    /// pump (its terminal/neutral path decrements). On drop
    /// with ownership still held — cancellation after dispatch,
    /// during the retry sleep — the count is released
    /// neutrally instead of leaking prune protection forever;
    /// the pre-dispatch initial-slot refund already decrements,
    /// so that path does not release twice.
    in_flight_owned: bool,
}

impl<H: HealthView> ReservationGuard<H> {
    /// The pending send contacted an upstream: its slot is spent.
    fn contacted(&mut self) {
        self.refundable = None;
    }
}

impl<H: HealthView> Drop for ReservationGuard<H> {
    fn drop(&mut self) {
        let mut in_flight_released = false;
        if let Some(generation) = self.refundable {
            let dispatched = self
                .contact
                .as_ref()
                .is_some_and(|signal| signal.is_contacted());
            if !dispatched {
                if self.refundable_is_additional {
                    self.health.refund_additional(&self.candidate, generation);
                } else {
                    // The initial-slot refund also releases the
                    // attempt's in-flight count.
                    self.health.refund_reservation_owned(
                        &self.candidate,
                        generation,
                        self.in_flight_owned,
                    );
                    in_flight_released = true;
                }
            }
        }
        // A stream pump behind the commit gate owns the
        // in-flight/claim release while the gate holds the
        // attempt uncommitted (wave 69 batch B): cancelling
        // the route future there drops the gate's receiver,
        // the pump abandons neutrally and releases both —
        // releasing here too would eat a sibling attempt's
        // in-flight count. The transport clears the flag when
        // the gate returns a failure, handing ownership back
        // to this guard / the verdict record.
        let pump_owns = self
            .contact
            .as_ref()
            .is_some_and(|signal| signal.pump_owns());
        if self.in_flight_owned && !in_flight_released && !pump_owns {
            self.health
                .release_in_flight_owned(&self.candidate, self.in_flight_owned);
        }
        if self.release_claim && !pump_owns {
            self.health.release_probe_claim(&self.candidate, self.claim);
        }
    }
}

/// The router. Generic over the concrete implementations the server wires in.
/// The loud refusal for a `models[]` list while the
/// operator opt-in is off, shared by the generating walk,
/// `count_tokens`, and (via the same wording) the server's
/// pre-cache check.
pub const MODEL_LIST_DISABLED_MESSAGE: &str =
    "`models`/`fallbacks` fallback lists are disabled by the operator      (`strategy.allow_client_model_lists` is off); send a single `model`,      or ask the operator to enable client model lists";

/// Resolve a client `models[]` list (wave 48 batch B): each
/// entry resolves exactly like a direct `model` request
/// (combo, alias, auto, or concrete `provider/model` — the
/// uniform-resolution default from the design doc), chains
/// concatenate in list order, deduplicated by concrete
/// candidate with first occurrence winning. Returns the
/// candidates plus each candidate's list-entry rank, the
/// segment boundary latency ordering / affinity promotion /
/// spill / provider sort must not cross (list order is the
/// client's stated ranking, stronger than a warm cache or a
/// measured-latency heuristic).
///
/// An entry that resolves to nothing is a loud 400 naming
/// it — silently skipping a typo'd fallback would hide
/// exactly the failure the list exists to survive (the
/// design doc's proposed default, matching unknown
/// `provider.only` slugs). No upstream is contacted.
fn resolve_model_list<R: ModelRegistry>(
    registry: &R,
    list: &vibe_router_core::ModelList,
) -> RouterResult<(Vec<Candidate>, std::collections::HashMap<String, usize>)> {
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut entry_rank: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (rank, entry) in list.entries().iter().enumerate() {
        let resolved = registry.resolve(entry).map_err(|err| match err {
            RouterError::ModelNotFound { detail, .. } => RouterError::BadRequest(format!(
                "`models[{rank}]` entry `{entry}` does not resolve: {detail}"
            )),
            other => other,
        })?;
        let chain = resolved.into_candidates();
        if chain.is_empty() {
            return Err(RouterError::BadRequest(format!(
                "`models[{rank}]` entry `{entry}` does not resolve: combo is empty"
            )));
        }
        for mut cand in chain {
            if entry_rank.contains_key(&cand.model) {
                continue;
            }
            entry_rank.insert(cand.model.clone(), rank);
            // Global position in the concatenated chain
            // (wave 63 audit): each entry resolves with its
            // own per-entry indices (direct entries all at
            // 0), and `fell_back_past` accounting compares
            // candidate indices — colliding indices would
            // undercount candidates passed over.
            cand.index = candidates.len();
            candidates.push(cand);
        }
    }
    Ok((candidates, entry_rank))
}

/// Recognise a round-robin combo chain: every candidate
/// came from the same combo and carries the same round-robin
/// strategy. Returns `(combo, members in declared order,
/// sticky_limit)`. Anything else — direct request, fallback
/// combo, generated auto chain, a client `models[]`
/// concatenation mixing entries — is `None` and keeps
/// exactly its existing ordering. (The driver additionally
/// requires the chain to come from a single combo request,
/// not a `models[]` list whose sole entry is a round-robin
/// combo: list order is the client's stated ranking, and
/// rotation inside one entry of it is not defined.)
fn round_robin_chain(candidates: &[Candidate]) -> Option<(String, Vec<String>, u32)> {
    let first = candidates.first()?;
    let combo = first.combo.clone()?;
    let sticky_limit = first.strategy.sticky_limit()?;
    if candidates
        .iter()
        .any(|c| c.combo.as_deref() != Some(combo.as_str()) || c.strategy != first.strategy)
    {
        return None;
    }
    // Duplicate stored members dedupe order-preserving
    // (wave 52 audit): a combo declaring [a, a, b] rotates
    // over [a, b] — advancing past `a` must land on `b`,
    // not on the second `a` slot, and the cursor member
    // list the store advances over names each member once.
    let mut members: Vec<String> = Vec::new();
    for cand in candidates {
        if !members.contains(&cand.model) {
            members.push(cand.model.clone());
        }
    }
    Some((combo, members, sticky_limit))
}

/// Drop duplicate candidates order-preserving (first
/// occurrence wins). Applied to a round-robin chain before
/// rotation (wave 52 audit): the deduped member list
/// `round_robin_chain` returns indexes rotation, so the
/// candidate chain it rotates must name each member once
/// too — otherwise `rotate_left` by a deduped index lands
/// on a duplicate slot and the same member serves again.
fn dedupe_candidates(candidates: &mut Vec<Candidate>) {
    let mut seen: Vec<String> = Vec::new();
    candidates.retain(|cand| {
        if seen.contains(&cand.model) {
            false
        } else {
            seen.push(cand.model.clone());
            true
        }
    });
}

pub struct Router<R, H, C, U>
where
    R: ModelRegistry,
    H: HealthView,
    C: ErrorClassifier,
    U: UpstreamClient,
{
    registry: Arc<R>,
    health: Arc<H>,
    classifier: Arc<C>,
    upstream: Arc<U>,
    policy: Policy,
    budget: Arc<dyn BudgetGate>,
    /// Session-affinity pins, shared across router
    /// generations by the server. `None` = affinity never
    /// engages (no store wired).
    affinity: Option<Arc<AffinityStore>>,
    /// Round-robin combo cursors. Unlike affinity (an
    /// operator opt-in needing a wired store), a round-robin
    /// combo is its own opt-in stated on the candidates, so
    /// a fresh store exists by default; the server replaces
    /// it with one shared across router generations so a
    /// config reload keeps rotation position.
    rotation: Arc<ComboRotationStore>,
}

impl<R, H, C, U> Router<R, H, C, U>
where
    R: ModelRegistry,
    H: HealthView,
    C: ErrorClassifier,
    U: UpstreamClient,
{
    pub fn new(
        registry: Arc<R>,
        health: Arc<H>,
        classifier: Arc<C>,
        upstream: Arc<U>,
        policy: Policy,
    ) -> Self {
        Self {
            registry,
            health,
            classifier,
            upstream,
            policy,
            budget: Arc::new(NoBudget),
            affinity: None,
            rotation: Arc::new(ComboRotationStore::new()),
        }
    }

    /// Wire the daily-budget gate (server-owned spend cache). Without
    /// one, routing is unrestricted — the pre-budget behaviour.
    pub fn with_budget_gate(mut self, budget: Arc<dyn BudgetGate>) -> Self {
        self.budget = budget;
        self
    }

    /// Wire the session-affinity store (server-owned, shared
    /// across config reloads). Without one, the internal
    /// affinity marker is ignored and routing is exactly the
    /// pre-affinity behaviour.
    pub fn with_affinity_store(mut self, store: Arc<AffinityStore>) -> Self {
        self.affinity = Some(store);
        self
    }

    /// Wire the round-robin rotation store (server-owned,
    /// shared across config reloads). Without one, this
    /// router generation rotates from a fresh store —
    /// correct, but a reload would restart rotation at the
    /// first member.
    pub fn with_rotation_store(mut self, store: Arc<ComboRotationStore>) -> Self {
        self.rotation = store;
        self
    }

    /// The rotation store this generation reads/writes.
    pub fn rotation_store(&self) -> &Arc<ComboRotationStore> {
        &self.rotation
    }

    pub fn health(&self) -> &Arc<H> {
        &self.health
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Whether this generation latency-orders combo candidates
    /// per request. The cache layer reads it from the same
    /// router snapshot it routes through, so cache and driver
    /// can never disagree across a config reload.
    pub fn combo_latency_ordering(&self) -> bool {
        self.policy.combo_latency_ordering
    }

    /// Count input tokens for an Anthropic-shaped body
    /// (`POST /v1/messages/count_tokens`, wave 44).
    ///
    /// Selection is the head of the existing candidate chain
    /// that is not known dead (wave 90 batch B: a
    /// cooldown-blocked or credential-dead head is skipped
    /// in chain order, RPM alone does not skip, and an
    /// all-blocked chain estimates locally with zero
    /// contact),
    /// for the requested model/alias/combo — the candidate a
    /// generating request would try first — after the
    /// data-policy eligibility gate (a native forward sends
    /// the prompt upstream, so an ineligible candidate must
    /// never receive it; the operator floor in the policy is
    /// tightened by `data_policy_requirement`, the per-request
    /// header the server resolved). Nothing else about
    /// routing engages: no health reserve, no cooldown or
    /// RPM booking, no daily-budget or price-ceiling gate, no
    /// affinity, no usage/cost record — a count is advisory
    /// and must not move any state a generating request
    /// would. (The transport likewise suppresses key cooling
    /// and observed-limit recording for this operation.)
    ///
    /// An Anthropic-dialect selected candidate counts
    /// natively: the body forwards verbatim (model id
    /// rewritten to the upstream id, `anthropic-beta` and
    /// `anthropic-version` carried) and its `input_tokens`
    /// returns as-is. Any
    /// other dialect — or a native count that fails for a
    /// non-client reason (endpoint unsupported, rate limit,
    /// upstream/transport failure) — answers the local
    /// estimate instead: the wave-42/43 context estimator
    /// over `system` + `messages` + `tools`, media payloads
    /// at their flat allowance, no output reserve. It is an
    /// estimate, never a count, and the response shape stays
    /// Anthropic's `{"input_tokens": N}` either way (the
    /// server marks native vs estimate in a header). A
    /// `allow_native` is false when guardrails apply: a
    /// native forward would send the prompt upstream
    /// unscanned/unredacted, so the count estimates locally
    /// instead (the generating path still scans). A
    /// native client error (400/413: the request itself is
    /// invalid or too large) passes through verbatim —
    /// estimating over it would hide a request the
    /// generating call would refuse.
    ///
    /// The client's provider preference (wave 45) applies to
    /// selection exactly as on a generating request, after
    /// the data-policy gate: a native count sends the prompt
    /// upstream, so `only`/`ignore` must bind who may receive
    /// it and `order` picks the head — never silently
    /// stripped (wave 46 audit). Unknown `only`/`order`
    /// slugs and an empty remainder are loud 400s. `sort`
    /// (wave 47) orders within each (demotion-tier, explicit
    /// order-rank, list-entry-rank) segment before the head
    /// is picked; without a sort, combo latency ordering
    /// orders the same segments by measured p50 (wave 51
    /// audit), cost ladders exempt as in the walk. A
    /// round-robin combo's head starts at its rotation
    /// cursor (pure read — a count records no success) and
    /// is latency-exempt, as in the walk.
    /// Selection then mirrors the generating
    /// walk's head-shaping stages (wave 50 audit: it diverged
    /// here): `require_parameters` excludes a candidate
    /// stated incapable of any judged parameter — tools,
    /// image content, explicit effort (the Anthropic
    /// `thinking` / `output_config.effort` spellings, mapped
    /// as the translator maps them, beside the canonical
    /// spelling), `response_format` expressibility (beside
    /// `output_config.format`), and stated context vs the
    /// estimate — and an empty remainder under
    /// `require_parameters` is a loud 400, not a silent local
    /// estimate. Without it, the capability and context
    /// partitions still demote stated-incapable /
    /// stated-too-small candidates behind capable / fitting
    /// ones (all-incapable / all-too-small keeps the original
    /// order), so the count head is the generating head. A
    /// `models[]` list (wave 48, operator
    /// opt-in) concatenates each entry's chain exactly as
    /// the generating walk does, so the selected head is the
    /// candidate a generating request would try first.
    pub async fn count_tokens(
        &self,
        body: serde_json::Value,
        anthropic_beta: Option<String>,
        data_policy_requirement: vibe_router_core::DataPolicyRequirement,
        allow_native: bool,
        provider_pref: Option<vibe_router_core::ProviderPreference>,
        model_list: Option<vibe_router_core::ModelList>,
    ) -> RouterResult<CountTokensOutcome> {
        self.count_tokens_traced(
            body,
            anthropic_beta,
            None,
            None,
            data_policy_requirement,
            allow_native,
            provider_pref,
            model_list,
            None,
            None,
            0,
        )
        .await
    }

    /// [`Self::count_tokens`] with the client's validated
    /// W3C trace context (wave 71 batch B): a native count
    /// forward carries the same outbound `traceparent` /
    /// `tracestate` a generating request would. Still books
    /// nothing — the trace id is propagated, not recorded.
    /// `retry_ordinal` is the judge-retry rotation (wave
    /// 78 batch B): applied to the fully ordered eligible
    /// chain exactly as the generating walk rotates it, so
    /// the count head is the candidate a generating retry
    /// call would try first.
    #[allow(clippy::too_many_arguments)]
    pub async fn count_tokens_traced(
        &self,
        body: serde_json::Value,
        anthropic_beta: Option<String>,
        anthropic_version: Option<String>,
        openai_beta: Option<String>,
        data_policy_requirement: vibe_router_core::DataPolicyRequirement,
        allow_native: bool,
        provider_pref: Option<vibe_router_core::ProviderPreference>,
        model_list: Option<vibe_router_core::ModelList>,
        trace: Option<TraceContext>,
        deadline: Option<ClientDeadline>,
        retry_ordinal: usize,
    ) -> RouterResult<CountTokensOutcome> {
        let requested = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if requested.is_empty() {
            return Err(RouterError::BadRequest("missing `model` field".to_string()));
        }
        // A `models[]` list (wave 48) selects from the same
        // concatenated chain a generating request would walk,
        // under the same operator opt-in: the head after the
        // gates below is the candidate that would try first.
        // Unknown entries are the same loud 400 as on the
        // generating path, before any native forward.
        let (candidates, entry_rank) = match &model_list {
            Some(list) => {
                if !self.policy.allow_client_model_lists {
                    return Err(RouterError::BadRequest(
                        MODEL_LIST_DISABLED_MESSAGE.to_string(),
                    ));
                }
                resolve_model_list(&*self.registry, list)?
            }
            None => (
                self.registry.resolve(&requested)?.into_candidates(),
                std::collections::HashMap::new(),
            ),
        };
        // `provider.data_collection: "deny"` / `zdr: true`
        // (wave 49 batch B) tighten selection exactly as on a
        // generating request: a native count sends the prompt
        // upstream, so it must never land on a candidate the
        // client ruled out — an empty remainder estimates
        // locally below instead of forwarding.
        let pref_requirement = provider_pref
            .as_ref()
            .map(|pref| pref.data_policy_requirement())
            .unwrap_or_default();
        let requirement = self
            .policy
            .data_policy_requirement
            .tightened(&data_policy_requirement)
            .tightened(&pref_requirement);
        // Round-robin rotation is the generating walk's base
        // order, so the count head starts from the same
        // cursor member. Pure read: a count never moves
        // rotation state (no success is recorded here).
        let mut candidates = candidates;
        let round_robin = if model_list.is_none() {
            round_robin_chain(&candidates)
        } else {
            None
        };
        if let Some((combo, members, _)) = &round_robin {
            dedupe_candidates(&mut candidates);
            let start = self.rotation.start_index(combo, members);
            if start > 0 {
                candidates.rotate_left(start);
            }
        }
        // Head of chain after data-policy eligibility; a
        // malformed member (no `provider/model` slash) can
        // never be contacted and is passed over like the
        // driver's walk passes it. The provider preference
        // then narrows/reorders the eligible set, as in the
        // generating walk.
        let eligible: Vec<Candidate> = candidates
            .into_iter()
            .filter(|cand| {
                split_model(&cand.model).is_some()
                    && requirement.check(cand.data_policy.as_deref()).is_ok()
            })
            .collect();
        let mut eligible = match &provider_pref {
            Some(pref) => pref
                .apply(eligible, |cand| {
                    cand.model.split('/').next().unwrap_or(&cand.model)
                })
                .map(|(kept, _skipped)| kept)
                .map_err(|detail| {
                    // Replay-pending preference verdict
                    // (wave 128 batch B, the count twin of
                    // wave 127): the generating walk
                    // answers retryable 503 while the
                    // catalog replay may still register
                    // the named provider (or a further
                    // chain member); flattening the same
                    // refusal to a terminal 400 here told
                    // the count client the preference was
                    // wrong moments before it landed. The
                    // terminal 400 returns once the replay
                    // lands.
                    if self.registry.catalog_replay_pending() {
                        RouterError::AllUnavailable {
                            requested: requested.clone(),
                            detail: format!(
                                "{detail}; remote catalog replay is still pending, \
                                 so the named provider may register momentarily — \
                                 retry shortly"
                            ),
                            retry_after_secs: Some(1),
                            upstream: Box::default(),
                        }
                    } else {
                        RouterError::BadRequest(detail)
                    }
                })?,
            None => eligible,
        };
        // Head-shaping stages, in the generating walk's
        // order (wave 50 audit M3): require-parameters
        // exclusion, capability partition, context
        // partition, then sort inside demotion tiers. The
        // count head must be the candidate a generating
        // request would try first — a native count sends
        // the prompt to that candidate.
        let needs_tools = request_needs_tools(&body);
        let has_image = request_has_image(&body);
        if let Some(pref) = &provider_pref {
            if pref.require_parameters == Some(true) {
                let effort = count_explicit_effort(&body);
                let needed = estimated_request_tokens(&body);
                // (tools, vision, effort, response_format, context)
                let total = eligible.len();
                let mut counts = [0usize; 5];
                eligible.retain(|cand| {
                    let mut reasons = [false; 5];
                    reasons[0] = needs_tools && cand.supports_tools == Some(false);
                    reasons[1] = has_image && cand.supports_vision == Some(false);
                    reasons[2] = effort.as_ref().is_some_and(|effort| {
                        cand.effort_levels
                            .as_ref()
                            .is_some_and(|levels| !levels.iter().any(|level| level == effort))
                    });
                    reasons[3] = count_response_format_inexpressible(
                        &body,
                        self.registry.candidate_format(cand),
                    );
                    reasons[4] = cand
                        .context_length
                        .is_some_and(|window| u64::from(window) < needed);
                    if reasons.iter().any(|r| *r) {
                        for (count, reason) in counts.iter_mut().zip(reasons) {
                            *count += usize::from(reason);
                        }
                        false
                    } else {
                        true
                    }
                });
                if eligible.is_empty() && total > 0 {
                    return Err(RouterError::BadRequest(format!(
                        "`provider.require_parameters` excludes every eligible candidate: \
                         {total} excluded by stated metadata (tools {}, vision {}, \
                         reasoning_effort {}, response_format {}, context {}); unknown \
                         metadata is kept, so declare the capability/effort levels on a \
                         candidate that can honor the request, or drop \
                         `require_parameters`",
                        counts[0], counts[1], counts[2], counts[3], counts[4],
                    )));
                }
            }
        }
        // Modality proven-capability partition (wave 68
        // batch B), before the capability/context partitions
        // as in the generating walk: candidates whose stated
        // capabilities prove every modality the body carries
        // (pdf / audio_input / video_input) go first;
        // unproven candidates demote behind them, nobody is
        // excluded, and no proven candidate (or all proven)
        // leaves the order unchanged — absence of a stated
        // capability is unknown, never incapability.
        let required_modalities = request_required_modalities(&body);
        let mut modality_demoted_active = false;
        if !required_modalities.is_empty() {
            let proven = |c: &Candidate| modality_proven(c, &required_modalities);
            let (proven_cands, unproven): (Vec<Candidate>, Vec<Candidate>) =
                eligible.into_iter().partition(|c| proven(c));
            if proven_cands.is_empty() || unproven.is_empty() {
                eligible = proven_cands.into_iter().chain(unproven).collect();
            } else {
                modality_demoted_active = true;
                eligible = proven_cands.into_iter().chain(unproven).collect();
            }
        }
        // Capability partition: stated-incapable candidates
        // demote behind capable ones (all-incapable keeps
        // the original order), as in the generating walk.
        let mut capability_demoted_active = false;
        if needs_tools || has_image {
            let incapable = |c: &Candidate| {
                (needs_tools && c.supports_tools == Some(false))
                    || (has_image && c.supports_vision == Some(false))
            };
            let (capable, demoted): (Vec<Candidate>, Vec<Candidate>) =
                eligible.into_iter().partition(|c| !incapable(c));
            if capable.is_empty() {
                eligible = demoted;
            } else {
                capability_demoted_active = !demoted.is_empty();
                eligible = capable.into_iter().chain(demoted).collect();
            }
        }
        // Context partition: stated-too-small candidates
        // demote behind fitting ones (all-too-small keeps
        // the original order), as in the generating walk.
        let mut context_needed: Option<u64> = None;
        {
            let needed = estimated_request_tokens(&body);
            let too_small = |c: &Candidate| {
                c.context_length
                    .is_some_and(|window| u64::from(window) < needed)
            };
            if eligible.iter().any(&too_small) {
                let (fits, demoted): (Vec<Candidate>, Vec<Candidate>) =
                    eligible.into_iter().partition(|c| !too_small(c));
                if fits.is_empty() {
                    eligible = demoted;
                } else {
                    context_needed = Some(needed);
                    eligible = fits.into_iter().chain(demoted).collect();
                }
            }
        }
        // Ordering stage, as in the generating walk: an
        // explicit `provider.sort` orders each segment by
        // stated data and replaces measured-latency ordering;
        // without a sort, combo latency ordering (when the
        // operator enabled it) orders each segment by
        // measured p50 — the count head must be the candidate
        // a generating request would try first (wave 51
        // audit: latency ordering was missing here, so a
        // native count sent the prompt to the stored head
        // the walk would have tried later). The cost ladders
        // `auto/cheap` / `auto/tiered` are latency-exempt in
        // both walks. A multi-candidate remainder only ever
        // comes from a chain/list, so the generating walk's
        // `is_chain` condition is implied by `len() > 1`.
        let pref_sort = provider_pref.as_ref().and_then(|pref| pref.sort);
        let pref_latency = provider_pref
            .as_ref()
            .and_then(|pref| pref.preferred_max_latency_p50_ms);
        let pref_throughput = provider_pref
            .as_ref()
            .and_then(|pref| pref.preferred_min_throughput_p50_tps_milli);
        // Round-robin combos are latency-exempt in the walk,
        // so they are here too — the count head must be the
        // candidate the walk would try first.
        let latency_exempt = round_robin.is_some()
            || eligible
                .iter()
                .any(|c| matches!(c.combo.as_deref(), Some("auto/cheap" | "auto/tiered")));
        if eligible.len() > 1
            && (pref_sort.is_some()
                || pref_latency.is_some()
                || pref_throughput.is_some()
                || (self.policy.combo_latency_ordering && !latency_exempt))
        {
            // Order within (demotion-tier, explicit
            // order-rank, models[] entry-rank) segments, as
            // in the generating walk (wave 49 audit: the
            // entry rank was discarded here; wave 50: the
            // demotion tier was too, so sort re-promoted a
            // demoted candidate to the count head).
            let tier_rank = |c: &Candidate| -> u8 {
                let too_small = context_needed.is_some_and(|needed| {
                    c.context_length
                        .is_some_and(|window| u64::from(window) < needed)
                });
                let incapable = capability_demoted_active
                    && ((needs_tools && c.supports_tools == Some(false))
                        || (has_image && c.supports_vision == Some(false)));
                let modality_unproven =
                    modality_demoted_active && !modality_proven(c, &required_modalities);
                u8::from(too_small) * 4 + u8::from(incapable) * 2 + u8::from(modality_unproven)
            };
            let pref_order: &[String] = provider_pref
                .as_ref()
                .map(|pref| pref.order.as_slice())
                .unwrap_or(&[]);
            let order_rank = |c: &Candidate| -> (u8, usize, usize) {
                let slug = c.model.split('/').next().unwrap_or(&c.model);
                (
                    tier_rank(c),
                    pref_order
                        .iter()
                        .position(|s| s == slug)
                        .unwrap_or(usize::MAX),
                    entry_rank.get(&c.model).copied().unwrap_or(0),
                )
            };
            let stats = |model: &str| self.registry.measured_stats(model);
            let order_segment = |segment: Vec<Candidate>| {
                // As in the generating walk: sort replaces
                // measured ordering; a stated latency ceiling
                // then tiers the segment (meets / unknown /
                // misses) without excluding anyone.
                let segment = match pref_sort {
                    Some(sort) => vibe_router_core::sort_candidates(sort, segment, stats),
                    None if self.policy.combo_latency_ordering && !latency_exempt => {
                        order_by_measured_latency(segment, stats)
                    }
                    None => segment,
                };
                let segment = match pref_latency {
                    Some(ceiling) => {
                        vibe_router_core::apply_preferred_max_latency(ceiling, segment)
                    }
                    None => segment,
                };
                match pref_throughput {
                    Some(floor) => {
                        vibe_router_core::apply_preferred_min_throughput(floor, segment, stats)
                    }
                    None => segment,
                }
            };
            let mut ordered: Vec<Candidate> = Vec::with_capacity(eligible.len());
            let mut segment: Vec<Candidate> = Vec::new();
            let mut segment_rank: Option<(u8, usize, usize)> = None;
            for cand in eligible {
                let rank = order_rank(&cand);
                if segment_rank.is_some_and(|r| r != rank) {
                    ordered.extend(order_segment(std::mem::take(&mut segment)));
                }
                segment_rank = Some(rank);
                segment.push(cand);
            }
            ordered.extend(order_segment(segment));
            eligible = ordered;
        }
        // Judge-retry rotation, as in the generating walk:
        // rotate the ordered chain by the ordinal
        // (wrapping) before the head is picked.
        if retry_ordinal > 0 && eligible.len() > 1 {
            let shift = retry_ordinal % eligible.len();
            eligible.rotate_left(shift);
        }
        // Beta/version drops on a local estimate (wave 87
        // batch A; `anthropic-version` mirrors, wave 89
        // batch A): none of them shapes the estimate, and
        // `openai-beta` is dropped on a native count too
        // (never an OpenAI-format forward). Wave 97 batch
        // C: body fields the estimate never reads join
        // them — an unknown top-level field or an
        // Anthropic-only known field vanished silently
        // here while the same body on `/v1/messages`
        // refuses this candidate by name, so the count
        // described a request that can never be sent.
        let body_dropped = count_estimate_dropped_fields(&body);
        let mut estimate_dropped: Vec<String> = Vec::new();
        if anthropic_beta.is_some() {
            estimate_dropped.push("anthropic-beta".to_string());
        }
        if anthropic_version.is_some() {
            estimate_dropped.push("anthropic-version".to_string());
        }
        if openai_beta.is_some() {
            estimate_dropped.push("openai-beta".to_string());
        }
        estimate_dropped.extend(body_dropped.iter().cloned());
        let estimate_dropped = cap_count_dropped_fields(estimate_dropped, false);
        if eligible.is_empty() {
            // No eligible candidate: estimate locally without
            // sending the prompt anywhere. The count still
            // describes the requested model; privacy and
            // availability both beat a native count here.
            return Ok(CountTokensOutcome::Counted {
                input_tokens: estimate_count_tokens(&body),
                native: false,
                candidate: requested,
                dropped_fields: estimate_dropped,
            });
        }
        // Known-dead skip (wave 90 batch B): the head used
        // to receive the native forward even when health
        // knew it dead (provider/model/circuit cooling) or
        // its whole key pool was cooling/unresolvable,
        // every call, never failing over — the generating
        // walk would not contact it either. Walk the
        // eligible chain in order to the first candidate
        // that is not cooldown-blocked and whose credential
        // can serve; RPM alone does not skip (owner call:
        // a count books no RPM slot, pacing is not a dead
        // route). All blocked estimates locally with zero
        // contact. Peeks book nothing, as before.
        // Credential verdicts cache per provider for this
        // call. Non-parking form (wave 101 batch B): a
        // cold file-secret verdict used to condvar-park
        // this tokio worker up to 2s per distinct
        // provider; now it answers not-proven-servable
        // (skip/estimate this once) while the background
        // refresh lands for the next count.
        let mut credential_cache: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();
        let head_model = eligible[0].model.clone();
        let selected = eligible.into_iter().find(|cand| {
            if self.health.peek_cooldown(cand).is_some() {
                return false;
            }
            let provider_id = cand.model.split('/').next().unwrap_or(&cand.model);
            *credential_cache
                .entry(provider_id.to_string())
                .or_insert_with(|| self.registry.credential_servable_nonblocking(cand))
        });
        let Some(selected) = selected else {
            return Ok(CountTokensOutcome::Counted {
                input_tokens: estimate_count_tokens(&body),
                native: false,
                candidate: head_model,
                dropped_fields: estimate_dropped,
            });
        };
        let estimate =
            |native_candidate: &Candidate, dropped_fields: Vec<String>| -> CountTokensOutcome {
                CountTokensOutcome::Counted {
                    input_tokens: estimate_count_tokens(&body),
                    native: false,
                    candidate: native_candidate.model.clone(),
                    dropped_fields,
                }
            };
        if !allow_native
            || self.registry.candidate_format(&selected)
                != Some(vibe_router_core::WireFormat::Anthropic)
        {
            return Ok(estimate(&selected, estimate_dropped));
        }
        let (provider_id, upstream_model) =
            split_model(&selected.model).expect("selected candidate is concrete");
        let mut forward = body.clone();
        // Router-internal `_vibe_*` markers never forward
        // on a native count, at any depth (wave 87 batch
        // A: only the top level was stripped at ingress,
        // so a marker nested in a message, tool, or
        // metadata object rode verbatim to the Anthropic
        // upstream). The estimate still reads the
        // client's body whole.
        strip_vibe_markers(&mut forward);
        forward["model"] = serde_json::Value::String(upstream_model.to_string());
        // Wave 84 batch A: the count endpoint's schema has
        // no generation fields, and router metadata tags
        // are not Anthropic metadata. Strip both on the
        // forwarded clone only; the local estimate still
        // reads the client's body whole.
        if let Some(obj) = forward.as_object_mut() {
            for field in [
                "max_tokens",
                "max_completion_tokens",
                "stream",
                "temperature",
                "top_p",
                "top_k",
                "stop_sequences",
            ] {
                obj.remove(field);
            }
            let user_id = obj
                .get("metadata")
                .and_then(|metadata| metadata.get("user_id"))
                .cloned();
            match user_id {
                Some(user_id) => {
                    obj.insert(
                        "metadata".to_string(),
                        serde_json::json!({"user_id": user_id}),
                    );
                }
                None => {
                    obj.remove("metadata");
                }
            }
        }
        // Client deadline (wave 72 batch B): the native
        // count forward is bounded by the same effective
        // bound a generating request would route under —
        // tighten-only, resolved at ingress. A count cut
        // at the deadline falls back to the local estimate
        // like any other native-count failure (the count
        // is advisory; it never terminally exhausts).
        // Per-member cap (wave 98 batch B): this forward
        // was the one upstream send outside
        // `max_member_elapsed` (default 30s), so a hung
        // Anthropic head held the count for the whole
        // request budget / connect timeout while the
        // local estimate alternative sat ready. The
        // estimate is always an alternative here, so the
        // cap always binds when set; `0`/absent in config
        // already resolved to `None` (explicit disable).
        let budget = deadline.map_or(self.policy.request_budget, |d| {
            std::time::Duration::from_millis(d.effective_ms())
        });
        let budget = match self.policy.max_member_elapsed {
            Some(cap) => budget.min(cap),
            None => budget,
        };
        let deadline = instant_plus(Instant::now(), budget);
        let count_started = Instant::now();
        let response = self
            .upstream
            .execute(UpstreamRequest {
                provider_id: provider_id.to_string(),
                model: upstream_model.to_string(),
                body: forward,
                stream: false,
                operation: UpstreamOperation::CountTokens,
                multipart: None,
                connect_timeout: self.policy.connect_timeout,
                first_chunk_timeout: self.policy.first_chunk_timeout,
                chunk_stall_timeout: self.policy.chunk_stall_timeout,
                deadline: Some(deadline),
                stream_total_timeout: None,
                probe_claim: None,
                in_flight_owned: false,
                require_free: false,
                // Generated free-only chain (wave 92 batch
                // A): the count prompt obeys the same
                // execution-time unmetered revalidation as
                // a generating request.
                require_unmetered: selected.require_unmetered,
                require_tools: false,
                require_vision: false,
                // Re-validated at execution like a generating
                // request: a generation swap must not send the
                // prompt to a now-ineligible provider.
                data_policy_requirement: requirement,
                price_ceiling: vibe_router_core::PriceCeiling::default(),
                anthropic_beta,
                anthropic_version,
                // A count never forwards to an OpenAI-format
                // upstream; the server signals the drop.
                openai_beta: None,
                traceparent: trace.as_ref().map(|t| t.outbound_traceparent()),
                tracestate: trace
                    .as_ref()
                    .and_then(|t| t.tracestate().map(str::to_string)),
                require_anthropic_format: true,
                anthropic_only_reason: None,
                prewarm: false,
                contact: ContactSignal::new(),
                ttft: vibe_router_core::TtftSignal::new(),
                // count_tokens is not charged against the
                // attempt caps; only the asymmetric failure
                // verdicts below record health (wave 93).
                send_budget: None,
                health_model: selected
                    .health_provider
                    .as_ref()
                    .map(|_| selected.health_key().into_owned()),
            })
            .await;
        // The transport's dropped list on the native
        // attempt (a differing beta pin) plus the
        // `openai-beta` a count never carries.
        let mut native_dropped = match &response {
            UpstreamResponse::Json { dropped_fields, .. }
            | UpstreamResponse::Stream { dropped_fields, .. } => dropped_fields.clone(),
            UpstreamResponse::Binary(_) | UpstreamResponse::Transport(_) => Vec::new(),
        };
        if openai_beta.is_some() && !native_dropped.iter().any(|f| f == "openai-beta") {
            native_dropped.push("openai-beta".to_string());
            native_dropped.sort();
        }
        // Asymmetric failure recording (wave 93 batch A
        // finding 5, clearly-correct slice): a native
        // count that met a pool-less generic 401/403, a
        // dead 404/410, or a 429/quota verdict records
        // that failure verdict against the model, so the
        // known-dead head is skipped next time instead of
        // re-contacted by every count. Success records
        // nothing (a count proves no chat serve), pooled
        // generic auth records nothing at model scope
        // (the transport marks the tried key, wave 99
        // batch A; the model must not cool for one key's
        // verdict), and no
        // usage/RPM/rotation state moves: the record
        // carries no in-flight ownership and no claim, and
        // the stated wait floors the cooldown exactly as
        // on a generating attempt.
        let mut effective_status = None;
        let mut invalid_model = false;
        let mut account_verdict = false;
        if let UpstreamResponse::Json {
            status,
            body,
            retry_after,
            ..
        } = &response
        {
            if !(200..300).contains(status) {
                let detail = extract_error_message(body, *status);
                // Typed numeric verdict on any envelope
                // (wave 102 batch A), as the generating
                // walk judges it; a 402 envelope keeps
                // its billing verdict (owner decision).
                // Wave 103 batch A: the wording verdict
                // governs on candidate-fault envelopes
                // too (`pre_stream_effective_status`
                // states the envelope set; every other
                // status passes through unchanged).
                // Wave 110 batch A: candidate-scoped-only
                // verdict precedence, generating-walk
                // parity (a dead model stated on 401/402
                // records its dead-candidate verdict and
                // estimates, instead of re-contacting the
                // known-dead head on every count).
                let typed_status = vibe_router_core::typed_numeric_status(body);
                let effective = vibe_router_core::candidate_scoped_verdict_status(
                    typed_status.unwrap_or(*status),
                    &detail,
                )
                .unwrap_or_else(|| {
                    if *status == 402 {
                        *status
                    } else {
                        // Wave 121 batch A: a typed
                        // candidate numeric code beside
                        // a quota/auth verdict states
                        // the wording verdict over it,
                        // as the in-stream twin books
                        // it; a typed 429/401/503 keeps
                        // its stated status through the
                        // same helper.
                        vibe_router_core::pre_stream_effective_status(
                            typed_status.unwrap_or(*status),
                            &detail,
                        )
                    }
                });
                effective_status = Some(effective);
                // Wave 94 batch A: a bare 402 and clear
                // account/billing wording record too —
                // the same verdicts a generating attempt
                // books (and marks its tried key for);
                // the count rotates nothing.
                // Wave 95 batch A: the remaining holes —
                // a pooled 401/403 stating quota/clear/
                // billing wording is the account verdict,
                // not one key's generic auth fault, so it
                // records (downgraded to model scope
                // below; generic pooled auth still records
                // nothing); a bare 408/529 is the candidate
                // not answering / overloaded and always
                // records like 429; and a classifier
                // invalid-model 400/409/422 is the dead-
                // catalog verdict in client-error clothing,
                // so it records and estimates below instead
                // of surfacing a terminal 400 (a generic
                // 400 is unchanged).
                let account_wording = vibe_router_core::is_quota_wording(&detail)
                    || vibe_router_core::is_clear_account_wording(&detail)
                    || vibe_router_core::is_account_billing_wording(&detail);
                account_verdict = account_wording;
                invalid_model = matches!(effective, 400 | 409 | 422)
                    && vibe_router_core::is_invalid_model_wording(&detail);
                let record = match effective {
                    401 | 403 => selected.provider_pool_empty || account_wording,
                    402 | 404 | 408 | 410 | 425 | 429 | 529 => true,
                    // Wave 96 batch A: the overloaded
                    // verdict stated on a 503 is the 529
                    // verdict in another envelope; a
                    // generic 503 stays unrecorded. Wave
                    // 98 batch A: the same stated overload
                    // / rate-limit verdict on any other
                    // 5xx envelope records too; a generic
                    // 5xx stays unrecorded.
                    500..=599 => {
                        account_wording
                            || invalid_model
                            || vibe_router_core::is_overloaded_wording(&detail)
                            || vibe_router_core::is_rate_limit_wording(&detail)
                            // Wave 117 batch A: a typed
                            // transient verdict on a 5xx
                            // (or, via the effective
                            // status, a client) envelope
                            // records like its 502/504
                            // twin; a generic 5xx stays
                            // unrecorded.
                            || vibe_router_core::transient_upstream_status(&detail).is_some()
                            // Wave 116 batch A: a pool-less
                            // auth/permission verdict on a
                            // 5xx envelope recorded
                            // nothing, so every later
                            // count re-contacted the dead
                            // head; pooled, the transport
                            // marks the tried key and the
                            // model must not cool.
                            || (selected.provider_pool_empty
                                && (vibe_router_core::is_auth_wording(&detail)
                                    || vibe_router_core::is_permission_wording(&detail)))
                    }
                    _ => account_wording || invalid_model,
                };
                if record {
                    let stated = (*retry_after)
                        .max(vibe_router_core::body_stated_wait(body))
                        .max(vibe_router_core::parse_stated_wait(&detail));
                    let prev_level = self.health.backoff_level(&selected.health_key());
                    let outcome = match self
                        .classifier
                        .classify_with_retry_after(effective, &detail, prev_level, stated)
                    {
                        Outcome::Success => Outcome::fallback(effective),
                        other => other,
                    };
                    let outcome = if selected.provider_pool_empty {
                        vibe_router_core::pool_less_generic_auth_outcome(
                            outcome, effective, &detail, stated,
                        )
                    } else {
                        outcome
                    };
                    if matches!(outcome, Outcome::Fallback(_)) {
                        // Wave 148 batch A: the dead
                        // gateway keeps provider scope
                        // pooled, generating-walk parity.
                        let recorded = if selected.provider_pool_less
                            || vibe_router_core::is_non_json_gateway_detail(effective, &detail)
                        {
                            outcome
                        } else {
                            outcome.downgrade_to_model_scope()
                        };
                        self.health.record_since_claim_owned(
                            &selected,
                            recorded,
                            count_started,
                            None,
                            false,
                        );
                    }
                }
            }
        }
        // A contacted transport failure records the
        // same asymmetric verdict (wave 105 batch A):
        // connect/timeout is the generating walk's
        // 502/504 fallback, but the count recorded
        // nothing, so every later count re-contacted
        // the known-dead head instead of estimating
        // zero-contact. A local no-contact refusal
        // (vanished provider, SSRF block, all keys
        // cooling, format mismatch) records nothing:
        // no upstream evidence exists. The classifier
        // judges the verdict, exactly as the JSON arm
        // above; pooled scope downgrades to model.
        if let UpstreamResponse::Transport(error) = &response {
            if matches!(
                error.kind,
                TransportErrorKind::Connect | TransportErrorKind::Timeout
            ) {
                let status = if error.kind == TransportErrorKind::Timeout {
                    504
                } else {
                    502
                };
                let detail = format!("{}: {}", transport_kind(error.kind), error.message);
                let prev_level = self.health.backoff_level(&selected.health_key());
                let outcome = match self.classifier.classify_with_retry_after(
                    status,
                    &detail,
                    prev_level,
                    error.retry_after,
                ) {
                    Outcome::Success => Outcome::fallback(status),
                    other => other,
                };
                if matches!(outcome, Outcome::Fallback(_)) {
                    let recorded = if selected.provider_pool_less {
                        outcome
                    } else {
                        outcome.downgrade_to_model_scope()
                    };
                    self.health.record_since_claim_owned(
                        &selected,
                        recorded,
                        count_started,
                        None,
                        false,
                    );
                }
            }
        }
        // A native attempt that falls back to the local
        // estimate drops the same unread body fields a
        // direct estimate drops (wave 97 batch C); the
        // native success below forwarded them verbatim,
        // so only the fallback merges them.
        let fallback_dropped = cap_count_dropped_fields(
            native_dropped
                .iter()
                .cloned()
                .chain(body_dropped.iter().cloned())
                .collect(),
            false,
        );
        match response {
            UpstreamResponse::Json {
                status, body: resp, ..
            } if (200..300).contains(&status) => {
                match resp.get("input_tokens").and_then(serde_json::Value::as_u64) {
                    Some(input_tokens) => Ok(CountTokensOutcome::Counted {
                        input_tokens,
                        native: true,
                        candidate: selected.model.clone(),
                        dropped_fields: native_dropped,
                    }),
                    // A 2xx without a count is not a count:
                    // estimate rather than fabricate a zero.
                    None => Ok(estimate(&selected, fallback_dropped)),
                }
            }
            UpstreamResponse::Json {
                status, body: resp, ..
            } if matches!(status, 400 | 409 | 413 | 422)
                && !invalid_model
                // Wave 116 batch A: a generic 409/422
                // passes through like its 400 twin;
                // a quota/account verdict on those
                // envelopes estimates like its
                // 402/429/503 twins (the 400/413
                // relay stands as pinned). Wave 120
                // batch A: the quota/billing effective
                // status (429/402) no longer equals the
                // 400 envelope, so the pinned relay
                // names the account verdict explicitly.
                && (matches!(status, 400 | 413) || !account_verdict)
                && effective_status.is_none_or(|effective| {
                    effective == status
                        || (matches!(status, 400 | 413) && account_verdict)
                }) =>
            {
                Ok(CountTokensOutcome::UpstreamError { status, body: resp })
            }
            // Unsupported endpoint, rate limit, upstream or
            // transport failure (and a typed rate/auth
            // verdict riding a 400 envelope, wave 93): the
            // advisory count falls back to the local
            // estimate (documented); only the asymmetric
            // failure verdicts above were recorded.
            _ => Ok(estimate(&selected, fallback_dropped)),
        }
    }

    /// Route `body` (a client request already validated) to a provider.
    /// Discarding wrapper over [`Self::route_operation`]: callers
    /// that book usage or answer telemetry headers pass their
    /// own explanation sink there instead.
    pub async fn route(&self, body: serde_json::Value) -> RouterResult<Routed> {
        let mut explain = None;
        self.route_operation(body, UpstreamOperation::Chat, None, &mut explain)
            .await
    }

    /// Route one side-endpoint request (`embeddings`, `rerank`,
    /// `moderations`, `audio/speech`, `audio/transcriptions`,
    /// `audio/translations`, `images/generations`,
    /// `images/edits`) through the same failover engine.
    ///
    /// Gating is stated-capability only, and stricter than the
    /// chat tools/vision filter: a candidate without the
    /// operation's capability in its declaration is *removed*,
    /// not demoted — unknown is not capable here, and a
    /// chat-only model must never receive an embeddings request
    /// as a last resort. When no candidate states the
    /// capability the answer is an honest 404 naming the
    /// declaration that would enable it, before any upstream
    /// contact. `multipart` carries the parsed form parts for
    /// the multipart surfaces (the JSON `body` then holds only
    /// `model`); the transport rewrites the model part per
    /// candidate.
    ///
    /// `explain` is the route-explanation sink: overwritten
    /// with a fresh [`RouteExplanation`] on entry and filled
    /// progressively at every decision, so it is complete on
    /// every return path, early returns included. Codes,
    /// statuses, and counts only — never a detail string, URL,
    /// or credential.
    pub async fn route_operation(
        &self,
        body: serde_json::Value,
        operation: UpstreamOperation,
        multipart: Option<Vec<MultipartPart>>,
        explain: &mut Option<RouteExplanation>,
    ) -> RouterResult<Routed> {
        self.route_operation_traced(body, operation, multipart, explain, None, None)
            .await
    }

    /// [`Self::route_operation`] with the client's
    /// validated W3C trace context (wave 71 batch B),
    /// threaded explicitly — never through the body, so it
    /// cannot enter the prompt-cache key or an upstream
    /// payload. Every attempt of the walk (same-candidate
    /// retries, failover) carries the same outbound
    /// `traceparent` (one gateway span per client request)
    /// and verbatim `tracestate`. The trace context never
    /// influences candidate selection, ordering, or gates.
    /// `deadline` is the client's resolved
    /// `x-vibe-deadline-ms` bound (wave 72 batch B),
    /// likewise threaded explicitly — never through the
    /// body, so it cannot enter the prompt-cache key or an
    /// upstream payload. It replaces `request_budget` as
    /// the walk's wall-clock bound (it is already
    /// `min(operator budget, header)`, resolved at ingress
    /// against the ingress snapshot): same clock origin,
    /// same scope — attempts, retry sleeps, blocked waits,
    /// per-member caps composing by `min()` — and it never
    /// kills an opened stream.
    pub async fn route_operation_traced(
        &self,
        body: serde_json::Value,
        operation: UpstreamOperation,
        multipart: Option<Vec<MultipartPart>>,
        explain: &mut Option<RouteExplanation>,
        trace: Option<TraceContext>,
        deadline: Option<ClientDeadline>,
    ) -> RouterResult<Routed> {
        let result = self
            .route_operation_inner(
                body,
                operation,
                multipart,
                explain,
                trace.as_ref(),
                deadline,
            )
            .await;
        // One aggregate counter per affinity-active request,
        // booked from the finalized explanation so every exit
        // path (success, client error, terminal failure,
        // budget gate) counts exactly once.
        if let (Some(store), Some(e)) = (&self.affinity, explain.as_ref()) {
            if let Some(affinity) = e.affinity {
                store.note_outcome(affinity.outcome);
            }
        }
        result
    }

    async fn route_operation_inner(
        &self,
        body: serde_json::Value,
        operation: UpstreamOperation,
        multipart: Option<Vec<MultipartPart>>,
        explain: &mut Option<RouteExplanation>,
        trace: Option<&TraceContext>,
        client_deadline: Option<ClientDeadline>,
    ) -> RouterResult<Routed> {
        *explain = Some(RouteExplanation::new());
        if let (Some(e), Some(d)) = (explain.as_mut(), client_deadline) {
            e.deadline_source = Some(d.source());
            e.deadline_ms = Some(d.effective_ms());
        }
        let requested = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if requested.is_empty() {
            return Err(RouterError::BadRequest("missing `model` field".to_string()));
        }
        // Side endpoints never stream through this engine: the
        // server rejects `stream: true` there, and a stray field
        // must not turn an embeddings call into an SSE attempt.
        let stream = operation == UpstreamOperation::Chat
            && body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

        // Client `models[]` fallback list (wave 48 batch B),
        // carried in the internal `_vibe_models` marker
        // (canonical form; part of the cache key, stripped
        // before any upstream send; client-supplied `_vibe_*`
        // fields are stripped at ingress, so only the
        // server-parsed list can reach here). Honouring it is
        // the operator opt-in
        // `strategy.allow_client_model_lists` (default off —
        // the design doc's conservative default): while off
        // the list is a loud 400 naming the switch, checked
        // here against the snapshot this request routes
        // through (the server checks before the prompt cache
        // too, so a cached list answer cannot outlive the
        // opt-in being turned off). While on, each entry
        // resolves like a direct request and the chains
        // concatenate deduplicated; every gate below then
        // applies per candidate exactly as for a combo — the
        // list cannot widen past operator policy. List order
        // is a segment boundary for the ordering heuristics
        // below (`entry_rank`): latency ordering, affinity
        // promotion, spill, and provider sort move candidates
        // only inside one entry's chain, never a later entry
        // ahead of an earlier one. Explicit client/provider
        // instructions that already reorder whole chains
        // (`provider.order`, capability/context demotion,
        // judge-retry rotation) keep their existing
        // precedence.
        let model_list = body
            .get("_vibe_models")
            .and_then(|v| v.as_str())
            .and_then(vibe_router_core::ModelList::parse_canonical);
        let (mut candidates, is_chain, entry_rank) = match &model_list {
            Some(list) => {
                if !self.policy.allow_client_model_lists {
                    return Err(RouterError::BadRequest(
                        MODEL_LIST_DISABLED_MESSAGE.to_string(),
                    ));
                }
                let (candidates, entry_rank) = resolve_model_list(&*self.registry, list)?;
                (candidates, true, entry_rank)
            }
            None => match self.registry.resolve(&requested)? {
                Resolution::Single(c) => (vec![c], false, std::collections::HashMap::new()),
                Resolution::Chain(cs) if cs.is_empty() => {
                    if let Some(e) = explain.as_mut() {
                        e.combo = Some(requested.clone());
                    }
                    return Err(RouterError::ModelNotFound {
                        requested,
                        detail: "combo is empty".into(),
                    });
                }
                Resolution::Chain(cs) => (cs, true, std::collections::HashMap::new()),
            },
        };
        if let Some(e) = explain.as_mut() {
            e.chain_len = candidates.len();
            // The explanation's combo label names the list
            // (`models[0]` + fallback count) so a usage row
            // shows the chain came from a client list, not an
            // operator combo; a single-entry list keeps the
            // entry's own label.
            e.combo = match &model_list {
                Some(list) if list.entries().len() > 1 => Some(format!(
                    "{} (+{} fallback)",
                    list.primary(),
                    list.entries().len() - 1
                )),
                _ => candidates.first().and_then(|c| c.combo.clone()),
            };
        }
        // Round-robin combo rotation: the cursor member
        // starts this request and the declared order wraps
        // behind it, so failover walks each member once
        // (the per-request attempted set below) starting
        // from the cursor. Rotation is the *base* order,
        // applied before every gate: data-policy / price /
        // budget exclusions, capability and context
        // demotion, and an explicit client `provider.order`
        // or `provider.sort` still narrow/reorder exactly
        // as they do over a fallback chain. Two operator
        // heuristics are exempted below because they would
        // silently defeat the stated rotation, like the
        // cost ladders: combo latency ordering and session
        // affinity. A client `models[]` list never rotates
        // (list order is the client's ranking). Ordering
        // reads the cursor at dispatch; the sticky batch
        // counts successes at completion (see
        // `crate::rotation`).
        let round_robin = if model_list.is_none() {
            round_robin_chain(&candidates)
        } else {
            None
        };
        if let Some((combo, members, sticky_limit)) = &round_robin {
            dedupe_candidates(&mut candidates);
            let start = self.rotation.start_index(combo, members);
            if start > 0 {
                candidates.rotate_left(start);
            }
            if let Some(e) = explain.as_mut() {
                e.combo_strategy = Some(ComboStrategy::RoundRobin {
                    sticky_limit: *sticky_limit,
                });
            }
        }
        // The sink is always `Some` from here; the helper keeps
        // every push one line without an unwrap per site.
        macro_rules! explain_push {
            ($entry:expr) => {
                if let Some(e) = explain.as_mut() {
                    e.push($entry);
                }
            };
        }
        // Explain the untried remainder from `$pos` onward when
        // the attempt cap or the deadline ends the walk:
        // candidates already attempted (any pass) or already
        // given a verdict this pass (blocked/malformed) keep
        // their existing entry; duplicates explain once.
        macro_rules! explain_remainder {
            ($pos:expr, $code:expr, $attempted:expr, $seen:expr) => {{
                let mut explained: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                for rest in &candidates[$pos..] {
                    if $attempted.contains(&rest.model)
                        || $seen.contains(&rest.model)
                        || !explained.insert(rest.model.as_str())
                    {
                        continue;
                    }
                    explain_push!(explain_entry(rest, $code));
                }
            }};
        }

        // Original positions, for `fell_back_past` accounting:
        // a candidate passed over before the serving one —
        // capability-demoted, budget-filtered, blocked, or
        // failed — counts, so a fallback answer is never cached
        // as the primary's. The registry's own index should
        // already say this; restamp it so the accounting does
        // not depend on every registry remembering to.
        for (i, cand) in candidates.iter_mut().enumerate() {
            cand.index = i;
        }
        // Cache-aware session affinity: resolve the pin now
        // (before any gate removes anyone, so "in the chain
        // but budget-skipped" stays distinguishable from "no
        // longer in the chain"), promote it later — after the
        // capability filter, the budget gate, and latency
        // ordering, before the judge-retry rotation. Chat
        // only; a judge retry turns affinity fully off (the
        // judge asked for a *different* candidate); the cost
        // ladders `auto/cheap` / `auto/tiered` are exempt,
        // exactly as for latency ordering — a warm cache must
        // not spend past a cheaper tier. A round-robin combo
        // is exempt for the same reason: the operator stated
        // load-spreading rotation, and a session pin would
        // hold that session on one member past its sticky
        // batch indefinitely. The server does not
        // inject the marker for exempt/retry requests either;
        // this is the driver-side guarantee.
        // A cache pre-warm disables judge retry: it warms one
        // candidate's prompt cache, so rotating to a different
        // candidate (or turning affinity off for the rotation)
        // would warm the wrong cache. The server does not set
        // the retry marker for a pre-warm either; this is the
        // driver-side guarantee, and affinity below therefore
        // still engages for a pre-warm.
        let prewarm = body.get("_vibe_prewarm").and_then(|v| v.as_bool()) == Some(true);
        let ordinal = if prewarm { 0 } else { retry_ordinal(&body) };
        let mut affinity: Option<AffinityPlan> = None;
        if operation == UpstreamOperation::Chat && ordinal == 0 {
            if let (Some(store), Some((key, source))) = (&self.affinity, affinity_marker(&body)) {
                let exempt = round_robin.is_some()
                    || candidates
                        .iter()
                        .any(|c| matches!(c.combo.as_deref(), Some("auto/cheap" | "auto/tiered")));
                if !exempt {
                    let prior = store.lookup(&key, Instant::now());
                    let prior_in_chain = prior
                        .as_ref()
                        .is_some_and(|pin| candidates.iter().any(|c| &c.model == pin));
                    affinity = Some(AffinityPlan {
                        key,
                        source,
                        prior,
                        prior_in_chain,
                        prior_blocked: false,
                        prior_contacted_failed: false,
                        moved_from: None,
                        spilled_to: None,
                    });
                    if let Some(e) = explain.as_mut() {
                        // Provisional; every exit after this
                        // point finalizes the outcome.
                        e.affinity = Some(AffinityExplanation {
                            outcome: AffinityOutcome::Miss,
                            source,
                            promoted_from_index: None,
                        });
                    }
                }
            }
        }
        // Finalize the explanation's affinity outcome from
        // the plan at an exit (`$served`: the serving model,
        // or `None` when nothing served).
        macro_rules! affinity_finalize {
            ($served:expr) => {
                if let (Some(plan), Some(e)) = (&affinity, explain.as_mut()) {
                    e.affinity = Some(AffinityExplanation {
                        outcome: plan.outcome($served),
                        source: plan.source,
                        promoted_from_index: plan.moved_from,
                    });
                }
            };
        }
        // A merely-blocked pin is kept, not overwritten — and
        // its TTL refreshes (bounded by the store's total-age
        // cap), so a pin blocked longer than one TTL still
        // returns once it can serve. A spilled pin refreshes
        // the same way: the neighbour's serve is not a
        // re-pin, and the original pin must not expire while
        // spill is relieving it. `$served` mirrors
        // `affinity_finalize!`.
        macro_rules! affinity_refresh_blocked {
            ($served:expr) => {
                if let (Some(store), Some(plan)) = (&self.affinity, &affinity) {
                    if matches!(
                        plan.outcome($served),
                        AffinityOutcome::Blocked | AffinityOutcome::Spilled
                    ) {
                        store.refresh_blocked(&plan.key, self.policy.affinity_ttl, Instant::now());
                    }
                }
            };
        }
        // The client's provider preference, parsed once here:
        // its `data_collection: "deny"` / `zdr: true` fields
        // (wave 49 batch B) tighten the data-policy hard gate
        // below, so the marker must be read before that gate;
        // the narrowing/reordering gate further down reuses
        // this parse.
        let provider_pref = body
            .get("_vibe_provider_pref")
            .and_then(|v| v.as_str())
            .and_then(vibe_router_core::ProviderPreference::parse_canonical);
        // Data-policy hard gate FIRST (wave 39 batch B): before
        // the side-endpoint capability gate, capability
        // demotion, the daily-budget gate, latency ordering,
        // and affinity promotion. The effective requirement is
        // the operator floor (`[strategy.data_policy]`, in the
        // policy) tightened by the per-request
        // `x-vibe-data-policy` header, which the server carries
        // in the internal `_vibe_data_policy` marker (canonical
        // form; stripped before any upstream send, and part of
        // the cache key), and by the body-field spellings of
        // the same tokens (`provider.data_collection: "deny"`
        // = no-train, `provider.zdr: true` = zdr, carried in
        // the `_vibe_provider_pref` marker; `"allow"` /
        // `zdr: false` tighten nothing). Tightening only:
        // neither marker can loosen the operator floor or each
        // other. Unknown declarations are
        // ineligible and there is no safety valve — a request
        // that asked for no-training / zero-retention must
        // never silently land on an undeclared provider. An
        // empty eligible set is a loud 403 `data_policy`
        // counting exclusions by reason. Applies to every
        // operation (chat, side endpoints, pre-warm) and to
        // direct `provider/model` requests alike: the
        // candidate list is the same either way.
        let data_policy_requirement = {
            let header_requirement = body
                .get("_vibe_data_policy")
                .and_then(|v| v.as_str())
                .and_then(vibe_router_core::DataPolicyRequirement::parse_canonical)
                .unwrap_or_default();
            let pref_requirement = provider_pref
                .as_ref()
                .map(|pref| pref.data_policy_requirement())
                .unwrap_or_default();
            self.policy
                .data_policy_requirement
                .tightened(&header_requirement)
                .tightened(&pref_requirement)
        };
        // Original indices of candidates removed or demoted
        // ahead of where they stood (data policy / capability /
        // budget). At success, those ahead of the serving
        // candidate count toward `fell_back_past`.
        let mut pre_skipped: Vec<(usize, String)> = Vec::new();
        if !data_policy_requirement.is_empty() {
            let mut eligible: Vec<Candidate> = Vec::new();
            let mut skipped: Vec<Candidate> = Vec::new();
            let mut counts = [0usize; 4];
            for cand in candidates {
                match data_policy_requirement.check(cand.data_policy.as_deref()) {
                    Ok(()) => eligible.push(cand),
                    Err(reason) => {
                        counts[match reason {
                            DataPolicyExclusion::Unknown => 0,
                            DataPolicyExclusion::Trains => 1,
                            DataPolicyExclusion::Retention => 2,
                            DataPolicyExclusion::Region => 3,
                        }] += 1;
                        skipped.push(cand);
                    }
                }
            }
            for cand in &skipped {
                explain_push!(explain_entry(cand, AttemptOutcomeCode::SkippedDataPolicy));
            }
            // A data-policy-excluded pin is merely blocked: the
            // session keeps it, not overwritten by whoever
            // served under the requirement.
            if let Some(plan) = &mut affinity {
                if plan
                    .prior
                    .as_ref()
                    .is_some_and(|pin| skipped.iter().any(|c| &c.model == pin))
                {
                    plan.prior_blocked = true;
                }
            }
            if eligible.is_empty() {
                if let Some(e) = explain.as_mut() {
                    e.failovers = skipped.len().saturating_sub(1);
                }
                affinity_finalize!(None);
                affinity_refresh_blocked!(None);
                return Err(RouterError::DataPolicy {
                    requested,
                    detail: format!(
                        "excluded {} candidate(s) by operator-declared data policy: \
                         unknown {}, trains {}, retention {}, region {}; unknown is \
                         ineligible — declare [providers.data_policy] on a provider \
                         that satisfies the requirement (declarations are \
                         operator-declared, not verified)",
                        skipped.len(),
                        counts[0],
                        counts[1],
                        counts[2],
                        counts[3],
                    ),
                });
            }
            tracing::info!(
                model = %requested,
                eligible = eligible.len(),
                excluded = skipped.len(),
                "data-policy requirement applied; restricting to eligible candidates"
            );
            pre_skipped.extend(skipped.iter().map(|c| (c.index, c.model.clone())));
            candidates = eligible;
        }
        // Price-ceiling hard gate (wave 40 batch B), beside
        // the data-policy gate: failover must never silently
        // escalate cost, so every candidate — primary, every
        // failover hop, auto combos, direct requests, side
        // endpoints, pre-warms — is judged before any contact.
        // The effective ceiling is the operator floor
        // (`strategy.max_price_*_per_mtok`, in the policy)
        // tightened by the per-request ceiling (body
        // `provider.max_price` or `x-vibe-max-price` header),
        // which the server carries in the internal
        // `_vibe_max_price` marker (canonical form; stripped
        // before any upstream send, and part of the cache
        // key). Tightening only: the marker can never loosen
        // the operator floor. Over-ceiling stated prices and
        // unknown prices are ineligible (unknown is not
        // cheap); known-free and operator-declared
        // subscription candidates are unmetered and pass any
        // ceiling. No safety valve: an empty eligible set is
        // a loud 403 `price_ceiling` naming the ceiling and
        // counting exclusions by reason, with no upstream
        // contact — the data-policy shape.
        let price_ceiling = {
            let client_ceiling = body
                .get("_vibe_max_price")
                .and_then(|v| v.as_str())
                .and_then(vibe_router_core::PriceCeiling::parse_canonical)
                .unwrap_or_default();
            self.policy.price_ceiling.tightened(&client_ceiling)
        };
        if !price_ceiling.is_empty() {
            let mut eligible: Vec<Candidate> = Vec::new();
            let mut skipped: Vec<Candidate> = Vec::new();
            let mut counts = [0usize; 2];
            for cand in candidates {
                match price_ceiling.check_judged_for_operation(
                    cand.price_micros,
                    cand.persisted_rate_for_ceiling(),
                    cand.free,
                    // One-time credit is never unmetered
                    // (wave 94 batch E), subscription or not.
                    cand.subscription && !cand.offer_blocks_known_free(),
                    operation,
                ) {
                    Ok(()) => eligible.push(cand),
                    Err(reason) => {
                        counts[match reason {
                            PriceCeilingExclusion::OverCeiling => 0,
                            PriceCeilingExclusion::UnknownPrice => 1,
                        }] += 1;
                        skipped.push(cand);
                    }
                }
            }
            for cand in &skipped {
                explain_push!(explain_entry(cand, AttemptOutcomeCode::SkippedPriceCeiling));
            }
            // A ceiling-excluded pin is merely blocked: the
            // session keeps it, not overwritten by whoever
            // served under the ceiling.
            if let Some(plan) = &mut affinity {
                if plan
                    .prior
                    .as_ref()
                    .is_some_and(|pin| skipped.iter().any(|c| &c.model == pin))
                {
                    plan.prior_blocked = true;
                }
            }
            if eligible.is_empty() {
                if let Some(e) = explain.as_mut() {
                    // Distinct candidates passed over before
                    // this verdict (data-policy skips plus
                    // ceiling skips), minus the terminal one —
                    // the budget gate's accounting.
                    let passed: std::collections::HashSet<&str> = pre_skipped
                        .iter()
                        .map(|(_, m)| m.as_str())
                        .chain(skipped.iter().map(|c| c.model.as_str()))
                        .collect();
                    e.failovers = passed.len().saturating_sub(1);
                }
                affinity_finalize!(None);
                affinity_refresh_blocked!(None);
                let detail = format!(
                    "ceiling {} excluded {} candidate(s): over_ceiling {}, \
                     unknown_price {}; unknown price is ineligible under a \
                     ceiling — declare a stated price at or under the ceiling, \
                     or raise it (known-free and subscription candidates \
                     always pass)",
                    price_ceiling.describe(),
                    skipped.len(),
                    counts[0],
                    counts[1],
                );
                // Replay-pending unknown price (wave 120
                // batch B, the wave-119 deferred metadata
                // verdict): the catalog overlay only fills
                // metadata a declaration left unknown, so
                // an unknown-price exclusion is exactly
                // what the pending replay may state
                // momentarily — a terminal 403 told the
                // client to raise the ceiling moments
                // before a stated under-ceiling price
                // landed. While pending, and only when an
                // unknown-price exclusion stands, the
                // honest answer is the retryable 503
                // unknown names already get; an
                // over-ceiling stated price is never
                // overwritten by the overlay, so an
                // over-only verdict stays terminal, and
                // the 403 returns once the replay lands.
                if counts[1] > 0 && self.registry.catalog_replay_pending() {
                    return Err(RouterError::AllUnavailable {
                        requested,
                        detail: format!(
                            "{detail}; remote catalog replay is still pending, \
                             so a stated price may register momentarily — retry shortly"
                        ),
                        retry_after_secs: Some(1),
                        upstream: Box::default(),
                    });
                }
                return Err(RouterError::PriceCeiling { requested, detail });
            }
            tracing::info!(
                model = %requested,
                ceiling = %price_ceiling.canonical(),
                eligible = eligible.len(),
                excluded = skipped.len(),
                "price ceiling applied; restricting to eligible candidates"
            );
            pre_skipped.extend(skipped.iter().map(|c| (c.index, c.model.clone())));
            candidates = eligible;
        }
        // Provider-preference gate (wave 45 batch B): the
        // OpenRouter `provider: {order, only, ignore,
        // allow_fallbacks}` subset, carried in the internal
        // `_vibe_provider_pref` marker (canonical form;
        // stripped before any upstream send, part of the
        // cache key). Applied AFTER the data-policy and
        // price-ceiling hard gates: a preference can only
        // narrow/reorder what those gates left eligible,
        // never widen past them. Unknown `only`/`order`
        // slugs and an empty remainder are loud 400s naming
        // the problem, never a silent route elsewhere. The
        // `order` list is kept for the latency/affinity
        // stages below: explicit client order is a segment
        // boundary operator heuristics must not cross
        // (wave 46 audit — they silently defeated it).
        let mut pref_order: Vec<String> = Vec::new();
        let mut pref_sort: Option<vibe_router_core::ProviderSort> = None;
        let mut pref_latency: Option<u64> = None;
        let mut pref_throughput: Option<u64> = None;
        let mut require_parameters = false;
        if let Some(pref) = &provider_pref {
            match pref.apply(candidates, |cand| {
                cand.model.split('/').next().unwrap_or(&cand.model)
            }) {
                Ok((kept, skipped)) => {
                    for cand in &skipped {
                        explain_push!(explain_entry(
                            cand,
                            AttemptOutcomeCode::SkippedProviderPreference
                        ));
                    }
                    if let Some(plan) = &mut affinity {
                        if plan
                            .prior
                            .as_ref()
                            .is_some_and(|pin| skipped.iter().any(|c| &c.model == pin))
                        {
                            plan.prior_blocked = true;
                        }
                    }
                    pre_skipped.extend(skipped.iter().map(|c| (c.index, c.model.clone())));
                    pref_order = pref.order.clone();
                    pref_sort = pref.sort;
                    pref_latency = pref.preferred_max_latency_p50_ms;
                    pref_throughput = pref.preferred_min_throughput_p50_tps_milli;
                    require_parameters = pref.require_parameters == Some(true);
                    candidates = kept;
                }
                Err(detail) => {
                    affinity_finalize!(None);
                    affinity_refresh_blocked!(None);
                    // Replay-pending preference verdict
                    // (wave 127 batch B): an `only`/`order`
                    // slug naming a catalog provider the
                    // snapshot replay has not registered
                    // yet matches no candidate, and an
                    // `ignore` covering every standing
                    // member empties the chain - both
                    // judged names/members the replay may
                    // still register, exactly as the
                    // unknown model (wave 115), the
                    // side-endpoint capability (wave 119),
                    // and the unknown price/free verdicts
                    // (wave 120). While pending the honest
                    // answer is retryable 503; the terminal
                    // 400 returns once the replay lands.
                    if self.registry.catalog_replay_pending() {
                        return Err(RouterError::AllUnavailable {
                            requested,
                            detail: format!(
                                "{detail}; remote catalog replay is still pending, \
                                 so the named provider may register momentarily — \
                                 retry shortly"
                            ),
                            retry_after_secs: Some(1),
                            upstream: Box::default(),
                        });
                    }
                    return Err(RouterError::BadRequest(detail));
                }
            }
        }
        // `provider.require_parameters: true` (wave 47 batch
        // B): a candidate that cannot honor a request
        // parameter per stated metadata is excluded, not
        // demoted (tools/vision/context) and not served with
        // the parameter coerced/stripped (reasoning effort) or
        // conversion-refused (a `response_format` its wire
        // format cannot express). Judged parameters, chat
        // only: tools, image content, explicit reasoning
        // effort against the stated effort subset, stated
        // context window vs the estimate, and
        // `response_format` expressibility per wire format.
        // Unknown metadata is kept — it is not stated
        // incapability, and there is no supported-parameters
        // list to consult (the router does not invent one).
        // Side endpoints are already stated-capability strict
        // (the gate below) and carry no chat parameters to
        // judge, so the flag adds nothing there. An empty
        // remainder is a loud 400 counting exclusions by
        // reason, before any upstream contact — never a
        // silent route to a candidate the client ruled out.
        let needs_tools = operation == UpstreamOperation::Chat && request_needs_tools(&body);
        let has_image = operation == UpstreamOperation::Chat && request_has_image(&body);
        if require_parameters && operation == UpstreamOperation::Chat {
            let effort = explicit_effort(&body);
            let needed = estimated_request_tokens(&body);
            // (tools, vision, effort, response_format, context)
            let mut counts = [0usize; 5];
            let mut eligible: Vec<Candidate> = Vec::new();
            let mut skipped: Vec<Candidate> = Vec::new();
            for cand in candidates {
                let mut reasons = [false; 5];
                reasons[0] = needs_tools && cand.supports_tools == Some(false);
                reasons[1] = has_image && cand.supports_vision == Some(false);
                reasons[2] = effort.as_ref().is_some_and(|effort| {
                    cand.effort_levels
                        .as_ref()
                        .is_some_and(|levels| !levels.iter().any(|level| level == effort))
                });
                reasons[3] =
                    response_format_inexpressible(&body, self.registry.candidate_format(&cand));
                reasons[4] = cand
                    .context_length
                    .is_some_and(|window| u64::from(window) < needed);
                if reasons.iter().any(|r| *r) {
                    for (count, reason) in counts.iter_mut().zip(reasons) {
                        *count += usize::from(reason);
                    }
                    skipped.push(cand);
                } else {
                    eligible.push(cand);
                }
            }
            if !skipped.is_empty() {
                for cand in &skipped {
                    explain_push!(explain_entry(
                        cand,
                        AttemptOutcomeCode::SkippedRequireParameters
                    ));
                }
                if let Some(plan) = &mut affinity {
                    if plan
                        .prior
                        .as_ref()
                        .is_some_and(|pin| skipped.iter().any(|c| &c.model == pin))
                    {
                        plan.prior_blocked = true;
                    }
                }
                pre_skipped.extend(skipped.iter().map(|c| (c.index, c.model.clone())));
                tracing::info!(
                    model = %requested,
                    eligible = eligible.len(),
                    excluded = skipped.len(),
                    "require_parameters applied; excluding stated-incapable candidates"
                );
            }
            if eligible.is_empty() {
                if let Some(e) = explain.as_mut() {
                    let passed: std::collections::HashSet<&str> =
                        pre_skipped.iter().map(|(_, m)| m.as_str()).collect();
                    e.failovers = passed.len().saturating_sub(1);
                }
                affinity_finalize!(None);
                affinity_refresh_blocked!(None);
                return Err(RouterError::BadRequest(format!(
                    "`provider.require_parameters` excludes every eligible candidate:                      {} excluded by stated metadata (tools {}, vision {},                      reasoning_effort {}, response_format {}, context {}); unknown                      metadata is kept, so declare the capability/effort levels on a                      candidate that can honor the request, or drop                      `require_parameters`",
                    skipped.len(),
                    counts[0],
                    counts[1],
                    counts[2],
                    counts[3],
                    counts[4],
                )));
            }
            candidates = eligible;
        }
        // Side-endpoint capability gate (see `route_operation`):
        // keep only candidates whose declaration states the
        // capability. Indices keep their original global
        // positions (wave 63 audit): ineligible members are
        // never recorded in `pre_skipped`, so they do not
        // count toward `fell_back_past`, while candidates an
        // earlier gate skipped ahead of the server still do.
        // Restamping the eligible remainder to 0.. collided
        // with those recorded indices and undercounted.
        if let Some(required) = operation.required_capability() {
            let (eligible, ineligible): (Vec<Candidate>, Vec<Candidate>) = candidates
                .into_iter()
                .partition(|c| c.capabilities.contains(&required));
            for cand in &ineligible {
                explain_push!(explain_entry(cand, AttemptOutcomeCode::SkippedCapability));
            }
            candidates = eligible;
            if candidates.is_empty() {
                let detail = format!(
                    "no candidate states the `{}` capability required by POST /v1/{}; declare capabilities on a provider model (or state it in the catalog) — capability is never inferred from a model id",
                    required.as_str(),
                    operation.name(),
                );
                // Replay-pending capability verdict
                // (wave 119 batch B, the wave-118
                // deferred residual): the candidate
                // resolved, but its capability may be
                // stated only by the catalog snapshot
                // whose replay is still pending — the
                // gate's own message names the catalog
                // as a source. A terminal 404 told the
                // client the model is gone moments
                // before the capability landed; while
                // pending the honest answer is the
                // retryable 503 unknown names already
                // get (wave 115 batch B), and the
                // terminal verdict returns once the
                // replay lands.
                if self.registry.catalog_replay_pending() {
                    return Err(RouterError::AllUnavailable {
                        requested,
                        detail: format!(
                            "{detail}; remote catalog replay is still pending, \
                             so the capability may register momentarily — retry shortly"
                        ),
                        retry_after_secs: Some(1),
                        upstream: Box::default(),
                    });
                }
                return Err(RouterError::ModelNotFound { requested, detail });
            }
        }
        // Capability filter: a request that carries tools (or image
        // content) must not burn an attempt on a candidate *stated*
        // incapable of serving it while a capable one remains.
        // Only `Some(false)` is demoted — unknown metadata is
        // never treated as incapable. Demoted, not dropped: the
        // stated-incapable candidates stay as last resort behind
        // every capable one, so stated metadata alone never makes
        // routing stricter than it was before the filter existed
        // (the old safety valve, generalised: if all are stated
        // incapable the original order stands).
        // Whether each demotion actually split the chain (its
        // safety valve did not keep the original list): only a
        // real split creates a tier latency ordering and
        // affinity promotion must stay inside (wave 43 audit —
        // both respected the capability tier but re-promoted
        // context-demoted candidates ahead of fits).
        let mut capability_demoted_active = false;
        let mut context_needed: Option<u64> = None;
        // Modality proven-capability demotion (wave 68 batch
        // B): a chat request carrying pdf / audio / video
        // evidence prefers candidates whose *stated*
        // capabilities prove every required modality.
        // Unproven candidates (absence is unknown, never
        // stated incapability) demote behind proven ones —
        // nobody is excluded, and when none or all are
        // proven the order is unchanged. Chat only: side
        // endpoints keep their strict stated-capability gate
        // above and carry no chat content to judge. Runs
        // before the capability/context partitions so the
        // chain stays monotonic in the demotion tier
        // (too_small*4 + incapable*2 + modality_unproven):
        // sort, latency, affinity, and `provider.order`
        // reorder only inside a tier, so an affinity pin is
        // never promoted across the modality boundary.
        // `require_parameters`, data policy, price, and
        // budget above/below are untouched, and the
        // modality set is a pure function of the body the
        // cache key already covers.
        let required_modalities = if operation == UpstreamOperation::Chat {
            request_required_modalities(&body)
        } else {
            Vec::new()
        };
        let mut modality_demoted_active = false;
        if !required_modalities.is_empty() {
            let proven = |c: &Candidate| modality_proven(c, &required_modalities);
            let (proven_cands, unproven): (Vec<Candidate>, Vec<Candidate>) =
                candidates.into_iter().partition(|c| proven(c));
            if proven_cands.is_empty() || unproven.is_empty() {
                candidates = proven_cands.into_iter().chain(unproven).collect();
            } else {
                modality_demoted_active = true;
                tracing::info!(
                    model = %requested,
                    demoted = unproven.len(),
                    "modality filter demoted unproven candidates behind proven ones"
                );
                for cand in &unproven {
                    // Distinct code from the tools/vision
                    // stated-incapability demotion below: a
                    // candidate can earn both, and identical
                    // entries would be indistinguishable
                    // (wave 69 batch A).
                    explain_push!(explain_entry(cand, AttemptOutcomeCode::DemotedModality));
                }
                pre_skipped.extend(unproven.iter().map(|c| (c.index, c.model.clone())));
                candidates = proven_cands.into_iter().chain(unproven).collect();
            }
        }
        if needs_tools || has_image {
            let incapable = |c: &Candidate| {
                (needs_tools && c.supports_tools == Some(false))
                    || (has_image && c.supports_vision == Some(false))
            };
            let (capable, demoted): (Vec<Candidate>, Vec<Candidate>) =
                candidates.into_iter().partition(|c| !incapable(c));
            if capable.is_empty() {
                tracing::warn!(
                    model = %requested,
                    needs_tools,
                    has_image,
                    "every candidate is stated-incapable; keeping the original list"
                );
                candidates = demoted;
            } else {
                capability_demoted_active = !demoted.is_empty();
                if !demoted.is_empty() {
                    tracing::info!(
                        model = %requested,
                        demoted = demoted.len(),
                        "capability filter demoted stated-incapable candidates to last resort"
                    );
                    for cand in &demoted {
                        explain_push!(explain_entry(cand, AttemptOutcomeCode::DemotedCapability));
                    }
                    pre_skipped.extend(demoted.iter().map(|c| (c.index, c.model.clone())));
                }
                candidates = capable.into_iter().chain(demoted).collect();
            }
        }

        // Context-eligibility demotion: a candidate whose
        // *stated* window cannot hold the estimated request
        // (input estimate + stated output reserve) goes behind
        // every candidate that can, instead of burning an
        // attempt on a near-certain context-overflow 400 while
        // a larger window remains. Demoted, not dropped — the
        // estimate is conservative but not exact, so stated
        // metadata alone never makes routing stricter than it
        // was (all-too-small keeps the original order, and an
        // unknown window is never demoted).
        if operation == UpstreamOperation::Chat {
            let needed = estimated_request_tokens(&body);
            let too_small = |c: &Candidate| {
                c.context_length
                    .is_some_and(|window| u64::from(window) < needed)
            };
            if candidates.iter().any(&too_small) {
                let (fits, demoted): (Vec<Candidate>, Vec<Candidate>) =
                    candidates.into_iter().partition(|c| !too_small(c));
                if fits.is_empty() {
                    tracing::warn!(
                        model = %requested,
                        needed,
                        "every candidate's stated context is below the estimate; keeping the original list"
                    );
                    candidates = demoted;
                } else {
                    context_needed = Some(needed);
                    tracing::info!(
                        model = %requested,
                        needed,
                        demoted = demoted.len(),
                        "context filter demoted stated-too-small candidates to last resort"
                    );
                    for cand in &demoted {
                        explain_push!(explain_entry(cand, AttemptOutcomeCode::DemotedContext));
                    }
                    pre_skipped.extend(demoted.iter().map(|c| (c.index, c.model.clone())));
                    candidates = fits.into_iter().chain(demoted).collect();
                }
            }
        }

        // Daily-budget gate: at or over the cap, only known-free
        // candidates may serve (stated free — unknown is not free).
        // No known-free candidate is a clear budget error, never a
        // silent spend. Unlike the capability filter there is no
        // safety valve here: the operator set a hard cap.
        if self.budget.over_budget() {
            let (free, skipped): (Vec<Candidate>, Vec<Candidate>) =
                candidates.into_iter().partition(|c| c.free == Some(true));
            for cand in &skipped {
                explain_push!(explain_entry(cand, AttemptOutcomeCode::SkippedBudget));
            }
            // A budget-skipped pin is merely blocked: the
            // session keeps it and returns once the budget
            // resets, instead of re-pinning to whichever free
            // candidate served under the cap.
            if let Some(plan) = &mut affinity {
                if plan
                    .prior
                    .as_ref()
                    .is_some_and(|pin| skipped.iter().any(|c| &c.model == pin))
                {
                    plan.prior_blocked = true;
                }
            }
            if free.is_empty() {
                // Failover transitions over the distinct
                // candidates passed over before this terminal
                // verdict (demoted + budget-skipped), minus the
                // terminal one.
                let passed: std::collections::HashSet<&str> = pre_skipped
                    .iter()
                    .map(|(_, m)| m.as_str())
                    .chain(skipped.iter().map(|c| c.model.as_str()))
                    .collect();
                if let Some(e) = explain.as_mut() {
                    e.failovers = passed.len().saturating_sub(1);
                }
                affinity_finalize!(None);
                affinity_refresh_blocked!(None);
                // Replay-pending unknown free (wave 120
                // batch B, the price-ceiling twin above):
                // the catalog overlay only fills an
                // unknown free flag, so a skipped
                // unknown-free candidate may state free
                // momentarily — the terminal budget
                // verdict told the client to wait for UTC
                // midnight moments before a known-free
                // candidate landed. While pending, and
                // only when an unknown-free candidate was
                // skipped, answer retryable 503; stated
                // paid is never overwritten, so an
                // all-stated-paid verdict stays the
                // budget error, which also returns once
                // the replay lands.
                if skipped
                    .iter()
                    .any(|c| c.free.is_none() && !c.offer_blocks_known_free())
                    && self.registry.catalog_replay_pending()
                {
                    return Err(RouterError::AllUnavailable {
                        requested,
                        detail: "daily spend cap reached and no known-free candidate can \
                                 serve this request yet; remote catalog replay is still \
                                 pending, so a known-free candidate may register \
                                 momentarily — retry shortly"
                            .into(),
                        retry_after_secs: Some(1),
                        upstream: Box::default(),
                    });
                }
                return Err(RouterError::BudgetExceeded {
                    requested,
                    detail: "daily spend cap reached and no known-free candidate can serve \
                             this request; the budget resets at UTC midnight"
                        .into(),
                    retry_after_secs: None,
                });
            }
            tracing::info!(
                model = %requested,
                free_candidates = free.len(),
                "daily budget reached; restricting to known-free candidates"
            );
            pre_skipped.extend(skipped.iter().map(|c| (c.index, c.model.clone())));
            candidates = free;
        }

        // Latency ordering (opt-in): combo chains only, measured
        // candidates (≥5 success samples with a p50) first by ascending p50,
        // unmeasured candidates keep their relative order after them,
        // known-bad candidates last. Ordering never drops a candidate.
        // It runs *within* demotion tiers: ordering the whole
        // list after the capability partition re-promoted a
        // stated-incapable candidate with a fast p50 ahead of
        // every capable one, undoing the demotion.
        //
        // Exempt: `auto/cheap` and `auto/tiered`. Their order is
        // a price/billing ladder — latency reordering would
        // silently spend past a cheaper tier (a fast priced
        // model ahead of the subscription, a fast unknown ahead
        // of known-free). Capability demotion and the budget
        // gate above still apply to them; only the latency
        // reorder does not.
        //
        // Demotion tier of a candidate, in the order the
        // partitions above produced (wave 68 batch B adds
        // the modality bit): too_small*4 + incapable*2 +
        // modality_unproven, so proven+capable+fits first
        // and unproven+incapable+too-small last. A demotion
        // whose safety valve
        // kept the original list creates no tier. The chain
        // is tier-monotonic here (stable partitions, budget
        // gate only removes), and latency ordering / affinity
        // promotion below must never move a candidate across
        // a tier boundary — a fast or pinned stated-too-small
        // candidate jumping ahead of every fit would undo
        // the context demotion exactly as whole-list latency
        // ordering once undid the capability demotion.
        let tier_rank = |c: &Candidate| -> u8 {
            let too_small = context_needed.is_some_and(|needed| {
                c.context_length
                    .is_some_and(|window| u64::from(window) < needed)
            });
            let incapable = capability_demoted_active
                && ((needs_tools && c.supports_tools == Some(false))
                    || (has_image && c.supports_vision == Some(false)));
            let modality_unproven =
                modality_demoted_active && !modality_proven(c, &required_modalities);
            u8::from(too_small) * 4 + u8::from(incapable) * 2 + u8::from(modality_unproven)
        };
        // Explicit provider-order rank (wave 46 audit): like
        // the demotion tier, a segment boundary — latency
        // ordering, affinity promotion, and prefix spill move
        // candidates only inside their (tier, order-rank)
        // segment, never ahead of a provider the client
        // ordered earlier. Unlisted providers share the last
        // rank; with no `order` every candidate shares it and
        // behaviour is unchanged.
        let order_rank = |c: &Candidate| -> usize {
            let slug = c.model.split('/').next().unwrap_or(&c.model);
            pref_order
                .iter()
                .position(|s| s == slug)
                .unwrap_or(usize::MAX)
        };
        // Client `models[]` entry rank (wave 48): like the
        // demotion tier and the explicit order rank, a
        // segment boundary — provider sort, latency ordering,
        // affinity promotion, and spill move candidates only
        // inside one list entry's chain. The client's stated
        // model ranking is stronger than a stated-price sort
        // across entries, a measured-latency heuristic, or a
        // warm cache (the design doc's affinity decision,
        // applied to every heuristic reorder). Without a
        // list every candidate shares rank 0 and behaviour is
        // unchanged.
        let list_rank = |c: &Candidate| -> usize { entry_rank.get(&c.model).copied().unwrap_or(0) };
        // A round-robin combo is latency-exempt for the same
        // reason as the ladders: measured-latency ordering
        // would pin the fastest member at the head and
        // silently defeat the operator's stated rotation.
        // An explicit client `provider.sort` still applies
        // (below) — a stated client instruction beats the
        // operator's rotation, exactly as it beats a ladder.
        let latency_exempt = round_robin.is_some()
            || candidates
                .iter()
                .any(|c| matches!(c.combo.as_deref(), Some("auto/cheap" | "auto/tiered")));
        // `provider.sort` (wave 47 batch B) occupies this
        // stage: an explicit client sort orders each
        // (tier, order-rank) segment by stated price/latency
        // only (unknown last) and replaces the operator's
        // measured-latency ordering for this request — a
        // heuristic re-sort would silently defeat the sort
        // the client asked for. Precedence, outermost first:
        // data-policy / price-ceiling / preference /
        // require-parameters exclusions, capability/context
        // demotion tiers, the daily-budget gate, explicit
        // `order` rank, then sort inside the segment. Sort
        // applies to side-endpoint chains too (the preference
        // does), and to `auto/cheap`/`auto/tiered`: an
        // explicit client instruction beats the ladder
        // heuristic, exactly as `order` does.
        // `provider.preferred_max_latency` (wave 61 batch B)
        // shares this stage: a soft stated-p50 ceiling tiers
        // each segment meets / unknown / misses after any
        // sort or measured-latency ordering (that ordering
        // survives inside a tier), never excluding anyone.
        // Like `sort` it is an explicit client instruction,
        // so it applies on the latency-exempt ladders and
        // round-robin combos too — but only the tiering:
        // measured ordering stays exempt there.
        let measured_ordering = pref_sort.is_none()
            && self.policy.combo_latency_ordering
            && is_chain
            && !latency_exempt;
        if candidates.len() > 1
            && (pref_sort.is_some()
                || pref_latency.is_some()
                || pref_throughput.is_some()
                || measured_ordering)
        {
            // Measured throughput is a chat-stream figure:
            // side endpoints carry no TTFT/decode samples of
            // their own, so the throughput sort/preference is
            // inert there (every candidate unknown, chain
            // order stands) rather than judging an embeddings
            // chain by chat decode speed. Measured-latency
            // ordering keeps its existing side behaviour.
            let throughput_stats = |model: &str| {
                if operation == UpstreamOperation::Chat {
                    self.registry.measured_stats(model)
                } else {
                    None
                }
            };
            let stats = |model: &str| self.registry.measured_stats(model);
            // Consecutive (tier, order-rank, list-rank)
            // segments: the chain is monotonic in all three
            // here (stable partitions over the
            // preference-sorted list), and segment-local
            // ordering can never move a candidate across an
            // intervening one regardless.
            let order_segment = |segment: Vec<Candidate>| {
                let segment = match pref_sort {
                    Some(sort) => {
                        vibe_router_core::sort_candidates(sort, segment, throughput_stats)
                    }
                    None if measured_ordering => order_by_measured_latency(segment, stats),
                    None => segment,
                };
                let segment = match pref_latency {
                    Some(ceiling) => {
                        vibe_router_core::apply_preferred_max_latency(ceiling, segment)
                    }
                    None => segment,
                };
                // Throughput tiers outermost of the two soft
                // preferences (documented): each tier keeps
                // the ordering the earlier stages produced.
                match pref_throughput {
                    Some(floor) => vibe_router_core::apply_preferred_min_throughput(
                        floor,
                        segment,
                        throughput_stats,
                    ),
                    None => segment,
                }
            };
            let mut ordered: Vec<Candidate> = Vec::with_capacity(candidates.len());
            let mut segment: Vec<Candidate> = Vec::new();
            let mut segment_key: Option<(u8, usize, usize)> = None;
            for cand in candidates {
                let key = (tier_rank(&cand), order_rank(&cand), list_rank(&cand));
                if segment_key.is_some_and(|k| k != key) {
                    ordered.extend(order_segment(std::mem::take(&mut segment)));
                }
                segment_key = Some(key);
                segment.push(cand);
            }
            ordered.extend(order_segment(segment));
            candidates = ordered;
        }

        // Affinity promotion: move the pinned candidate to
        // the front of its demotion tier. After the budget
        // gate (a budget-skipped pin is already gone and
        // merely blocked) and after latency ordering (a warm
        // prompt cache beats a faster cold prefill — latency
        // ordering still decides the order *behind* the pin),
        // before the judge-retry rotation (which disables
        // affinity entirely, so the two never compose). A pin
        // demoted by the capability or context filter
        // promotes only within its demoted tier: affinity
        // never puts a stated-incapable candidate ahead of a
        // capable one, nor a stated-too-small pin ahead of a
        // candidate whose window fits this request — the
        // pin is merely blocked for this oversized request
        // and kept for the smaller ones that follow.
        // A direct single-candidate request records the pin
        // without reordering anything.
        if let Some(plan) = &mut affinity {
            if let Some(pin) = &plan.prior {
                if let Some(pos) = candidates.iter().position(|c| &c.model == pin) {
                    // An explicit client `provider.sort` (or
                    // stated `preferred_max_latency` ceiling)
                    // is a segment boundary of the same kind
                    // as `order`: affinity promotion (and
                    // spill) must not move the pin ahead of a
                    // candidate the sort/ceiling ranked first.
                    // A pin left behind the head is merely
                    // blocked and kept, never overwritten by
                    // whoever was put first.
                    if pref_sort.is_some() || pref_latency.is_some() || pref_throughput.is_some() {
                        if pos > 0 {
                            plan.prior_blocked = true;
                        }
                    } else {
                        // Tiers are contiguous here (see
                        // `tier_rank`): the pin's tier is the
                        // same-rank segment around it. A demoted
                        // pin (rank > 0) is merely blocked. The
                        // promotion segment is narrower still:
                        // same tier AND same explicit order rank
                        // (wave 46 audit) — a pin the client
                        // ordered behind another provider (or left
                        // unlisted behind listed ones) is blocked
                        // by that order and kept, never promoted
                        // past it.
                        let pin_rank = tier_rank(&candidates[pos]);
                        let pin_order_rank = order_rank(&candidates[pos]);
                        // A `models[]` pin promotes only inside
                        // its own list entry (wave 48): list
                        // order wins over a warm cache, so a
                        // pin in a later entry is merely
                        // blocked and kept, never promoted
                        // ahead of an earlier entry.
                        let pin_list_rank = list_rank(&candidates[pos]);
                        let tier_start = candidates
                            .iter()
                            .position(|c| tier_rank(c) == pin_rank)
                            .unwrap_or(pos);
                        let mut segment_start = pos;
                        while segment_start > tier_start
                            && order_rank(&candidates[segment_start - 1]) == pin_order_rank
                            && list_rank(&candidates[segment_start - 1]) == pin_list_rank
                        {
                            segment_start -= 1;
                        }
                        let mut segment_end = pos + 1;
                        while segment_end < candidates.len()
                            && tier_rank(&candidates[segment_end]) == pin_rank
                            && order_rank(&candidates[segment_end]) == pin_order_rank
                            && list_rank(&candidates[segment_end]) == pin_list_rank
                        {
                            segment_end += 1;
                        }
                        if pin_rank > 0 || segment_start > tier_start {
                            plan.prior_blocked = true;
                        }
                        if pos > segment_start {
                            let pinned = candidates.remove(pos);
                            candidates.insert(segment_start, pinned);
                            plan.moved_from = Some(pos);
                        }
                        // Prefix-herding spill: a prefix-derived
                        // pin is shared by every session with the
                        // same stable prefix, so promotion can
                        // herd a fleet onto one model. When the
                        // pinned model is carrying far more
                        // in-flight attempts than the candidate
                        // directly behind it, divert a bounded
                        // share (one request in four per pin, by
                        // ticket) to that neighbour: demote the
                        // pin exactly one position, so it stays
                        // the immediate fallback if the neighbour
                        // fails or blocks at reserve. Explicit
                        // session/cache-key pins never spill —
                        // that identity is the client's own, and
                        // its cache warmth is not ours to trade.
                        // The neighbour must be in the same
                        // demotion tier (spill never promotes a
                        // stated-incapable or stated-too-small
                        // candidate), from a
                        // different provider (same-provider spill
                        // does not relieve the herd), in the same
                        // stated free class (spill never spends
                        // past a free/paid boundary), and Ready
                        // by a non-consuming, non-minting peek —
                        // as must the pin itself (a cooling pin
                        // is blocked, not herding). In-flight
                        // reads are likewise non-minting. A cache
                        // pre-warm never spills (wave 38 audit),
                        // exactly as it disables judge retry above:
                        // it exists to warm the pinned candidate's
                        // prompt cache, and spilling would warm the
                        // neighbour's instead.
                        if !prewarm
                            && plan.source == AffinitySource::Prefix
                            && segment_start + 1 < segment_end
                        {
                            let pinned = &candidates[segment_start];
                            let alt = &candidates[segment_start + 1];
                            let different_provider =
                                match (split_model(&pinned.model), split_model(&alt.model)) {
                                    (Some((pin_provider, _)), Some((alt_provider, _))) => {
                                        pin_provider != alt_provider
                                    }
                                    _ => false,
                                };
                            let pin_in_flight = self.health.in_flight(pinned);
                            let alt_in_flight = self.health.in_flight(alt);
                            let herding = pin_in_flight >= PREFIX_SPILL_MIN_IN_FLIGHT
                                && u64::from(pin_in_flight)
                                    >= u64::from(alt_in_flight) * PREFIX_SPILL_ALT_MULTIPLIER
                                        + PREFIX_SPILL_ALT_MARGIN;
                            if different_provider
                                && tier_rank(alt) == pin_rank
                                && pinned.free == alt.free
                                && herding
                                && self.health.peek(pinned).is_ready()
                                && self.health.peek(alt).is_ready()
                            {
                                if let Some(store) = &self.affinity {
                                    let ticket = store.next_spill_ticket(&plan.key, Instant::now());
                                    if ticket.is_some_and(|t| t % PREFIX_SPILL_TICKET_MODULUS == 0)
                                    {
                                        candidates.swap(segment_start, segment_start + 1);
                                        plan.spilled_to =
                                            Some(candidates[segment_start].model.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Vibe-Link Judge Retry: rotate by the retry ordinal so
        // successive judge retries advance through the chain
        // (1 = second candidate, 2 = third, wrapping).
        if ordinal > 0 && candidates.len() > 1 {
            let shift = ordinal % candidates.len();
            candidates.rotate_left(shift);
        }

        // The walk's wall-clock bound: the operator budget,
        // tightened by the client's resolved deadline when
        // one arrived (already `min(operator, header)` from
        // ingress). Same origin and scope either way.
        let budget = client_deadline.map_or(self.policy.request_budget, |d| {
            std::time::Duration::from_millis(d.effective_ms())
        });
        let deadline = instant_plus(Instant::now(), budget);
        // The client deadline bound this walk's end (see
        // `RouteExplanation::deadline_exhausted`): set where
        // the deadline is reached mid-walk, an attempt ends
        // because of it, or a blocked wait is refused for
        // crossing it. Booked into the explanation only on
        // a terminal (non-served) exit.
        let mut deadline_bound_walk = false;
        // Terminal-status honesty. Two different ways a chain can
        // end without an attempt succeeding, and they must not be
        // conflated:
        // * attempts were made and failed — surface the most
        //   informative upstream status (see `terminal_rank`),
        //   not blindly the last candidate's;
        // * no attempt could be made — 429 only when a candidate
        //   was actually rate-limited (full RPM window); a chain
        //   blocked purely by failure cooldown / open circuit /
        //   busy canary is 503, with the earliest reopen as
        //   Retry-After where known. The old code returned 429
        //   with a fabricated Retry-After for a provider that was
        //   simply down.
        let mut best_failure: Option<TerminalFailure> = None;
        let mut failures = 0usize;
        let mut all_malformed = true;
        let mut all_format_mismatch = true;
        // Earliest reopen per blocking kind, final pass.
        let mut blocked_rate_limited: Option<Instant> = None;
        let mut blocked_cooldown: Option<Instant> = None;
        let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
        // `fell_back_past` accounting, computed at success from
        // distinct models passed over: candidates that failed
        // (any pass), candidates blocked-skipped in the serving
        // pass, and capability/budget-skipped candidates that
        // stood ahead of the server. Blocked-skipped resets per
        // pass, so a primary that waits out its cooldown and
        // then serves counts 0, while a fallback serving past a
        // still-blocked primary counts it — the server caches
        // only at 0, so undercounting caches a fallback answer
        // as the primary's.
        let mut passed_over: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Distinct candidates ever blocked (any pass), for the
        // terminal failover count: a candidate blocked in an
        // earlier wait pass was still passed over, even when a
        // later pass gives it a different verdict.
        let mut blocked_ever: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Total time slept waiting for blocked candidates,
        // bounded by `max_blocked_wait` across all wait passes.
        let mut waited_total = std::time::Duration::ZERO;
        // Any contacted attempt across both passes: a budget
        // that runs out while *waiting* for blocked candidates
        // (nothing ever contacted) must surface as the blocked
        // 429/503 + Retry-After, never as an upstream 504 — no
        // upstream was ever asked anything.
        let mut contacted_ever = false;
        // Bounded failover: contacted upstream sends across the
        // whole chain (same-candidate retries included), capped
        // by `policy.max_attempts` alongside the wall-clock
        // deadline. Blocked/malformed candidates never contacted
        // do not count.
        let mut attempts_used = 0u32;
        let mut attempt_cap_hit = false;
        // Largest stated window an upstream has already
        // refused this request for context overflow (0 = no
        // overflow evidence yet). A remaining candidate stated
        // at or below it is proven too small for this request
        // and is demoted behind larger/unknown windows; the
        // floor only rises, so a later overflow on an
        // unknown-window candidate cannot resurrect a
        // stated-too-small one ahead of the evidence.
        let mut overflow_floor = 0u32;
        // Candidates already explained as overflow-demoted, so
        // repeated overflows do not re-explain the same
        // demotion.
        let mut overflow_demoted: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Wave 44 audit B2: per-candidate blocked records
        // (rate-limited?, reopen) kept across passes, so a
        // context overflow can tell whether a *larger or
        // unknown* window is merely blocked — that candidate
        // may serve once it reopens, so the walk waits
        // (bounded) or reports the block with Retry-After
        // instead of terminal-400ing on the overflow.
        let mut blocked_records: std::collections::HashMap<String, (bool, Instant)> =
            std::collections::HashMap::new();
        let mut overflow_seen = false;
        // Providers proven quota-dead in this walk (wave 89
        // batch B): provider -> reopen. A provider-scope
        // failure (pool-less, or pooled 429/403 rotation
        // exhausted) dead-marks the provider, and later
        // same-provider candidates are explained
        // blocked_cooldown and skipped before reserve — no
        // send, no attempt-cap charge. Removal only: free /
        // price / capability gates already ran and are
        // untouched, and a distinct provider is never
        // affected. (Health provider cooling covers the
        // next request for pool-less providers; this set
        // covers pooled rotation-exhausted and any health
        // refusal at its cap, within this walk.)
        let mut quota_dead_providers: std::collections::HashMap<String, Instant> =
            std::collections::HashMap::new();

        // Bounded wait passes: staggered reopens may need more
        // than one wait (the earliest reopen can move, or a
        // candidate can still be blocked when its turn comes),
        // but never an unbounded loop — the pass cap plus the
        // total-wait cap below bound it, and an already-elapsed
        // reopen retries immediately instead of failing.
        const MAX_PASSES: u32 = 8;
        for pass in 0..MAX_PASSES {
            // The previous pass's blocked state, kept so a budget
            // that expires before this pass re-derives it (the
            // wait pass slept right up to the deadline) still
            // reports the block instead of a fabricated timeout.
            let prev_blocked = (blocked_rate_limited, blocked_cooldown);
            blocked_rate_limited = None;
            blocked_cooldown = None;
            // Only a *contacted* attempt suppresses the wait pass:
            // a malformed member or a local no-contact refusal
            // says nothing about the rate-limited members behind
            // it, and waiting for their reopen is still right.
            let mut contacted_any = false;
            let mut blocked_this_pass: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            // One attempt (or block verdict) per distinct model
            // per pass: a duplicate combo member that is locally
            // cooling must not be re-attempted later in the same
            // pass just because blocked candidates leave
            // `attempted` for the wait pass.
            let mut seen_this_pass: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            // Index walk, not an iterator: a context-overflow
            // failure reorders the untried tail in place
            // (larger stated windows first), which an iterator
            // borrow would forbid. Every `continue` below
            // advances `pos` first.
            let mut pos = 0usize;
            while pos < candidates.len() {
                let cand = candidates[pos].clone();
                if Instant::now() >= deadline {
                    if client_deadline.is_some_and(|d| d.client_binding()) {
                        deadline_bound_walk = true;
                    }
                    explain_remainder!(
                        pos,
                        AttemptOutcomeCode::NotTriedDeadline,
                        attempted,
                        seen_this_pass
                    );
                    let blocked_known = blocked_rate_limited.is_some()
                        || blocked_cooldown.is_some()
                        || prev_blocked.0.is_some()
                        || prev_blocked.1.is_some();
                    if contacted_ever || !blocked_known {
                        record_failure(
                            &mut best_failure,
                            &mut failures,
                            &mut all_malformed,
                            &mut all_format_mismatch,
                            TerminalFailure {
                                status: 504,
                                detail: match client_deadline {
                                    Some(d) if d.client_binding() => d.exhausted_detail(),
                                    _ => "request budget exhausted".to_string(),
                                },
                                malformed: false,
                                budget: false,
                                format_mismatch: false,
                                context_overflow: false,
                                retry_after: None,
                                upstream: UpstreamErrorFields::default(),
                            },
                        );
                    } else {
                        // Budget spent waiting for blocked
                        // candidates: restore the block so the
                        // terminal report is the honest
                        // 429/503 + Retry-After.
                        if blocked_rate_limited.is_none() {
                            blocked_rate_limited = prev_blocked.0;
                        }
                        if blocked_cooldown.is_none() {
                            blocked_cooldown = prev_blocked.1;
                        }
                    }
                    // A client deadline that ended the walk
                    // names itself in the terminal detail
                    // when the best failure so far is only a
                    // timeout it caused (equal rank keeps the
                    // earlier detail under `record_failure`):
                    // the client set this bound, so "upstream
                    // timed out" alone would misattribute
                    // it. A better upstream verdict (429,
                    // 401/403, 402, an explicit 4xx) still
                    // wins untouched.
                    if let Some(d) = client_deadline.filter(|d| d.client_binding()) {
                        if let Some(best) = &mut best_failure {
                            if matches!(best.status, 504 | 408)
                                && !best.budget
                                && !best.format_mismatch
                                && !best.malformed
                            {
                                best.detail = d.exhausted_detail();
                            }
                        }
                    }
                    break;
                }
                if attempts_used >= self.policy.max_attempts {
                    // Attempt cap reached: stop walking the chain
                    // and surface the best failure so far. Note it
                    // in the detail once so the bound is visible,
                    // not a mystery truncation.
                    if !attempt_cap_hit {
                        attempt_cap_hit = true;
                        explain_remainder!(
                            pos,
                            AttemptOutcomeCode::NotTriedAttemptCap,
                            attempted,
                            seen_this_pass
                        );
                        if let Some(best) = &mut best_failure {
                            best.detail.push_str(&format!(
                                " (attempt cap {} reached; remaining candidates not tried)",
                                self.policy.max_attempts
                            ));
                        }
                    }
                    break;
                }
                // Skip candidates already attempted in this request
                // — on every pass, so a duplicate stored combo
                // member is never charged (or contacted) twice in
                // one pass either. Blocked candidates are not in
                // `attempted`, so the wait pass still retries them.
                if attempted.contains(&cand.model) {
                    pos += 1;
                    continue;
                }
                if !seen_this_pass.insert(cand.model.clone()) {
                    pos += 1;
                    continue;
                }
                // A malformed candidate (stored combo member that
                // is a combo/alias name, no `provider/model` slash)
                // is rejected before reserving: no RPM slot charged,
                // no half-open canary claimed for a provider that
                // will never be contacted.
                if split_model(&cand.model).is_none() {
                    attempted.insert(cand.model.clone());
                    passed_over.insert(cand.model.clone());
                    let mut entry = explain_entry(&cand, AttemptOutcomeCode::Malformed);
                    entry.status = Some(404);
                    explain_push!(entry);
                    record_failure(
                        &mut best_failure,
                        &mut failures,
                        &mut all_malformed,
                        &mut all_format_mismatch,
                        TerminalFailure {
                            status: 404,
                            detail: format!(
                                "combo member `{}` is not a concrete `provider/model` id",
                                cand.model
                            ),
                            malformed: true,
                            budget: false,
                            format_mismatch: false,
                            context_overflow: false,
                            retry_after: None,
                            upstream: UpstreamErrorFields::default(),
                        },
                    );
                    pos += 1;
                    continue;
                }
                // Quota-dead provider sibling (wave 89 batch
                // B): skip before reserve, explained as
                // blocked_cooldown with the reopen, charging
                // neither a send nor the attempt cap.
                if split_model(&cand.model).is_some() {
                    // Exact twins share the quota-dead
                    // verdict (wave 97 batch A): the map
                    // keys on the canonical health
                    // provider, not the raw twin id.
                    let provider_id = cand.health_provider_id();
                    if let Some(&until) = quota_dead_providers.get(provider_id) {
                        if until > Instant::now() {
                            blocked_records.insert(cand.model.clone(), (false, until));
                            blocked_cooldown =
                                Some(blocked_cooldown.map_or(until, |x| x.min(until)));
                            blocked_this_pass.insert(cand.model.clone());
                            blocked_ever.insert(cand.model.clone());
                            let mut entry =
                                explain_entry(&cand, AttemptOutcomeCode::BlockedCooldown);
                            entry.blocked_for_ms = Some(ms_until(until));
                            explain_push!(entry);
                            if let Some(plan) = &mut affinity {
                                if plan.prior.as_deref() == Some(cand.model.as_str()) {
                                    plan.prior_blocked = true;
                                }
                            }
                            pos += 1;
                            continue;
                        }
                        quota_dead_providers.remove(provider_id);
                    }
                }
                // Lazy reservation: a slot is consumed only when we are about
                // to execute this candidate, never upfront for the whole chain.
                let attempt_started = Instant::now();
                let (usability, reservation) = self.health.reserve_claim(&cand);
                match usability {
                    Usability::Ready => {}
                    Usability::Cooldown(t) => {
                        blocked_records.insert(cand.model.clone(), (false, t));
                        blocked_cooldown = Some(blocked_cooldown.map_or(t, |x| x.min(t)));
                        blocked_this_pass.insert(cand.model.clone());
                        blocked_ever.insert(cand.model.clone());
                        let mut entry = explain_entry(&cand, AttemptOutcomeCode::BlockedCooldown);
                        entry.blocked_for_ms = Some(ms_until(t));
                        explain_push!(entry);
                        if let Some(plan) = &mut affinity {
                            if plan.prior.as_deref() == Some(cand.model.as_str()) {
                                plan.prior_blocked = true;
                            }
                        }
                        pos += 1;
                        continue;
                    }
                    Usability::RateLimited(t) => {
                        blocked_records.insert(cand.model.clone(), (true, t));
                        blocked_rate_limited = Some(blocked_rate_limited.map_or(t, |x| x.min(t)));
                        blocked_this_pass.insert(cand.model.clone());
                        blocked_ever.insert(cand.model.clone());
                        let mut entry =
                            explain_entry(&cand, AttemptOutcomeCode::BlockedRateLimited);
                        entry.blocked_for_ms = Some(ms_until(t));
                        explain_push!(entry);
                        if let Some(plan) = &mut affinity {
                            if plan.prior.as_deref() == Some(cand.model.as_str()) {
                                plan.prior_blocked = true;
                            }
                        }
                        pos += 1;
                        continue;
                    }
                }

                attempted.insert(cand.model.clone());
                // An untried distinct candidate behind this
                // one is a real alternative to fail over to
                // only when it could actually serve next
                // (wave 81 batch B): it arms the opt-in
                // per-member elapsed cap and the Retry-After
                // failover-instead-of-sleep rule inside
                // `attempt`, so counting an ineligible tail
                // cut the only serve into a terminal
                // timeout. Eligible means: the attempt cap
                // still leaves a send for it after this
                // candidate's (`attempts_used + 1 <
                // max_attempts`; a capped member then
                // reserves that send for the alternative —
                // wave 82 batch B — so same-candidate
                // retries / key rotation cannot consume it
                // and strand the alternative the cap exists
                // to fail over to), a
                // demotion tier no worse than this
                // candidate's with a stated window above
                // the context-overflow floor, health Ready
                // on a non-consuming peek, a known wire
                // format (absent provider = no format =
                // never contactable) that is Anthropic
                // when the request requires it, and
                // known-free when the daily budget is over.
                // The sole/last member (or one followed
                // only by duplicates, already-attempted, or
                // malformed members — wave 51 audit) has no
                // alternative and stays uncapped.
                let require_anthropic_format = body
                    .get("_vibe_require_anthropic_format")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || body
                        .get("_vibe_prewarm")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let current_tier = tier_rank(&cand);
                let tail = &candidates[pos + 1..];
                // Credential verdicts cache per provider
                // for this check (wave 92 batch A): secret
                // resolution may read files, and a tail
                // naming one provider repeatedly must not
                // re-read per member.
                let mut credential_cache: std::collections::HashMap<String, bool> =
                    std::collections::HashMap::new();
                let over_budget = !tail.is_empty()
                    && attempts_used + 1 < self.policy.max_attempts
                    && self.budget.over_budget();
                let has_alternative = attempts_used + 1 < self.policy.max_attempts
                    && tail.iter().any(|c| {
                        c.model != cand.model
                            && !attempted.contains(&c.model)
                            && quota_dead_providers
                                .get(c.health_provider_id())
                                .is_none_or(|until| *until <= Instant::now())
                            && split_model(&c.model).is_some()
                            && tier_rank(c) <= current_tier
                            && c.context_length
                                .is_none_or(|window| window > overflow_floor)
                            && self.health.peek(c).is_ready()
                            // A credential-dead tail is no
                            // alternative (wave 92 batch A):
                            // arming the member cap for it
                            // cut a serving primary to fail
                            // over to a candidate that cannot
                            // authenticate. Non-parking
                            // verdict (wave 101 batch B): a
                            // cold file-secret tail parked
                            // this worker up to 2s per
                            // distinct provider before the
                            // attempt even started; unknown
                            // is not a proven alternative,
                            // so the primary stays uncapped
                            // this once and the refresh
                            // lands for the next request.
                            && {
                                let provider_id =
                                    c.model.split('/').next().unwrap_or(&c.model);
                                *credential_cache
                                    .entry(provider_id.to_string())
                                    .or_insert_with(|| {
                                        self.registry.credential_servable_nonblocking(c)
                                    })
                            }
                            && match self.registry.candidate_format(c) {
                                Some(format) => {
                                    !require_anthropic_format
                                        || format == vibe_router_core::WireFormat::Anthropic
                                }
                                None => false,
                            }
                            // A free-only tail that is metered
                            // in its resolve snapshot is no
                            // alternative (wave 93 batch A
                            // finding 9): execution revalidates
                            // require_unmetered and would refuse
                            // it locally, so arming the member
                            // cap for it cut the only serve.
                            // Unmetered is known-free or
                            // subscription with no nonzero
                            // persisted rate, as at execution.
                            && (!c.require_unmetered
                                || (!c.offer_blocks_known_free()
                                    && (c.free == Some(true) || c.subscription)
                                    && !c
                                        .persisted_rate
                                        .as_deref()
                                        .is_some_and(|rate| rate.is_nonzero())))
                            && (!over_budget || c.free == Some(true))
                    });
                match self
                    .attempt(
                        &cand,
                        &body,
                        operation,
                        multipart.as_deref(),
                        stream,
                        deadline,
                        attempt_started,
                        has_alternative,
                        AttemptGate {
                            claim: reservation.claim,
                            in_flight_owned: reservation.in_flight_owned,
                            rpm_generation: reservation.rpm_generation,
                            needs_tools,
                            has_image,
                            data_policy_requirement: data_policy_requirement.clone(),
                            price_ceiling,
                        },
                        &mut attempts_used,
                        trace,
                        client_deadline,
                    )
                    .await
                {
                    Ok((mut routed, entry)) => {
                        explain_push!(entry);
                        let mut past: std::collections::HashSet<&str> = passed_over
                            .iter()
                            .chain(blocked_this_pass.iter())
                            .map(String::as_str)
                            .collect();
                        for (index, model) in &pre_skipped {
                            if *index < cand.index {
                                past.insert(model.as_str());
                            }
                        }
                        past.remove(cand.model.as_str());
                        routed.fell_back_past = past.len();
                        if let Some(e) = explain.as_mut() {
                            e.served = Some(cand.model.clone());
                            e.fell_back_past = Some(routed.fell_back_past);
                            e.failovers = routed.fell_back_past;
                        }
                        affinity_finalize!(Some(cand.model.as_str()));
                        affinity_refresh_blocked!(Some(cand.model.as_str()));
                        // Record the pin on success only (a
                        // stream that opened counts: the
                        // provider is serving this session's
                        // prefix). A merely-blocked prior pin
                        // is kept — see `should_record`.
                        if let (Some(store), Some(plan)) = (&self.affinity, &affinity) {
                            if plan.should_record(&cand.model) {
                                store.record(
                                    plan.key,
                                    &cand.model,
                                    self.policy.affinity_ttl,
                                    Instant::now(),
                                );
                            }
                        }
                        // Round-robin sticky batch: count this
                        // success at completion (a stream that
                        // opened counts, like the affinity
                        // pin; a later mid-stream failure does
                        // not un-count it). The serving member
                        // becomes current — after a failover
                        // that is the member that actually
                        // served, and the failed member's
                        // batch is untouched. A cache pre-warm
                        // never counts: it is not client load
                        // to spread, and counting it would
                        // rotate away from the cache it just
                        // warmed. Failures and client errors
                        // record nothing.
                        if !prewarm {
                            if let Some((combo, members, sticky_limit)) = &round_robin {
                                self.rotation.record_success(
                                    combo,
                                    members,
                                    &cand.model,
                                    *sticky_limit,
                                );
                            }
                        }
                        return Ok(routed);
                    }
                    Err(f) => {
                        if f.deadline_exhausted {
                            deadline_bound_walk = true;
                        }
                        // A client error stops the chain: the next
                        // provider would see the same bad request,
                        // so do not punish them for it. Context
                        // overflow is the exception while a larger
                        // stated window (or an unknown window,
                        // which may be larger) remains untried:
                        // that candidate may serve the very
                        // request this one refused for size. With
                        // none left, the overflow is terminal
                        // exactly like a client error — burning
                        // attempts on windows the overflow
                        // evidence already rules out would only
                        // mask the honest 400.
                        let overflow_floor_now = if f.context_overflow {
                            overflow_floor.max(cand.context_length.unwrap_or(0))
                        } else {
                            overflow_floor
                        };
                        // A larger window blocked earlier in
                        // the walk (cooldown / rate limit)
                        // counts too: whether it stood ahead
                        // of or behind the overflowing
                        // candidate must not decide if the
                        // demoted tail gets its last-resort
                        // attempt (wave 43 audit).
                        let larger_remains = f.context_overflow
                            && (candidates[pos + 1..].iter().any(|c| {
                                !attempted.contains(&c.model)
                                    && !seen_this_pass.contains(&c.model)
                                    && c.context_length.is_none_or(|w| w > overflow_floor_now)
                            }) || candidates.iter().any(|c| {
                                !attempted.contains(&c.model)
                                    && blocked_ever.contains(&c.model)
                                    && c.context_length.is_none_or(|w| w > overflow_floor_now)
                            }));
                        if matches!(*f.err, RouterError::Upstream { .. }) && !larger_remains {
                            explain_push!(*f.explanation);
                            // Parity with the success path (wave 33
                            // audit M3): only demoted/budget-skipped
                            // candidates that stood *ahead* of the
                            // terminal candidate were passed over;
                            // one behind it was never reached.
                            let passed: std::collections::HashSet<&str> = passed_over
                                .iter()
                                .chain(blocked_ever.iter())
                                .map(String::as_str)
                                .chain(
                                    pre_skipped
                                        .iter()
                                        .filter(|(index, _)| *index < cand.index)
                                        .map(|(_, m)| m.as_str()),
                                )
                                .chain(std::iter::once(cand.model.as_str()))
                                .collect();
                            if let Some(e) = explain.as_mut() {
                                e.failovers = passed.len().saturating_sub(1);
                            }
                            if let Some(plan) = &mut affinity {
                                if plan.prior.as_deref() == Some(cand.model.as_str()) {
                                    // Wave 44 audit B1: the pin
                                    // refusing for context size
                                    // says nothing about its
                                    // health for the session's
                                    // normal turns — merely
                                    // blocked for this request,
                                    // never a contacted failure
                                    // that overwrites the pin.
                                    if f.context_overflow {
                                        plan.prior_blocked = true;
                                    } else {
                                        plan.prior_contacted_failed = true;
                                    }
                                }
                            }
                            affinity_finalize!(None);
                            affinity_refresh_blocked!(None);
                            if deadline_bound_walk {
                                if let Some(e) = explain.as_mut() {
                                    e.deadline_exhausted = true;
                                }
                            }
                            // Wave 49 audit: an earlier
                            // candidate's stated wait (or a
                            // blocked reopen) is still when a
                            // retry may reach it; the
                            // chain-stopping error must not
                            // drop it.
                            let mut err = *f.err;
                            if let RouterError::Upstream {
                                retry_after_secs, ..
                            } = &mut err
                            {
                                let earliest = [
                                    best_failure.as_ref().and_then(|b| b.retry_after),
                                    blocked_rate_limited,
                                    blocked_cooldown,
                                ]
                                .into_iter()
                                .flatten()
                                .min()
                                .map(secs_until);
                                *retry_after_secs = match (*retry_after_secs, earliest) {
                                    (Some(a), Some(b)) => Some(a.min(b)),
                                    (a, b) => a.or(b),
                                };
                            }
                            return Err(err);
                        }
                        explain_push!((*f.explanation).clone());
                        if let Some(until) = f.quota_dead_reopen {
                            if split_model(&cand.model).is_some() {
                                let entry = quota_dead_providers
                                    .entry(cand.health_provider_id().to_string())
                                    .or_insert(until);
                                if *entry < until {
                                    *entry = until;
                                }
                            }
                        }
                        if let Some(plan) = &mut affinity {
                            if plan.prior.as_deref() == Some(cand.model.as_str()) {
                                if f.context_overflow {
                                    // Wave 44 audit B1 (failover
                                    // path): same as the terminal
                                    // path — size refusal keeps
                                    // the pin.
                                    plan.prior_blocked = true;
                                } else if f.contacted {
                                    plan.prior_contacted_failed = true;
                                } else if f.blocked_until.is_some() {
                                    // Locally blocked (all keys
                                    // cooling): merely blocked,
                                    // like a health cooldown.
                                    plan.prior_blocked = true;
                                }
                            }
                        }
                        contacted_any = contacted_any || f.contacted;
                        contacted_ever = contacted_ever || f.contacted;
                        if f.context_overflow {
                            overflow_seen = true;
                        }
                        if let Some(until) = f.blocked_until {
                            blocked_records.insert(cand.model.clone(), (false, until));
                            blocked_cooldown =
                                Some(blocked_cooldown.map_or(until, |x| x.min(until)));
                            if !f.contacted {
                                // Blocked, not attempted (all keys
                                // cooling): the wait pass may retry
                                // this candidate once it reopens,
                                // exactly like a health cooldown.
                                attempted.remove(&cand.model);
                                blocked_this_pass.insert(cand.model.clone());
                                blocked_ever.insert(cand.model.clone());
                            }
                        }
                        if f.contacted || f.blocked_until.is_none() {
                            passed_over.insert(cand.model.clone());
                        }
                        tracing::warn!(candidate = %cand, "falling over: {}", f.err);
                        // A pre-contact budget exhaustion (the
                        // wait pass slept to the deadline, then
                        // this candidate's attempt found no budget
                        // left) is not an upstream timeout: when
                        // a block is known and nothing was ever
                        // contacted, the blocked 429/503 +
                        // Retry-After below is the honest report.
                        let budget_spent_waiting = !f.contacted
                            && f.status == 504
                            && !contacted_ever
                            && (blocked_rate_limited.is_some()
                                || blocked_cooldown.is_some()
                                || prev_blocked.0.is_some()
                                || prev_blocked.1.is_some());
                        if budget_spent_waiting {
                            if blocked_rate_limited.is_none() {
                                blocked_rate_limited = prev_blocked.0;
                            }
                            if blocked_cooldown.is_none() {
                                blocked_cooldown = prev_blocked.1;
                            }
                        } else {
                            record_failure(
                                &mut best_failure,
                                &mut failures,
                                &mut all_malformed,
                                &mut all_format_mismatch,
                                TerminalFailure {
                                    status: f.status,
                                    detail: f.err.message(),
                                    malformed: matches!(*f.err, RouterError::ModelNotFound { .. }),
                                    budget: f.budget,
                                    format_mismatch: f.format_mismatch,
                                    context_overflow: f.context_overflow,
                                    retry_after: f
                                        .retry_after
                                        .map(|d| instant_plus(Instant::now(), d)),
                                    upstream: (*f.upstream).clone(),
                                },
                            );
                        }
                        if f.context_overflow {
                            // Fail over preferring a larger
                            // window: raise the proven-too-small
                            // floor and reorder the untried tail
                            // — larger stated windows first
                            // (largest first, fewest attempts),
                            // unknown windows next (never
                            // demoted on absence of evidence),
                            // stated at-or-below the floor last
                            // as a last resort if the larger
                            // candidates fail some other way.
                            // Bounded by the same attempt cap
                            // and deadline checked at the top of
                            // the walk; the reorder itself
                            // contacts nobody.
                            overflow_floor = overflow_floor_now;
                            let floor = overflow_floor;
                            for rest in &candidates[pos + 1..] {
                                if rest.context_length.is_some_and(|w| w <= floor)
                                    && !attempted.contains(&rest.model)
                                    && !seen_this_pass.contains(&rest.model)
                                    && overflow_demoted.insert(rest.model.clone())
                                {
                                    explain_push!(explain_entry(
                                        rest,
                                        AttemptOutcomeCode::DemotedContext
                                    ));
                                    pre_skipped.push((rest.index, rest.model.clone()));
                                }
                            }
                            // Capability tier stays primary:
                            // a larger window that is stated
                            // incapable of this request (tools
                            // / vision) must not jump ahead of
                            // a capable candidate on window
                            // size alone.
                            // Wave 44 audit B3: auto ladders
                            // (`auto`, `auto/cheap`,
                            // `auto/tiered`, …) are ordered
                            // by tier/cost/latency on
                            // purpose; sorting their larger
                            // windows biggest-first silently
                            // promoted the most expensive /
                            // slowest member over the
                            // ladder's own next choice.
                            // Ladders keep their order
                            // within each rank (stable
                            // sort); explicit chains keep
                            // largest-first (fewest
                            // attempts).
                            let ladder_order = candidates[pos + 1..].iter().any(|c| {
                                c.combo
                                    .as_deref()
                                    .is_some_and(|n| n == "auto" || n.starts_with("auto/"))
                            });
                            candidates[pos + 1..].sort_by_key(|c| {
                                let incapable = (needs_tools && c.supports_tools == Some(false))
                                    || (has_image && c.supports_vision == Some(false));
                                let rank = match c.context_length {
                                    Some(w) if w > floor => 0u8,
                                    None => 1,
                                    Some(_) => 2,
                                };
                                (
                                    incapable,
                                    rank,
                                    std::cmp::Reverse(if ladder_order {
                                        0
                                    } else {
                                        c.context_length.unwrap_or(0)
                                    }),
                                )
                            });
                            tracing::info!(
                                candidate = %cand,
                                floor,
                                "context overflow; remaining chain reordered larger-window first"
                            );
                        }
                        pos += 1;
                    }
                }
            }

            // Nothing succeeded. Only wait-and-retry when *no*
            // candidate could be attempted (all blocked), the
            // earliest reopen is inside the remaining budget, and
            // the total wait stays within `max_blocked_wait` —
            // "wait instead of provoking", but capped: sleeping
            // inside the request for a whole 30s cooldown (the old
            // behaviour, bounded only by the 180s budget) queued
            // every request behind the block and collapsed
            // throughput under load. Beyond the cap, fail fast:
            // the terminal reporting below answers the honest
            // 429/503 + Retry-After and the client decides.
            // Staggered reopens get further passes while the cap
            // allows: the earliest reopen may pass with its
            // candidate still blocked (keys reopen one by one),
            // and a reopen that already elapsed during the pass
            // retries immediately rather than failing terminally.
            // Wave 44 audit B2: earliest reopen among blocked
            // candidates whose window is larger than the
            // overflow floor (or unknown) and that were never
            // attempted. A blocked smaller/equal window is
            // proven too small and never resurrects the walk.
            let blocked_larger = if overflow_seen {
                candidates
                    .iter()
                    .filter(|c| {
                        !attempted.contains(&c.model)
                            && c.context_length.is_none_or(|w| w > overflow_floor)
                    })
                    .filter_map(|c| blocked_records.get(&c.model).copied())
                    .min_by_key(|(_, until)| *until)
            } else {
                None
            };
            if (!contacted_any || blocked_larger.is_some())
                && !attempt_cap_hit
                && pass + 1 < MAX_PASSES
            {
                // A format refusal plus only blocked
                // candidates whose format cannot serve:
                // waiting buys a second refusal (wave 91
                // batch C H2), so report the 400 now.
                let format_blocked_dead = failures > 0
                    && all_format_mismatch
                    && !self.blocked_format_servable(
                        &candidates,
                        &blocked_records,
                        &attempted,
                        &body,
                        operation,
                    );
                let reopen = if format_blocked_dead {
                    None
                } else if contacted_any {
                    // Contacted only for the overflow: wait
                    // for the blocked larger window, not for
                    // any blocked candidate.
                    blocked_larger.map(|(_, until)| until)
                } else {
                    [blocked_rate_limited, blocked_cooldown]
                        .into_iter()
                        .flatten()
                        .min()
                };
                if let Some(until) = reopen {
                    let now = Instant::now();
                    if until <= now {
                        continue;
                    }
                    let wait = until.saturating_duration_since(now);
                    let remaining = deadline.saturating_duration_since(now);
                    if waited_total.saturating_add(wait) <= self.policy.max_blocked_wait
                        && wait < remaining
                    {
                        tracing::info!("all candidates blocked; waiting {wait:?}");
                        sleep(wait).await;
                        waited_total = waited_total.saturating_add(wait);
                        continue;
                    }
                    // A wait that fits the blocked-wait cap
                    // but crosses the client deadline was
                    // refused by the deadline, not the cap.
                    if client_deadline.is_some_and(|d| d.client_binding())
                        && waited_total.saturating_add(wait) <= self.policy.max_blocked_wait
                        && wait >= remaining
                    {
                        deadline_bound_walk = true;
                    }
                    tracing::info!(
                        "all candidates blocked; reopen in {wait:?} exceeds \
                         max_blocked_wait {:?} or the remaining budget; \
                         failing fast",
                        self.policy.max_blocked_wait
                    );
                }
            }
            break;
        }

        if deadline_bound_walk {
            if let Some(e) = explain.as_mut() {
                e.deadline_exhausted = true;
            }
        }
        // Nothing served: finalize the affinity outcome
        // (blocked when the pin was merely blocked or never
        // reached, miss with no usable pin, failed when the
        // pin was contacted and failed). No pin is recorded
        // on total failure.
        affinity_finalize!(None);
        affinity_refresh_blocked!(None);
        // Terminal failover transitions over the distinct
        // candidates passed over (failed / blocked / demoted /
        // budget-skipped), minus the terminal one. Exact even
        // when the attempt trail truncated at its cap.
        {
            // Same parity at the terminal verdict: a demoted /
            // budget-skipped candidate behind every candidate
            // that was attempted or blocked (attempt cap,
            // deadline) was never passed over.
            let furthest = candidates
                .iter()
                .filter(|c| {
                    attempted.contains(&c.model)
                        || blocked_ever.contains(&c.model)
                        || passed_over.contains(&c.model)
                })
                .map(|c| c.index)
                .max();
            let passed: std::collections::HashSet<&str> = passed_over
                .iter()
                .chain(blocked_ever.iter())
                .map(String::as_str)
                .chain(
                    pre_skipped
                        .iter()
                        .filter(|(index, _)| furthest.is_some_and(|f| *index < f))
                        .map(|(_, m)| m.as_str()),
                )
                .collect();
            if let Some(e) = explain.as_mut() {
                e.failovers = passed.len().saturating_sub(1);
            }
        }
        // Wave 44 audit B2 (terminal half): the wait pass was
        // not possible (reopen beyond the bounded wait, cap, or
        // deadline) but a larger/unknown window is still merely
        // blocked — the blocked verdict with Retry-After is the
        // actionable answer, never the overflow 400, which
        // would tell the client the request can never fit.
        let blocked_larger_terminal = if overflow_seen {
            candidates
                .iter()
                .filter(|c| {
                    !attempted.contains(&c.model)
                        && c.context_length.is_none_or(|w| w > overflow_floor)
                })
                .filter_map(|c| blocked_records.get(&c.model).copied())
                .min_by_key(|(_, until)| *until)
        } else {
            None
        };
        if let Some(best) = best_failure {
            // Malformed members (or format refusals) plus genuinely
            // blocked members: the block (429/cooldown with
            // Retry-After) is the actionable verdict, not the
            // config/format error — a blocked candidate might serve
            // once it reopens. Fall through to the blocked
            // reporting below.
            let blocked_known = blocked_rate_limited.is_some() || blocked_cooldown.is_some();
            // Blocked reporting wins over a format
            // refusal only when a blocked candidate's
            // format could serve (wave 91 batch C H2);
            // malformed-only chains keep the old rule.
            let blocked_wins = blocked_known
                && (all_malformed
                    || (all_format_mismatch
                        && self.blocked_format_servable(
                            &candidates,
                            &blocked_records,
                            &attempted,
                            &body,
                            operation,
                        )));
            if best.context_overflow {
                if let Some((rate_limited, until)) = blocked_larger_terminal {
                    return Err(if rate_limited {
                        RouterError::RateLimited {
                            requested,
                            retry_after_secs: Some(secs_until(until)),
                            detail: "a larger-context candidate is rate-limited".to_string(),
                            upstream: Box::default(),
                        }
                    } else {
                        RouterError::AllUnavailable {
                            requested,
                            detail: "a larger-context candidate is cooling down".to_string(),
                            retry_after_secs: Some(secs_until(until)),
                            upstream: Box::default(),
                        }
                    });
                }
            }
            if !blocked_wins {
                // Every attempt was a malformed stored member: that is
                // a configuration/not-found error (404), not an
                // availability failure (503).
                if all_malformed {
                    return Err(RouterError::ModelNotFound {
                        requested,
                        detail: best.detail,
                    });
                }
                // Earliest reopen across every blocked
                // candidate, whatever blocked it (health
                // cooldown, RPM window, all-keys-cooling): the
                // terminal Retry-After is when *something* can
                // serve again, not one candidate kind's reopen.
                let earliest_blocked = [blocked_rate_limited, blocked_cooldown]
                    .into_iter()
                    .flatten()
                    .min();
                if best.budget {
                    return Err(RouterError::BudgetExceeded {
                        requested,
                        detail: best.detail,
                        retry_after_secs: earliest_blocked.map(secs_until),
                    });
                }
                // Every concrete candidate refused locally because
                // the request carries Anthropic-only features and
                // none is Anthropic-format: the request cannot be
                // served by this model/combo as configured — a 400
                // invalid-request error, not a 503 availability
                // failure retrying would fix.
                if all_format_mismatch {
                    return Err(RouterError::BadRequest(best.detail));
                }
                return Err(match best.status {
                    429 => RouterError::RateLimited {
                        requested,
                        // An upstream-stated wait is preserved:
                        // the health cooldown of the 429'd
                        // candidate may be far shorter than the
                        // wait it asked for, and advertising it
                        // invites an immediate retry into the
                        // same wall. A merely-blocked candidate
                        // reopening sooner is still the honest
                        // earliest retry. With no stated wait,
                        // the health reopen stands as before.
                        retry_after_secs: match best.retry_after {
                            Some(stated) => [Some(stated), earliest_blocked]
                                .into_iter()
                                .flatten()
                                .min()
                                .map(secs_until),
                            None => [self.earliest_reopen(&candidates), earliest_blocked]
                                .into_iter()
                                .flatten()
                                .min()
                                .map(secs_until),
                        },
                        detail: best.detail,
                        upstream: Box::new(best.upstream),
                    },
                    // Preserve explicit terminal statuses
                    // instead of masking them behind a 503:
                    // account-scoped 401/402/403 (the operator's
                    // to fix) and candidate-scoped fallback 4xx
                    // (400 invalid/unknown model-or-alias, 404
                    // gone model, 413 overflow, operator-rule
                    // fallbacks). A generic client 4xx returned
                    // early above, so what reaches here is the
                    // upstream's own refusal, surfaced with its
                    // status, wording, and stated wait.
                    400..=428 | 430..=499 => RouterError::Upstream {
                        status: best.status,
                        message: best.detail,
                        // Wave 50 audit M4: merge the earliest
                        // blocked reopen like the 429/504/503
                        // arms — a merely-blocked candidate
                        // reopening sooner is the honest
                        // earliest retry, not this arm's own
                        // stated wait alone (or none).
                        retry_after_secs: [best.retry_after, earliest_blocked]
                            .into_iter()
                            .flatten()
                            .min()
                            .map(secs_until),
                        upstream: Box::new(best.upstream),
                    },
                    // Propagate a chain-wide timeout as 504 — masking
                    // it as 503 would hide "the upstream never
                    // answered" behind "try another provider".
                    504 => RouterError::Timeout {
                        requested,
                        detail: best.detail,
                        // Wave 48 audit: a stated wait on the
                        // terminal 504 was dropped here, unlike
                        // the 429/4xx/503 arms.
                        retry_after_secs: [best.retry_after, earliest_blocked]
                            .into_iter()
                            .flatten()
                            .min()
                            .map(secs_until),
                        upstream: Box::new(best.upstream),
                    },
                    _ => RouterError::AllUnavailable {
                        requested,
                        detail: best.detail,
                        // A generic failure that stated a wait
                        // (503 + `Retry-After`) keeps it, like
                        // the 429 arm; a sooner blocked reopen
                        // still wins as the earliest retry.
                        retry_after_secs: [best.retry_after, earliest_blocked]
                            .into_iter()
                            .flatten()
                            .min()
                            .map(secs_until),
                        upstream: Box::new(best.upstream),
                    },
                });
            }
        }
        // No attempt was made: report why the chain was blocked.
        if let Some(until) = blocked_rate_limited {
            return Err(RouterError::RateLimited {
                requested,
                retry_after_secs: Some(secs_until(until)),
                detail: "all candidates are rate-limited".to_string(),
                upstream: Box::default(),
            });
        }
        if let Some(until) = blocked_cooldown {
            let secs = secs_until(until);
            return Err(RouterError::AllUnavailable {
                requested,
                detail: format!(
                    "all candidates are cooling down or behind an open circuit; \
                     earliest reopen in ~{secs}s"
                ),
                retry_after_secs: Some(secs),
                upstream: Box::default(),
            });
        }
        Err(RouterError::AllUnavailable {
            requested,
            detail: "no candidate was available".to_string(),
            retry_after_secs: None,
            upstream: Box::default(),
        })
    }

    /// Attempt one candidate: same-candidate retries per the classifier's
    /// table, then classify the final failure and record it into health.
    #[allow(clippy::too_many_arguments)]
    async fn attempt(
        &self,
        cand: &Candidate,
        body: &serde_json::Value,
        operation: UpstreamOperation,
        multipart: Option<&[MultipartPart]>,
        stream: bool,
        deadline: Instant,
        attempt_started: Instant,
        has_alternative: bool,
        mut gate: AttemptGate,
        attempts_used: &mut u32,
        trace: Option<&TraceContext>,
        client_deadline: Option<ClientDeadline>,
    ) -> Result<(Routed, AttemptExplanation), AttemptFailure> {
        // Opt-in per-member wall-clock cap (wave 50 batch
        // B): bounded by the global deadline and by
        // attempt start + cap, and only while an untried
        // candidate remains behind this one — the sole/last
        // member keeps the full global budget, so the cap
        // can only hasten failover, never manufacture a
        // terminal timeout. `member_capped` is true only
        // when the cap actually binds tighter than the
        // global deadline; a cap at/past it changes nothing
        // and must not claim the explanation flag.
        let member_deadline = match (has_alternative, self.policy.max_member_elapsed) {
            (true, Some(cap)) => deadline.min(instant_plus(attempt_started, cap)),
            _ => deadline,
        };
        let member_capped = member_deadline < deadline;
        // Wave 82 batch B: a capped member reserves one
        // contacted send for the alternative it is capped
        // in favour of. Its execute budget and retry gate
        // both hold that send back, so the alternative is
        // guaranteed a try instead of the cap merely
        // hastening a terminal attempt-cap failure.
        // Tradeoff: the capped member loses its final
        // retry / rotation send even when that send might
        // have served inside the cap, and even if the
        // alternative later turns ineligible — the
        // reservation is what makes the cap's failover
        // promise real, and it binds only when the cap
        // itself binds (`member_capped`).
        let reserve = u32::from(member_capped);
        // Set where a per-member bound (elapsed or sends)
        // is the constraint that ends this attempt; the
        // entry builder below stamps it onto whichever
        // explanation the return path builds. An atomic
        // because the builder is defined before the loop
        // that learns the verdict, and the attempt future
        // must stay `Send` across its awaits.
        let member_budget_exhausted = std::sync::atomic::AtomicBool::new(false);
        // The client deadline bound this attempt's end
        // (retry sleep refused for crossing it; the cut /
        // pre-contact paths state it on their own returns).
        let mut deadline_exhausted = false;
        let client_binding = client_deadline.is_some_and(|d| d.client_binding());
        // Explanation entry builder for this candidate: codes,
        // statuses, and counts only, built where each return
        // path knows them.
        let entry = |outcome: AttemptOutcomeCode,
                     status: Option<u16>,
                     contacted: bool,
                     verdict: Option<VerdictCode>,
                     cooldown_ms: Option<u64>,
                     blocked_for_ms: Option<u64>,
                     sends: u32| {
            let mut e = explain_entry(cand, outcome);
            e.status = status;
            e.contacted = contacted;
            e.verdict = verdict;
            e.cooldown_ms = cooldown_ms;
            e.blocked_for_ms = blocked_for_ms;
            e.sends = sends;
            e.member_budget_exhausted =
                member_budget_exhausted.load(std::sync::atomic::Ordering::Relaxed);
            Box::new(e)
        };
        // Contacted upstream sends so far, retries included.
        let mut sends = 0u32;
        // Owns the reserve's RPM slot (refundable until contact)
        // and the canary claim until a verdict is recorded. Every
        // early return below — and cancellation of the whole
        // route future — drops it, refunding/releasing instead
        // of leaking.
        let mut guard = ReservationGuard {
            health: self.health.clone(),
            candidate: cand.clone(),
            refundable: gate.rpm_generation,
            refundable_is_additional: false,
            contact: None,
            claim: gate.claim,
            release_claim: true,
            in_flight_owned: gate.in_flight_owned,
        };
        let (provider, upstream_model) = match split_model(&cand.model) {
            Some(parts) => parts,
            None => {
                // Unreachable via `route` (it pre-checks before
                // reserving), kept as defense for other callers.
                // The guard refunds the slot and releases any
                // canary claim neutrally — the provider was never
                // contacted, so no outcome is recorded against it.
                return Err(AttemptFailure {
                    status: 404,
                    err: Box::new(RouterError::ModelNotFound {
                        requested: cand.model.clone(),
                        detail: "malformed `provider/model` id".into(),
                    }),
                    budget: false,
                    format_mismatch: false,
                    context_overflow: false,
                    quota_dead_reopen: None,
                    contacted: false,
                    blocked_until: None,
                    retry_after: None,
                    deadline_exhausted: false,
                    upstream: Box::default(),
                    explanation: entry(
                        AttemptOutcomeCode::Malformed,
                        Some(404),
                        false,
                        None,
                        None,
                        None,
                        0,
                    ),
                });
            }
        };

        // Rewrite the model id for the upstream; the server layer restores the
        // client's own string in the response body. Strip the internal
        // judge-retry marker so it never leaks to the provider.
        let mut upstream_body = body.clone();
        upstream_body["model"] = serde_json::Value::String(upstream_model.to_string());
        // The client's `anthropic-beta` header rides the canonical
        // body as an internal marker (set only by the Anthropic
        // route from the actual header); extract it into the
        // request so the transport can forward it as a header to
        // Anthropic-shaped upstreams, and strip it from the body.
        let anthropic_beta = upstream_body
            .get("_vibe_anthropic_beta")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // The client's `anthropic-version` rides the same
        // marker channel (wave 83 batch A): extract and
        // strip, transport forwards it to Anthropic-shaped
        // upstreams unless the provider config pins its own.
        let anthropic_version = upstream_body
            .get("_vibe_anthropic_version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // The client's `openai-beta` rides the same marker
        // channel (wave 87 batch A): extract and strip,
        // transport forwards it to OpenAI-shaped upstreams
        // unless the provider config pins its own.
        let openai_beta = upstream_body
            .get("_vibe_openai_beta")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // Anthropic-only features marker, set only by the Anthropic
        // translator (the OpenAI route strips client-supplied
        // `_vibe_*` fields at ingress): extract it into the request
        // so execution can refuse non-Anthropic candidates, and
        // strip it from the body.
        let require_anthropic_format = upstream_body
            .get("_vibe_require_anthropic_format")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // The actual offending field(s), for the refusal
        // message (wave 79 audit): set only by the
        // Anthropic translator beside the require marker.
        let anthropic_only_reason = upstream_body
            .get("_vibe_require_anthropic_reason")
            .and_then(|v| v.as_str())
            .filter(|reason| !reason.trim().is_empty())
            .map(str::to_string);
        // Cache pre-warm marker, set only by the Anthropic
        // translator for `max_tokens: 0` (client-supplied
        // `_vibe_*` fields are stripped at ingress on the
        // other surfaces and never copied on this one):
        // extracted into the request for the transport's
        // empty-success gate, and kept in the body because the
        // Anthropic converter emits `max_tokens: 0` only with
        // the marker present. The converter builds a fresh
        // body, so the marker itself never reaches the wire;
        // toward any other shape execution refuses first
        // (a pre-warm always requires Anthropic format).
        let prewarm = upstream_body
            .get("_vibe_prewarm")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if let Some(obj) = upstream_body.as_object_mut() {
            obj.remove("_vibe_retry");
            obj.remove("_vibe_affinity");
            obj.remove("_vibe_data_policy");
            obj.remove("_vibe_max_price");
            obj.remove("_vibe_provider_pref");
            obj.remove("_vibe_models");
            obj.remove("_vibe_anthropic_beta");
            obj.remove("_vibe_anthropic_version");
            obj.remove("_vibe_openai_beta");
            obj.remove("_vibe_require_anthropic_format");
            obj.remove("_vibe_require_anthropic_reason");
        }

        // The request carries the absolute deadline; the transport
        // caps each phase (key rotation, headers+body, headers+
        // first chunk) at what remains. Per-attempt timeouts are
        // recomputed inside the retry loop below — freezing them
        // here gave every same-candidate retry a fresh full timeout
        // starting after the previous failure, overrunning the
        // budget by retries × timeout.
        let mut req = UpstreamRequest {
            provider_id: provider.to_string(),
            model: upstream_model.to_string(),
            body: upstream_body,
            stream,
            operation,
            multipart: multipart.map(<[MultipartPart]>::to_vec),
            connect_timeout: self.policy.connect_timeout,
            first_chunk_timeout: self.policy.first_chunk_timeout,
            chunk_stall_timeout: self.policy.chunk_stall_timeout,
            // The member deadline, not the global one: the
            // transport caps each phase at what remains, so
            // a slow member is cut at its cap and the walk
            // fails over with global budget to spare.
            deadline: Some(member_deadline),
            stream_total_timeout: self.policy.stream_total_timeout,
            probe_claim: gate.claim,
            in_flight_owned: gate.in_flight_owned,
            // Re-validated against the provider generation that
            // actually executes (see UpstreamRequest): candidates
            // were resolved against an earlier generation whose
            // free/capability statements may no longer hold.
            // `require_free` is refreshed per execute below, as
            // the gate can trip mid-chain.
            require_free: false,
            require_unmetered: cand.require_unmetered,
            require_tools: gate.needs_tools && cand.supports_tools != Some(false),
            require_vision: gate.has_image && cand.supports_vision != Some(false),
            data_policy_requirement: gate.data_policy_requirement.clone(),
            price_ceiling: gate.price_ceiling,
            anthropic_beta,
            anthropic_version,
            openai_beta,
            // W3C trace context: the same outbound value on
            // every attempt of this client request.
            traceparent: trace.map(|t| t.outbound_traceparent()),
            tracestate: trace.and_then(|t| t.tracestate().map(str::to_string)),
            require_anthropic_format: require_anthropic_format || prewarm,
            anthropic_only_reason,
            prewarm,
            // Replaced with a fresh signal per send below; the
            // guard holds the same signal to decide refunds.
            contact: ContactSignal::new(),
            ttft: vibe_router_core::TtftSignal::new(),
            // Set per execute below from the remaining caps.
            send_budget: None,
            // Exact-twin canonical health key (wave 97
            // batch A): transport health accounting books
            // under the key the driver reserved.
            health_model: cand
                .health_provider
                .as_ref()
                .map(|_| cand.health_key().into_owned()),
        };

        let mut failures = 0u32;
        // Assigned on every contacted-failure path through the
        // loop before the read below it; the defaults only cover
        // the local/budget break paths, which return or record
        // the previous contacted verdict.
        let mut status = 503u16;
        // `detail` is the classifier's view (stated code
        // appended, wave 81 batch A); `client_detail` is the
        // same message without that append, since the code
        // now rides structured on the envelope.
        let mut detail = String::new();
        let mut client_detail = String::new();
        let mut upstream_fields = UpstreamErrorFields::default();
        let mut timed_out = false;
        // Whether the last failure produced no upstream HTTP status at
        // all (connect/DNS/read error): the Fallback detail must not then
        // fabricate an "(upstream N)" for a response that never existed.
        let mut transport_failure = false;
        // The last contacted send's upstream-stated wait
        // (`Retry-After` / reset hint), when it sent one.
        let mut upstream_retry_after: Option<std::time::Duration> = None;
        // Transport rotation-exhaustion evidence for the
        // last contacted failure (wave 91 batch A, M1).
        let mut rotation_exhausted = false;
        // The last contacted failure's envelope status
        // (see `ResponseClass::Fail::envelope_status`).
        let mut envelope_status = 503u16;
        // The budget gate tripped after a contacted failure, so
        // the retry is blocked: record the contacted verdict,
        // then surface the budget error.
        let mut budget_blocked = false;
        // Known reopen when a no-contact block ended the attempt
        // after a contacted failure, or a full RPM window refused
        // an extra send: surfaced for `Retry-After`.
        let mut blocked_until: Option<Instant> = None;
        // The canary claim was acquired by a retry re-admission
        // (the breaker half-opened during the retry delay), not
        // at reserve: if that retry send then refuses locally
        // without dispatching, the claim is released neutrally
        // and the previous contacted verdict records tokenless,
        // instead of judging the half-open breaker on evidence
        // from before it half-opened.
        let mut retry_claim_acquired = false;

        loop {
            if Instant::now() >= member_deadline {
                if member_capped {
                    member_budget_exhausted.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if failures == 0 {
                    // Never contacted this candidate: no health
                    // verdict; the guard refunds the RPM slot and
                    // releases a canary claim neutrally.
                    return Err(AttemptFailure {
                        status: 504,
                        err: Box::new(RouterError::Timeout {
                            requested: cand.model.clone(),
                            detail: if member_capped {
                                "per-member budget exhausted".into()
                            } else if let Some(d) = client_deadline.filter(|d| d.client_binding()) {
                                d.exhausted_detail()
                            } else {
                                "request budget exhausted".into()
                            },
                            retry_after_secs: None,
                            upstream: Box::default(),
                        }),
                        budget: false,
                        format_mismatch: false,
                        context_overflow: false,
                        quota_dead_reopen: None,
                        contacted: false,
                        blocked_until: None,
                        retry_after: None,
                        deadline_exhausted: client_binding && !member_capped,
                        upstream: Box::default(),
                        explanation: entry(
                            AttemptOutcomeCode::NotTriedDeadline,
                            None,
                            false,
                            None,
                            None,
                            None,
                            0,
                        ),
                    });
                }
                // Budget expired during the retry sleep
                // (scheduler overshoot past the delay check
                // below): the last contacted verdict stands.
                // Overwriting it with TimedOut/504 converted a
                // contacted 429/401 into a breaker-counted
                // timeout and masked the actionable status —
                // every adjacent stop path (retry overrun,
                // budget gate, gate refusal, local refusal)
                // already preserves the contacted verdict.
                break;
            }
            // Budget re-check per execute, not just at route
            // start: spend can cross the cap while earlier
            // candidates fail over, and a paid candidate later in
            // the chain must not then execute. Known-free
            // candidates carry `require_free` into execution-time
            // re-validation instead.
            if self.budget.over_budget() {
                if cand.free != Some(true) {
                    if failures == 0 {
                        // Guard refunds/releases: never contacted.
                        return Err(AttemptFailure {
                            status: 429,
                            err: Box::new(RouterError::BudgetExceeded {
                                requested: cand.model.clone(),
                                detail: "daily spend cap reached and this candidate is not                                          known-free; the budget resets at UTC midnight"
                                    .into(),
                                retry_after_secs: None,
                            }),
                            budget: true,
                            format_mismatch: false,
                            context_overflow: false,
                            quota_dead_reopen: None,
                            contacted: false,
                            blocked_until: None,
                            retry_after: None,
                            deadline_exhausted: false,
                            upstream: Box::default(),
                            explanation: entry(
                                AttemptOutcomeCode::BudgetBlocked,
                                Some(429),
                                false,
                                None,
                                None,
                                None,
                                0,
                            ),
                        });
                    }
                    budget_blocked = true;
                    break;
                }
                req.require_free = true;
            }

            // Per-send RPM accounting: the reserve booked the
            // first send; every same-candidate retry is another
            // upstream send and books another slot, refundable
            // until it contacts. A full window refuses the extra
            // send — the last contacted verdict stands instead of
            // an uncharged retry provoking the very 429 the limit
            // exists to avoid. (Multi-key rotation inside one
            // execute charges the same way in the transport.)
            if failures > 0 {
                // Re-admit through the health gate after the
                // retry delay, atomically with the extra send's
                // RPM charge: a concurrent failure may have
                // cooled this candidate or opened its breaker
                // while we slept, and the retry must not send
                // into that cooldown. When the breaker instead
                // half-opened with no probe claimed, the retry
                // claims the canary itself — the old non-claiming
                // peek let it send as an unclaimed second probe
                // racing the real canary. The last contacted
                // verdict stands on refusal. A claim owner is
                // exempt from the gate re-check (inside
                // `charge_retry`): the probe must be allowed to
                // finish judging the provider.
                match self.health.charge_retry(cand, gate.claim, true) {
                    Ok((claim, generation)) => {
                        if claim.is_some() && claim != gate.claim {
                            retry_claim_acquired = true;
                        }
                        gate.claim = claim;
                        guard.claim = claim;
                        req.probe_claim = claim;
                        guard.refundable = generation;
                        guard.refundable_is_additional = true;
                    }
                    Err(reopen) => {
                        blocked_until = Some(reopen);
                        break;
                    }
                }
            }

            let remaining = member_deadline.saturating_duration_since(Instant::now());
            req.connect_timeout = self.policy.connect_timeout.min(remaining);
            req.first_chunk_timeout = self.policy.first_chunk_timeout.min(remaining);
            // Fresh dispatch signal for this send: the transport
            // marks it at dispatch, the guard consults it on
            // drop. A cancellation after dispatch therefore
            // never refunds this send's slot; before dispatch it
            // still does.
            let contact = ContactSignal::new();
            req.contact = contact.clone();
            guard.contact = Some(contact);
            // Fresh TTFT cell per send, like the contact
            // signal: a retry/failover serve is timed from
            // its own dispatch, never from an earlier
            // candidate's attempt.
            let ttft = TtftSignal::new();
            req.ttft = ttft.clone();
            // Remaining contacted-send budget for this
            // execute (wave 80 audit): key rotation inside
            // the transport must stop at the same global
            // and per-member caps enforced between
            // executes, not rotate through every key. A
            // capped member's budget also holds back the
            // one send reserved for its alternative
            // (wave 82 batch B).
            let global_remaining = self
                .policy
                .max_attempts
                .saturating_sub(*attempts_used)
                .saturating_sub(reserve);
            req.send_budget = Some(match self.policy.max_member_attempts {
                Some(cap) => global_remaining.min(cap.saturating_sub(sends)),
                None => global_remaining,
            });
            let response = self.upstream.execute(req.clone()).await;
            // Contacted sends this execute actually
            // dispatched (rotation included), as marked
            // on the dispatch signal.
            let sends_made = req.contact.contacted_sends();
            match classify_response(&response) {
                ResponseClass::Ok => {
                    *attempts_used = attempts_used.saturating_add(sends_made.max(1));
                    sends = sends.saturating_add(sends_made.max(1));
                    guard.contacted();
                    // Verdict recorded below (JSON) or owned by
                    // the stream pump from here (Stream): the
                    // guard must not release the claim, and the
                    // in-flight count is the record's / pump's to
                    // decrement.
                    guard.release_claim = false;
                    guard.in_flight_owned = false;
                    let usage = match &response {
                        UpstreamResponse::Json { usage, .. } => *usage,
                        UpstreamResponse::Binary(binary) => binary.usage,
                        _ => None,
                    };
                    let dropped_fields = match &response {
                        UpstreamResponse::Json { dropped_fields, .. }
                        | UpstreamResponse::Stream { dropped_fields, .. } => dropped_fields.clone(),
                        _ => Vec::new(),
                    };
                    let (served_format, served_allow_ollama_client_options) = match &response {
                        UpstreamResponse::Json {
                            served_format,
                            served_allow_ollama_client_options,
                            ..
                        }
                        | UpstreamResponse::Stream {
                            served_format,
                            served_allow_ollama_client_options,
                            ..
                        } => (*served_format, *served_allow_ollama_client_options),
                        _ => (None, false),
                    };
                    // Streams are judged by the pump when they end, not
                    // at open: recording Success here would mark the
                    // provider healthy before a single byte arrived (and
                    // erase a single-key ObservedLimit pacing cooldown
                    // applied at open). JSON responses are complete, so
                    // they still book immediately.
                    if !matches!(response, UpstreamResponse::Stream { .. }) {
                        self.health.record_since_claim_owned(
                            cand,
                            Outcome::Success,
                            attempt_started,
                            gate.claim,
                            gate.in_flight_owned,
                        );
                    }
                    // Upstream status where one exists; an
                    // opened stream states none here.
                    let served_status = match &response {
                        UpstreamResponse::Json { status, .. } => Some(*status),
                        UpstreamResponse::Binary(binary) => Some(binary.status),
                        _ => None,
                    };
                    // A stream books no verdict at open (the
                    // pump judges it at end, mirroring the
                    // health record above): `served` here means
                    // opened, and the usage row's terminal
                    // status may still be 502/499.
                    let verdict = if matches!(response, UpstreamResponse::Stream { .. }) {
                        None
                    } else {
                        Some(VerdictCode::Success)
                    };
                    let explanation = *entry(
                        AttemptOutcomeCode::Served,
                        served_status,
                        true,
                        verdict,
                        None,
                        None,
                        sends,
                    );
                    return Ok((
                        Routed {
                            candidate: cand.clone(),
                            provider: provider.to_string(),
                            response,
                            usage,
                            fell_back_past: 0,
                            dropped_fields,
                            served_format,
                            served_allow_ollama_client_options,
                            ttft,
                        },
                        explanation,
                    ));
                }
                ResponseClass::Fail {
                    status: s,
                    envelope_status: envelope,
                    body: m,
                    client_body,
                    fields,
                    retry_after,
                    rotation_exhausted: exhausted,
                } => {
                    *attempts_used = attempts_used.saturating_add(sends_made.max(1));
                    sends = sends.saturating_add(sends_made.max(1));
                    guard.contacted();
                    status = s;
                    envelope_status = envelope;
                    detail = m;
                    client_detail = client_body;
                    upstream_fields = fields;
                    timed_out = false;
                    transport_failure = false;
                    upstream_retry_after = retry_after;
                    rotation_exhausted = exhausted;
                }
                ResponseClass::Transport { timeout, message } => {
                    *attempts_used = attempts_used.saturating_add(sends_made.max(1));
                    sends = sends.saturating_add(sends_made.max(1));
                    // Connect/DNS/timeout: the send happened (or
                    // was attempted against the network) — its
                    // slot is spent, unlike a local refusal.
                    guard.contacted();
                    status = if timeout { 504 } else { 502 };
                    envelope_status = status;
                    detail = message;
                    client_detail = detail.clone();
                    upstream_fields = UpstreamErrorFields::default();
                    timed_out = timeout;
                    transport_failure = true;
                    upstream_retry_after = None;
                    rotation_exhausted = false;
                }
                ResponseClass::Local {
                    message,
                    retry_after,
                    format_mismatch,
                } => {
                    // No upstream was contacted (vanished
                    // provider, SSRF block, all keys cooling,
                    // missing secret, re-validation refusal):
                    // fail over without booking a health verdict
                    // — this is not provider 5xx evidence and
                    // must not cool the candidate or trip the
                    // breaker. After a contacted failure, keep
                    // that verdict instead.
                    // The guard refunds this send's slot (and
                    // releases the claim when nothing was ever
                    // contacted): a request never sent is never
                    // charged. A local verdict after rotation
                    // already dispatched sends still counts
                    // those sends (wave 80 audit).
                    *attempts_used = attempts_used.saturating_add(sends_made);
                    sends = sends.saturating_add(sends_made);
                    if sends_made > 0 {
                        guard.contacted();
                    }
                    if failures == 0 {
                        // A format refusal is a 400-class verdict
                        // for this candidate (the chain may still
                        // fail over to an Anthropic candidate);
                        // other local refusals are 503-class.
                        let (status, err) = if format_mismatch {
                            (
                                400,
                                RouterError::BadRequest(format!(
                                    "{}: {}",
                                    cand.model,
                                    truncate(&message)
                                )),
                            )
                        } else {
                            (
                                503,
                                RouterError::AllUnavailable {
                                    requested: cand.model.clone(),
                                    detail: format!("{}: {}", cand.model, truncate(&message)),
                                    retry_after_secs: retry_after
                                        .map(|d| secs_until(instant_plus(Instant::now(), d))),
                                    upstream: Box::default(),
                                },
                            )
                        };
                        let explanation = if format_mismatch {
                            entry(
                                AttemptOutcomeCode::FormatMismatch,
                                Some(400),
                                sends_made > 0,
                                None,
                                None,
                                None,
                                sends_made,
                            )
                        } else if let Some(d) = retry_after {
                            // A known reopen (all keys cooling):
                            // blocked, not failed — the wait
                            // pass may retry this candidate.
                            entry(
                                AttemptOutcomeCode::BlockedCooldown,
                                None,
                                sends_made > 0,
                                None,
                                None,
                                Some(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                                sends_made,
                            )
                        } else {
                            entry(
                                AttemptOutcomeCode::Failed,
                                Some(status),
                                sends_made > 0,
                                None,
                                None,
                                None,
                                sends_made,
                            )
                        };
                        return Err(AttemptFailure {
                            status,
                            err: Box::new(err),
                            budget: false,
                            contacted: sends_made > 0,
                            blocked_until: retry_after.map(|d| instant_plus(Instant::now(), d)),
                            retry_after: None,
                            format_mismatch,
                            context_overflow: false,
                            // Wave 147 batch A: a no-contact
                            // local block with a known reopen
                            // is the all-keys-cooling pool —
                            // a provider-wide fact until the
                            // earliest key reopens, so later
                            // siblings skip pre-reserve like a
                            // quota-dead provider instead of
                            // each reserving and executing
                            // into the same refusal. A format
                            // refusal is candidate-scoped and
                            // a contacted local verdict keeps
                            // its own accounting; neither
                            // skips siblings.
                            quota_dead_reopen: if sends_made == 0 && !format_mismatch {
                                retry_after.map(|d| instant_plus(Instant::now(), d))
                            } else {
                                None
                            },
                            deadline_exhausted: false,
                            upstream: Box::default(),
                            explanation,
                        });
                    }
                    if retry_claim_acquired {
                        // The retry claimed the canary but never
                        // dispatched: release it neutrally and
                        // record the previous contacted verdict
                        // tokenless (see `retry_claim_acquired`).
                        self.health.release_probe_claim(cand, gate.claim);
                        gate.claim = None;
                        guard.claim = None;
                        req.probe_claim = None;
                    }
                    blocked_until = retry_after.map(|d| instant_plus(Instant::now(), d));
                    break;
                }
            }

            failures += 1;
            // A contacted failure that lands at/past the
            // member deadline (the transport cut a slow send
            // there, or the answer simply arrived late) has
            // exhausted the per-member elapsed budget,
            // whatever the retry table says next.
            if member_capped && Instant::now() >= member_deadline {
                member_budget_exhausted.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            // Retry the *same* candidate only while the retry
            // table says to — and never into a stated
            // quota/account/billing verdict (wave 93 batch A
            // finding 6): the allowance/account state will
            // not change inside one request, so the retry
            // only re-burns a send before the failover the
            // verdict already decided. Generic rate-limit /
            // overload wording keeps the table's retry.
            // Wave 110 batch A: a dead-model / overflow
            // verdict likewise never changes inside one
            // request; retrying the same candidate only
            // re-burns a send before the failover.
            let retry_hint = if vibe_router_core::is_quota_account_billing_wording(&detail)
                || vibe_router_core::is_dead_model_only_wording(&detail)
                || vibe_router_core::is_context_overflow_only_wording(&detail)
            {
                None
            } else {
                self.classifier.retry_for(status)
            };
            if let Some(hint) = retry_hint {
                // Opt-in per-member send cap (wave 50 batch
                // B): total contacted sends to this member,
                // first included. It only ever refuses a
                // retry — the first send is never gated by
                // it — and the flag is claimed only when it
                // is the binding refusal (the table and the
                // global cap would still have retried).
                let member_attempts_ok = self
                    .policy
                    .max_member_attempts
                    .is_none_or(|cap| sends < cap);
                // The reservation binds when the retry table
                // and the global cap would still retry, but
                // the send it would spend is the one held
                // for the alternative (wave 82 batch B).
                let reservation_binds =
                    attempts_used.saturating_add(reserve) >= self.policy.max_attempts;
                if failures <= hint.attempts
                    && *attempts_used < self.policy.max_attempts
                    && (!member_attempts_ok || reservation_binds)
                {
                    member_budget_exhausted.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if failures <= hint.attempts
                    && attempts_used.saturating_add(reserve) < self.policy.max_attempts
                    && member_attempts_ok
                {
                    // Retry-After floor (wave 50 batch B):
                    // never retry a member before its stated
                    // wait. With an untried alternative
                    // behind it, a stated wait longer than
                    // the configured delay fails over
                    // immediately instead of sleeping inside
                    // the request; the sole/last member
                    // sleeps the stated wait (bounded by the
                    // remaining budget below).
                    if has_alternative
                        && upstream_retry_after.is_some_and(|stated| stated > hint.delay)
                    {
                        break;
                    }
                    let delay = hint
                        .delay
                        .max(upstream_retry_after.unwrap_or(std::time::Duration::ZERO));
                    let now = Instant::now();
                    if delay >= member_deadline.saturating_duration_since(now) {
                        // The retry would overrun the member
                        // deadline (the global one when
                        // uncapped), so stop retrying — but
                        // this is not a timeout of the last
                        // attempt: the 503 (say) that
                        // triggered the retry stays a 503
                        // instead of being misreported as
                        // 504. Claim the member flag only
                        // when the member cap is what binds:
                        // absent it, the sleep would have fit
                        // the global budget.
                        if member_capped && delay < deadline.saturating_duration_since(now) {
                            member_budget_exhausted
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        if client_binding && !member_capped {
                            deadline_exhausted = true;
                        }
                        break;
                    }
                    tracing::debug!(
                        candidate = %cand,
                        "retry {} of {} in {delay:?} (status {status})",
                        failures,
                        hint.attempts
                    );
                    sleep(delay).await;
                    continue;
                }
            }
            break;
        }

        // Out of retries (or none configured): classify, record, report.
        let outcome = if timed_out {
            Outcome::TimedOut
        } else {
            let prev_level = self.health.backoff_level(&cand.health_key());
            // The stated wait floors the health cooldown
            // (wave 77 batch C): a 503/529/502/402 or pool-less
            // 429 naming Retry-After must not reopen before it
            // merely because no key pool applied the wait.
            match self.classifier.classify_with_retry_after(
                status,
                &detail,
                prev_level,
                upstream_retry_after,
            ) {
                // A classifier claiming Success for a contacted
                // failure is broken; never book a success verdict
                // (it would clear cooldowns) and never panic —
                // fall over with the failure's own status.
                Outcome::Success => Outcome::fallback(status),
                other => other,
            }
        };
        // Pool-less generic auth (wave 92 batch A): an
        // empty key pool has no key for the transport to
        // retire, so a generic 401/403
        // failover-without-cooldown verdict cools the
        // model instead of burning an attempt on every
        // request. Clear account wording already
        // classifies provider-scope and stands;
        // content-filter is exempt.
        let outcome = if cand.provider_pool_empty && !timed_out {
            vibe_router_core::pool_less_generic_auth_outcome(
                outcome,
                status,
                &detail,
                upstream_retry_after,
            )
        } else {
            outcome
        };
        // Provider-scope quota verdict (wave 89 batch B):
        // remember it before the pooled gate downgrades the
        // health record to model scope. The provider is
        // quota-dead for this walk when the candidate is
        // single-account (pool-less or one key: one account
        // state, siblings share it; wave 90 batch A), when
        // key rotation exhausted every healthy key (wave 91
        // batch A, M1: transport evidence, never the status
        // alone, so a member-cap-1 stop leaves the sibling
        // its untested key), or when clear account wording
        // (insufficient_quota / free-allowance / billing) on
        // a non-rotating status names the account state
        // every sibling shares (wave 91 batch A, H2). Bare
        // or ambiguous pooled 402/5xx keeps sibling contact:
        // its other keys are untested.
        // Wave 103 batch A: candidate-fault envelopes
        // join the sibling-skip set, transport parity.
        // Wave 120 batch A: judged on the envelope
        // status, so a clear-account quota verdict on
        // a 400 envelope (effective 429, no rotation
        // ran) still skips the sibling, while a
        // genuine rotating 429 without exhaustion
        // evidence still leaves it the untested key.
        let clear_account = matches!(
            envelope_status,
            400 | 402
                | 404
                | 405
                | 406
                | 407
                | 408
                | 409
                | 410
                | 413
                | 414
                | 415
                | 417
                | 421
                | 422
                | 424
                | 425
                | 426
                | 431
                | 451
                | 500..=599
        ) && vibe_router_core::is_clear_account_wording(&detail);
        // Wave 148 batch A: a non-JSON 404/410 dead
        // gateway (HTML auth wall, kilo shape) on a pooled
        // provider never rotates keys (not a key fault), so
        // rotation-exhaustion evidence never arrives and
        // every sibling burned an attempt on the same dead
        // endpoint. The gateway fact is key-independent:
        // siblings skip in-walk like clear-account, and the
        // health record keeps provider scope below (no key
        // or account behind the endpoint can serve), unlike
        // a pooled quota verdict whose other keys may.
        let dead_gateway = vibe_router_core::is_non_json_gateway_detail(envelope_status, &detail);
        let quota_dead_reopen = match &outcome {
            Outcome::Fallback(f)
                if f.is_provider_scope()
                    && (cand.provider_pool_less
                        || rotation_exhausted
                        || clear_account
                        || dead_gateway) =>
            {
                let wait = f
                    .cooldown
                    .or(upstream_retry_after)
                    .unwrap_or(std::time::Duration::from_secs(600));
                Some(instant_plus(Instant::now(), wait))
            }
            _ => None,
        };
        // Health provider cooling is single-account only: a
        // multi-key pooled provider's other keys/accounts
        // may still serve. The dead gateway above is the
        // exception (wave 148 batch A): the endpoint itself
        // answered, so no key/account behind it can serve
        // and assignment must not recommend a sibling.
        let recorded = if cand.provider_pool_less || dead_gateway {
            outcome.clone()
        } else {
            outcome.clone().downgrade_to_model_scope()
        };
        self.health.record_since_claim_owned(
            cand,
            recorded,
            attempt_started,
            gate.claim,
            gate.in_flight_owned,
        );
        // The verdict moved (or deliberately did not move) the
        // breaker; the guard's neutral release no longer applies,
        // and the record already decremented the in-flight
        // count. A still-refundable extra slot (local refusal
        // after a contacted failure) is refunded on drop.
        guard.release_claim = false;
        guard.in_flight_owned = false;
        let (verdict, cooldown_ms) = match &outcome {
            Outcome::Success => (Some(VerdictCode::Success), None),
            Outcome::Fallback(f) => (
                Some(VerdictCode::Fallback),
                f.cooldown
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            ),
            Outcome::ClientError { .. } => (Some(VerdictCode::ClientError), None),
            Outcome::FailoverNoCooldown { .. } => (Some(VerdictCode::FailoverNoCooldown), None),
            Outcome::ContextOverflow { .. } => (Some(VerdictCode::ContextOverflow), None),
            Outcome::TimedOut => (Some(VerdictCode::TimedOut), None),
        };
        let blocked_for_ms = blocked_until.map(ms_until);
        if budget_blocked {
            return Err(AttemptFailure {
                status: 429,
                err: Box::new(RouterError::BudgetExceeded {
                    requested: cand.model.clone(),
                    detail: "daily spend cap reached during failover and this candidate is                              not known-free; the budget resets at UTC midnight"
                        .into(),
                    retry_after_secs: blocked_until.map(secs_until),
                }),
                budget: true,
                format_mismatch: false,
                context_overflow: false,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted,
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::BudgetBlocked,
                    Some(429),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            });
        }

        match outcome {
            Outcome::ClientError { status } => Err(AttemptFailure {
                status,
                err: Box::new(RouterError::Upstream {
                    status,
                    message: truncate(&client_detail),
                    retry_after_secs: upstream_retry_after.map(|d| {
                        u32::try_from(d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0)))
                            .unwrap_or(u32::MAX)
                    }),
                    upstream: Box::new(upstream_fields.clone()),
                }),
                budget: false,
                format_mismatch: false,
                context_overflow: false,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted,
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::ClientError,
                    Some(status),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            }),
            // Candidate-scoped overflow: the error shape matches
            // a client error's (the upstream's own status and
            // wording), but the flag lets the chain fail over
            // to a larger stated window while one remains —
            // and answer this same error terminally when none
            // does, instead of burning attempts on windows the
            // overflow evidence already rules out.
            Outcome::ContextOverflow { status } => Err(AttemptFailure {
                status,
                err: Box::new(RouterError::Upstream {
                    status,
                    message: truncate(&client_detail),
                    retry_after_secs: upstream_retry_after.map(|d| {
                        u32::try_from(d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0)))
                            .unwrap_or(u32::MAX)
                    }),
                    upstream: Box::new(upstream_fields.clone()),
                }),
                budget: false,
                format_mismatch: false,
                context_overflow: true,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted,
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::ContextOverflow,
                    Some(status),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            }),
            Outcome::TimedOut => Err(AttemptFailure {
                status: 504,
                err: Box::new(RouterError::Timeout {
                    requested: cand.model.clone(),
                    // Cut at the client deadline (not a
                    // member cap, not an upstream that
                    // merely timed out on its own clock
                    // before the deadline): name the bound
                    // the client set.
                    detail: match client_deadline.filter(|d| {
                        d.client_binding() && !member_capped && Instant::now() >= deadline
                    }) {
                        Some(d) => d.exhausted_detail(),
                        None => truncate(&client_detail),
                    },
                    retry_after_secs: upstream_retry_after.map(|d| {
                        u32::try_from(d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0)))
                            .unwrap_or(u32::MAX)
                    }),
                    upstream: Box::new(upstream_fields.clone()),
                }),
                budget: false,
                format_mismatch: false,
                context_overflow: false,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted: deadline_exhausted
                    || (client_binding && !member_capped && Instant::now() >= deadline),
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::Failed,
                    Some(504),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            }),
            Outcome::Fallback(f) => Err(AttemptFailure {
                status: f.status,
                err: Box::new(RouterError::BadGateway {
                    provider: provider.to_string(),
                    detail: if transport_failure {
                        format!("{}: {}", cand.model, truncate(&client_detail))
                    } else {
                        format!(
                            "{} (upstream {}): {}",
                            cand.model,
                            f.status,
                            truncate(&client_detail)
                        )
                    },
                }),
                budget: false,
                format_mismatch: false,
                context_overflow: false,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted,
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::Failed,
                    Some(f.status),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            }),
            // Account-scoped fault: fail over without cooling
            // (health already recorded it that way). The error
            // shape matches Fallback's so terminal ranking sees
            // the upstream status (401/403) if the chain ends.
            Outcome::FailoverNoCooldown { status } => Err(AttemptFailure {
                status,
                err: Box::new(RouterError::BadGateway {
                    provider: provider.to_string(),
                    detail: format!(
                        "{} (upstream {}): {}",
                        cand.model,
                        status,
                        truncate(&client_detail)
                    ),
                }),
                budget: false,
                format_mismatch: false,
                context_overflow: false,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted,
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::Failed,
                    Some(status),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            }),
            // Converted to a fallback above; kept total so no
            // classifier output can panic the request task.
            Outcome::Success => Err(AttemptFailure {
                status,
                err: Box::new(RouterError::BadGateway {
                    provider: provider.to_string(),
                    detail: format!("{}: {}", cand.model, truncate(&client_detail)),
                }),
                budget: false,
                format_mismatch: false,
                context_overflow: false,
                quota_dead_reopen,
                contacted: true,
                blocked_until,
                retry_after: upstream_retry_after,
                deadline_exhausted,
                upstream: Box::new(upstream_fields.clone()),
                explanation: entry(
                    AttemptOutcomeCode::Failed,
                    Some(status),
                    true,
                    verdict,
                    cooldown_ms,
                    blocked_for_ms,
                    sends,
                ),
            }),
        }
    }

    /// Whether any merely-blocked candidate's wire
    /// format could serve this request once it reopens
    /// (wave 91 batch C H2): blocked reporting (503 +
    /// Retry-After) wins over a format refusal only
    /// then. A cooling sibling in a format that would
    /// refuse the same way (Anthropic-only request,
    /// non-Anthropic sibling; side operation,
    /// non-OpenAI sibling; inexpressible
    /// `response_format`) can never serve, so the 400
    /// format refusal is the honest verdict and no
    /// wait is spent on it. Unknown format (absent
    /// provider) states no servability.
    fn blocked_format_servable(
        &self,
        candidates: &[Candidate],
        blocked_records: &std::collections::HashMap<String, (bool, Instant)>,
        attempted: &std::collections::HashSet<String>,
        body: &serde_json::Value,
        operation: UpstreamOperation,
    ) -> bool {
        use vibe_router_core::WireFormat;
        let require_anthropic = body
            .get("_vibe_require_anthropic_format")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || body
                .get("_vibe_prewarm")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            || operation == UpstreamOperation::CountTokens;
        candidates.iter().any(|cand| {
            if !blocked_records.contains_key(&cand.model) || attempted.contains(&cand.model) {
                return false;
            }
            let Some(format) = self.registry.candidate_format(cand) else {
                return false;
            };
            if require_anthropic && format != WireFormat::Anthropic {
                return false;
            }
            if let Some(required) = operation.required_capability() {
                if format != WireFormat::OpenAi || !cand.capabilities.contains(&required) {
                    return false;
                }
            }
            let inexpressible = if operation == UpstreamOperation::CountTokens {
                count_response_format_inexpressible(body, Some(format))
            } else {
                response_format_inexpressible(body, Some(format))
            };
            !inexpressible
        })
    }

    /// The soonest any candidate reopens per health, reported
    /// honestly to the client.
    fn earliest_reopen(&self, candidates: &[Candidate]) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for cand in candidates {
            match self.health.peek(cand) {
                Usability::Cooldown(t) | Usability::RateLimited(t) => {
                    earliest = Some(match earliest {
                        Some(x) => x.min(t),
                        None => t,
                    });
                }
                Usability::Ready => {}
            }
        }
        earliest
    }
}

/// True when the request actually wants tool calling: a
/// non-empty `tools` array, or the legacy `functions` array
/// (pre-tools OpenAI shape, still sent by older clients) —
/// unless the client explicitly disabled calling with
/// `tool_choice: "none"` (or legacy `function_call: "none"`;
/// the Anthropic surface's `{type: "none"}` converts to the
/// string form, and the object form is accepted here too).
/// Filtering a `"none"` request would skip stated-incapable
/// candidates for a capability the request forbids using.
/// Conservative token estimate for context eligibility:
/// serialized body bytes / 3 (English averages ~4 bytes/token,
/// code/JSON less; /3 overestimates rather than under) plus
/// the client's stated output reserve (`max_tokens` /
/// `max_completion_tokens`, whichever is present). An
/// estimate, never a count: it only demotes, never drops.
///
/// Base64 media payloads are the exception (wave 43 audit):
/// a 1 MB image is not ~333k tokens — providers bill media
/// by tile/page, orders of magnitude below its byte size —
/// so counting payload bytes demoted every stated window
/// under the inflated estimate behind unknown windows on
/// ordinary vision requests. Each base64 payload (a
/// `;base64` data URI anywhere, or raw base64 under a
/// `data` key whose sibling `type` states `base64` /
/// `input_audio`) counts a flat media allowance instead.
/// Plain-text data URIs count in full: they are text.
fn estimated_tokens(body: &serde_json::Value, include_output_reserve: bool) -> u64 {
    /// Flat per-payload media allowance in tokens: generous
    /// for an image's tile billing, still far below the
    /// byte count of any real payload. Under-counting only
    /// risks an overflow attempt the retry then handles;
    /// over-counting demotes windows that would have fit.
    const MEDIA_ALLOWANCE_TOKENS: u64 = 4096;
    fn is_base64_data_uri(text: &str) -> bool {
        let Some(rest) = text.get(5..) else {
            return false;
        };
        if !text[..5].eq_ignore_ascii_case("data:") {
            return false;
        }
        let Some((meta, _payload)) = rest.split_once(',') else {
            return false;
        };
        meta.rsplit(';')
            .next()
            .is_some_and(|last| last.eq_ignore_ascii_case("base64"))
    }
    fn estimated_bytes(value: &serde_json::Value) -> u64 {
        estimated_bytes_in(value, false)
    }
    fn estimated_bytes_in(value: &serde_json::Value, media_data_container: bool) -> u64 {
        match value {
            serde_json::Value::String(text) => {
                if is_base64_data_uri(text) {
                    MEDIA_ALLOWANCE_TOKENS * 3
                } else {
                    // +2 for the serialized quotes.
                    text.len() as u64 + 2
                }
            }
            serde_json::Value::Array(items) => {
                items
                    .iter()
                    .map(|item| estimated_bytes_in(item, false))
                    .sum::<u64>()
                    + items.len() as u64
                    + 2
            }
            serde_json::Value::Object(map) => {
                let raw_base64_data = matches!(
                    map.get("type").and_then(serde_json::Value::as_str),
                    Some("base64" | "input_audio")
                );
                // Wave 44 audit B6: the canonical OpenAI audio
                // part nests the payload —
                // `{"type":"input_audio","input_audio":
                // {"data":"…","format":"wav"}}` — so the inner
                // `data` has no sibling `type` and counted at
                // bytes/3, demoting every stated window on an
                // ordinary audio request. The nested object
                // inherits the media allowance for its `data`.
                let nested_audio =
                    map.get("type").and_then(serde_json::Value::as_str) == Some("input_audio");
                map.iter()
                    .map(|(key, val)| {
                        let val_bytes = if (raw_base64_data || media_data_container)
                            && key == "data"
                            && val.as_str().is_some_and(|s| s.len() > 1024)
                        {
                            MEDIA_ALLOWANCE_TOKENS * 3
                        } else {
                            estimated_bytes_in(val, nested_audio && key == "input_audio")
                        };
                        key.len() as u64 + val_bytes + 4
                    })
                    .sum::<u64>()
                    + 2
            }
            serde_json::Value::Number(n) => n.to_string().len() as u64,
            serde_json::Value::Bool(_) => 5,
            serde_json::Value::Null => 4,
        }
    }
    let reserve = if include_output_reserve {
        ["max_completion_tokens", "max_tokens"]
            .iter()
            .filter_map(|key| body.get(key).and_then(serde_json::Value::as_u64))
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    estimated_bytes(body) / 3 + reserve
}

/// Context-eligibility estimate: input estimate plus the
/// client's stated output reserve.
fn estimated_request_tokens(body: &serde_json::Value) -> u64 {
    estimated_tokens(body, true)
}

/// Input-only estimate: the same estimator with no
/// output reserve (a count describes the prompt, never
/// the answer that has not been generated). Public for
/// the server's disconnect booking (wave 85 batch A):
/// a pre-terminal disconnect carries this prompt
/// estimate instead of a fabricated reported zero.
pub fn estimated_input_tokens(body: &serde_json::Value) -> u64 {
    estimated_tokens(body, false)
}

/// Remove every `_vibe_*` key at any depth (wave 87
/// batch A, count native forward): router-internal
/// markers are set only by this server, so a nested one
/// in a client body is forged and must not ride
/// verbatim to an Anthropic upstream.
fn strip_vibe_markers(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(obj) => {
            obj.retain(|key, _| !key.starts_with("_vibe_"));
            for child in obj.values_mut() {
                strip_vibe_markers(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                strip_vibe_markers(child);
            }
        }
        _ => {}
    }
}

/// Sort, deduplicate, and cap a count dropped-fields
/// list, reserving the last slot for the `+more`
/// sentinel when entries were omitted — the translator's
/// dropped-fields discipline, restated here because the
/// routing crate cannot depend on the translate crate
/// (downward deps).
fn cap_count_dropped_fields(mut dropped: Vec<String>, omitted: bool) -> Vec<String> {
    let omitted = omitted || dropped.iter().any(|name| name == "+more");
    dropped.retain(|name| name != "+more");
    dropped.sort();
    dropped.dedup();
    if omitted || dropped.len() > 16 {
        dropped.truncate(15);
        dropped.push("+more".to_string());
    }
    dropped
}

/// Body fields a local count estimate did not read that
/// a generating `/v1/messages` request would bag or
/// require an Anthropic-format candidate for (wave 97
/// batch C): unknown top-level fields, the Anthropic-
/// only known fields (`service_tier` beyond the `auto`
/// no-op, `container`, `mcp_servers`,
/// `context_management`), a non-standard `thinking`
/// shape, and an unmapped `output_config`. Mirrors the
/// Anthropic translator's bag/require rules; the
/// estimate reads only `system`/`messages`/`tools`, and
/// the inert generating fields (cap, sampling, stream)
/// stay unsignalled exactly as wave 94 left them.
/// Names only, sanitized and capped like every
/// dropped-fields list; null and empty containers carry
/// no feature to degrade.
fn count_estimate_dropped_fields(body: &serde_json::Value) -> Vec<String> {
    const KNOWN_FIELDS: &[&str] = &[
        "model",
        "messages",
        "system",
        "stream",
        "temperature",
        "top_p",
        "top_k",
        "max_tokens",
        "max_completion_tokens",
        "stop_sequences",
        "metadata",
        "service_tier",
        "container",
        "mcp_servers",
        "context_management",
        "thinking",
        "output_config",
        "tools",
        "tool_choice",
    ];
    fn signalable(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    }
    fn present(value: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
        value.filter(|v| !v.is_null())
    }
    let Some(obj) = body.as_object() else {
        return Vec::new();
    };
    let mut dropped: Vec<String> = Vec::new();
    let mut omitted = false;
    for (field, value) in obj {
        let empty_container = value.as_array().is_some_and(|items| items.is_empty())
            || value.as_object().is_some_and(|map| map.is_empty());
        if !KNOWN_FIELDS.contains(&field.as_str())
            && !field.starts_with("_vibe_")
            && !value.is_null()
            && !empty_container
        {
            if signalable(field) {
                dropped.push(field.clone());
            } else {
                omitted = true;
            }
        }
    }
    if let Some(tier) = present(body.get("service_tier")) {
        if tier.as_str() != Some("auto") {
            dropped.push("service_tier".to_string());
        }
    }
    for field in ["container", "mcp_servers", "context_management"] {
        if let Some(value) = present(body.get(field)) {
            if !value.as_array().is_some_and(|items| items.is_empty()) {
                dropped.push(field.to_string());
            }
        }
    }
    if let Some(thinking) = present(body.get("thinking")) {
        let standard_type = matches!(
            thinking.get("type").and_then(serde_json::Value::as_str),
            Some("enabled" | "disabled" | "adaptive")
        );
        let extra_key = thinking.as_object().is_some_and(|map| {
            map.iter().any(|(key, value)| {
                !matches!(key.as_str(), "type" | "budget_tokens") && !value.is_null()
            })
        });
        if !standard_type || extra_key {
            dropped.push("thinking".to_string());
        }
    }
    if let Some(output_config) = present(body.get("output_config")) {
        let mut unmapped = output_config.as_object().is_some_and(|map| {
            map.iter().any(|(key, value)| {
                !matches!(key.as_str(), "effort" | "format") && !value.is_null()
            })
        });
        if let Some(format) = present(output_config.get("format")) {
            let extra_format_key = format.as_object().is_some_and(|map| {
                map.iter().any(|(key, value)| {
                    !matches!(key.as_str(), "type" | "schema") && !value.is_null()
                })
            });
            let mapped = !extra_format_key
                && format.get("type").and_then(serde_json::Value::as_str) == Some("json_schema")
                && format
                    .get("schema")
                    .is_some_and(serde_json::Value::is_object);
            if !mapped {
                unmapped = true;
            }
        }
        if let Some(effort) = present(output_config.get("effort")) {
            if !matches!(
                effort.as_str(),
                Some("minimal" | "low" | "medium" | "high" | "xhigh" | "max")
            ) {
                unmapped = true;
            }
        }
        if unmapped {
            dropped.push("output_config".to_string());
        }
    }
    cap_count_dropped_fields(dropped, omitted)
}

/// Local count_tokens estimate over the Anthropic body's
/// `system` + `messages` + `tools` (the fields Anthropic
/// counts; `model`, sampling fields, and any output reserve
/// are not input). Reuses the context estimator, media
/// allowance included.
fn estimate_count_tokens(body: &serde_json::Value) -> u64 {
    let mut subset = serde_json::Map::new();
    for key in ["system", "messages", "tools"] {
        if let Some(value) = body.get(key) {
            subset.insert(key.to_string(), value.clone());
        }
    }
    estimated_input_tokens(&serde_json::Value::Object(subset))
}

/// The client's explicit reasoning effort, flat
/// (`reasoning_effort`) or nested (`reasoning.effort`),
/// normalized like the translate crate's reader. `None` when
/// the client did not ask, and for `"none"` (no thinking is
/// honored by every stated subset, including accepts-none).
fn explicit_effort(body: &serde_json::Value) -> Option<String> {
    body.get("reasoning_effort")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(serde_json::Value::as_str)
        })
        .map(|effort| effort.trim().to_ascii_lowercase())
        // Wave 48 audit: canonicalize the `max` alias like
        // effort coercion / `effort_rank` do — a candidate
        // stating `xhigh` honors `max` and must not be
        // excluded under `require_parameters`.
        .map(|effort| {
            if effort == "max" {
                "xhigh".to_string()
            } else {
                effort
            }
        })
        .filter(|effort| !effort.is_empty() && effort != "none")
}

/// True when the request's `response_format` cannot be
/// expressed in the candidate's wire format, mirroring the
/// translate converters (the source of truth): Anthropic has
/// no schema-less JSON mode; every native shape needs a
/// schema *object* for `json_schema` and refuses unknown
/// types and a non-object `response_format` (wave 48 audit:
/// the mirror counted a non-object schema as present and
/// kept Anthropic candidates for unknown types, so
/// `require_parameters` served candidates whose conversion
/// then refused or forwarded a broken schema).
/// OpenAI-format candidates forward it verbatim, and an
/// unknown format states nothing — neither is excluded.
fn response_format_inexpressible(
    body: &serde_json::Value,
    format: Option<vibe_router_core::WireFormat>,
) -> bool {
    use vibe_router_core::WireFormat;
    let Some(format_value) = body.get("response_format").filter(|v| !v.is_null()) else {
        return false;
    };
    // Wave 50 audit L3: a present but non-string `type`
    // (123, null, an object) read as "no type" here and
    // silently dropped on native shapes, whose converters
    // likewise match only string types. Under
    // `require_parameters` it is inexpressible there; a
    // *missing* type on an object stays the documented
    // no-op, and OpenAI forwards verbatim for the upstream
    // to judge.
    if format_value.get("type").is_some_and(|t| !t.is_string())
        && matches!(
            format,
            Some(WireFormat::Anthropic | WireFormat::Gemini | WireFormat::Ollama)
        )
    {
        return true;
    }
    let kind = format_value.get("type").and_then(serde_json::Value::as_str);
    let has_schema_object = format_value
        .get("json_schema")
        .and_then(|j| j.get("schema"))
        .is_some_and(serde_json::Value::is_object);
    match format {
        Some(WireFormat::Anthropic) => match kind {
            Some("text") => false,
            None => !format_value.is_object(),
            Some("json_schema") => !has_schema_object,
            Some(_) => true,
        },
        Some(WireFormat::Gemini | WireFormat::Ollama) => match kind {
            Some("text" | "json_object") => false,
            None => !format_value.is_object(),
            Some("json_schema") => !has_schema_object,
            Some(_) => true,
        },
        Some(WireFormat::OpenAi) | None => false,
    }
}

/// The explicit effort a `count_tokens` body carries, in
/// the spellings a generating Anthropic request would map
/// to canonical `reasoning_effort` (wave 50 audit M3):
/// `thinking` enabled+budget maps by budget band, disabled
/// is explicit none (no effort to judge, and
/// `output_config.effort` does not override it), adaptive
/// defaults to high with `output_config.effort` winning,
/// and otherwise `output_config.effort` (known levels only,
/// `max` canonicalized to `xhigh`) wins over the canonical
/// `reasoning_effort` / `reasoning.effort` spelling. This
/// mirrors the Anthropic translator's mapping; the routing
/// crate cannot depend on the translate crate (downward
/// deps), so the bands are restated here.
fn count_explicit_effort(body: &serde_json::Value) -> Option<String> {
    let output_effort = || -> Option<String> {
        let effort = body
            .get("output_config")
            .and_then(|c| c.get("effort"))
            .and_then(serde_json::Value::as_str)?;
        match effort.trim().to_ascii_lowercase().as_str() {
            "minimal" | "low" | "medium" | "high" | "xhigh" => {
                Some(effort.trim().to_ascii_lowercase())
            }
            "max" => Some("xhigh".to_string()),
            _ => None,
        }
    };
    if let Some(thinking) = body.get("thinking").filter(|v| !v.is_null()) {
        match thinking.get("type").and_then(serde_json::Value::as_str) {
            Some("disabled") => return None,
            Some("enabled") => {
                if let Some(budget) = thinking
                    .get("budget_tokens")
                    .and_then(serde_json::Value::as_u64)
                {
                    return Some(
                        match budget {
                            0..=1024 => "minimal",
                            1025..=4096 => "low",
                            4097..=8192 => "medium",
                            8193..=16384 => "high",
                            _ => "xhigh",
                        }
                        .to_string(),
                    );
                }
            }
            Some("adaptive") => {
                return Some(output_effort().unwrap_or_else(|| "high".to_string()));
            }
            _ => {}
        }
    }
    output_effort().or_else(|| explicit_effort(body))
}

/// `response_format` expressibility for a `count_tokens`
/// body (wave 50 audit M3): the canonical field judged as
/// in the generating walk, beside the Anthropic spelling
/// `output_config.format` — which the translator maps to
/// canonical `response_format: json_schema` only when a
/// schema is present, so exactly that mapping is judged
/// here (native shapes need a schema object; OpenAI
/// forwards the mapped field verbatim).
fn count_response_format_inexpressible(
    body: &serde_json::Value,
    format: Option<vibe_router_core::WireFormat>,
) -> bool {
    use vibe_router_core::WireFormat;
    if let Some(format_config) = body.get("output_config").and_then(|c| c.get("format")) {
        if format_config
            .get("type")
            .and_then(serde_json::Value::as_str)
            == Some("json_schema")
        {
            if let Some(schema) = format_config.get("schema") {
                return matches!(
                    format,
                    Some(WireFormat::Anthropic | WireFormat::Gemini | WireFormat::Ollama)
                ) && !schema.is_object();
            }
        }
    }
    response_format_inexpressible(body, format)
}

fn request_needs_tools(body: &serde_json::Value) -> bool {
    // Wave 44 audit B6: tool *history* needs a tool-capable
    // candidate even when this turn declares no tools — the
    // candidate must still parse assistant `tool_calls`, role
    // `tool` results, and Anthropic tool_use/tool_result
    // blocks. History also overrides `tool_choice: "none"`:
    // "none" forbids new calls, it does not make the existing
    // tool protocol disappear from the prompt.
    let history = body
        .get("messages")
        .and_then(|v| v.as_array())
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                matches!(
                    message.get("role").and_then(|v| v.as_str()),
                    Some("tool" | "function")
                ) || message
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|calls| !calls.is_empty())
                    || message.get("function_call").is_some_and(|v| !v.is_null())
                    || message.get("tool_call_id").is_some_and(|v| !v.is_null())
                    || message
                        .get("content")
                        .and_then(|v| v.as_array())
                        .is_some_and(|parts| parts.iter().any(part_is_tool_block))
            })
        });
    if history {
        return true;
    }
    let choice_none = |v: Option<&serde_json::Value>| match v {
        Some(serde_json::Value::String(s)) => s == "none",
        Some(obj) => obj.get("type").and_then(|t| t.as_str()) == Some("none"),
        None => false,
    };
    if choice_none(body.get("tool_choice")) || choice_none(body.get("function_call")) {
        return false;
    }
    let non_empty = |key: &str| {
        body.get(key)
            .and_then(|v| v.as_array())
            .is_some_and(|items| !items.is_empty())
    };
    non_empty("tools") || non_empty("functions")
}

fn part_is_tool_block(part: &serde_json::Value) -> bool {
    matches!(
        part.get("type").and_then(|v| v.as_str()),
        Some(
            "tool_use"
                | "tool_result"
                | "server_tool_use"
                | "web_search_tool_result"
                | "code_execution_tool_result"
                | "bash_code_execution_tool_result"
                | "text_editor_code_execution_tool_result"
                | "tool_search_tool_result"
        )
    ) || part
        .get("content")
        .and_then(|v| v.as_array())
        .is_some_and(|parts| parts.iter().any(part_is_tool_block))
}

/// True when any message carries image content. OpenAI shapes
/// (`image_url`, `input_image`), the Anthropic shape
/// (`type: "image"` with a base64/file source — the Anthropic
/// surface usually converts before routing, but a verbatim
/// Anthropic-dialect candidate receives it as-is), and file
/// parts whose evidence says image (data-URI media type,
/// stated mime type, or image filename extension; a bare
/// `file_id` states nothing and is not claimed). Wave 44
/// audit B6.
fn request_has_image(body: &serde_json::Value) -> bool {
    fn file_is_image(obj: &serde_json::Value) -> bool {
        let image_uri = ["file_data", "image_url", "url", "data"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(|v| v.as_str()))
            .any(|text| {
                text.get(..11)
                    .is_some_and(|head| head.eq_ignore_ascii_case("data:image/"))
            });
        let image_mime = ["media_type", "mime_type", "content_type"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(|v| v.as_str()))
            .any(|mime| mime.to_ascii_lowercase().starts_with("image/"));
        let image_name = ["filename", "name"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(|v| v.as_str()))
            .any(|name| {
                let lower = name.to_ascii_lowercase();
                [
                    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".avif",
                ]
                .iter()
                .any(|ext| lower.ends_with(ext))
            });
        image_uri || image_mime || image_name
    }
    fn part_has_image(part: &serde_json::Value) -> bool {
        match part.get("type").and_then(|v| v.as_str()) {
            Some("image_url" | "input_image" | "image") => true,
            Some("file" | "input_file") => {
                file_is_image(part)
                    || part.get("file").is_some_and(file_is_image)
                    || part.get("source").is_some_and(file_is_image)
            }
            _ => part
                .get("content")
                .and_then(|v| v.as_array())
                .is_some_and(|parts| parts.iter().any(part_has_image)),
        }
    }
    let Some(messages) = body.get("messages").and_then(|v| v.as_array()) else {
        return false;
    };
    messages.iter().any(|message| {
        message
            .get("content")
            .and_then(|v| v.as_array())
            .is_some_and(|parts| parts.iter().any(part_has_image))
    })
}

/// True when the candidate's *stated* capabilities prove
/// every required modality (wave 68 batch B). Absence of a
/// stated capability is unknown, never incapability: an
/// unproven candidate demotes behind proven ones, it is
/// never excluded.
fn modality_proven(cand: &Candidate, required: &[vibe_router_core::Capability]) -> bool {
    required.iter().all(|cap| cand.capabilities.contains(cap))
}

/// Modalities a chat body provably carries, evidence-only,
/// mirroring [`request_has_image`]: the whole history is
/// scanned (a modality part in an earlier turn still rides
/// every later request), including verbatim Anthropic
/// blocks and the Anthropic `system` blocks a
/// `count_tokens` body carries untranslated.
///
/// - `audio_input`: an `input_audio` part with non-empty
///   `data` (flat or nested under `input_audio`).
/// - `pdf`: a `file` / `input_file` / `document` part whose
///   evidence says PDF — a `data:application/pdf` payload,
///   a stated `application/pdf` media/mime/content type, a
///   `.pdf` filename (Anthropic `title` included), or a
///   `url`/`file_url` whose path (query/fragment stripped)
///   ends `.pdf`, on the part or its nested `file`/`source`
///   object. A bare `file_id` states nothing and claims
///   nothing.
/// - `video_input`: a `video_url` / `input_video` / `video`
///   part with a non-empty `url` or `data` (flat, nested
///   under the type-named object, or a bare string value).
///
/// Empty strings are not evidence. Anything else — a part
/// type alone, a filename with another extension, a
/// `file_id` — requires nothing, so the demotion stays
/// inert rather than guessing.
fn request_required_modalities(body: &serde_json::Value) -> Vec<vibe_router_core::Capability> {
    use vibe_router_core::Capability;
    fn non_empty_str(value: Option<&serde_json::Value>) -> bool {
        value
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.is_empty())
    }
    fn pdf_evidence(obj: &serde_json::Value) -> bool {
        // Bounded checks only (wave 69 batch A): payload
        // strings can run to the body cap, so never copy or
        // lowercase a whole value to judge its first/last
        // few bytes.
        const PDF_DATA_URI: &[u8] = b"data:application/pdf";
        let data_uri = ["file_data", "data", "url", "file_url"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(serde_json::Value::as_str))
            .any(|text| {
                let bytes = text.as_bytes();
                bytes
                    .get(..PDF_DATA_URI.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PDF_DATA_URI))
                    && matches!(bytes.get(PDF_DATA_URI.len()), Some(b';' | b','))
            });
        let media_type = ["media_type", "mime_type", "content_type"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(serde_json::Value::as_str))
            .any(|mime| {
                mime.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/pdf")
            });
        let pdf_suffix = |text: &str| {
            text.as_bytes()
                .get(text.len().saturating_sub(4)..)
                .is_some_and(|suffix| suffix.len() == 4 && suffix.eq_ignore_ascii_case(b".pdf"))
        };
        let filename = ["filename", "name", "title"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(serde_json::Value::as_str))
            .any(pdf_suffix);
        // PDF by URL (wave 69 batch A): an Anthropic
        // document `url` source or an OpenAI `file_url`
        // whose path ends `.pdf` is the same strength of
        // evidence as a `.pdf` filename. Query/fragment are
        // stripped first, so `.pdf` appearing only there
        // claims nothing.
        let url_path = ["url", "file_url"]
            .iter()
            .filter_map(|key| obj.get(key).and_then(serde_json::Value::as_str))
            .any(|text| {
                let path = text.split(['?', '#']).next().unwrap_or_default();
                pdf_suffix(path)
            });
        data_uri || media_type || filename || url_path
    }
    fn part_modalities(part: &serde_json::Value, found: &mut Vec<Capability>) {
        let push = |cap: Capability, found: &mut Vec<Capability>| {
            if !found.contains(&cap) {
                found.push(cap);
            }
        };
        match part.get("type").and_then(serde_json::Value::as_str) {
            Some("input_audio") => {
                if non_empty_str(part.get("data"))
                    || part
                        .get("input_audio")
                        .is_some_and(|audio| non_empty_str(audio.get("data")))
                {
                    push(Capability::AudioInput, found);
                }
            }
            Some("file" | "input_file" | "document") => {
                if pdf_evidence(part)
                    || part.get("file").is_some_and(pdf_evidence)
                    || part.get("source").is_some_and(pdf_evidence)
                {
                    push(Capability::Pdf, found);
                }
            }
            Some(kind @ ("video_url" | "input_video" | "video")) => {
                let nested = part.get(kind);
                let evidence = non_empty_str(part.get("url"))
                    || non_empty_str(part.get("data"))
                    || non_empty_str(nested)
                    || nested.is_some_and(|obj| {
                        non_empty_str(obj.get("url")) || non_empty_str(obj.get("data"))
                    })
                    || part.get("source").is_some_and(|obj| {
                        non_empty_str(obj.get("url")) || non_empty_str(obj.get("data"))
                    });
                if evidence {
                    push(Capability::VideoInput, found);
                }
            }
            _ => {}
        }
        // Nested carriers: tool_result content, a content-
        // source document's blocks, any part wrapping parts.
        if let Some(parts) = part.get("content").and_then(serde_json::Value::as_array) {
            for nested in parts {
                part_modalities(nested, found);
            }
        }
        if let Some(parts) = part
            .get("source")
            .and_then(|source| source.get("content"))
            .and_then(serde_json::Value::as_array)
        {
            for nested in parts {
                part_modalities(nested, found);
            }
        }
    }
    let mut found: Vec<Capability> = Vec::new();
    let scan_parts = |parts: Option<&Vec<serde_json::Value>>, found: &mut Vec<Capability>| {
        if let Some(parts) = parts {
            for part in parts {
                part_modalities(part, found);
            }
        }
    };
    if let Some(messages) = body.get("messages").and_then(serde_json::Value::as_array) {
        for message in messages {
            scan_parts(
                message.get("content").and_then(serde_json::Value::as_array),
                &mut found,
            );
            scan_parts(
                message
                    .get("_vibe_anthropic_blocks")
                    .and_then(serde_json::Value::as_array),
                &mut found,
            );
        }
    }
    scan_parts(
        body.get("system").and_then(serde_json::Value::as_array),
        &mut found,
    );
    scan_parts(
        body.get("_vibe_system_blocks")
            .and_then(serde_json::Value::as_array),
        &mut found,
    );
    // Deterministic order regardless of part order.
    let mut required = Vec::new();
    for cap in [
        Capability::Pdf,
        Capability::AudioInput,
        Capability::VideoInput,
    ] {
        if found.contains(&cap) {
            required.push(cap);
        }
    }
    required
}

/// Minimum measured *success* samples before a candidate's p50
/// may move it. The p50 is computed over successes only, so the
/// floor counts successes: four failures plus one fast success is
/// one latency sample, not five, and must not order first. Below
/// this the figure is anecdote, not evidence.
const LATENCY_ORDER_MIN_SUCCESS_SAMPLES: u64 = 5;

/// Stable latency ordering (wave 63 batch B TTFT classes):
/// healthy candidates with measured TTFT evidence (at least
/// [`LATENCY_ORDER_MIN_SUCCESS_SAMPLES`] TTFT samples and a
/// p50) first by ascending TTFT p50, then healthy candidates
/// with only total-latency evidence (enough success samples
/// and a p50) by ascending total p50 — a thinking model's
/// long total duration no longer penalises it once its
/// first-token speed is measured, and a candidate without
/// TTFT evidence keeps today's total-latency tiering behind
/// the TTFT-measured ones — then every unmeasured candidate
/// in its original relative order, then known-bad candidates
/// by ascending total p50 (no p50 last). Equal figures keep
/// declared order. Known-bad mirrors the assignment chat
/// ranking: a success rate below 0.5 on at least
/// [`LATENCY_ORDER_MIN_SUCCESS_SAMPLES`] total samples, and
/// known-bad ranks below unknown — a fast TTFT/p50 must not
/// promote a candidate that usually fails, and the demotion
/// does not wait for latency evidence: a candidate failing
/// most of the time has few success samples and maybe no p50
/// precisely because it is bad. Below the total-sample floor
/// the rate is anecdote and does not demote.
fn order_by_measured_latency(
    candidates: Vec<Candidate>,
    stats: impl Fn(&str) -> Option<vibe_router_core::MeasuredStats>,
) -> Vec<Candidate> {
    let mut ttft_measured: Vec<(u64, Candidate)> = Vec::new();
    let mut measured: Vec<(u64, Candidate)> = Vec::new();
    let mut unmeasured: Vec<Candidate> = Vec::new();
    let mut unhealthy: Vec<(u64, Candidate)> = Vec::new();
    for cand in candidates {
        match stats(&cand.model) {
            Some(s) if s.samples >= LATENCY_ORDER_MIN_SUCCESS_SAMPLES && s.success_rate < 0.5 => {
                unhealthy.push((s.latency_p50_ms.unwrap_or(u64::MAX), cand))
            }
            Some(s)
                if s.ttft_samples >= LATENCY_ORDER_MIN_SUCCESS_SAMPLES
                    && s.ttft_p50_ms.is_some() =>
            {
                ttft_measured.push((s.ttft_p50_ms.unwrap_or(u64::MAX), cand))
            }
            Some(s) if s.success_samples >= LATENCY_ORDER_MIN_SUCCESS_SAMPLES => {
                match s.latency_p50_ms {
                    Some(p50) => measured.push((p50, cand)),
                    None => unmeasured.push(cand),
                }
            }
            _ => unmeasured.push(cand),
        }
    }
    // `sort_by_key` is stable: equal figures keep declared order.
    ttft_measured.sort_by_key(|(p50, _)| *p50);
    measured.sort_by_key(|(p50, _)| *p50);
    unhealthy.sort_by_key(|(p50, _)| *p50);
    ttft_measured
        .into_iter()
        .map(|(_, cand)| cand)
        .chain(measured.into_iter().map(|(_, cand)| cand))
        .chain(unmeasured)
        .chain(unhealthy.into_iter().map(|(_, cand)| cand))
        .collect()
}

/// `provider/upstream-model` split on the **first** slash.
fn split_model(model: &str) -> Option<(&str, &str)> {
    let (provider, rest) = model.split_once('/')?;
    if provider.is_empty() || rest.is_empty() {
        return None;
    }
    Some((provider, rest))
}

/// How an upstream response maps onto the attempt loop's control flow.
enum ResponseClass {
    /// 2xx — deliver it.
    Ok,
    /// An HTTP error: status + the message extracted from the
    /// body + the upstream's stated wait, when it sent one.
    /// `body` is the classifier's view (stated code appended
    /// so its text rules see it); `client_body` is the same
    /// message without that append, since the code now rides
    /// structured in `fields` (wave 81 batch A).
    Fail {
        status: u16,
        /// The envelope status the upstream stated,
        /// before the wording verdict's effective
        /// status replaced it (wave 120 batch A: a
        /// clear-account quota verdict on a 400
        /// envelope books effective 429, but the
        /// sibling skip judges the non-rotating
        /// envelope it arrived on, not a genuine
        /// rotating 429).
        envelope_status: u16,
        body: String,
        client_body: String,
        fields: UpstreamErrorFields,
        retry_after: Option<std::time::Duration>,
        /// Transport rotation-exhaustion evidence (M1).
        rotation_exhausted: bool,
    },
    /// Never got a parseable HTTP response.
    Transport { timeout: bool, message: String },
    /// Never contacted an upstream for a local reason; no
    /// health verdict may be booked for it. `retry_after` is
    /// the known reopen (all keys cooling), when stated.
    Local {
        message: String,
        retry_after: Option<std::time::Duration>,
        /// The refusal is an Anthropic-format mismatch (400-class
        /// terminally), not a generic local refusal (503-class).
        format_mismatch: bool,
    },
}

/// The upstream's stated wait: the header/field value,
/// the wait stated in the error body's own fields (wave
/// 90 batch A — `error.retry_after`, Gemini
/// `retryDelay`, reset instants; the transport already
/// folds these into the response, and reading the body
/// here keeps a scripted/other upstream honest too), or
/// the wait stated in the error message text itself
/// ("retry in 19618 seconds", wave 88 quota-failover —
/// some quota upstreams state it nowhere else). The
/// longer stated wait wins, so the cooldown floor, the
/// same-candidate retry floor and the terminal
/// `Retry-After` all honour the same number.
fn stated_wait(
    header: Option<std::time::Duration>,
    message: &str,
    body: &serde_json::Value,
) -> Option<std::time::Duration> {
    header
        .max(vibe_router_core::body_stated_wait(body))
        .max(vibe_router_core::parse_stated_wait(message))
}

fn classify_response(resp: &UpstreamResponse) -> ResponseClass {
    match resp {
        UpstreamResponse::Json {
            status,
            body,
            retry_after,
            rotation_exhausted,
            ..
        } => {
            if (200..300).contains(status) {
                // Defence in depth behind the transport gate
                // (wave 83 batch B): a 2xx whose choices all
                // finished in error, with no non-error usable
                // choice, is a failure to fail over from —
                // never a health success or a cacheable serve.
                // A typed choice-level error classifies as
                // itself; otherwise the generic 502. Mixed
                // good+error bodies serve (the good choice).
                if let Some((typed_status, message, fields, typed_retry_after)) =
                    all_error_finished(body)
                {
                    return ResponseClass::Fail {
                        status: typed_status,
                        envelope_status: *status,
                        retry_after: stated_wait(
                            (*retry_after).max(typed_retry_after),
                            &message,
                            body,
                        ),
                        body: message.clone(),
                        client_body: message,
                        fields,
                        rotation_exhausted: false,
                    };
                }
                ResponseClass::Ok
            } else {
                // A typed numeric code/status differing from
                // a generic 400/409/422 envelope is the real
                // verdict status (wave 91 batch A, H1): a
                // 400 carrying `error.code: 429` is a rate
                // limit, not a terminal bad request. Wave 93
                // batch A finding 1: a typed/text rate-limit,
                // overload, auth, or permission verdict on
                // the same envelope stands for its
                // 429/529/401/403 exactly as in-stream, so
                // it fails over (and cools/marks) instead of
                // stopping the chain. Another generic
                // 400/409/422 states nothing new and stays
                // terminal.
                let message = extract_error_message(body, *status);
                // Typed numeric verdict on any envelope
                // (wave 102 batch A): a gateway wrapping
                // the downstream verdict in 503/408
                // stated the same fault the mid-stream
                // twin books from the code, but it was
                // judged (and cooled) as the envelope.
                // A 402 envelope keeps its billing
                // verdict (owner decision: no rotation
                // scope change around it).
                // Wave 103 batch A: the wording verdict
                // governs on candidate-fault envelopes
                // too, as the count path judges it.
                // Wave 110 batch A: a candidate-scoped-only
                // verdict (dead model / overflow / content
                // on a pacing envelope) stands for its own
                // status over a typed numeric code and the
                // 402 envelope alike — judged at either it
                // cooled the provider/keys for a candidate
                // fault. Every other 402 keeps billing.
                let typed_status = vibe_router_core::typed_numeric_status(body);
                let effective_status = vibe_router_core::candidate_scoped_verdict_status(
                    typed_status.unwrap_or(*status),
                    &message,
                )
                .unwrap_or_else(|| {
                    if *status == 402 {
                        *status
                    } else {
                        // Wave 121 batch A: see the
                        // count twin above — the wording
                        // verdict governs over a typed
                        // candidate numeric code.
                        vibe_router_core::pre_stream_effective_status(
                            typed_status.unwrap_or(*status),
                            &message,
                        )
                    }
                });
                let fields = UpstreamErrorFields::from_body(body);
                // The classifier keeps the appended tokens;
                // the client message drops them once they
                // ride structured, instead of stating them
                // twice.
                let client_body = strip_appended_tokens(&message);
                ResponseClass::Fail {
                    status: effective_status,
                    envelope_status: *status,
                    retry_after: stated_wait(*retry_after, &message, body),
                    body: message,
                    client_body,
                    fields,
                    rotation_exhausted: *rotation_exhausted,
                }
            }
        }
        UpstreamResponse::Stream { .. } => ResponseClass::Ok,
        UpstreamResponse::Binary(binary) => {
            let status = &binary.status;
            if (200..300).contains(status) {
                ResponseClass::Ok
            } else {
                // The transport only builds Binary for 2xx; a
                // non-2xx here is still an HTTP failure verdict.
                let message = format!("upstream returned HTTP {status}");
                ResponseClass::Fail {
                    status: *status,
                    envelope_status: *status,
                    client_body: message.clone(),
                    body: message,
                    fields: UpstreamErrorFields::default(),
                    retry_after: None,
                    rotation_exhausted: false,
                }
            }
        }
        UpstreamResponse::Transport(e)
            if matches!(
                e.kind,
                TransportErrorKind::NotContacted
                    | TransportErrorKind::NoCredential
                    | TransportErrorKind::FormatMismatch
            ) =>
        {
            ResponseClass::Local {
                message: e.message.clone(),
                retry_after: e.retry_after,
                format_mismatch: e.kind == TransportErrorKind::FormatMismatch,
            }
        }
        UpstreamResponse::Transport(e) => ResponseClass::Transport {
            timeout: matches!(e.kind, TransportErrorKind::Timeout),
            message: format!("{}: {}", transport_kind(e.kind), e.message),
        },
    }
}

/// `(status, message, fields, retry_after)` when a 2xx
/// body's choices
/// all finished in error with no non-error usable choice
/// (wave 83 batch B, see `classify_response`); `None`
/// otherwise, including bodies with no `choices` array
/// (side-endpoint shapes are not judged here).
fn all_error_finished(
    body: &serde_json::Value,
) -> Option<(
    u16,
    String,
    UpstreamErrorFields,
    Option<std::time::Duration>,
)> {
    let choices = body.get("choices").and_then(serde_json::Value::as_array)?;
    if choices.is_empty()
        || !choices
            .iter()
            .any(vibe_router_core::openai_choice_error_finished)
        || choices.iter().any(|choice| {
            !vibe_router_core::openai_choice_error_finished(choice)
                && vibe_router_core::openai_choice_usable(choice)
        })
    {
        return None;
    }
    let typed = choices
        .iter()
        .filter(|choice| vibe_router_core::openai_choice_error_finished(choice))
        .find_map(|choice| match choice.get("error") {
            Some(serde_json::Value::Object(error)) if !error.is_empty() => {
                Some(serde_json::Value::Object(error.clone()))
            }
            Some(serde_json::Value::String(message)) if !message.trim().is_empty() => {
                Some(serde_json::json!({"message": message}))
            }
            _ => None,
        });
    match typed {
        Some(error) => {
            // Keep the typed error's stated wait (wave 90
            // batch A): dropping it here lost the terminal
            // Retry-After and the cooldown floor for a
            // choice-level rate limit.
            let (status, retry_after) = vibe_router_core::in_stream_error_status(&error);
            let wrapped = serde_json::json!({"error": error});
            let message = extract_error_message(&wrapped, status);
            let fields = UpstreamErrorFields::from_body(&wrapped);
            Some((status, message, fields, retry_after))
        }
        None => Some((
            502,
            "upstream returned a 2xx response whose choices all finished in error".to_string(),
            UpstreamErrorFields::default(),
            None,
        )),
    }
}

fn transport_kind(kind: TransportErrorKind) -> &'static str {
    match kind {
        TransportErrorKind::Connect => "connect",
        TransportErrorKind::Timeout => "timeout",
        TransportErrorKind::NoCredential => "no-credential",
        TransportErrorKind::NotContacted => "not-contacted",
        TransportErrorKind::FormatMismatch => "format-mismatch",
    }
}

/// Classifier detail for an error body: the shared core
/// builder (wave 91 batch A, H1), so typed
/// `error.type` / `error.status` / numeric code evidence
/// reaches the classifier pre-stream exactly as it does
/// mid-stream instead of a generic terminal 400.
fn extract_error_message(body: &serde_json::Value, status: u16) -> String {
    vibe_router_core::error_detail(body, status)
}

/// Drop every trailing ` (code: TOKEN)` the shared detail
/// builder appended, for the client-facing message.
fn strip_appended_tokens(message: &str) -> String {
    let mut out = message;
    while let Some(idx) = out.rfind(" (code: ") {
        let tail = &out[idx + 9..];
        if tail.ends_with(')')
            && !tail[..tail.len() - 1].is_empty()
            && tail[..tail.len() - 1]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
        {
            out = &out[..idx];
        } else {
            break;
        }
    }
    out.to_string()
}

fn truncate(s: &str) -> String {
    const MAX: usize = 300;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(MAX).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests;
