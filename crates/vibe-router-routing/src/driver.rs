//! The failover engine.
//!
//! One pass: reserve candidates through health, attempt them in order,
//! interpret failures through the classifier, and either return a response,
//! hand back a client error, or fail over. Rate limiting participates in the
//! same walk: a full window makes a candidate unreservable, and if *only*
//! window-limited models remain we wait for the earliest reopen rather than
//! returning 429 — waiting beats provoking.
//!
//! Note on model ids: a candidate's `model` is `provider/upstream-model`, and
//! the upstream part may itself contain slashes (`openrouter/anthropic/claude-
//! sonnet-4`). Everything here splits on the **first** slash only.

use std::sync::Arc;
use std::time::Instant;

use tokio::time::sleep;
use vibe_router_core::{
    Candidate, ErrorClassifier, ModelRegistry, Outcome, Resolution, RouterError, RouterResult,
    TransportErrorKind, UpstreamClient, UpstreamRequest, UpstreamResponse, Usage,
};
use vibe_router_health::{HealthView, Usability};

use crate::budget::{BudgetGate, NoBudget};
use crate::policy::Policy;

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
}

/// A failed candidate attempt: the client-facing error plus the *upstream*
/// status that produced it, so the chain can surface an accurate terminal code
/// (429/401/403) rather than the router's 502/503 wrapper.
struct AttemptFailure {
    status: u16,
    err: RouterError,
}

