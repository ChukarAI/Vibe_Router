//! Mock-driven unit tests for the routing engine: every layer of the loop is
//! exercised without a network, a config file, or a real provider.
//!
//! The mocks are shared with the integration tests via `pub` re-export from
//! the crate root (`vibe_router_routing::testing`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use vibe_router_core::{
    Candidate, ErrorClassifier, MeasuredStats, ModelInfo, ModelRegistry, Outcome, Resolution,
    RetryHint, RouterError, TransportError, TransportErrorKind, UpstreamClient, UpstreamRequest,
    UpstreamResponse, Usage,
};

use crate::budget::BudgetGate;
use vibe_router_health::NoopHealth;

use super::{Routed, Router};
use crate::policy::Policy;

// -- mock registry ---------------------------------------------------------

/// Stated (supports_tools, supports_vision, free) for one model.
type StatedMetadata = (Option<bool>, Option<bool>, Option<bool>);

pub struct MapRegistry {
    chains: HashMap<String, Vec<String>>,
    /// Stated (supports_tools, supports_vision, free) per `provider/model`.
    metadata: HashMap<String, StatedMetadata>,
    measured: HashMap<String, MeasuredStats>,
}

impl MapRegistry {
    pub fn new(chains: HashMap<String, Vec<String>>) -> Self {
        Self {
            chains,
            metadata: HashMap::new(),
            measured: HashMap::new(),
        }
    }

    pub fn with_metadata(mut self, metadata: HashMap<String, StatedMetadata>) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_measured(mut self, measured: HashMap<String, MeasuredStats>) -> Self {
        self.measured = measured;
        self
    }

    fn annotate(&self, cand: Candidate) -> Candidate {
        match self.metadata.get(&cand.model) {
            Some(&(tools, vision, free)) => cand.with_stated_metadata(tools, vision, free),
            None => cand,
        }
    }
}

impl ModelRegistry for MapRegistry {
    fn resolve(&self, model: &str) -> Result<Resolution, RouterError> {
        if let Some(chain) = self.chains.get(model) {
            let cands: Vec<Candidate> = chain
                .iter()
                .enumerate()
                .map(|(i, m)| self.annotate(Candidate::combo(model, m).with_index(i)))
                .collect();
            return Ok(Resolution::Chain(cands));
        }
        if model.contains('/') {
            return Ok(Resolution::Single(self.annotate(Candidate::direct(model))));
        }
        Err(RouterError::ModelNotFound {
            requested: model.to_string(),
            detail: "unknown model or combo".into(),
        })
    }

    fn list(&self) -> Vec<ModelInfo> {
        Vec::new()
    }

    fn measured_stats(&self, model: &str) -> Option<MeasuredStats> {
        self.measured.get(model).copied()
    }
}

// -- mock upstream ---------------------------------------------------------

/// Scripted responses per model: each call pops the next scripted answer.
pub struct ScriptedUpstream {
    scripts: Mutex<HashMap<String, Vec<Script>>>,
    pub calls: AtomicUsize,
    /// The connect_timeout each execute() was handed, in order.
    pub seen_connect_timeouts: Mutex<Vec<Duration>>,
    /// The require_free flag each execute() was handed, in order.
    pub seen_require_free: Mutex<Vec<bool>>,
}

#[derive(Clone, Debug)]
pub enum Script {
    Json(u16, serde_json::Value),
    Transport {
        timeout: bool,
        msg: String,
    },
    /// Local/no-contact failure (vanished provider, SSRF block,
    /// all keys cooling, missing secret).
    Local(String),
}

impl ScriptedUpstream {
    pub fn new(scripts: HashMap<String, Vec<Script>>) -> Self {
        Self {
            scripts: Mutex::new(scripts),
            calls: AtomicUsize::new(0),
            seen_connect_timeouts: Mutex::new(Vec::new()),
            seen_require_free: Mutex::new(Vec::new()),
        }
    }

    fn next(&self, model: &str) -> Script {
        let mut g = self.scripts.lock();
        let list = g.get_mut(model).expect("no script for model");
        if list.len() > 1 {
            list.remove(0)
        } else {
            list[0].clone() // repeat the last scripted answer
        }
    }
}

#[async_trait::async_trait]
impl UpstreamClient for ScriptedUpstream {
    async fn execute(&self, req: UpstreamRequest) -> UpstreamResponse {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_connect_timeouts.lock().push(req.connect_timeout);
        self.seen_require_free.lock().push(req.require_free);
        match self.next(&req.model) {
            Script::Json(status, body) => UpstreamResponse::Json {
                status,
                body,
                usage: Some(Usage::reported(1, 2)),
            },
            Script::Transport { timeout, msg } => UpstreamResponse::Transport(TransportError {
                kind: if timeout {
                    TransportErrorKind::Timeout
                } else {
                    TransportErrorKind::Connect
                },
                message: msg,
            }),
            Script::Local(msg) => UpstreamResponse::Transport(TransportError {
                kind: TransportErrorKind::NotContacted,
                message: msg,
            }),
        }
    }
}

// -- mock classifier -------------------------------------------------------

/// Default table: 400/404 are client errors; 429 and 5xx fall back; 502 also
/// retries once at 1ms.
pub struct TestClassifier;

impl ErrorClassifier for TestClassifier {
    fn classify(&self, status: u16, _body: &str, _prev: u32) -> Outcome {
        match status {
            400 | 404 => Outcome::ClientError { status },
            _ => Outcome::fallback(status),
        }
    }
    fn retry_for(&self, status: u16) -> Option<RetryHint> {
        if status == 502 {
            Some(RetryHint {
                attempts: 1,
                delay: Duration::from_millis(1),
            })
        } else {
            None
        }
    }
}

// -- helpers ----------------------------------------------------------------

fn ok_body(model: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "cmpl-1", "object": "chat.completion", "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"},
                     "finish_reason": "stop"}],
    })
}

fn err_body(msg: &str) -> serde_json::Value {
    serde_json::json!({"error": {"message": msg}})
}

fn router_with(
    chains: HashMap<String, Vec<String>>,
    scripts: HashMap<String, Vec<Script>>,
    policy: Policy,
) -> Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream> {
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream,
        policy,
    )
}

fn quick_policy() -> Policy {
    Policy {
        request_budget: Duration::from_secs(5),
        ..Policy::default()
    }
}

async fn route_ok(r: &Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream>) -> Routed {
    let body = serde_json::json!({"model": "p/m", "messages": []});
    r.route(body).await.expect("route should succeed")
}

// -- tests -------------------------------------------------------------------

#[tokio::test]
async fn first_candidate_success_short_circuits() {
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(200, ok_body("m"))]);
    let r = router_with(chains, scripts, quick_policy());
    let routed = route_ok(&r).await;
    assert_eq!(routed.provider, "p");
    assert_eq!(routed.fell_back_past, 0);
    assert!(routed.usage.is_some());
}

#[tokio::test]
async fn combo_walks_to_second_candidate_on_503() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(503, err_body("overloaded"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(routed.fell_back_past, 1);
}

#[tokio::test]
async fn same_candidate_retries_before_falling_over() {
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    // first attempt 502 (retryable), second 200.
    scripts.insert(
        "m".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("m")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let routed = route_ok(&r).await;
    assert_eq!(routed.fell_back_past, 0);
}

#[tokio::test]
async fn client_error_stops_the_chain() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("bad params"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    // Passed through with the upstream's own status and message.
    assert_eq!(err.status(), 400);
    assert_eq!(err.message(), "bad params");
}

#[tokio::test]
async fn transport_failure_falls_over() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Transport {
            timeout: false,
            msg: "connection refused".into(),
        }],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
}