/// The router. Generic over the concrete implementations the server wires in.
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
        }
    }

    /// Wire the daily-budget gate (server-owned spend cache). Without
    /// one, routing is unrestricted — the pre-budget behaviour.
    pub fn with_budget_gate(mut self, budget: Arc<dyn BudgetGate>) -> Self {
        self.budget = budget;
        self
    }

    pub fn health(&self) -> &Arc<H> {
        &self.health
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Route `body` (a client request already validated) to a provider.
    pub async fn route(&self, body: serde_json::Value) -> RouterResult<Routed> {
        let requested = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if requested.is_empty() {
            return Err(RouterError::BadRequest("missing `model` field".to_string()));
        }
        let stream = body
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let (mut candidates, is_chain) = match self.registry.resolve(&requested)? {
            Resolution::Single(c) => (vec![c], false),
            Resolution::Chain(cs) if cs.is_empty() => {
                return Err(RouterError::ModelNotFound {
                    requested,
                    detail: "combo is empty".into(),
                })
            }
            Resolution::Chain(cs) => (cs, true),
        };

        // Capability filter: a request that carries tools (or image
        // content) must not burn an attempt on a candidate *stated*
        // incapable of serving it. Only `Some(false)` is skipped —
        // unknown metadata is never treated as incapable. Safety
        // valve: if filtering would empty the list, the original
        // list stands; stated metadata alone never makes routing
        // stricter than it was before the filter existed.
        let needs_tools = request_needs_tools(&body);
        let has_image = request_has_image(&body);
        if needs_tools || has_image {
            let filtered: Vec<Candidate> = candidates
                .iter()
                .filter(|c| {
                    !(needs_tools && c.supports_tools == Some(false))
                        && !(has_image && c.supports_vision == Some(false))
                })
                .cloned()
                .collect();
            if filtered.is_empty() {
                tracing::warn!(
                    model = %requested,
                    needs_tools,
                    has_image,
                    "capability filter would empty the candidate list; keeping the original list"
                );
            } else {
                if filtered.len() < candidates.len() {
                    tracing::info!(
                        model = %requested,
                        skipped = candidates.len() - filtered.len(),
                        "capability filter skipped stated-incapable candidates"
                    );
                }
                candidates = filtered;
            }
        }

        // Daily-budget gate: at or over the cap, only known-free
        // candidates may serve (stated free — unknown is not free).
        // No known-free candidate is a clear budget error, never a
        // silent spend. Unlike the capability filter there is no
        // safety valve here: the operator set a hard cap.
        if self.budget.over_budget() {
            let free: Vec<Candidate> = candidates
                .into_iter()
                .filter(|c| c.free == Some(true))
                .collect();
            if free.is_empty() {
                return Err(RouterError::BudgetExceeded {
                    requested,
                    detail: "daily spend cap reached and no known-free candidate can serve \
                             this request; the budget resets at UTC midnight"
                        .into(),
                });
            }
            tracing::info!(
                model = %requested,
                free_candidates = free.len(),
                "daily budget reached; restricting to known-free candidates"
            );
            candidates = free;
        }

        // Latency ordering (opt-in): combo chains only, measured
        // candidates (≥5 samples with a p50) first by ascending p50,
        // unmeasured candidates keep their relative order after them.
        // Ordering never drops a candidate.
        if self.policy.combo_latency_ordering && is_chain && candidates.len() > 1 {
            candidates =
                order_by_measured_latency(candidates, |model| self.registry.measured_stats(model));
        }

        // Vibe-Link Judge Retry: rotate candidates so retry attempts the next fallback candidate
        if body
            .get("_vibe_retry")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && candidates.len() > 1
        {
            candidates.rotate_left(1);
        }

        let deadline = Instant::now() + self.policy.request_budget;
        let mut reopen: Option<Instant> = None;
        // The terminal *upstream* status (not the router's wrapper status), so
        // a chain that ends in 429/401/403 surfaces that code, not 502/503.
        let mut last_status: u16 = 0;
        let mut last_detail = String::from("no candidate was available");
        let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut fell_back_past = 0usize;

        for pass in 0..2u32 {
            reopen = None;
            let mut attempted_any = false;

            for cand in &candidates {
                if Instant::now() >= deadline {
                    last_status = 504;
                    last_detail = "request budget exhausted".to_string();
                    break;
                }
                // On the retry pass, skip candidates already attempted so an
                // RPM slot is never charged twice for the same request.
                if pass > 0 && attempted.contains(&cand.model) {
                    continue;
                }
                // Lazy reservation: a slot is consumed only when we are about
                // to execute this candidate, never upfront for the whole chain.
                match self.health.reserve(cand) {
                    Usability::Ready => {}
                    Usability::Cooldown(t) | Usability::RateLimited(t) => {
                        reopen = Some(match reopen {
                            Some(x) => x.min(t),
                            None => t,
                        });
                        continue;
                    }
                }

                attempted.insert(cand.model.clone());
                attempted_any = true;
                match self.attempt(cand, &body, stream, deadline).await {
                    Ok(mut routed) => {
                        routed.fell_back_past = fell_back_past;
                        return Ok(routed);
                    }
                    // A client error stops the chain: the next provider would
                    // see the same bad request, so do not punish them for it.
                    Err(f) if matches!(f.err, RouterError::Upstream { .. }) => return Err(f.err),
                    Err(f) => {
                        last_status = f.status;
                        last_detail = f.err.message();
                        fell_back_past += 1;
                        tracing::warn!(candidate = %cand, "falling over: {}", f.err);
                    }
                }
            }

            // Nothing succeeded. Only wait-and-retry when *no* candidate could
            // be attempted (all blocked) and a window reopens inside the budget
            // — "wait instead of provoking", scoped to the remaining budget.
            if pass == 0 && !attempted_any {
                if let Some(until) = reopen {
                    let wait = until.saturating_duration_since(Instant::now());
                    if !wait.is_zero() && Instant::now() + wait < deadline {
                        tracing::info!("all candidates rate-limited; waiting {wait:?}");
                        sleep(wait).await;
                        continue;
                    }
                }
            }
            break;
        }

        if last_status == 429 || (last_status == 0 && reopen.is_some()) {
            return Err(RouterError::RateLimited {
                requested,
                retry_after_secs: self.retry_after(&candidates),
                detail: last_detail,
            });
        }
        // Preserve account-scoped terminal statuses instead of masking them.
        if last_status == 401 || last_status == 403 {
            return Err(RouterError::Upstream {
                status: last_status,
                message: last_detail,
            });
        }
        // Propagate a chain-wide timeout as 504 — masking it as 503 would
        // hide "the upstream never answered" behind "try another provider".
        if last_status == 504 {
            return Err(RouterError::Timeout {
                requested,
                detail: last_detail,
            });
        }
        Err(RouterError::AllUnavailable {
            requested,
            detail: last_detail,
        })
    }

    /// Attempt one candidate: same-candidate retries per the classifier's
    /// table, then classify the final failure and record it into health.
    async fn attempt(
        &self,
        cand: &Candidate,
        body: &serde_json::Value,
        stream: bool,
        deadline: Instant,
    ) -> Result<Routed, AttemptFailure> {
        let (provider, upstream_model) = match split_model(&cand.model) {
            Some(parts) => parts,
            None => {
                // The reservation may have claimed the half-open
                // canary; record a neutral client-error outcome so
                // the claim is released. Returning without recording
                // stranded the probe forever (provider stuck in
                // HalfOpen, every later request refused). A 404
                // client error cools nothing down and does not count
                // toward the breaker — the candidate string is
                // malformed, the provider was never contacted.
                self.health
                    .record(cand, Outcome::ClientError { status: 404 });
                return Err(AttemptFailure {
                    status: 404,
                    err: RouterError::ModelNotFound {
                        requested: cand.model.clone(),
                        detail: "malformed `provider/model` id".into(),
                    },
                });
            }
        };

        // Rewrite the model id for the upstream; the server layer restores the
        // client's own string in the response body. Strip the internal
        // judge-retry marker so it never leaks to the provider.
        let mut upstream_body = body.clone();
        upstream_body["model"] = serde_json::Value::String(upstream_model.to_string());
        if let Some(obj) = upstream_body.as_object_mut() {
            obj.remove("_vibe_retry");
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
            connect_timeout: self.policy.connect_timeout,
            first_chunk_timeout: self.policy.first_chunk_timeout,
            chunk_stall_timeout: self.policy.chunk_stall_timeout,
            deadline: Some(deadline),
        };

        let mut failures = 0u32;
        // Assigned on every non-Ok path through the loop before the read
        // below the loop; left uninitialized until then.
        let mut status;
        let mut detail;
        let mut timed_out;
        // Whether the last failure produced no upstream HTTP status at
        // all (connect/DNS/read error): the Fallback detail must not then
        // fabricate an "(upstream N)" for a response that never existed.
        let mut transport_failure = false;

        loop {
            if Instant::now() >= deadline {
                timed_out = true;
                status = 504;
                detail = "request budget exhausted".to_string();
                break;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            req.connect_timeout = self.policy.connect_timeout.min(remaining);
            req.first_chunk_timeout = self.policy.first_chunk_timeout.min(remaining);
            let response = self.upstream.execute(req.clone()).await;
            match classify_response(&response) {
                ResponseClass::Ok => {
                    let usage = match &response {
                        UpstreamResponse::Json { usage, .. } => *usage,
                        _ => None,
                    };
                    // Streams are judged by the pump when they end, not
                    // at open: recording Success here would mark the
                    // provider healthy before a single byte arrived (and
                    // erase a single-key ObservedLimit pacing cooldown
                    // applied at open). JSON responses are complete, so
                    // they still book immediately.
                    if !matches!(response, UpstreamResponse::Stream { .. }) {
                        self.health.record(cand, Outcome::Success);
                    }
                    return Ok(Routed {
                        candidate: cand.clone(),
                        provider: provider.to_string(),
                        response,
                        usage,
                        fell_back_past: 0,
                    });
                }
                ResponseClass::Fail { status: s, body: m } => {
                    status = s;
                    detail = m;
                    timed_out = false;
                    transport_failure = false;
                }
                ResponseClass::Transport { timeout, message } => {
                    status = if timeout { 504 } else { 502 };
                    detail = message;
                    timed_out = timeout;
                    transport_failure = true;
                }
            }

            failures += 1;
            // Retry the *same* candidate only while the retry table says to.
            if let Some(hint) = self.classifier.retry_for(status) {
                if failures <= hint.attempts {
                    let delay = hint.delay;
                    if Instant::now() + delay >= deadline {
                        // The retry would overrun the budget, so stop
                        // retrying — but this is not a timeout of the last
                        // attempt: the 503 (say) that triggered the retry
                        // stays a 503 instead of being misreported as 504.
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
            let prev_level = self.health.backoff_level(&cand.model);
            self.classifier.classify(status, &detail, prev_level)
        };
        self.health.record(cand, outcome.clone());

        match outcome {
            Outcome::ClientError { status } => Err(AttemptFailure {
                status,
                err: RouterError::Upstream {
                    status,
                    message: truncate(&detail),
                },
            }),
            Outcome::TimedOut => Err(AttemptFailure {
                status: 504,
                err: RouterError::Timeout {
                    requested: cand.model.clone(),
                    detail: truncate(&detail),
                },
            }),
            Outcome::Fallback(f) => Err(AttemptFailure {
                status: f.status,
                err: RouterError::BadGateway {
                    provider: provider.to_string(),
                    detail: if transport_failure {
                        format!("{}: {}", cand.model, truncate(&detail))
                    } else {
                        format!(
                            "{} (upstream {}): {}",
                            cand.model,
                            f.status,
                            truncate(&detail)
                        )
                    },
                },
            }),
            Outcome::Success => unreachable!("a success returns before classification"),
        }
    }

    /// The soonest any candidate reopens, reported honestly to the client.
    fn retry_after(&self, candidates: &[Candidate]) -> Option<u32> {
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
        earliest.map(|t| t.saturating_duration_since(Instant::now()).as_secs().max(1) as u32)
    }
}

/// True when the request carries a non-empty `tools` array.
fn request_needs_tools(body: &serde_json::Value) -> bool {
    body.get("tools")
        .and_then(|v| v.as_array())
        .is_some_and(|tools| !tools.is_empty())
}

/// True when any message carries image content (OpenAI shape:
/// `messages[].content[]` parts typed `image_url` or `input_image`).
/// The Anthropic surface converts to this shape before routing, so
/// one detector covers both.
fn request_has_image(body: &serde_json::Value) -> bool {
    let Some(messages) = body.get("messages").and_then(|v| v.as_array()) else {
        return false;
    };
    messages.iter().any(|message| {
        message
            .get("content")
            .and_then(|v| v.as_array())
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    matches!(
                        part.get("type").and_then(|v| v.as_str()),
                        Some("image_url") | Some("input_image")
                    )
                })
            })
    })
}