#[tokio::test]
async fn all_fail_reports_all_unavailable() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("nope"))]);
    scripts.insert("y".to_string(), vec![Script::Json(500, err_body("nope"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503);
    assert!(err.message().contains("chain"));
}

#[tokio::test]
async fn unknown_model_is_not_found() {
    let mut chains = HashMap::new();
    chains.insert("real".to_string(), vec!["p/m".to_string()]);
    let r = router_with(chains, HashMap::new(), quick_policy());
    let body = serde_json::json!({"model": "nope", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 404);
}

#[tokio::test]
async fn provider_models_with_inner_slashes_split_on_first_only() {
    // "openrouter/anthropic/claude-sonnet-4" -> provider "openrouter",
    // upstream id "anthropic/claude-sonnet-4".
    let mut chains = HashMap::new();
    chains.insert(
        "or/x".to_string(),
        vec!["openrouter/anthropic/claude-sonnet-4".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "anthropic/claude-sonnet-4".to_string(),
        vec![Script::Json(200, ok_body("x"))],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "or/x", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "openrouter");
}

#[tokio::test]
async fn timed_out_candidate_falls_over_and_times_out_chain() {
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::Transport {
            timeout: true,
            msg: "stalled".into(),
        }],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 504);
}

/// Classifier that retries a 503 once after a long delay — longer than the
/// test's request budget — so the delay-past-deadline path is exercised.
struct SlowRetryClassifier;

impl ErrorClassifier for SlowRetryClassifier {
    fn classify(&self, status: u16, _body: &str, _prev: u32) -> Outcome {
        match status {
            400 | 404 => Outcome::ClientError { status },
            _ => Outcome::fallback(status),
        }
    }
    fn retry_for(&self, status: u16) -> Option<RetryHint> {
        if status == 503 {
            Some(RetryHint {
                attempts: 1,
                delay: Duration::from_millis(500),
            })
        } else {
            None
        }
    }
}

#[tokio::test]
async fn retry_delay_past_deadline_keeps_original_status() {
    // A 503 whose retry delay (500 ms) overruns the 50 ms budget used to be
    // misreported as a 504 Timeout; the 503 that actually happened must
    // survive.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::Json(503, err_body("overloaded"))],
    );
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(SlowRetryClassifier),
        upstream,
        Policy {
            request_budget: Duration::from_millis(50),
            ..Policy::default()
        },
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503, "got {}: {}", err.status(), err.message());
    assert!(err.message().contains("overloaded"), "{}", err.message());
}

#[tokio::test]
async fn transport_failure_detail_has_no_fabricated_upstream_status() {
    // A connect failure produces no upstream HTTP status, so the detail
    // must not invent "(upstream 502)" for a response that never existed.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::Transport {
            timeout: false,
            msg: "connection refused".into(),
        }],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503);
    assert!(
        !err.message().contains("(upstream"),
        "fabricated status in detail: {}",
        err.message()
    );
    assert!(
        err.message().contains("connection refused"),
        "{}",
        err.message()
    );
}

// -- capability filter / budget gate / latency ordering ---------------------

fn chain_router(
    members: &[&str],
    metadata: HashMap<String, StatedMetadata>,
    policy: Policy,
) -> (
    Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream>,
    Arc<ScriptedUpstream>,
) {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        members.iter().map(|m| m.to_string()).collect(),
    );
    let mut scripts = HashMap::new();
    for m in members {
        let upstream = m.split_once('/').unwrap().1;
        scripts.insert(
            upstream.to_string(),
            vec![Script::Json(200, ok_body(upstream))],
        );
    }
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let router = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        policy,
    );
    (router, upstream)
}

fn tools_body() -> serde_json::Value {
    serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    })
}

fn image_body() -> serde_json::Value {
    serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
        ]}],
    })
}

#[tokio::test]
async fn tools_request_skips_stated_tool_incapable_candidate() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let (r, upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let routed = r.route(tools_body()).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "a/x never attempted"
    );
}

#[tokio::test]
async fn tools_request_never_skips_unknown_tool_support() {
    // a/x has no stated metadata at all: unknown is not incapable.
    let mut metadata = HashMap::new();
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let routed = r.route(tools_body()).await.unwrap();
    assert_eq!(routed.provider, "a");
}

#[tokio::test]
async fn capability_filter_emptying_the_list_keeps_the_original() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let routed = r.route(tools_body()).await.unwrap();
    assert_eq!(
        routed.provider, "a",
        "all stated-incapable: original list stands, first candidate serves"
    );
}

#[tokio::test]
async fn image_request_skips_stated_vision_incapable_candidate() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, Some(false), None));
    // b/y vision unknown: never skipped.
    let (r, upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let routed = r.route(image_body()).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn image_filter_emptying_the_list_keeps_the_original() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, Some(false), None));
    metadata.insert("b/y".to_string(), (None, Some(false), None));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let routed = r.route(image_body()).await.unwrap();
    assert_eq!(routed.provider, "a");
}

#[tokio::test]
async fn plain_request_ignores_capability_metadata() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), Some(false), None));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a", "no tools, no image: no filtering");
}

struct FixedBudget(bool);

impl BudgetGate for FixedBudget {
    fn over_budget(&self) -> bool {
        self.0
    }
}

fn budget_metadata() -> HashMap<String, StatedMetadata> {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(false)));
    metadata.insert("c/z".to_string(), (None, None, None)); // unknown-free
    metadata.insert("b/y".to_string(), (None, None, Some(true)));
    metadata
}

#[tokio::test]
async fn under_budget_routes_normally() {
    let (r, _upstream) = chain_router(&["a/x", "c/z", "b/y"], budget_metadata(), quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(false)));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.provider, "a",
        "paid first candidate serves under cap"
    );
}

#[tokio::test]
async fn over_budget_attempts_only_known_free_candidates() {
    let (r, upstream) = chain_router(&["a/x", "c/z", "b/y"], budget_metadata(), quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(true)));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.provider, "b",
        "known-paid and unknown-free both skipped"
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn over_budget_with_no_known_free_candidate_is_a_budget_error() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(false)));
    metadata.insert("c/z".to_string(), (None, None, None));
    let (r, upstream) = chain_router(&["a/x", "c/z"], metadata, quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(true)));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429);
    assert_eq!(err.code(), "daily_budget_exceeded");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        0,
        "no upstream call may spend past the cap"
    );
}

fn measured(p50: u64, samples: u64) -> MeasuredStats {
    MeasuredStats {
        success_rate: 1.0,
        latency_p50_ms: Some(p50),
        samples,
        success_samples: samples,
    }
}

fn latency_router(
    members: &[&str],
    stats: HashMap<String, MeasuredStats>,
    ordering: bool,
) -> Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream> {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        members.iter().map(|m| m.to_string()).collect(),
    );
    let mut scripts = HashMap::new();
    for m in members {
        let upstream = m.split_once('/').unwrap().1;
        scripts.insert(
            upstream.to_string(),
            vec![Script::Json(200, ok_body(upstream))],
        );
    }
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        Policy {
            combo_latency_ordering: ordering,
            ..quick_policy()
        },
    )
}

#[tokio::test]
async fn latency_ordering_disabled_keeps_declared_order() {
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(100, 10));
    let r = latency_router(&["a/x", "b/y"], stats, false);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a", "opt-in off: declared order stands");
}

#[tokio::test]
async fn latency_ordering_puts_fastest_measured_first() {
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(100, 10));
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
}

#[tokio::test]
async fn latency_ordering_ignores_insufficient_samples() {
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(100, 3)); // anecdote, not evidence
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body.clone()).await.unwrap();
    assert_eq!(
        routed.provider, "a",
        "b/y is unmeasured at 3 samples and keeps its place after measured a/x"
    );
}