/// Minimum measured samples before a candidate's p50 may move it.
/// Below this the figure is anecdote, not evidence.
const LATENCY_ORDER_MIN_SAMPLES: u64 = 5;

/// Stable latency ordering: measured candidates (enough samples and
/// a p50) first by ascending p50 — equal p50s keep declared order —
/// then every unmeasured candidate in its original relative order.
fn order_by_measured_latency(
    candidates: Vec<Candidate>,
    stats: impl Fn(&str) -> Option<vibe_router_core::MeasuredStats>,
) -> Vec<Candidate> {
    let mut measured: Vec<(u64, Candidate)> = Vec::new();
    let mut unmeasured: Vec<Candidate> = Vec::new();
    for cand in candidates {
        match stats(&cand.model) {
            Some(s) if s.samples >= LATENCY_ORDER_MIN_SAMPLES => match s.latency_p50_ms {
                Some(p50) => measured.push((p50, cand)),
                None => unmeasured.push(cand),
            },
            _ => unmeasured.push(cand),
        }
    }
    // `sort_by_key` is stable: equal latencies keep declared order.
    measured.sort_by_key(|(p50, _)| *p50);
    measured
        .into_iter()
        .map(|(_, cand)| cand)
        .chain(unmeasured)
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
    /// An HTTP error: status + the message extracted from the body.
    Fail { status: u16, body: String },
    /// Never got a parseable HTTP response.
    Transport { timeout: bool, message: String },
}

fn classify_response(resp: &UpstreamResponse) -> ResponseClass {
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            if (200..300).contains(status) {
                ResponseClass::Ok
            } else {
                ResponseClass::Fail {
                    status: *status,
                    body: extract_error_message(body),
                }
            }
        }
        UpstreamResponse::Stream { .. } => ResponseClass::Ok,
        UpstreamResponse::Transport(e) => ResponseClass::Transport {
            timeout: matches!(e.kind, TransportErrorKind::Timeout),
            message: format!("{}: {}", transport_kind(e.kind), e.message),
        },
    }
}

fn transport_kind(kind: TransportErrorKind) -> &'static str {
    match kind {
        TransportErrorKind::Connect => "connect",
        TransportErrorKind::Timeout => "timeout",
        TransportErrorKind::NoCredential => "no-credential",
    }
}

/// Pull `error.message` out of an OpenAI-shaped error body, falling back to a
/// compact rendering so the classifier's text rules still see the provider's
/// own wording ("overloaded", "quota exceeded", …).
fn extract_error_message(body: &serde_json::Value) -> String {
    if let Some(m) = body.pointer("/error/message").and_then(|m| m.as_str()) {
        return m.to_string();
    }
    if let Some(s) = body.as_str() {
        return s.to_string();
    }
    body.to_string()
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