#[tokio::test]
async fn latency_ordering_counts_success_samples_not_total_samples() {
    // b/y: 5 samples but only 1 success (4 failures + 1 fast
    // success). Its p50 rests on that single success, so it is
    // unmeasured for ordering and must not jump ahead of a/x,
    // whose p50 rests on 5 successes — the old total-samples
    // floor ordered b/y first.
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 5));
    stats.insert(
        "b/y".to_string(),
        MeasuredStats {
            success_rate: 0.2,
            latency_p50_ms: Some(10),
            samples: 5,
            success_samples: 1,
        },
    );
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body.clone()).await.unwrap();
    assert_eq!(
        routed.provider, "a",
        "1 success sample is not latency evidence, however fast"
    );

    // At 5 success samples the same fast candidate is measured
    // and does order first.
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 5));
    stats.insert("b/y".to_string(), measured(10, 5));
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "5 success samples is evidence");
}

#[tokio::test]
async fn latency_ordering_keeps_unmeasured_relative_order_after_measured() {
    // Declared: a (unmeasured), b (p50 500), c (p50 100), d (unmeasured).
    // Ordered: c, b, a, d. c and b fail, so a must serve third.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "a/x".to_string(),
            "b/y".to_string(),
            "c/z".to_string(),
            "d/w".to_string(),
        ],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(503, err_body("overloaded"))],
    );
    scripts.insert(
        "z".to_string(),
        vec![Script::Json(503, err_body("overloaded"))],
    );
    scripts.insert("w".to_string(), vec![Script::Json(200, ok_body("w"))]);
    let mut stats = HashMap::new();
    stats.insert("b/y".to_string(), measured(500, 10));
    stats.insert("c/z".to_string(), measured(100, 10));
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        Policy {
            combo_latency_ordering: true,
            ..quick_policy()
        },
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(routed.fell_back_past, 2, "c then b attempted before a");
}

#[tokio::test]
async fn latency_ordering_never_reorders_a_direct_request() {
    let mut stats = HashMap::new();
    stats.insert("p/m".to_string(), measured(900, 10));
    let registry = Arc::new(MapRegistry::new(HashMap::new()).with_measured(stats));
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(200, ok_body("m"))]);
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        Policy {
            combo_latency_ordering: true,
            ..quick_policy()
        },
    );
    let routed = route_ok(&r).await;
    assert_eq!(routed.provider, "p");
}

/// H2 layer (b): a malformed candidate that claimed the half-open
/// canary records an outcome, so the probe is not stranded.
#[tokio::test]
async fn malformed_candidate_releases_half_open_canary() {
    use vibe_router_core::Outcome;
    use vibe_router_health::{CircuitState, HealthState};
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    // Trip the breaker for the malformed candidate's "provider"
    // (the whole string, since it has no slash).
    health.record("malformed", Outcome::fallback(500));
    health.record("malformed", Outcome::fallback(500));
    assert_eq!(health.circuit_state("malformed"), CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(health.circuit_state("malformed"), CircuitState::HalfOpen);

    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["malformed".to_string(), "p/m".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(200, ok_body("m"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream,
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.expect("failover must succeed");
    assert_eq!(routed.provider, "p");
    // The canary claim was released by the recorded outcome: a new
    // reserve for that provider is admitted as the next probe.
    assert!(
        health.reserve("malformed/x").is_ready(),
        "probe claim must not be stranded by the malformed candidate"
    );
    assert_eq!(health.circuit_state("malformed"), CircuitState::HalfOpen);
}

/// H3: same-candidate retries recompute the timeout from the
/// remaining budget instead of reusing the frozen first-attempt
/// value.
#[tokio::test]
async fn retry_recomputes_timeout_from_remaining_budget() {
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("m")),
        ],
    );
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let policy = Policy {
        request_budget: Duration::from_millis(300),
        connect_timeout: Duration::from_secs(10),
        ..Policy::default()
    };
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        policy,
    );
    let _ = route_ok(&r).await;
    let seen = upstream.seen_connect_timeouts.lock().clone();
    assert_eq!(seen.len(), 2, "one retry: {seen:?}");
    assert!(
        seen[0] <= Duration::from_millis(300),
        "first attempt capped at budget: {seen:?}"
    );
    assert!(
        seen[1] < seen[0],
        "retry timeout recomputed from remaining, not frozen: {seen:?}"
    );
}

// -- terminal-status honesty ----------------------------------------------

fn health_router(
    chains: HashMap<String, Vec<String>>,
    scripts: HashMap<String, Vec<Script>>,
    health: Arc<vibe_router_health::HealthState>,
) -> Router<MapRegistry, vibe_router_health::HealthState, TestClassifier, ScriptedUpstream> {
    Router::new(
        Arc::new(MapRegistry::new(chains)),
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    )
}

#[tokio::test]
async fn all_cooling_chain_is_503_not_429() {
    // Blocked by failure cooldown (provider down), not by a rate
    // limit: 503 with an honest Retry-After, never 429.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(503));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let r = health_router(chains, HashMap::new(), health);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503, "cooling chain: {}", err.message());
    assert_eq!(err.code(), "service_unavailable");
    let retry = err.retry_after_secs().expect("known reopen is advertised");
    assert!((1..=30).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn all_rate_limited_chain_is_429_with_retry_after() {
    let health = Arc::new(vibe_router_health::HealthState::default());
    health.set_rpm("a/x", 1, 100);
    assert!(health.reserve("a/x").is_ready(), "consume the only slot");
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let r = health_router(chains, HashMap::new(), health);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429, "rate-limited chain: {}", err.message());
    assert_eq!(err.code(), "rate_limit_exceeded");
    let retry = err.retry_after_secs().expect("window reopen advertised");
    assert!((1..=60).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn mixed_429_then_503_chain_surfaces_429() {
    // The most informative status wins, not the last: an early
    // 429 must not be masked by a later candidate's 503.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(429, err_body("slow down"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429, "got {}: {}", err.status(), err.message());
    assert!(err.message().contains("slow down"), "{}", err.message());
}

#[tokio::test]
async fn mixed_401_then_503_chain_surfaces_401() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(401, err_body("bad key"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 401, "got {}: {}", err.status(), err.message());
}

#[tokio::test]
async fn single_candidate_terminal_status_unchanged() {
    // Precedence must not change single-candidate behaviour.
    for (upstream, want) in [(429u16, 429u16), (401, 401), (503, 503)] {
        let mut chains = HashMap::new();
        chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
        let mut scripts = HashMap::new();
        scripts.insert(
            "m".to_string(),
            vec![Script::Json(upstream, err_body("nope"))],
        );
        let r = router_with(chains, scripts, quick_policy());
        let body = serde_json::json!({"model": "p/m", "messages": []});
        let err = r.route(body).await.unwrap_err();
        assert_eq!(err.status(), want, "single {upstream}");
    }
}

#[tokio::test]
async fn all_malformed_chain_is_404_not_503() {
    // Stored combo whose members are combo/alias names: honest
    // 404, and no upstream call is burned on them.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["other-combo".to_string(), "some-alias".to_string()],
    );
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 404, "got {}: {}", err.status(), err.message());
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
}

// -- legacy functions / tool_choice none -----------------------------------

#[tokio::test]
async fn legacy_functions_request_skips_tool_incapable_candidate() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let (r, upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "functions": [{"name": "f", "parameters": {"type": "object"}}],
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "legacy functions need tool support");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tool_choice_none_does_not_filter_tool_incapable_candidate() {
    for choice in [
        serde_json::json!("none"),
        serde_json::json!({"type": "none"}),
    ] {
        let mut metadata = HashMap::new();
        metadata.insert("a/x".to_string(), (Some(false), None, None));
        metadata.insert("b/y".to_string(), (Some(true), None, None));
        let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
        let mut body = tools_body();
        body["tool_choice"] = choice;
        let routed = r.route(body).await.unwrap();
        assert_eq!(
            routed.provider, "a",
            "tool_choice none forbids calling: no filtering"
        );
    }
    // Legacy function_call none likewise.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "functions": [{"name": "f"}],
        "function_call": "none",
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a");
}

#[test]
fn html_error_body_is_sanitized() {
    // Kilo-style HTML auth wall must not leak raw markup to clients.
    let body = serde_json::Value::String(
        "<!DOCTYPE html><html><head><title>Sign in</title></head></html>".to_string(),
    );
    let msg = super::extract_error_message(&body, 404);
    assert_eq!(
        msg,
        "upstream returned a non-JSON error response (HTTP 404)"
    );
    assert!(!msg.contains('<'));
}

#[test]
fn plain_text_and_json_error_messages_pass_through() {
    let body = serde_json::Value::String("Service Unavailable: overloaded".to_string());
    assert_eq!(
        super::extract_error_message(&body, 503),
        "Service Unavailable: overloaded"
    );
    let body = serde_json::json!({"error": {"message": "quota exceeded"}});
    assert_eq!(super::extract_error_message(&body, 429), "quota exceeded");
    // HTML smuggled inside error.message is sanitized too.
    let body = serde_json::json!({"error": {"message": "<html>blocked</html>"}});
    assert_eq!(
        super::extract_error_message(&body, 403),
        "upstream returned a non-JSON error response (HTTP 403)"
    );
}

#[tokio::test]
async fn local_no_contact_failure_books_no_health_verdict() {
    // All keys cooling / missing secret / SSRF-blocked / vanished
    // provider: the driver fails over, but the candidate is not
    // cooled and its breaker does not count the failure — no
    // upstream was contacted, so there is no 5xx evidence.
    use vibe_router_health::{CircuitState, HealthState, Usability};
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Local("all API keys are cooling down".into())],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_secs(30),
        Duration::from_secs(60),
        2,
        Duration::from_secs(30),
    ));
    let router = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    for _ in 0..3 {
        let body = serde_json::json!({"model": "chain", "messages": []});
        let routed = router.route(body).await.unwrap();
        assert_eq!(routed.provider, "b", "local failure fails over");
    }
    assert!(
        matches!(health.peek("a/x"), Usability::Ready),
        "no cooldown may be booked for a no-contact failure"
    );
    assert_eq!(
        health.circuit_state("a"),
        CircuitState::Closed,
        "no-contact failures must not trip the breaker"
    );
}

#[tokio::test]
async fn budget_tripping_mid_chain_blocks_later_paid_candidate() {
    // Under cap at route start; the first candidate's failure
    // crosses the cap (spend recorded elsewhere). The next paid
    // candidate must not execute.
    use std::sync::atomic::AtomicBool;
    struct FlipBudget(Arc<AtomicBool>);
    impl BudgetGate for FlipBudget {
        fn over_budget(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    struct FlipUpstream {
        over: Arc<AtomicBool>,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl UpstreamClient for FlipUpstream {
        async fn execute(&self, _req: UpstreamRequest) -> UpstreamResponse {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.over.store(true, Ordering::SeqCst);
            UpstreamResponse::Json {
                status: 503,
                body: err_body("down"),
                usage: None,
            }
        }
    }
    let over = Arc::new(AtomicBool::new(false));
    let upstream = Arc::new(FlipUpstream {
        over: over.clone(),
        calls: AtomicUsize::new(0),
    });
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(false)));
    metadata.insert("b/y".to_string(), (None, None, Some(false)));
    let router = Router::new(
        Arc::new(MapRegistry::new(chains).with_metadata(metadata)),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FlipBudget(over)));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = router.route(body).await.unwrap_err();
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "second paid candidate must not execute after the cap trips"
    );
    // The contacted 503 is the terminal verdict; the budget
    // block only stops further paid execution.
    assert_eq!(err.code(), "service_unavailable");
}

#[tokio::test]
async fn over_budget_free_candidate_carries_require_free_to_execute() {
    // Execution-time re-validation input: a known-free candidate
    // serving an over-budget request must tell the transport to
    // re-check the current generation's free statement.
    let (r, upstream) = chain_router(&["a/x", "b/y"], budget_metadata(), quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(true)));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        upstream.seen_require_free.lock().as_slice(),
        [true],
        "execute must re-validate free state for over-budget requests"
    );
}
