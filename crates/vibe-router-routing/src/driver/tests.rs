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
    /// Selection strategy per combo name (absent = fallback).
    strategies: HashMap<String, vibe_router_core::ComboStrategy>,
    /// Stated (supports_tools, supports_vision, free) per `provider/model`.
    metadata: HashMap<String, StatedMetadata>,
    measured: HashMap<String, MeasuredStats>,
    /// Declared data policy per `provider/model` (absent =
    /// unknown, like an undeclared provider).
    policies: HashMap<String, vibe_router_core::DataPolicy>,
    /// Stated capabilities per `provider/model`.
    capabilities: HashMap<String, Vec<vibe_router_core::Capability>>,
    /// Stated (price, subscription) per `provider/model`
    /// (absent = unknown price, not subscription).
    prices: HashMap<String, (Option<vibe_router_core::PriceMicros>, bool)>,
    /// Persisted operator rate per `provider/model`.
    persisted: HashMap<String, vibe_router_core::PersistedRate>,
    /// Stated context window per `provider/model`.
    contexts: HashMap<String, u32>,
    /// Catalog-stated latency p50 per `provider/model`.
    latencies: HashMap<String, u64>,
    /// Stated effort levels per `provider/model`.
    efforts: HashMap<String, Option<Vec<String>>>,
    /// Wire format per `provider/model` (absent = the
    /// default OpenAI-format provider every scripted
    /// candidate implicitly is).
    formats: HashMap<String, vibe_router_core::WireFormat>,
    /// Models whose provider is absent: no wire format.
    absent_formats: Vec<String>,
    /// Providers with no key pool (wave 89 batch B).
    pool_less_providers: Vec<String>,
    /// Providers with an empty key pool (wave 92 batch A).
    pool_empty_providers: Vec<String>,
    /// Models carrying require_unmetered (wave 92 batch A).
    require_unmetered_models: Vec<String>,
    /// Providers whose credential cannot serve (wave 90
    /// batch B: whole pool cooling / unresolvable).
    credential_blocked_providers: Vec<String>,
    /// Providers whose bounded credential verdict parks
    /// (wave 101 batch B: cold file-secret verdict);
    /// the non-parking verdict answers false at once.
    credential_parking_providers: Vec<String>,
    /// Catalog snapshot replay still pending (wave 119
    /// batch B): capability metadata may land momentarily.
    catalog_replay_pending: bool,
}

impl MapRegistry {
    pub fn new(chains: HashMap<String, Vec<String>>) -> Self {
        Self {
            chains,
            strategies: HashMap::new(),
            metadata: HashMap::new(),
            measured: HashMap::new(),
            policies: HashMap::new(),
            capabilities: HashMap::new(),
            prices: HashMap::new(),
            persisted: HashMap::new(),
            contexts: HashMap::new(),
            latencies: HashMap::new(),
            efforts: HashMap::new(),
            formats: HashMap::new(),
            absent_formats: Vec::new(),
            pool_less_providers: Vec::new(),
            pool_empty_providers: Vec::new(),
            require_unmetered_models: Vec::new(),
            credential_blocked_providers: Vec::new(),
            credential_parking_providers: Vec::new(),
            catalog_replay_pending: false,
        }
    }

    pub fn with_catalog_replay_pending(mut self, pending: bool) -> Self {
        self.catalog_replay_pending = pending;
        self
    }

    pub fn with_pool_less_providers(mut self, providers: Vec<String>) -> Self {
        self.pool_less_providers = providers;
        self
    }

    pub fn with_pool_empty_providers(mut self, providers: Vec<String>) -> Self {
        self.pool_empty_providers = providers;
        self
    }

    pub fn with_require_unmetered_models(mut self, models: Vec<String>) -> Self {
        self.require_unmetered_models = models;
        self
    }

    pub fn with_credential_blocked_providers(mut self, providers: Vec<String>) -> Self {
        self.credential_blocked_providers = providers;
        self
    }

    pub fn with_credential_parking_providers(mut self, providers: Vec<String>) -> Self {
        self.credential_parking_providers = providers;
        self
    }

    pub fn with_strategies(
        mut self,
        strategies: HashMap<String, vibe_router_core::ComboStrategy>,
    ) -> Self {
        self.strategies = strategies;
        self
    }

    pub fn with_metadata(mut self, metadata: HashMap<String, StatedMetadata>) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_measured(mut self, measured: HashMap<String, MeasuredStats>) -> Self {
        self.measured = measured;
        self
    }

    pub fn with_policies(
        mut self,
        policies: HashMap<String, vibe_router_core::DataPolicy>,
    ) -> Self {
        self.policies = policies;
        self
    }

    pub fn with_capabilities(
        mut self,
        capabilities: HashMap<String, Vec<vibe_router_core::Capability>>,
    ) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_persisted(
        mut self,
        persisted: HashMap<String, vibe_router_core::PersistedRate>,
    ) -> Self {
        self.persisted = persisted;
        self
    }

    pub fn with_prices(
        mut self,
        prices: HashMap<String, (Option<vibe_router_core::PriceMicros>, bool)>,
    ) -> Self {
        self.prices = prices;
        self
    }

    pub fn with_contexts(mut self, contexts: HashMap<String, u32>) -> Self {
        self.contexts = contexts;
        self
    }

    pub fn with_latencies(mut self, latencies: HashMap<String, u64>) -> Self {
        self.latencies = latencies;
        self
    }

    pub fn with_efforts(mut self, efforts: HashMap<String, Option<Vec<String>>>) -> Self {
        self.efforts = efforts;
        self
    }

    pub fn with_formats(mut self, formats: HashMap<String, vibe_router_core::WireFormat>) -> Self {
        self.formats = formats;
        self
    }

    pub fn without_format(mut self, model: &str) -> Self {
        self.absent_formats.push(model.to_string());
        self
    }

    fn annotate(&self, cand: Candidate) -> Candidate {
        let cand = match self.metadata.get(&cand.model) {
            Some(&(tools, vision, free)) => cand.with_stated_metadata(tools, vision, free),
            None => cand,
        };
        let policy = self.policies.get(&cand.model).cloned().map(Arc::new);
        let cand = cand.with_data_policy(policy);
        let cand = match self.prices.get(&cand.model) {
            Some(&(price, subscription)) => cand.with_price(price, subscription),
            None => cand,
        };
        let persisted = self.persisted.get(&cand.model).copied();
        let cand = cand.with_persisted_rate(persisted);
        let cand = match self.capabilities.get(&cand.model) {
            Some(capabilities) => cand.with_capabilities(capabilities.clone()),
            None => cand,
        };
        let context = self.contexts.get(&cand.model).copied();
        let cand = cand.with_context_length(context);
        let latency = self.latencies.get(&cand.model).copied();
        let cand = cand.with_stated_latency_p50_ms(latency);
        let efforts = self.efforts.get(&cand.model).cloned().unwrap_or_default();
        let cand = cand.with_effort_levels(efforts);
        let pool_less = cand
            .model
            .split_once('/')
            .is_some_and(|(provider, _)| self.pool_less_providers.iter().any(|p| p == provider));
        let pool_empty = cand
            .model
            .split_once('/')
            .is_some_and(|(provider, _)| self.pool_empty_providers.iter().any(|p| p == provider));
        let require_unmetered = self.require_unmetered_models.contains(&cand.model);
        cand.with_provider_pool_less(pool_less)
            .with_provider_pool_empty(pool_empty)
            .with_require_unmetered(require_unmetered)
    }
}

impl ModelRegistry for MapRegistry {
    fn resolve(&self, model: &str) -> Result<Resolution, RouterError> {
        if let Some(chain) = self.chains.get(model) {
            let strategy = self.strategies.get(model).copied().unwrap_or_default();
            let cands: Vec<Candidate> = chain
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    self.annotate(
                        Candidate::combo(model, m)
                            .with_index(i)
                            .with_strategy(strategy),
                    )
                })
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

    fn catalog_replay_pending(&self) -> bool {
        self.catalog_replay_pending
    }

    fn measured_stats(&self, model: &str) -> Option<MeasuredStats> {
        self.measured.get(model).copied()
    }

    fn credential_servable(&self, candidate: &Candidate) -> bool {
        let provider = candidate
            .model
            .split('/')
            .next()
            .unwrap_or(&candidate.model);
        if self
            .credential_parking_providers
            .iter()
            .any(|p| p == provider)
        {
            // The bounded cold wait, compressed: a caller
            // that still uses this form on the request
            // path parks measurably.
            std::thread::sleep(Duration::from_secs(2));
            return true;
        }
        !self
            .credential_blocked_providers
            .iter()
            .any(|p| p == provider)
    }

    fn credential_servable_nonblocking(&self, candidate: &Candidate) -> bool {
        let provider = candidate
            .model
            .split('/')
            .next()
            .unwrap_or(&candidate.model);
        !self
            .credential_parking_providers
            .iter()
            .any(|p| p == provider)
            && !self
                .credential_blocked_providers
                .iter()
                .any(|p| p == provider)
    }

    fn candidate_format(&self, candidate: &Candidate) -> Option<vibe_router_core::WireFormat> {
        if self.absent_formats.contains(&candidate.model) {
            return None;
        }
        Some(
            self.formats
                .get(&candidate.model)
                .copied()
                .unwrap_or(vibe_router_core::WireFormat::OpenAi),
        )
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
    /// The require_unmetered flag each execute() was handed.
    pub seen_require_unmetered: Mutex<Vec<bool>>,
    /// The upstream body each execute() was handed, in order.
    pub seen_bodies: Mutex<Vec<serde_json::Value>>,
    /// The send_budget each execute() was handed, in order.
    pub seen_send_budgets: Mutex<Vec<Option<u32>>>,
}

#[derive(Clone, Debug)]
pub enum Script {
    Json(u16, serde_json::Value),
    /// A JSON answer after key rotation inside one
    /// execute: the transport dispatched `sends`
    /// contacted sends (one per rotated key) before this
    /// final answer, marking a dispatch child per send
    /// like the real transport.
    RotatedJson(u16, serde_json::Value, u32),
    /// A JSON error after key rotation exhausted every
    /// healthy key (wave 91 batch A, M1 evidence).
    ExhaustedJson(u16, serde_json::Value),
    /// A JSON error carrying an upstream-stated `Retry-After`.
    JsonRetryAfter(u16, serde_json::Value, Duration),
    /// A slow JSON answer: sleeps the delay, but is cut at
    /// the request's deadline like the real transport
    /// (a transport timeout), so per-member/global deadline
    /// behaviour is observable.
    DelayedJson(Duration, u16, serde_json::Value),
    /// An opened stream (no events scripted; the receiver
    /// just closes).
    Stream,
    Transport {
        timeout: bool,
        msg: String,
    },
    /// Local/no-contact failure (vanished provider, SSRF block,
    /// all keys cooling, missing secret).
    Local(String),
    /// Local no-contact block with a known reopen (all keys
    /// cooling until the earliest key cooldown expires).
    LocalCooling(Duration),
    /// Anthropic-format refusal (no contact, 400-class).
    FormatMismatch,
}

impl ScriptedUpstream {
    pub fn new(scripts: HashMap<String, Vec<Script>>) -> Self {
        Self {
            scripts: Mutex::new(scripts),
            calls: AtomicUsize::new(0),
            seen_connect_timeouts: Mutex::new(Vec::new()),
            seen_require_free: Mutex::new(Vec::new()),
            seen_require_unmetered: Mutex::new(Vec::new()),
            seen_bodies: Mutex::new(Vec::new()),
            seen_send_budgets: Mutex::new(Vec::new()),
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
        self.seen_require_unmetered
            .lock()
            .push(req.require_unmetered);
        self.seen_bodies.lock().push(req.body.clone());
        self.seen_send_budgets.lock().push(req.send_budget);
        let script = self.next(&req.model);
        // Mirror the real transport: a send that reaches the
        // upstream (JSON answer or transport failure) marks the
        // dispatch signal; a local no-contact refusal does not.
        if !matches!(
            script,
            Script::Local(_) | Script::LocalCooling(_) | Script::FormatMismatch
        ) {
            req.contact.mark_contacted();
        }
        match script {
            Script::RotatedJson(status, body, sends) => {
                for _ in 1..sends {
                    req.contact.child().mark_contacted();
                }
                UpstreamResponse::Json {
                    status,
                    body,
                    usage: Some(Usage::reported(1, 2)),
                    retry_after: None,
                    dropped_fields: Vec::new(),
                    served_format: None,
                    served_allow_ollama_client_options: false,
                    rotation_exhausted: false,
                }
            }
            Script::ExhaustedJson(status, body) => UpstreamResponse::Json {
                status,
                body,
                usage: Some(Usage::reported(1, 2)),
                retry_after: None,
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
                rotation_exhausted: true,
            },
            Script::Json(status, body) => UpstreamResponse::Json {
                status,
                body,
                usage: Some(Usage::reported(1, 2)),
                retry_after: None,
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
                rotation_exhausted: false,
            },
            Script::JsonRetryAfter(status, body, retry_after) => UpstreamResponse::Json {
                status,
                body,
                usage: None,
                retry_after: Some(retry_after),
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
                rotation_exhausted: false,
            },
            Script::DelayedJson(delay, status, body) => {
                let remaining = req
                    .deadline
                    .map(|d| d.saturating_duration_since(std::time::Instant::now()));
                match remaining {
                    Some(remaining) if delay > remaining => {
                        tokio::time::sleep(remaining).await;
                        UpstreamResponse::Transport(TransportError {
                            kind: TransportErrorKind::Timeout,
                            message: "deadline exceeded".into(),
                            retry_after: None,
                        })
                    }
                    _ => {
                        tokio::time::sleep(delay).await;
                        UpstreamResponse::Json {
                            status,
                            body,
                            usage: Some(Usage::reported(1, 2)),
                            retry_after: None,
                            dropped_fields: Vec::new(),
                            served_format: None,
                            served_allow_ollama_client_options: false,
                            rotation_exhausted: false,
                        }
                    }
                }
            }
            Script::Stream => {
                // Mirror the real transport's TTFT stamp at
                // the first content-bearing chunk (wave 63
                // batch B): a fixed 10ms first-token time.
                req.ttft.stamp(Duration::from_millis(10));
                let (_tx, events) = tokio::sync::mpsc::channel(1);
                UpstreamResponse::Stream {
                    status: 200,
                    events,
                    dropped_fields: Vec::new(),
                    served_format: None,
                    served_allow_ollama_client_options: false,
                }
            }
            Script::Transport { timeout, msg } => UpstreamResponse::Transport(TransportError {
                kind: if timeout {
                    TransportErrorKind::Timeout
                } else {
                    TransportErrorKind::Connect
                },
                message: msg,
                retry_after: None,
            }),
            Script::Local(msg) => UpstreamResponse::Transport(TransportError {
                kind: TransportErrorKind::NotContacted,
                message: msg,
                retry_after: None,
            }),
            Script::FormatMismatch => UpstreamResponse::Transport(TransportError {
                kind: TransportErrorKind::FormatMismatch,
                message: "candidate is not Anthropic-format".into(),
                retry_after: None,
            }),
            Script::LocalCooling(d) => UpstreamResponse::Transport(TransportError {
                kind: TransportErrorKind::NoCredential,
                message: "all API keys in the pool are cooling down or exhausted".into(),
                retry_after: Some(d),
            }),
        }
    }
}

// -- mock classifier -------------------------------------------------------

/// Default table: a generic 400 is a client error; 404 and a
/// 400 naming an unknown/gone model are candidate faults that
/// fall back (mirroring the config classifier's builtin); 429
/// and 5xx fall back; 502 also retries once at 1ms.
/// Context-overflow wording on 400 mirrors the builtin too
/// (wave 43 batch A).
pub struct TestClassifier;

impl ErrorClassifier for TestClassifier {
    fn classify(&self, status: u16, body: &str, _prev: u32) -> Outcome {
        if status == 400
            && (body.contains("context_length_exceeded") || body.contains("prompt is too long"))
        {
            return Outcome::ContextOverflow { status };
        }
        let lower = body.to_ascii_lowercase();
        // Wave 90/91 mirror: content-filter and clear
        // quota/billing wording on 400/409/422 is a
        // candidate fault, not a terminal client error.
        if matches!(status, 400 | 409 | 422) && vibe_router_core::is_content_filter_wording(&lower)
        {
            return Outcome::FailoverNoCooldown { status };
        }
        match status {
            400 | 409 | 422
                if !(lower.contains("model_not_found")
                    || lower.contains("unknown model")
                    || lower.contains("invalid model")
                    || lower.contains("insufficient_quota")
                    || lower.contains("resource_exhausted")
                    || lower.contains("free allowance")
                    || lower.contains("billing_error")
                    || lower.contains("payment required")) =>
            {
                Outcome::ClientError { status }
            }
            _ => {
                // Provider scope only on clear account quota
                // wording (wave 89 batch B), mirroring the
                // config classifier: bare quota_exceeded and
                // per-model limits stay model scope. Batch B2
                // mirrors the llm7 token/reached allowance
                // variants and the non-JSON 404/410 dead
                // gateway (the router-generated detail).
                let model_scoped = lower.contains("per-model")
                    || lower.contains("allowance for this model")
                    || lower.contains("token allowance for this model")
                    || lower.contains("allowance reached for this model")
                    || lower.contains("allowance exhausted for this model");
                let provider = !model_scoped
                    && (lower.contains("free allowance")
                        || lower.contains("free token allowance")
                        || lower.contains("allowance exhausted")
                        || lower.contains("allowance has been reached")
                        || lower.contains("allowance reached")
                        || lower.contains("account blocked")
                        || lower.contains("inference is blocked")
                        || lower.contains("insufficient credits")
                        || lower.contains("insufficient_quota")
                        || lower.contains("resource_exhausted")
                        || lower.contains("billing_error")
                        || lower.contains("payment required")
                        || lower.contains("billing disabled")
                        // Wave 151 batch A: clear-account
                        // wording (the copula/status
                        // account states, allowance
                        // ran-out) scopes to the provider
                        // as the config classifier books
                        // it; the mirror judged only the
                        // enumerated needles above, so the
                        // sibling skip never engaged here.
                        || vibe_router_core::is_clear_account_wording(&lower)
                        || (matches!(status, 404 | 410)
                            && lower.contains(&format!(
                                "upstream returned a non-json error response (http {status})"
                            ))));
                if provider {
                    Outcome::Fallback(
                        vibe_router_core::Fallback::new(status)
                            .with_scope(vibe_router_core::CooldownScope::Provider)
                            .with_cooldown(Duration::from_secs(600)),
                    )
                } else {
                    Outcome::fallback(status)
                }
            }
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
async fn stated_retry_after_floors_health_cooldown_pre_stream() {
    // Wave 77 batch C: a 503 naming Retry-After: 120 used to
    // cool only the rule/transient window unless a 429 key
    // pool applied the wait; the candidate reopened and was
    // hammered inside the stated wait.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::JsonRetryAfter(
            503,
            err_body("upstream went away"),
            Duration::from_secs(120),
        )],
    );
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    assert!(r.route(body).await.is_err());
    let entry = health
        .snapshot()
        .into_iter()
        .find(|m| m.model == "p/m")
        .expect("health entry");
    let remaining = entry
        .cooling_until
        .map(|until| until.saturating_duration_since(std::time::Instant::now()))
        .unwrap_or_default();
    assert!(
        remaining > Duration::from_secs(100),
        "stated wait must floor the cooldown, got {remaining:?}"
    );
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
async fn attempt_cap_bounds_combo_walk() {
    // Wave 31 bounded failover: a long dead chain stops at
    // max_attempts contacted sends, not at chain end / budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        (0..10).map(|i| format!("p{i}/m{i}")).collect(),
    );
    let mut scripts = HashMap::new();
    for i in 0..10 {
        scripts.insert(format!("m{i}"), vec![Script::Json(503, err_body("down"))]);
    }
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 3,
            ..quick_policy()
        },
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 3, "cap is exact");
    assert!(
        err.message().contains("attempt cap 3 reached"),
        "{}",
        err.message()
    );
}

#[tokio::test]
async fn attempt_cap_spent_on_distinct_candidates() {
    // Wave 88 quota-failover verification: duplicate chain
    // members dedupe before the walk, so a capped walk
    // spends its sends on distinct candidates — the cap is
    // never burned re-trying a member already tried in
    // this request (same-candidate retries and key
    // rotation are the counted exceptions, tested above).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "a/x".to_string(),
            "a/x".to_string(),
            "b/y".to_string(),
            "b/y".to_string(),
            "c/z".to_string(),
            "d/w".to_string(),
        ],
    );
    let mut scripts = HashMap::new();
    for m in ["x", "y", "z", "w"] {
        scripts.insert(m.to_string(), vec![Script::Json(503, err_body("down"))]);
    }
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 3,
            ..quick_policy()
        },
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    assert!(r.route(body).await.is_err());
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 3, "cap is exact");
    let models: Vec<String> = upstream
        .seen_bodies
        .lock()
        .iter()
        .map(|b| b["model"].as_str().unwrap_or_default().to_string())
        .collect();
    let mut distinct = models.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(
        models.len(),
        distinct.len(),
        "distinct candidates: {models:?}"
    );
}

#[tokio::test]
async fn quota_dead_provider_sibling_skipped_without_cap_charge() {
    // Wave 89 batch B: pool-less provider `a` states its
    // daily free allowance is exhausted; sibling a/y must
    // not be contacted (or charged the cap), and distinct
    // provider b/z serves within cap 2.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            err_body("daily free allowance exhausted"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) =
        explained(&r, serde_json::json!({"model": "chain", "messages": []})).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn llm7_free_token_allowance_sibling_skipped() {
    // Wave 89 batch B2 live follow-up: llm7's exact wording
    // ("Your free token allowance has been reached. Please
    // retry in 32768 seconds.") matched no provider-scope
    // needle, so radar-llm7/llm7 siblings each burned an
    // attempt in the live daily-free walk. It is account
    // allowance evidence: sibling a/y is skipped without a
    // send or cap charge and distinct provider b/z serves
    // within cap 2.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            err_body("Your free token allowance has been reached. Please retry in 32768 seconds."),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) =
        explained(&r, serde_json::json!({"model": "chain", "messages": []})).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "llm7 sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn non_json_404_410_gateway_sibling_skipped() {
    // Wave 89 batch B2 live follow-up: kilo/radar-kilo
    // answered an HTML auth-wall 404 (detail: the
    // router-generated "upstream returned a non-JSON error
    // response (HTTP 404)") and ten siblings each burned an
    // attempt. The gateway itself is dead, not one model:
    // provider scope skips sibling a/y without a send or
    // cap charge and b/z serves within cap 2. 410 is the
    // same fault stated permanently.
    for status in [404, 410] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(
                status,
                serde_json::Value::String(
                    "<!DOCTYPE html><html><head><title>Sign in</title></head></html>".to_string(),
                ),
            )],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let registry =
            Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                max_attempts: 2,
                ..quick_policy()
            },
        );
        let (routed, explain) =
            explained(&r, serde_json::json!({"model": "chain", "messages": []})).await;
        let routed = routed.expect("distinct provider serves");
        assert_eq!(routed.candidate.model, "b/z", "status {status}");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "status {status}: dead-gateway sibling not contacted"
        );
        assert!(
            outcomes(&explain).contains(&"blocked_cooldown"),
            "status {status}: sibling explained blocked_cooldown: {:?}",
            outcomes(&explain)
        );
    }
}

#[tokio::test]
async fn pooled_non_json_gateway_sibling_skipped_wave148() {
    // Wave 148 batch A (upstream instability): the kilo
    // HTML auth-wall 404/410 on a POOLED provider. The
    // transport never rotates keys on a 404 (not a key
    // fault), so no rotation-exhaustion evidence ever
    // arrives, and the non-JSON detail is not clear-account
    // wording: every pooled sibling burned an attempt on
    // the same dead gateway. The gateway fact is
    // key-independent (same endpoint, every key), so the
    // sibling skips in-walk exactly as pool-less, and the
    // distinct provider serves within cap 2. A pooled JSON
    // model-not-found keeps sibling contact (guard below).
    for status in [404, 410] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(
                status,
                serde_json::Value::String(
                    "<!DOCTYPE html><html><head><title>Sign in</title></head></html>".to_string(),
                ),
            )],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let registry = Arc::new(MapRegistry::new(chains));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            registry,
            health.clone(),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                max_attempts: 2,
                ..quick_policy()
            },
        );
        let (routed, explain) = explained(&r, chain_body()).await;
        let routed = routed.expect("distinct provider serves");
        assert_eq!(routed.candidate.model, "b/z", "status {status}");
        assert!(
            !health.peek("a/y").is_ready(),
            "status {status}: dead gateway cools the provider, \
             so assignment cannot recommend the sibling next request"
        );
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "status {status}: pooled dead-gateway sibling not contacted"
        );
        assert!(
            outcomes(&explain).contains(&"blocked_cooldown"),
            "status {status}: sibling explained blocked_cooldown: {:?}",
            outcomes(&explain)
        );
    }
    // Guard: pooled JSON model-not-found is one model gone;
    // the sibling still gets its attempt and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(404, err_body("model_not_found: gone"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let routed = r.route(chain_body()).await.expect("sibling serves");
    assert_eq!(routed.candidate.model, "a/y");
}

#[tokio::test]
async fn bom_html_404_gateway_sibling_skipped_wave148() {
    // Wave 148 batch A: an HTML auth page prefixed with a
    // UTF-8 BOM (some gateways/CDNs emit one) did not read
    // as markup, so the raw page became the classifier
    // detail, the 404 booked model scope, and every
    // sibling burned an attempt on the dead gateway (and
    // raw markup reached the client-facing detail). It is
    // the same non-JSON gateway verdict as the bare page.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            404,
            serde_json::Value::String(
                "\u{feff}<!DOCTYPE html><html><head><title>Sign in</title></head></html>"
                    .to_string(),
            ),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "BOM HTML sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn quota_dead_chain_terminal_no_paid_leak_wave148() {
    // Wave 148 batch A pin: daily-free head states its
    // allowance reached with an hours-long wait, its
    // sibling shares the dead allowance, and the only
    // other member is paid while the budget gate is over
    // cap. The walk must end in a fast bounded terminal
    // error: one contacted send total, the cooling
    // sibling and the paid candidate never contacted, and
    // a sane bounded Retry-After (never the raw stated
    // wait past the clamp, never zero).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            err_body("quota_exceeded: your free allowance has been reached, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_copula_sibling_skipped_wave151() {
    // Wave 151 batch A: a clear-account verdict stated
    // in copula form (`account is currently
    // suspended` on a 400 envelope, `subscription
    // status: cancelled` on a 403) stated no verdict,
    // so the chain stopped terminal or the sibling
    // re-burned the stated-dead account. It engages
    // the sibling skip as its bare twin does: the
    // sibling is never contacted and the distinct
    // provider serves within cap 2.
    for (status, message) in [
        (400, "account is currently suspended"),
        (403, "subscription status: cancelled"),
        (400, "request failed (code: account_suspended)"),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(status, err_body(message))],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let registry =
            Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                max_attempts: 2,
                ..quick_policy()
            },
        );
        let (routed, explain) = explained(&r, chain_body()).await;
        let routed = routed.expect("distinct provider serves");
        assert_eq!(routed.candidate.model, "b/z", "{status} {message}");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "{status} {message}: sibling not contacted"
        );
        assert!(
            outcomes(&explain).contains(&"blocked_cooldown"),
            "{status} {message}: sibling explained blocked_cooldown: {:?}",
            outcomes(&explain)
        );
    }
}

#[tokio::test]
async fn clear_account_adverb_sibling_skipped_wave152() {
    // Wave 152 batch A: a clear-account verdict stated
    // with an adverb bridge (`account is presently
    // suspended` on a 400 envelope, `credits are gone`
    // on a 403) stated no verdict, so the chain stopped
    // terminal or the sibling re-burned the stated-dead
    // account. It engages the sibling skip as its bare
    // twin does: the sibling is never contacted and the
    // distinct provider serves within cap 2. A dead key
    // in the same bridge (`api key is currently
    // disabled`) is not the account: the sibling still
    // gets its attempt and serves.
    for (status, message) in [
        (400, "account is presently suspended"),
        (403, "credits are gone"),
        (400, "request failed (code: account_lapsed)"),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(status, err_body(message))],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let registry =
            Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                max_attempts: 2,
                ..quick_policy()
            },
        );
        let (routed, explain) = explained(&r, chain_body()).await;
        let routed = routed.expect("distinct provider serves");
        assert_eq!(routed.candidate.model, "b/z", "{status} {message}");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "{status} {message}: sibling not contacted"
        );
        assert!(
            outcomes(&explain).contains(&"blocked_cooldown"),
            "{status} {message}: sibling explained blocked_cooldown: {:?}",
            outcomes(&explain)
        );
    }
    // Dead-key control: sibling contacted and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(401, err_body("api key is currently disabled"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn clear_account_colon_currently_sibling_skipped_wave153() {
    // Wave 153 batch A: a clear-account verdict stated
    // with a punctuation-plus-adverb or verb-first bridge
    // (`account: currently suspended` on a 400 envelope,
    // `we suspended your account` on a 403) stated no
    // verdict, so the chain stopped terminal or the
    // sibling re-burned the stated-dead account. It
    // engages the sibling skip as its bare twin does: the
    // sibling is never contacted and the distinct
    // provider serves within cap 2. A dead key in the
    // same bridge (`api key: currently disabled`) is not
    // the account: the sibling still gets its attempt
    // and serves.
    for (status, message) in [
        (400, "account: currently suspended"),
        (403, "we suspended your account"),
        (400, "allocation exhausted"),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(status, err_body(message))],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let registry =
            Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                max_attempts: 2,
                ..quick_policy()
            },
        );
        let (routed, explain) = explained(&r, chain_body()).await;
        let routed = routed.expect("distinct provider serves");
        assert_eq!(routed.candidate.model, "b/z", "{status} {message}");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "{status} {message}: sibling not contacted"
        );
        assert!(
            outcomes(&explain).contains(&"blocked_cooldown"),
            "{status} {message}: sibling explained blocked_cooldown: {:?}",
            outcomes(&explain)
        );
    }
    // Dead-key control: sibling contacted and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(401, err_body("api key: currently disabled"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_no_allowance_left_chain_wave153() {
    // Wave 153 batch A: the daily-free head states no
    // allowance left with an hours-long wait on a 400
    // envelope; the form booked the quota verdict
    // without the clear-account skip, so the sibling
    // sharing the dead allowance re-burned it instead of
    // the chain ending fast with a bounded Retry-After
    // while the paid member stays uncontacted over
    // budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("no allowance left, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_pipe_sibling_skipped_governed_key_serves_wave154() {
    // Wave 154 batch A: a clear-account verdict stated
    // with a pipe bridge (`account | suspended` on a
    // 400 envelope) stated no verdict, so the chain
    // stopped terminal; it engages the sibling skip
    // as its bare twin does. A dead key governed by
    // an account phrase (`key for your account is
    // disabled`) booked the clear-account verdict, so
    // the sibling on another key was skipped instead
    // of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("account | suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Governed dead-key control: sibling contacted
    // and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("key for your account is disabled"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the governed dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_allowance_remaining_none_chain_wave154() {
    // Wave 154 batch A: the daily-free head states
    // allowance remaining: none with an hours-long
    // wait on a 400 envelope; the form stated no
    // verdict, so the chain stopped terminal on the
    // head instead of booking the quota-dead verdict,
    // skipping the sibling sharing the dead allowance,
    // and ending fast with a bounded Retry-After while
    // the paid member stays uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("allowance remaining: none, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_reverse_governed_sibling_skipped_associated_key_serves_wave155() {
    // Wave 155 batch A: the reverse governed
    // statement (`account for this key is suspended`
    // on a 400 envelope) booked the auth verdict, so
    // the sibling re-burned the stated-dead account;
    // it engages the sibling skip as its bare twin
    // does. A dead key governed by an extended
    // account phrase (`api key associated with your
    // account is disabled`) booked the clear-account
    // verdict, so the sibling on another key was
    // skipped instead of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account for this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Governed dead-key control: sibling contacted
    // and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("api key associated with your account is disabled"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the governed dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_nothing_left_allowance_chain_wave155() {
    // Wave 155 batch A: the daily-free head states it
    // has nothing left in its allowance with an
    // hours-long wait on
    // a 400 envelope; the form stated no verdict, so
    // the chain stopped terminal on the head instead
    // of booking the quota-dead verdict, skipping the
    // sibling sharing the dead allowance, and ending
    // fast with a bounded Retry-After while the paid
    // member stays uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("nothing left in your allowance, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_owns_key_sibling_skipped_owned_by_serves_wave157() {
    // Wave 157 batch A: the account-that-owns
    // statement (`account that owns this key is
    // suspended` on a 400 envelope) booked the auth
    // verdict, so the sibling re-burned the
    // stated-dead account; it engages the sibling
    // skip as its bare twin does. A dead key owned by
    // its account (`key owned by your account is
    // revoked`) booked the clear-account verdict, so
    // the sibling on another key was skipped instead
    // of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account that owns this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Owned-by dead-key control: sibling contacted
    // and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("key owned by your account is revoked"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the owned-by dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_hit_allowance_chain_wave157() {
    // Wave 157 batch A: the daily-free head states it
    // hit its allowance with an hours-long wait on a
    // 400 envelope; the verb-first form stated no
    // verdict, so the chain stopped terminal on the
    // head instead of booking the quota-dead verdict,
    // skipping the sibling sharing the dead
    // allowance, and ending fast with a bounded
    // Retry-After while the paid member stays
    // uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("you hit your allowance, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_bound_key_sibling_skipped_bound_by_serves_wave158() {
    // Wave 158 batch A: the account-bound statement
    // (`account bound to this key is suspended` on a
    // 400 envelope) booked the auth verdict, so the
    // sibling re-burned the stated-dead account; it
    // engages the sibling skip as its bare twin does.
    // A dead key bound to its account (`key bound to
    // your account is revoked`) booked the
    // clear-account verdict, so the sibling on another
    // key was skipped instead of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account bound to this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Bound-to dead-key control: sibling contacted
    // and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("key bound to your account is revoked"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the bound-to dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_no_token_allowance_left_chain_wave158() {
    // Wave 158 batch A: the daily-free head states no
    // token allowance left with an hours-long wait on
    // a 400 envelope; the form stated no verdict, so
    // the chain stopped terminal on the head instead
    // of booking the quota-dead verdict, skipping the
    // sibling sharing the dead allowance, and ending
    // fast with a bounded Retry-After while the paid
    // member stays uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("no token allowance left, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_who_registered_sibling_skipped_paid_for_by_serves_wave161() {
    // Wave 161 batch A: the account-who-registered
    // statement (`account who registered this key is
    // suspended` on a 400 envelope) stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // which twin does. A dead key paid for by its
    // account (`key paid for by your account is
    // revoked`) stated no verdict, so the chain
    // stopped terminal instead of failing over to the
    // sibling on another key. A cancelled suspension
    // states a healthy account and no verdict: the
    // 400 stands terminal with no sibling skip or
    // cooldown booked against the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account who registered this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Paid-for-by dead-key control: sibling
    // contacted and serves.
    for body in ["key paid for by your account is revoked"] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(400, err_body(body))]);
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        let registry = Arc::new(MapRegistry::new(chains));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                max_attempts: 2,
                ..quick_policy()
            },
        );
        let (routed, _explain) = explained(&r, chain_body()).await;
        let routed = routed.expect("sibling serves");
        assert_eq!(routed.candidate.model, "a/y", "{body}");
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "{body}");
    }
    // Cancelled-suspension control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account suspension has been cancelled"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a healthy-account statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn quota_dead_free_quota_wait_duration_chain_wave161() {
    // Wave 161 batch A: the daily-free head states
    // its free quota exhausted with a duration-field
    // wait on a 400 envelope; the wait stated no
    // window beside its colon twin. The chain books
    // the quota-dead verdict, skips the sibling
    // sharing the dead allowance, and ends fast with
    // a bounded Retry-After while the paid member
    // stays uncontacted over budget: one send, no
    // paid leak.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("free quota exhausted, wait_duration: 32400"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert_eq!(
        retry_after, 32_400,
        "stated wait_duration window honoured exactly"
    );
}

#[tokio::test]
async fn clear_account_subscribers_sibling_skipped_revoked_suspension_terminal_wave162() {
    // Wave 162 batch A: the available-only-to-
    // subscribers statement on a 400 envelope stated
    // no verdict, so the sibling re-burned the
    // stated-dead account; it engages the sibling
    // skip as its subscribers-only twin does. A
    // revoked suspension states a healthy account
    // and no verdict: the 400 stands terminal with
    // no sibling skip or cooldown booked against
    // the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("available only to subscribers"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Revoked-suspension control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account suspension has been revoked"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a healthy-account statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn quota_dead_free_tier_ended_pause_for_chain_wave162() {
    // Wave 162 batch A: the daily-free head states
    // its free tier ended with a pause-for wait on
    // a 400 envelope; both stated no verdict/window
    // beside their exhausted/colon twins. The chain
    // books the quota-dead verdict, skips the
    // sibling sharing the dead allowance, and ends
    // fast with a bounded Retry-After while the
    // paid member stays uncontacted over budget:
    // one send, no paid leak.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("free tier ended, pause_for: 32400"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert_eq!(
        retry_after, 32_400,
        "stated pause_for window honoured exactly"
    );
}

#[tokio::test]
async fn clear_account_team_audience_sibling_skipped_other_companies_terminal_wave166() {
    // Wave 166 batch A: the team-accounts-only
    // statement on a 400 envelope stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // business-accounts-only twin does. A suspension
    // stated for other companies states no verdict
    // on this candidate: the 400 stands terminal
    // with no sibling skip or cooldown booked
    // against the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("team accounts only"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Other-companies control: no verdict, so the
    // 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("other companies' accounts are suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an other-companies statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_verified_audience_sibling_skipped_other_suppliers_terminal_wave167() {
    // Wave 167 batch A: the verified-accounts-only
    // statement on a 400 envelope stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // premium-accounts-only twin does. A suspension
    // stated for other suppliers states no verdict
    // on this candidate: the 400 stands terminal
    // with no sibling skip or cooldown booked
    // against the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("verified accounts only"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Other-suppliers control: no verdict, so the
    // 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("other suppliers' accounts are suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an other-suppliers statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_selected_audience_sibling_skipped_other_clinics_terminal_wave168() {
    // Wave 168 batch A: the selected-accounts-only
    // statement on a 400 envelope stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // verified-accounts-only twin does. A suspension
    // stated for other clinics states no verdict on
    // this candidate: the 400 stands terminal with
    // no sibling skip or cooldown booked against
    // the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("selected accounts only"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Other-clinics control: no verdict, so the 400
    // stands terminal, the sibling is not contacted,
    // and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("other clinics' accounts are suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an other-clinics statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_subscriber_audience_sibling_skipped_by_other_clinics_terminal_wave169() {
    // Wave 169 batch A: the subscriber-accounts-only
    // statement on a 400 envelope booked the
    // permission verdict, so the sibling re-burned
    // the stated-dead account; it engages the
    // sibling skip as its subscribers-only
    // twin does. A verdict stated by other clinics
    // states no verdict on this candidate: the 400
    // stands terminal with no sibling skip or
    // cooldown booked against the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("subscriber accounts only"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // By-other-clinics control: no verdict, so the
    // 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("credits exhausted by other clinics"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a by-other-clinics statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_own_suspended_sibling_skipped_at_other_terminal_wave172() {
    // Wave 172 batch A: a verdict stated at
    // another workspace states no verdict on this
    // candidate: the 400 stands terminal with no
    // sibling skip or cooldown booked against the
    // healthy account, where the own-account
    // suspended statement engages the sibling
    // skip as its members-only twin does.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("your account is suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // At-another-workspace control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("quota exceeded at another workspace"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an at-another-workspace statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_own_suspended_sibling_skipped_inside_other_terminal_wave173() {
    // Wave 173 batch A: a verdict stated inside
    // another workspace states no verdict on this
    // candidate: the 400 stands terminal with no
    // sibling skip or cooldown booked against the
    // healthy account, where the own-account
    // suspended statement engages the sibling
    // skip as its at-another-workspace twin does.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("your account is suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Inside-another-workspace control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("quota exceeded inside another workspace"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an inside-another-workspace statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn partitive_terminal_and_daily_free_one_send_fast_429_wave176() {
    // Wave 176 batch A: a verdict stated for a
    // partitive subset (`some of the accounts are
    // suspended`) states no verdict on this
    // candidate: the 400 stands terminal with no
    // sibling skip or cooldown booked against the
    // healthy account. Daily-free quota-dead pin:
    // a single candidate stating its daily free
    // allowance exhausted gets exactly one send
    // and a fast 429, no retry burn.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("some of the accounts are suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("partitive subset stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a partitive statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
    // Daily-free quota-dead: one send, fast 429.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            err_body("daily free allowance exhausted"),
        )],
    );
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let started = std::time::Instant::now();
    let (routed, _explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("daily-free quota-dead fails fast");
    assert_eq!(err.status(), 429, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "exactly one send on daily-free quota-dead"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "fast 429, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn clear_account_own_suspended_sibling_skipped_pronoun_possessive_terminal_wave175() {
    // Wave 175 batch A: a verdict stated under a
    // his/her/their pronoun possessive states no
    // verdict on this candidate: the 400 stands
    // terminal with no sibling skip or cooldown
    // booked against the healthy account, where
    // the own-account suspended statement engages
    // the sibling skip as its friend's-possessive
    // twin does.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("your account is suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Pronoun-possessive control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("their account is suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a pronoun-possessive statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_own_suspended_sibling_skipped_friend_possessive_terminal_wave174() {
    // Wave 174 batch A: a verdict stated under a
    // friend's possessive states no verdict on
    // this candidate: the 400 stands terminal
    // with no sibling skip or cooldown booked
    // against the healthy account, where the
    // own-account suspended statement engages
    // the sibling skip as its colleague's twin
    // does.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("your account is suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Friend's-possessive control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("a friend's account is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a friend's-possessive statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_holders_audience_sibling_skipped_via_other_terminal_wave171() {
    // Wave 171 batch A: the account-holders-only
    // statement on a 400 envelope stated no
    // verdict, so the sibling re-burned
    // the stated-dead account; it engages the
    // sibling skip as its members-only
    // twin does. A verdict stated via another
    // account states no verdict on this candidate:
    // the 400 stands terminal with no sibling skip
    // or cooldown booked against the healthy
    // account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("account holders only"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Via-another-account control: no verdict, so
    // the 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("quota exceeded via another account"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a via-another-account statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_member_audience_sibling_skipped_from_other_clinics_terminal_wave170() {
    // Wave 170 batch A: the member-accounts-only
    // statement on a 400 envelope stated no
    // verdict, so the sibling re-burned
    // the stated-dead account; it engages the
    // sibling skip as its members-only
    // twin does. A verdict stated from other clinics
    // states no verdict on this candidate: the 400
    // stands terminal with no sibling skip or
    // cooldown booked against the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("member accounts only"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // From-other-clinics control: no verdict, so the
    // 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("credits exhausted from other clinics"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on a from-other-clinics statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_professional_plan_sibling_skipped_other_developer_terminal_wave165() {
    // Wave 165 batch A: the professional-plan
    // statement on a 400 envelope stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // business-plan twin does. A suspension stated
    // for other developers states no verdict on this
    // candidate: the 400 stands terminal with no
    // sibling skip or cooldown booked against the
    // healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("requires a professional plan"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Other-developer control: no verdict, so the
    // 400 stands terminal, the sibling is not
    // contacted, and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("other developers' accounts are suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an other-developer statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_paying_customers_sibling_skipped_other_people_terminal_wave164() {
    // Wave 164 batch A: the paying-customers-only
    // statement on a 400 envelope stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // paid-users twin does. A suspension stated for
    // other people states no verdict on this
    // candidate: the 400 stands terminal with no
    // sibling skip or cooldown booked against the
    // healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("only for paying customers"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Other-people control: no verdict, so the 400
    // stands terminal, the sibling is not contacted,
    // and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("other people's accounts are suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an other-people statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_enterprise_sibling_skipped_other_account_terminal_wave163() {
    // Wave 163 batch A: the enterprise-audience
    // statement on a 400 envelope stated no verdict,
    // so the sibling re-burned the stated-dead
    // account; it engages the sibling skip as its
    // subscribers-only twin does. A suspension
    // stated for another account states no verdict
    // on this candidate: the 400 stands terminal
    // with no sibling skip or cooldown booked
    // against the healthy account.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("available only to enterprise customers"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Other-account control: no verdict, so the 400
    // stands terminal, the sibling is not contacted,
    // and no cooldown is explained.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("another account is suspended"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let err = routed.expect_err("no verdict stands terminal");
    assert_eq!(err.status(), 400, "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sibling not contacted on an other-account statement"
    );
    assert!(
        !outcomes(&explain).contains(&"blocked_cooldown"),
        "no cooldown booked: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn clear_account_registering_sibling_skipped_registered_by_serves_wave160() {
    // Wave 160 batch A: the account-registering
    // statement (`account registering this key is
    // suspended` on a 400 envelope) booked the auth
    // verdict, so the sibling re-burned the
    // stated-dead account; it engages the sibling
    // skip as its bare twin does. A dead key
    // registered by its account (`key registered by
    // your account is revoked`) booked the
    // clear-account verdict, so the sibling on
    // another key was skipped instead of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account registering this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Registered-by dead-key control: sibling
    // contacted and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("key registered by your account is revoked"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the registered-by dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_allowance_at_zero_chain_wave160() {
    // Wave 160 batch A: the daily-free head states
    // its allowance at zero with an hours-long wait
    // on a 400 envelope; the form stated no verdict,
    // so the chain stopped terminal on the head
    // instead of booking the quota-dead verdict,
    // skipping the sibling sharing the dead
    // allowance, and ending fast with a bounded
    // Retry-After while the paid member stays
    // uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("allowance at zero, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_administering_sibling_skipped_allocated_serves_wave159() {
    // Wave 159 batch A: the account-administering statement
    // (`account administering this key is suspended` on a
    // 400 envelope) booked the auth verdict, so the
    // sibling re-burned the stated-dead account; it
    // engages the sibling skip as its bare twin does.
    // A dead key allocated to its account (`key allocated to
    // your account is revoked`) booked the
    // clear-account verdict, so the sibling on another
    // key was skipped instead of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account administering this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Allocated-to dead-key control: sibling contacted
    // and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("key allocated to your account is revoked"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the allocated-to dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_no_more_allowance_chain_wave159() {
    // Wave 159 batch A: the daily-free head states no
    // more allowance with an hours-long wait on
    // a 400 envelope; the form stated no verdict, so
    // the chain stopped terminal on the head instead
    // of booking the quota-dead verdict, skipping the
    // sibling sharing the dead allowance, and ending
    // fast with a bounded Retry-After while the paid
    // member stays uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("no more allowance, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn clear_account_behind_key_sibling_skipped_issued_by_serves_wave156() {
    // Wave 156 batch A: the account-behind statement
    // (`account behind this key is suspended` on a
    // 400 envelope) booked the auth verdict, so the
    // sibling re-burned the stated-dead account; it
    // engages the sibling skip as its bare twin does.
    // A dead key issued by its account (`key issued
    // by your account is revoked`) booked the
    // clear-account verdict, so the sibling on
    // another key was skipped instead of serving.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("account behind this key is suspended"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    // Issued-by dead-key control: sibling contacted
    // and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("key issued by your account is revoked"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, _explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("sibling serves past the issued-by dead key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_dead_used_up_allowance_chain_wave156() {
    // Wave 156 batch A: the daily-free head states it
    // used up its allowance with an hours-long wait
    // on a 400 envelope; the verb-first form stated
    // no verdict, so the chain stopped terminal on
    // the head instead of booking the quota-dead
    // verdict, skipping the sibling sharing the dead
    // allowance, and ending fast with a bounded
    // Retry-After while the paid member stays
    // uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("you used up your allowance, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn quota_dead_allowance_ran_out_chain_wave151() {
    // Wave 151 batch A: the daily-free head states it
    // ran out of allowance with an hours-long wait on
    // a 400 envelope; the form stated no verdict, so
    // the chain stopped terminal on the head instead
    // of booking the quota-dead verdict, skipping the
    // sibling sharing the dead allowance, and ending
    // fast with a bounded Retry-After while the paid
    // member stays uncontacted over budget.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("a/y".to_string(), (None, None, Some(true)));
    metadata.insert("b/z".to_string(), (None, None, Some(false)));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("ran out of allowance, retry in 9 hours"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_pool_less_providers(vec!["a".to_string()]),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let start = std::time::Instant::now();
    let err = r.route(chain_body()).await.expect_err("terminal error");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast terminal, no stated-wait sleep: {:?}",
        start.elapsed()
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "only the quota-dead head contacted; sibling and paid never"
    );
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry_after = err.retry_after_secs().expect("bounded retry-after");
    assert!(
        (1..=86_400).contains(&retry_after),
        "retry-after bounded: {retry_after}"
    );
}

#[tokio::test]
async fn json_invalid_model_sibling_still_contacted() {
    // Batch B2 guard: a JSON model-not-found 404 (and the
    // same fault as an invalid-model 400) is this
    // candidate's model gone, model scope — the sibling on
    // the same pool-less provider still gets its attempt
    // and serves. Only the non-JSON dead gateway above
    // skips siblings.
    for (status, message) in [
        (404, "model_not_found: gone"),
        (400, "Invalid model or alias: a/x"),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(status, err_body(message))],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        let registry =
            Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let routed = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .expect("sibling serves");
        assert_eq!(routed.candidate.model, "a/y", "status {status}");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "status {status}: sibling contacted"
        );
    }
}

#[tokio::test]
async fn quota_dead_twenty_siblings_cap16_contacts_distinct_providers_only() {
    // Wave 89 batch B scale case: one dead provider with 20
    // siblings ahead of 20 distinct providers, cap 16 —
    // every contacted send is a distinct provider.
    let mut chain = vec!["dead/a0".to_string()];
    chain.extend((1..=20).map(|i| format!("dead/a{i}")));
    chain.extend((0..20).map(|i| format!("p{i}/d{i}")));
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), chain);
    let mut scripts = HashMap::new();
    scripts.insert(
        "a0".to_string(),
        vec![Script::Json(
            403,
            err_body("Inference is blocked on this account"),
        )],
    );
    for i in 1..=20 {
        scripts.insert(format!("a{i}"), vec![Script::Json(200, ok_body("a"))]);
    }
    for i in 0..20 {
        scripts.insert(format!("d{i}"), vec![Script::Json(503, err_body("down"))]);
    }
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["dead".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 16,
            ..quick_policy()
        },
    );
    let err = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap_err();
    assert!(
        err.message().contains("attempt cap 16"),
        "{}",
        err.message()
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 16);
    let models: Vec<String> = upstream
        .seen_bodies
        .lock()
        .iter()
        .map(|b| b["model"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(models.first().map(String::as_str), Some("a0"));
    assert!(
        models[1..].iter().all(|m| m.starts_with('d')),
        "no dead sibling contacted: {models:?}"
    );
    let mut distinct = models.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(models.len(), distinct.len(), "distinct only: {models:?}");
}

#[tokio::test]
async fn model_specific_429_sibling_still_contacted() {
    // Bare quota_exceeded is model scope: the sibling on the
    // same pool-less provider still gets its attempt.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            err_body("request failed (code: quota_exceeded)"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .expect("sibling serves");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn pooled_provider_quota_429_skips_sibling_but_does_not_cool_provider() {
    // Pooled 429 provider-scope wording surfaces only after
    // key rotation exhausted healthy keys: siblings skip
    // this walk, but health records model scope only (other
    // keys/accounts may serve the next request).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::ExhaustedJson(
            429,
            err_body("daily free allowance exhausted"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(1800),
    ));
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
    assert!(
        health.peek("a/y").is_ready(),
        "pooled provider not health-cooled"
    );
}

#[tokio::test]
async fn pooled_402_sibling_still_contacted() {
    // Pooled 402 does not rotate keys, so other keys are
    // untested: the sibling still gets its attempt and the
    // provider is not cooled.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(402, err_body("insufficient credits"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(1800),
    ));
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .expect("sibling serves on another key");
    assert_eq!(routed.candidate.model, "a/y");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn typed_error_fields_on_400_fail_over_wave91() {
    // Wave 91 batch A (H1): typed content_filter /
    // insufficient_quota / RESOURCE_EXHAUSTED stated only
    // in error.type / error.status (generic message) on
    // HTTP 400 was terminal: the driver detail dropped
    // those fields. A numeric code differing from the
    // HTTP status is the typed verdict too.
    for body in [
        serde_json::json!({"error": {"message": "blocked", "type": "content_filter"}}),
        serde_json::json!({"error": {"message": "request failed", "type": "insufficient_quota"}}),
        serde_json::json!({"error": {"code": 429, "message": "request failed", "status": "RESOURCE_EXHAUSTED"}}),
        serde_json::json!({"error": {"code": 429, "message": "slow down"}}),
        serde_json::json!({"error": {"message": "request failed", "code": "insufficient_quota"}}),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(400, body.clone())]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let r = router_with(chains, scripts, quick_policy());
        let routed = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .unwrap_or_else(|e| panic!("typed 400 fails over, body={body}: {}", e.message()));
        assert_eq!(routed.candidate.model, "b/z", "body={body}");
    }
    // Generic 400 stays terminal.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(400, err_body("bad params"))],
    );
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let r = router_with(chains, scripts, quick_policy());
    assert!(
        r.route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .is_err(),
        "generic 400 terminal"
    );
}

#[tokio::test]
async fn typed_numeric_on_odd_envelope_judged_as_stated_wave102() {
    // Wave 102 batch A: a typed numeric verdict wrapped
    // in a 503/408 envelope was judged as the envelope
    // (503 transient cooldown, terminal 503), where the
    // mid-stream twin books the stated code. The driver
    // now judges the stated verdict; a 402 envelope
    // keeps its billing verdict (owner decision).
    for (status, body, want) in [
        (
            503u16,
            serde_json::json!({"error": {"code": 401, "message": "upstream error"}}),
            401u16,
        ),
        (
            408,
            serde_json::json!({"error": {"code": 429, "message": "upstream error"}}),
            429,
        ),
        (
            402,
            serde_json::json!({"error": {"code": 401, "message": "upstream error"}}),
            402,
        ),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body)]);
        let r = router_with(chains, scripts, quick_policy());
        let err = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .expect_err("single dead candidate fails");
        assert_eq!(err.status(), want, "{status} envelope judged as stated");
    }
}

#[tokio::test]
async fn typed_candidate_numeric_wording_governs_wave121() {
    // Wave 121 batch A: a typed candidate numeric
    // code (404/410) beside a quota/auth verdict
    // governed the generating walk (terminal 404/410
    // dead-candidate verdict), where the in-stream
    // twin books 429/401. A typed 503 beside quota
    // wording keeps its stated verdict, and a 402
    // envelope keeps its billing verdict.
    for (status, body, want) in [
        (
            503u16,
            serde_json::json!({"error": {"code": 404, "type": "insufficient_quota", "message": "quota exceeded"}}),
            429u16,
        ),
        (
            503,
            serde_json::json!({"error": {"code": 410, "type": "invalid_api_key", "message": "bad key"}}),
            401,
        ),
        (
            400,
            serde_json::json!({"error": {"code": 503, "message": "quota exceeded"}}),
            503,
        ),
        (
            402,
            serde_json::json!({"error": {"code": 404, "type": "insufficient_quota", "message": "quota exceeded"}}),
            402,
        ),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body)]);
        let r = router_with(chains, scripts, quick_policy());
        let err = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .expect_err("single dead candidate fails");
        assert_eq!(err.status(), want, "{status} envelope wording governs");
    }
}

#[tokio::test]
async fn pooled_clear_account_wording_skips_sibling_wave91() {
    // Wave 91 batch A (H2): clear account wording
    // (insufficient_quota / free allowance / billing) on
    // a pooled 402/400/409/422/5xx is provider-scope for
    // this walk: the sibling is skipped without a send.
    // Bare/ambiguous wording keeps sibling contact (the
    // pooled_402 insufficient-credits test above).
    for (status, body) in [
        (402, err_body("insufficient_quota: no quota left")),
        (
            400,
            serde_json::json!({"error": {"message": "request failed", "type": "insufficient_quota"}}),
        ),
        (409, err_body("free allowance exhausted")),
        (422, err_body("billing_error: payment required")),
        (503, err_body("insufficient_quota")),
        (500, err_body("your free allowance has been reached")),
        // Wave 98 batch A: a clear-account 408 is the
        // same provider-scope account verdict; it was
        // missing from the sibling-skip status list, so
        // every sibling burned an attempt on it.
        (408, err_body("insufficient_quota: no quota left")),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body.clone())]);
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let registry = Arc::new(MapRegistry::new(chains));
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let routed = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .unwrap_or_else(|e| panic!("{status} {body}: {}", e.message()));
        assert_eq!(
            routed.candidate.model, "b/z",
            "{status} clear account wording skips sibling"
        );
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "{status}");
    }
    // Ambiguous pooled 5xx keeps sibling contact.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(503, err_body("insufficient credits"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .expect("ambiguous sibling serves");
    assert_eq!(routed.candidate.model, "a/y");
}

#[tokio::test]
async fn pooled_429_403_without_rotation_evidence_sibling_serves_wave91() {
    // Wave 91 batch A (M1): a pooled provider-scope
    // 429/403 surfaced without transport rotation
    // exhaustion (member send cap 1 stopped rotation
    // with a healthy second key untested) must not skip
    // the sibling, which can serve on that key. Status
    // alone is not rotation evidence. The scripted
    // answer carries no exhaustion evidence.
    for (status, message) in [
        (429, "daily free allowance exhausted"),
        (403, "Inference is blocked on this account"),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(status, err_body(message))],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let r = router_with(chains, scripts, quick_policy());
        let routed = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .expect("sibling serves on untested key");
        assert_eq!(routed.candidate.model, "a/y", "status {status}");
    }
}

#[tokio::test]
async fn all_keys_cooling_skips_siblings_wave147() {
    // Wave 147 batch A (pooled-402 decision, safe part):
    // once every pooled key is cooling (the state two
    // ambiguous 402s leave behind), the pool is a
    // provider-wide fact until the earliest reopen, but
    // each sibling still reserved and executed into the
    // same local refusal. Siblings now skip pre-reserve
    // as blocked_cooldown, charging no send and no
    // attempt cap, so a distinct provider still serves
    // even when the cap leaves exactly one send. A
    // sibling with a healthy key is untouched: that is
    // the pooled_402_sibling_still_contacted policy.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "a/x".to_string(),
            "a/y".to_string(),
            "a/w".to_string(),
            "b/z".to_string(),
        ],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::LocalCooling(Duration::from_secs(30))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("w".to_string(), vec![Script::Json(200, ok_body("w"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 1,
            ..quick_policy()
        },
    );
    let (routed, explain) = explained(&r, chain_body()).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "only the cooling head and the distinct provider execute"
    );
    assert_eq!(
        outcomes(&explain)
            .iter()
            .filter(|o| **o == "blocked_cooldown")
            .count(),
        3,
        "head and both siblings explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
}

#[tokio::test]
async fn pool_less_provider_cooldown_blocks_sibling_next_request() {
    // Health provider cooling carries across requests for a
    // pool-less provider: the second walk contacts only b/z.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            err_body("daily free allowance exhausted"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert(
        "z".to_string(),
        vec![
            Script::Json(200, ok_body("z")),
            Script::Json(200, ok_body("z")),
        ],
    );
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(1800),
    ));
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    for _ in 0..2 {
        let routed = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .expect("b/z serves");
        assert_eq!(routed.candidate.model, "b/z");
    }
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        3,
        "second walk contacts only b/z"
    );
    assert!(!health.peek("a/y").is_ready(), "sibling health-cooling");
}

#[tokio::test]
async fn attempt_cap_counts_same_candidate_retries() {
    // 502 retries once per TestClassifier; with cap 1 the retry
    // send must not happen, and the chain must not advance.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("x")),
        ],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 1,
            ..quick_policy()
        },
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert!(err.message().contains("attempt cap 1"), "{}", err.message());
}

#[tokio::test]
async fn key_rotation_sends_count_against_attempt_caps() {
    // Wave 80 audit: one execute() rotating through keys
    // dispatched many contacted sends while the driver
    // counted one, so `max_attempts` (and the explanation
    // sends count) understated the real sends and the
    // chain walked past the cap.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::RotatedJson(429, err_body("limited"), 3)],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 3,
            ..quick_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let err = routed.expect_err("rotation sends exhaust the cap; b/y not tried");
    assert!(err.message().contains("attempt cap 3"), "{}", err.message());
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert_eq!(e.attempts[0].sends, 3, "sends count is truthful");
}

#[tokio::test]
async fn member_elapsed_cap_bounds_slow_first_member_second_serves() {
    // Wave 50 batch B: the opt-in per-member elapsed cap
    // cuts a slow first member at the cap (its send carries
    // the member deadline) and the walk fails over with
    // global budget to spare; the explanation says the
    // member budget was the binding constraint.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_secs(5),
            200,
            ok_body("x"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, chain_body()).await;
    let routed = routed.expect("second member serves");
    assert_eq!(routed.provider, "b");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cap cut the slow member, not the 5s script: {:?}",
        started.elapsed()
    );
    assert_eq!(e.attempts[0].candidate, "a/x");
    assert!(
        e.attempts[0].member_budget_exhausted,
        "member budget named as the binding constraint"
    );
    assert_eq!(e.attempts[0].sends, 1);
    assert!(!e.attempts[1].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_reserves_one_send_for_the_alternative() {
    // Wave 82 batch B: max_attempts=2 with the member cap
    // armed. The capped member's 502 retry used to consume
    // the last send (cut at the member deadline), so the
    // alternative the cap existed to fail over to was never
    // tried and the request terminal-failed 504. The capped
    // member now reserves one send for the alternative: no
    // retry, its execute budget is global-remaining minus
    // the reserve, and the alternative serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::DelayedJson(Duration::from_millis(300), 200, ok_body("x")),
        ],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("alternative serves").provider, "b");
    assert_eq!(e.attempts.len(), 2);
    assert_eq!(e.attempts[0].sends, 1, "retry refused by the reserve");
    assert!(
        e.attempts[0].member_budget_exhausted,
        "the reservation is the binding member bound"
    );
    assert!(!e.attempts[1].member_budget_exhausted);
    assert_eq!(
        upstream.seen_send_budgets.lock().clone(),
        vec![Some(1), Some(1)],
        "capped execute budget holds one send back; the          alternative then spends the reserved send"
    );
}

#[tokio::test]
async fn member_elapsed_cap_never_caps_sole_or_last_member() {
    // The cap only hastens failover to a real alternative:
    // a sole member slower than the cap still serves, and
    // so does the last member of a chain.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::DelayedJson(
            Duration::from_millis(300),
            200,
            ok_body("m"),
        )],
    );
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let (routed, e) = explained(&r, body).await;
    assert_eq!(routed.expect("sole member uncapped").provider, "p");
    assert!(!e.attempts[0].member_budget_exhausted);

    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert(
        "y".to_string(),
        vec![Script::DelayedJson(
            Duration::from_millis(300),
            200,
            ok_body("y"),
        )],
    );
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("last member uncapped").provider, "b");
    assert!(
        e.attempts.iter().all(|a| !a.member_budget_exhausted),
        "no member budget bound anyone: {:?}",
        e.attempts
    );
}

#[tokio::test]
async fn malformed_tail_is_not_a_member_budget_alternative() {
    // Wave 51 audit: a malformed tail member (no
    // `provider/model` slash) can never be contacted, so it
    // is not a real alternative — it must neither arm the
    // per-member elapsed cap nor trigger the Retry-After
    // failover-instead-of-sleep rule. Before the fix both
    // cut the only contactable member and terminal-failed
    // on the malformed entry.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "malformed".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_millis(300),
            200,
            ok_body("x"),
        )],
    );
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(
        routed.expect("only contactable member uncapped").provider,
        "a"
    );
    assert!(!e.attempts[0].member_budget_exhausted);

    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "malformed".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::JsonRetryAfter(502, err_body("bad gateway"), Duration::from_millis(300)),
            Script::Json(200, ok_body("x")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(
        routed.expect("retry after stated wait serves").provider,
        "a"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "stated wait slept, not failed over to nowhere: {:?}",
        started.elapsed()
    );
    assert_eq!(e.attempts[0].sends, 2);
}

fn slow_primary_scripts() -> HashMap<String, Vec<Script>> {
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_millis(300),
            200,
            ok_body("x"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts
}

fn slow_primary_chains() -> HashMap<String, Vec<String>> {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    chains
}

fn member_cap_policy() -> Policy {
    Policy {
        max_member_elapsed: Some(Duration::from_millis(50)),
        ..quick_policy()
    }
}

#[tokio::test]
async fn member_cap_not_armed_by_attempt_cap_exhausted_alternative() {
    // Wave 81 batch B: max_attempts=1 means the slow
    // primary's send is the only contacted send allowed;
    // the alternative behind it can never be tried, so
    // it must not arm the member cap and cut the only
    // serve into a terminal timeout.
    let r = router_with(
        slow_primary_chains(),
        slow_primary_scripts(),
        Policy {
            max_attempts: 1,
            ..member_cap_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("slow primary serves uncapped").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_not_armed_by_cooling_alternative() {
    // A health-blocked alternative is no alternative:
    // cutting the slow primary for it only waits out /
    // terminal-fails on the cooldown.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record(
        "b/y",
        Outcome::Fallback(
            vibe_router_core::Fallback::new(503).with_cooldown(Duration::from_secs(5)),
        ),
    );
    let r = Router::new(
        Arc::new(MapRegistry::new(slow_primary_chains())),
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("slow primary serves").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn member_cap_not_armed_by_demoted_alternative() {
    // Stated-incapable (tools) and stated-too-small
    // alternatives sit in a worse demotion tier than
    // the capable/fitting primary: last resorts, not
    // a reason to cut the primary.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(true), None, None));
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    let registry = Arc::new(MapRegistry::new(slow_primary_chains()).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    let (routed, e) = explained(&r, body).await;
    assert_eq!(routed.expect("capable primary serves").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);

    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 100_000);
    contexts.insert("b/y".to_string(), 10);
    let registry = Arc::new(MapRegistry::new(slow_primary_chains()).with_contexts(contexts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "x".repeat(4000)}],
    });
    let (routed, e) = explained(&r, body).await;
    assert_eq!(routed.expect("fitting primary serves").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_not_armed_by_format_mismatched_alternative() {
    // The request requires Anthropic format; the
    // alternative is OpenAI-format and would refuse
    // locally without contact. Not an alternative.
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    formats.insert("b/y".to_string(), vibe_router_core::WireFormat::OpenAi);
    let registry = Arc::new(MapRegistry::new(slow_primary_chains()).with_formats(formats));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [],
        "_vibe_require_anthropic_format": true,
    });
    let (routed, e) = explained(&r, body).await;
    assert_eq!(routed.expect("anthropic primary serves").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_not_armed_by_absent_provider_alternative() {
    // No wire format = the provider is absent from the
    // registry: the alternative can never be contacted.
    let registry = Arc::new(MapRegistry::new(slow_primary_chains()).without_format("b/y"));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("slow primary serves").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_not_armed_by_budget_ineligible_alternative() {
    // The budget trips after the route-start filter:
    // the known-free slow primary may serve, the paid
    // alternative may not, so it arms no cap.
    struct TripBudget(std::sync::atomic::AtomicUsize);
    impl BudgetGate for TripBudget {
        fn over_budget(&self) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst) > 0
        }
    }
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("b/y".to_string(), (None, None, Some(false)));
    let registry = Arc::new(MapRegistry::new(slow_primary_chains()).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    )
    .with_budget_gate(Arc::new(TripBudget(std::sync::atomic::AtomicUsize::new(0))));
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("known-free primary serves").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_not_armed_by_credential_dead_alternative_wave92() {
    // Wave 92 batch A: has_alternative counted a tail
    // whose whole credential is dead (pool cooling /
    // unresolvable secret) as a real alternative, arming
    // the member cap and cutting the only serve.
    let registry = Arc::new(
        MapRegistry::new(slow_primary_chains())
            .with_credential_blocked_providers(vec!["b".to_string()]),
    );
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("slow primary serves uncapped").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_cap_alternative_check_never_parks_on_cold_credential_wave101() {
    // Wave 101 batch B: the alternative check used the
    // bounded credential verdict, so a cold file-secret
    // tail condvar-parked the tokio worker up to 2s per
    // distinct provider before the primary attempt even
    // started (serially across the tail; a herd could
    // park every worker). The non-parking verdict reads
    // unknown as no proven alternative: the slow primary
    // serves uncapped, promptly, and the refresh lands
    // for the next request.
    let registry = Arc::new(
        MapRegistry::new(slow_primary_chains())
            .with_credential_parking_providers(vec!["b".to_string()]),
    );
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
        member_cap_policy(),
    );
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("slow primary serves uncapped").provider, "a");
    assert!(!e.attempts[0].member_budget_exhausted);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "alternative check must not park on a cold credential verdict: {:?}",
        started.elapsed()
    );
}

/// Config-classifier mirror for generic auth (wave 92
/// batch A): generic 401/403 and content-filter wording
/// fail over without cooldown; clear account/billing
/// wording is a provider-scope fallback.
struct GenericAuthClassifier;

impl ErrorClassifier for GenericAuthClassifier {
    fn classify(&self, status: u16, body: &str, prev: u32) -> Outcome {
        if matches!(status, 401 | 403) {
            if vibe_router_core::is_content_filter_wording(body) {
                return Outcome::FailoverNoCooldown { status };
            }
            if vibe_router_core::is_account_billing_wording(body)
                || vibe_router_core::is_clear_account_wording(body)
                || vibe_router_core::is_quota_wording(body)
            {
                return Outcome::Fallback(
                    vibe_router_core::Fallback::new(status)
                        .with_scope(vibe_router_core::CooldownScope::Provider)
                        .with_cooldown(Duration::from_secs(1800)),
                );
            }
            return Outcome::FailoverNoCooldown { status };
        }
        TestClassifier.classify(status, body, prev)
    }
    fn retry_for(&self, status: u16) -> Option<RetryHint> {
        TestClassifier.retry_for(status)
    }
}

#[tokio::test]
async fn pool_less_generic_auth_cools_model_scope_wave92() {
    // Wave 92 batch A: keyless/static-auth (empty pool)
    // generic 401/403 has no key to retire, so the model
    // cools instead of burning an attempt every request.
    // Content-filter is exempt, pooled generic auth keeps
    // failover-without-cooldown, and clear account
    // wording keeps provider scope.
    for (status, msg, pool_empty, model_cooling, sibling_cooling) in [
        (401u16, "invalid api key", true, true, false),
        (
            403,
            "content filter blocked this request",
            true,
            false,
            false,
        ),
        (401, "invalid api key", false, false, false),
        (403, "account suspended", true, true, true),
    ] {
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, err_body(msg))]);
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        let mut registry = MapRegistry::new(chains);
        if pool_empty {
            registry = registry
                .with_pool_less_providers(vec!["a".to_string()])
                .with_pool_empty_providers(vec!["a".to_string()]);
        }
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            Arc::new(ScriptedUpstream::new(scripts)),
            quick_policy(),
        );
        let routed = r.route(chain_body()).await.expect("tail serves");
        assert_eq!(routed.provider, "b", "{status} {msg}");
        let model_ready = health.peek("a/x").is_ready();
        let sibling_ready = health.peek("a/z").is_ready();
        assert_eq!(!model_ready, model_cooling, "{status} {msg}: model cooling");
        assert_eq!(
            !sibling_ready, sibling_cooling,
            "{status} {msg}: sibling cooling"
        );
        if model_cooling && !sibling_cooling {
            let entry = health
                .snapshot()
                .into_iter()
                .find(|m| m.model == "a/x")
                .expect("health entry");
            let remaining = entry
                .cooling_until
                .map(|until| until.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or_default();
            assert!(
                remaining > Duration::from_secs(1500),
                "account-scale cooldown, got {remaining:?}"
            );
        }
    }
}

#[tokio::test]
async fn require_unmetered_flag_carried_to_execute_wave92() {
    // Wave 92 batch A: the generated free-only chain flag
    // rides the candidate into the execute request;
    // unflagged candidates execute without it.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_require_unmetered_models(vec!["a/x".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    r.route(chain_body()).await.expect("flagged head serves");
    let body = serde_json::json!({"model": "b/y", "messages": []});
    r.route(body).await.expect("direct serves");
    assert_eq!(*upstream.seen_require_unmetered.lock(), vec![true, false]);
}

#[tokio::test]
async fn member_attempts_cap_refuses_retry_and_fails_over() {
    // Wave 50 batch B: max_member_attempts counts the
    // first send, so 1 refuses the 502 retry the table
    // (and global cap) still allow, and the walk fails
    // over instead of serving from the retry.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("x")),
        ],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_attempts: Some(1),
            ..quick_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("fails over").provider, "b");
    assert_eq!(e.attempts[0].sends, 1);
    assert!(e.attempts[0].member_budget_exhausted);
    assert!(!e.attempts[1].member_budget_exhausted);

    // A cap of 2 admits exactly the first send + one retry.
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
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_attempts: Some(2),
            ..quick_policy()
        },
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let (routed, e) = explained(&r, body).await;
    routed.expect("retry within the member cap serves");
    assert_eq!(e.attempts[0].sends, 2);
    assert!(!e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn member_deadline_truncates_retry_sleep_to_failover() {
    // The retry-delay overrun check runs against the
    // member deadline: a 500ms retry sleep that fits the
    // 5s global budget but not the 50ms member cap is not
    // slept at all — the walk fails over immediately.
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
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(SlowRetryClassifier),
        upstream,
        Policy {
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let mut explain = None;
    let started = std::time::Instant::now();
    let routed = r
        .route_operation(
            chain_body(),
            vibe_router_core::UpstreamOperation::Chat,
            None,
            &mut explain,
        )
        .await
        .expect("second member serves");
    assert_eq!(routed.provider, "b");
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "retry sleep truncated by the member deadline: {:?}",
        started.elapsed()
    );
    let e = explain.expect("sink filled");
    assert_eq!(e.attempts[0].sends, 1, "no retry send after the cap");
    assert!(e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn retry_after_floor_fails_over_immediately_with_alternative() {
    // Wave 50 batch B: a member is never retried before
    // its stated wait. TestClassifier would retry the 502
    // after 1ms; the upstream stated 5s, and an untried
    // alternative exists, so the walk fails over at once
    // instead of sleeping (or retrying early).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::JsonRetryAfter(
            502,
            err_body("bad gateway"),
            Duration::from_secs(5),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.expect("fails over").provider, "b");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "no stated-wait sleep with an alternative: {:?}",
        started.elapsed()
    );
    assert_eq!(
        e.attempts[0].sends, 1,
        "never retried before the stated wait"
    );
    assert!(
        !e.attempts[0].member_budget_exhausted,
        "the stated wait, not a member budget, ended the attempt"
    );
}

#[tokio::test]
async fn retry_after_floor_sleeps_stated_wait_for_sole_member() {
    // With no alternative, the sole member's retry waits
    // the stated 300ms, not the table's 1ms.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![
            Script::JsonRetryAfter(502, err_body("bad gateway"), Duration::from_millis(300)),
            Script::Json(200, ok_body("m")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, body).await;
    routed.expect("retry after the stated wait serves");
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "slept the stated wait, not the 1ms table delay: {:?}",
        started.elapsed()
    );
    assert_eq!(e.attempts[0].sends, 2);
}

#[tokio::test]
async fn retry_after_beyond_remaining_budget_breaks_instead_of_sleeping() {
    // A stated wait past the remaining budget ends the
    // attempt (failover/terminal) rather than sleeping
    // into a deadline the retry could never beat.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![
            Script::JsonRetryAfter(502, err_body("bad gateway"), Duration::from_secs(5)),
            Script::Json(200, ok_body("m")),
        ],
    );
    let r = router_with(
        chains,
        scripts,
        Policy {
            request_budget: Duration::from_millis(200),
            ..Policy::default()
        },
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let started = std::time::Instant::now();
    let (routed, e) = explained(&r, body).await;
    routed.expect_err("stated wait beyond the budget is terminal");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "did not sleep the stated wait: {:?}",
        started.elapsed()
    );
    assert_eq!(e.attempts[0].sends, 1);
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
        ttft_p50_ms: None,
        ttft_samples: 0,
        throughput_p50_tps_milli: None,
        throughput_samples: 0,
    }
}

fn measured_ttft(total_p50: u64, ttft_p50: u64, ttft_samples: u64) -> MeasuredStats {
    MeasuredStats {
        ttft_p50_ms: Some(ttft_p50),
        ttft_samples,
        ..measured(total_p50, 10)
    }
}

fn measured_tps(tps_milli: u64, samples: u64) -> MeasuredStats {
    MeasuredStats {
        throughput_p50_tps_milli: Some(tps_milli),
        throughput_samples: samples,
        ..measured(1000, 10)
    }
}

fn latency_router(
    members: &[&str],
    stats: HashMap<String, MeasuredStats>,
    ordering: bool,
) -> Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream> {
    latency_router_named("chain", members, stats, ordering)
}

fn latency_router_named(
    name: &str,
    members: &[&str],
    stats: HashMap<String, MeasuredStats>,
    ordering: bool,
) -> Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream> {
    let mut chains = HashMap::new();
    chains.insert(
        name.to_string(),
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
async fn latency_ordering_exempts_cheap_and_tiered_ladders() {
    // b/y is far faster on proven samples, but auto/cheap and
    // auto/tiered are price/billing ladders: latency ordering
    // must not spend past the first (cheapest/subscription)
    // rung. A plain combo with the same stats does reorder.
    for name in ["auto/cheap", "auto/tiered"] {
        let mut stats = HashMap::new();
        stats.insert("a/x".to_string(), measured(900, 10));
        stats.insert("b/y".to_string(), measured(100, 10));
        let r = latency_router_named(name, &["a/x", "b/y"], stats, true);
        let body = serde_json::json!({"model": name, "messages": []});
        let routed = r.route(body).await.unwrap();
        assert_eq!(
            routed.provider, "a",
            "{name} keeps ladder order under latency ordering"
        );
        assert_eq!(routed.candidate.combo.as_deref(), Some(name));
    }
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(100, 10));
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "plain combos still reorder");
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
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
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
async fn terminal_429_preserves_upstream_retry_after() {
    // Wave 46: the upstream stated an hour; a later generic
    // 503 must not mask the 429, and the advertised wait is
    // the upstream's stated hour — not a shorter local
    // cooldown and not absent.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::JsonRetryAfter(
            429,
            err_body("quota window exhausted"),
            Duration::from_secs(3600),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429, "got {}: {}", err.status(), err.message());
    let retry = err.retry_after_secs().expect("stated wait advertised");
    assert!((3590..=3600).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn terminal_429_wait_is_earliest_stated_reopen() {
    // Two 429s: first detail stands, but the wait is the
    // earliest stated reopen (a retry then may reach the
    // second candidate).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::JsonRetryAfter(
            429,
            err_body("first window"),
            Duration::from_secs(3600),
        )],
    );
    scripts.insert(
        "y".to_string(),
        vec![Script::JsonRetryAfter(
            429,
            err_body("second window"),
            Duration::from_secs(60),
        )],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429);
    assert!(err.message().contains("first window"), "{}", err.message());
    let retry = err.retry_after_secs().expect("stated wait advertised");
    assert!((50..=60).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn explicit_refusal_not_masked_by_generic_or_local_fallback() {
    // Wave 46: a gone model (404) and an unknown-model 400 are
    // explicit candidate-scoped refusals; a later empty/generic
    // 502 or a local ineligible refusal must not replace them
    // with a masked 503.
    for (status, msg, later) in [
        (
            404u16,
            "model_not_found: gone",
            Script::Json(502, err_body("empty")),
        ),
        (
            400,
            "unknown model: gone",
            Script::Local("provider vanished".into()),
        ),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, err_body(msg))]);
        scripts.insert("y".to_string(), vec![later]);
        let r = router_with(chains, scripts, quick_policy());
        let body = serde_json::json!({"model": "chain", "messages": []});
        let err = r.route(body).await.unwrap_err();
        assert_eq!(
            err.status(),
            status,
            "explicit {status} masked: {} {}",
            err.status(),
            err.message()
        );
        assert!(err.message().contains("gone"), "{}", err.message());
    }
}

#[tokio::test]
async fn billing_refusal_preserves_status_and_stated_wait() {
    // 402 with a stated wait, then a generic 503: terminal is
    // the billing refusal with its Retry-After, not a 503.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::JsonRetryAfter(
            402,
            err_body("insufficient balance"),
            Duration::from_secs(120),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 402, "got {}: {}", err.status(), err.message());
    let retry = err.retry_after_secs().expect("stated wait advertised");
    assert!((110..=120).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn generic_503_stated_wait_survives_terminal() {
    // A 503 that stated a wait keeps it on the terminal
    // AllUnavailable instead of dropping it.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::JsonRetryAfter(
            503,
            err_body("overloaded"),
            Duration::from_secs(45),
        )],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503);
    let retry = err.retry_after_secs().expect("stated wait advertised");
    assert!((35..=45).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn terminal_504_preserves_upstream_retry_after() {
    // Wave 48 audit: a 504 that stated a wait lost it at the
    // terminal verdict (`RouterError::Timeout` carried no
    // retry-after), unlike the 429/402/503 arms wave 46 fixed.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::JsonRetryAfter(
            504,
            err_body("gateway timeout, retry later"),
            Duration::from_secs(90),
        )],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 504, "got {}: {}", err.status(), err.message());
    let retry = err.retry_after_secs().expect("stated wait advertised");
    assert!((80..=90).contains(&retry), "retry-after {retry}");
}

#[test]
fn require_parameters_mirror_and_effort_alias() {
    // Wave 48 audit: the require_parameters mirror must match
    // the converters it claims to mirror, and the effort judge
    // must canonicalize the `max` alias like coercion does
    // (a candidate stating `xhigh` honors `max`).
    use super::{explicit_effort, response_format_inexpressible};
    use vibe_router_core::WireFormat;
    let schema_string = serde_json::json!({
        "response_format": {"type": "json_schema",
                            "json_schema": {"schema": "object"}},
    });
    for format in [
        WireFormat::Anthropic,
        WireFormat::Gemini,
        WireFormat::Ollama,
    ] {
        assert!(
            response_format_inexpressible(&schema_string, Some(format)),
            "{format:?} cannot express a non-object schema"
        );
    }
    let unknown_type = serde_json::json!({"response_format": {"type": "yaml"}});
    for format in [
        WireFormat::Anthropic,
        WireFormat::Gemini,
        WireFormat::Ollama,
    ] {
        assert!(
            response_format_inexpressible(&unknown_type, Some(format)),
            "{format:?} cannot express an unknown response_format type"
        );
    }
    let schema_object = serde_json::json!({
        "response_format": {"type": "json_schema",
                            "json_schema": {"schema": {"type": "object"}}},
    });
    for format in [
        WireFormat::Anthropic,
        WireFormat::Gemini,
        WireFormat::Ollama,
    ] {
        assert!(!response_format_inexpressible(&schema_object, Some(format)));
    }
    assert_eq!(
        explicit_effort(&serde_json::json!({"reasoning_effort": " Max "})).as_deref(),
        Some("xhigh")
    );
    assert_eq!(
        explicit_effort(&serde_json::json!({"reasoning": {"effort": "max"}})).as_deref(),
        Some("xhigh")
    );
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

#[test]
fn upstream_error_credentials_scrubbed_wave89() {
    // Wave 89 batch A: the extracted message reaches the
    // client and the logs; an upstream echoing the key in
    // its refusal relayed it verbatim. Quota wording (the
    // classifier's evidence) survives.
    let key = format!("sk-{}", "abc123_def456-ghi789_jkl012-mno345");
    let body = serde_json::json!({"error": {
        "message": format!("quota exceeded for key {key}")}});
    assert_eq!(
        super::extract_error_message(&body, 429),
        "quota exceeded for key [redacted]"
    );
    // The compact-rendering fallback scrubs too.
    let body = serde_json::json!({"detail": "Bearer abc123.def456-ghi789"});
    let msg = super::extract_error_message(&body, 401);
    assert!(!msg.contains("abc123"), "{msg}");
    assert!(msg.contains("[redacted]"), "{msg}");
}

#[test]
fn error_code_rides_alongside_message_for_classifier() {
    // Providers that state the fault only in error.code: the
    // classifier must see it (invalid-model 400 failover), and
    // code-shaped bounds keep garbage/markup out of the detail.
    let body = serde_json::json!({"error": {
        "message": "request failed", "code": "model_not_found"}});
    assert_eq!(
        super::extract_error_message(&body, 400),
        "request failed (code: model_not_found)"
    );
    // Already in the message: not duplicated.
    let body = serde_json::json!({"error": {
        "message": "model_not_found: gone", "code": "model_not_found"}});
    assert_eq!(
        super::extract_error_message(&body, 400),
        "model_not_found: gone"
    );
    // Non-code-shaped values are dropped, message untouched.
    for code in ["<script>alert(1)</script>", "has spaces", ""] {
        let body = serde_json::json!({"error": {
            "message": "bad params", "code": code}});
        assert_eq!(super::extract_error_message(&body, 400), "bad params");
    }
    // Numeric codes are not stringified into the detail.
    let body = serde_json::json!({"error": {"message": "bad", "code": 400}});
    assert_eq!(super::extract_error_message(&body, 400), "bad");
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
                retry_after: None,
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
                rotation_exhausted: false,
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

// -- RPM accounting: refund on no-contact, charge per send -----------------

fn rpm_health(limit: u32, models: &[&str]) -> Arc<vibe_router_health::HealthState> {
    let health = Arc::new(vibe_router_health::HealthState::default());
    for m in models {
        health.set_rpm(m, limit, 100);
    }
    health
}

fn rpm_used(health: &vibe_router_health::HealthState, model: &str) -> u32 {
    health
        .snapshot()
        .into_iter()
        .find(|s| s.model == model)
        .map_or(0, |s| s.rpm_used)
}

#[tokio::test]
async fn local_refusal_refunds_the_rpm_slot() {
    // Vanished provider / SSRF block / missing secret: reserved,
    // never sent, must not be charged. Limit 1: after the local
    // refusal the slot is bookable again.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Local("provider vanished".into())],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let health = rpm_health(1, &["a/x"]);
    let r = health_router(chains, scripts, health.clone());
    let body = serde_json::json!({"model": "chain", "messages": []});
    assert_eq!(r.route(body).await.unwrap().provider, "b");
    assert_eq!(rpm_used(&health, "a/x"), 0, "never sent, never charged");
    assert!(health.reserve("a/x").is_ready(), "slot refunded");
}

#[tokio::test]
async fn same_candidate_retry_charges_per_send() {
    // 502 (retryable) then 200: two upstream sends, two slots.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("x")),
        ],
    );
    let health = rpm_health(2, &["a/x"]);
    let r = health_router(chains, scripts, health.clone());
    let body = serde_json::json!({"model": "chain", "messages": []});
    assert_eq!(r.route(body).await.unwrap().provider, "a");
    assert_eq!(rpm_used(&health, "a/x"), 2, "one charge per actual send");
}

#[tokio::test]
async fn retry_refused_when_rpm_window_is_full() {
    // Limit 1: the first send books the window; the retry would
    // be an uncharged second send, so it must not happen — the
    // contacted 502 verdict stands.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("x")),
        ],
    );
    let health = rpm_health(1, &["a/x"]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503, "contacted verdict stands: {err:?}");
    assert!(err.message().contains("upstream 502"), "{}", err.message());
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "no uncharged retry"
    );
    assert_eq!(rpm_used(&health, "a/x"), 1);
    assert_eq!(
        err.retry_after_secs(),
        Some(60),
        "full window reopen is advertised (ceiled)"
    );
}

#[tokio::test]
async fn all_keys_cooling_waits_for_reopen_and_retries() {
    // The transport reports the earliest key reopen; the driver
    // waits for it inside the budget and retries the same
    // candidate instead of a bare 503.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(50)),
            Script::Json(200, ok_body("x")),
        ],
    );
    let health = rpm_health(1, &["a/x"]);
    let r = health_router(chains, scripts, health.clone());
    let body = serde_json::json!({"model": "chain", "messages": []});
    assert_eq!(r.route(body).await.unwrap().provider, "a");
    assert_eq!(
        rpm_used(&health, "a/x"),
        1,
        "first booking refunded, retry charged once"
    );
}

#[tokio::test]
async fn all_keys_cooling_terminal_is_503_with_retry_after() {
    // Reopen beyond the request budget: no wait, but the 503
    // carries an honest Retry-After and the slot is refunded.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::LocalCooling(Duration::from_secs(30))],
    );
    let health = rpm_health(1, &["a/x"]);
    let r = health_router(chains, scripts, health.clone());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503, "{}", err.message());
    let retry = err.retry_after_secs().expect("earliest reopen advertised");
    assert!((29..=30).contains(&retry), "retry-after {retry}");
    assert_eq!(rpm_used(&health, "a/x"), 0, "never sent, never charged");
}

#[tokio::test]
async fn malformed_member_does_not_suppress_the_wait_pass() {
    // A malformed stored member is not a contacted attempt: the
    // genuinely blocked member behind it still gets its
    // wait-and-retry.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["malformed".to_string(), "a/x".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(50)),
            Script::Json(200, ok_body("x")),
        ],
    );
    let health = Arc::new(vibe_router_health::HealthState::default());
    let r = health_router(chains, scripts, health);
    let body = serde_json::json!({"model": "chain", "messages": []});
    assert_eq!(r.route(body).await.unwrap().provider, "a");
}

#[tokio::test]
async fn duplicate_member_is_attempted_and_charged_once() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/x".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    let health = rpm_health(10, &["a/x"]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    assert!(r.route(body).await.is_err());
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1, "one attempt");
    assert_eq!(rpm_used(&health, "a/x"), 1, "one charge");
}

#[test]
fn retry_after_seconds_ceil_not_floor() {
    // 59.9s must advertise 60: flooring invites a retry into
    // the still-closed window.
    let t = std::time::Instant::now() + Duration::from_millis(59_900);
    assert_eq!(super::secs_until(t), 60);
    let t = std::time::Instant::now() + Duration::from_millis(100);
    assert_eq!(super::secs_until(t), 1, "never zero");
}

#[tokio::test]
async fn latency_ordering_demotes_known_unhealthy_candidates() {
    // a/x is fast but fails 60% of the time on 20 samples: a
    // fast p50 must not promote it over healthy b/y (mirrors
    // the assignment chat ranking's success_ok demotion).
    let mut stats = HashMap::new();
    stats.insert(
        "a/x".to_string(),
        MeasuredStats {
            success_rate: 0.4,
            latency_p50_ms: Some(10),
            samples: 20,
            success_samples: 8,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        },
    );
    stats.insert("b/y".to_string(), measured(900, 10));
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "known-bad demoted below healthy");

    // Below the sample floor the rate is anecdote: a/x with a
    // 0.4 rate on 4 total samples (but 5 success samples is
    // impossible there, so use success_samples=5, samples=5,
    // rate 0.4 -> demotes; the anecdote case is samples<5 with
    // success_samples>=5, which cannot occur from real
    // aggregates) — instead verify rate exactly 0.5 is not
    // demoted (the rule is strictly below).
    let mut stats = HashMap::new();
    stats.insert(
        "a/x".to_string(),
        MeasuredStats {
            success_rate: 0.5,
            latency_p50_ms: Some(10),
            samples: 10,
            success_samples: 5,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        },
    );
    stats.insert("b/y".to_string(), measured(900, 10));
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a", "0.5 is not below 0.5");
}

#[tokio::test]
async fn cancelled_route_refunds_the_rpm_slot() {
    // Client disconnect / task abort mid-execute: the guard
    // drops with the future and refunds the booking instead of
    // leaking it for the rest of the window.
    struct SlowUpstream;
    #[async_trait::async_trait]
    impl UpstreamClient for SlowUpstream {
        async fn execute(&self, _req: UpstreamRequest) -> UpstreamResponse {
            tokio::time::sleep(Duration::from_secs(60)).await;
            unreachable!("aborted long before this")
        }
    }
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let health = rpm_health(1, &["a/x"]);
    let router = Arc::new(Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(TestClassifier),
        Arc::new(SlowUpstream),
        quick_policy(),
    ));
    let task = {
        let router = router.clone();
        tokio::spawn(async move {
            router
                .route(serde_json::json!({"model": "chain", "messages": []}))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rpm_used(&health, "a/x"), 1, "slot booked while in flight");
    task.abort();
    let _ = task.await;
    assert_eq!(rpm_used(&health, "a/x"), 0, "cancellation refunds");
    assert!(health.reserve("a/x").is_ready());
}

// -- dispatch-time contact + blocked-wait cap (wave 6 batch 1) -------------

fn health_router_policy(
    chains: HashMap<String, Vec<String>>,
    scripts: HashMap<String, Vec<Script>>,
    health: Arc<vibe_router_health::HealthState>,
    policy: Policy,
) -> Router<MapRegistry, vibe_router_health::HealthState, TestClassifier, ScriptedUpstream> {
    Router::new(
        Arc::new(MapRegistry::new(chains)),
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        policy,
    )
}

#[tokio::test]
async fn cancelled_after_dispatch_does_not_refund_the_rpm_slot() {
    // Regression (HIGH): the guard used to refund on any
    // cancellation, including after the send had dispatched —
    // disconnect-after-send bypassed the per-model RPM limit.
    // The transport marks the contact signal at dispatch; a
    // cancellation after that must keep the charge. (The
    // pre-dispatch twin is `cancelled_route_refunds_the_rpm_slot`.)
    struct DispatchedSlowUpstream;
    #[async_trait::async_trait]
    impl UpstreamClient for DispatchedSlowUpstream {
        async fn execute(&self, req: UpstreamRequest) -> UpstreamResponse {
            req.contact.mark_contacted();
            tokio::time::sleep(Duration::from_secs(60)).await;
            unreachable!("aborted long before this")
        }
    }
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let health = rpm_health(1, &["a/x"]);
    let router = Arc::new(Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(TestClassifier),
        Arc::new(DispatchedSlowUpstream),
        quick_policy(),
    ));
    let task = {
        let router = router.clone();
        tokio::spawn(async move {
            router
                .route(serde_json::json!({"model": "chain", "messages": []}))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rpm_used(&health, "a/x"), 1, "slot booked while in flight");
    task.abort();
    let _ = task.await;
    assert_eq!(
        rpm_used(&health, "a/x"),
        1,
        "dispatched send keeps its charge after disconnect"
    );
    assert!(
        !health.reserve("a/x").is_ready(),
        "window stays full: no RPM bypass via disconnect"
    );
}

#[tokio::test]
async fn all_blocked_beyond_cap_fails_fast_503_with_retry_after() {
    // Soak pathology: healthy member transient-cools 30s while
    // the other is in backoff; the old code slept inside the
    // request up to the full budget. Beyond the cap it must
    // fail fast with the terminal 503 + Retry-After.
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
    let policy = Policy {
        request_budget: Duration::from_secs(60),
        max_blocked_wait: Duration::from_millis(100),
        ..Policy::default()
    };
    let r = health_router_policy(chains, HashMap::new(), health, policy);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let started = std::time::Instant::now();
    let err = r.route(body).await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "fails fast, does not sleep out the cooldown: {:?}",
        started.elapsed()
    );
    assert_eq!(err.status(), 503, "cooling chain: {}", err.message());
    let retry = err.retry_after_secs().expect("known reopen is advertised");
    assert!((1..=30).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn all_rate_limited_beyond_cap_fails_fast_429_with_retry_after() {
    let health = Arc::new(vibe_router_health::HealthState::default());
    health.set_rpm("a/x", 1, 100);
    assert!(health.reserve("a/x").is_ready(), "consume the only slot");
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let policy = Policy {
        request_budget: Duration::from_secs(60),
        max_blocked_wait: Duration::from_millis(100),
        ..Policy::default()
    };
    let r = health_router_policy(chains, HashMap::new(), health, policy);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let started = std::time::Instant::now();
    let err = r.route(body).await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "fails fast instead of sleeping to the window reopen"
    );
    assert_eq!(err.status(), 429, "rate-limited chain: {}", err.message());
    let retry = err.retry_after_secs().expect("window reopen advertised");
    assert!((1..=60).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn all_blocked_within_cap_waits_and_retries() {
    // Reopen inside the cap: the wait-and-retry still happens.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_millis(150),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    let policy = Policy {
        request_budget: Duration::from_secs(5),
        max_blocked_wait: Duration::from_secs(2),
        ..Policy::default()
    };
    let r = health_router_policy(chains, scripts, health, policy);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let started = std::time::Instant::now();
    let routed = r.route(body).await.expect("waits for reopen, then serves");
    assert_eq!(routed.provider, "a");
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "actually waited for the cooldown: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn max_blocked_wait_zero_never_waits() {
    // 0 = never wait, even for a reopen that would succeed.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_millis(150),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    let policy = Policy {
        request_budget: Duration::from_secs(5),
        max_blocked_wait: Duration::ZERO,
        ..Policy::default()
    };
    let r = health_router_policy(chains, scripts, health, policy);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503, "no wait at cap 0: {}", err.message());
    assert!(err.retry_after_secs().is_some(), "reopen still advertised");
}

#[tokio::test]
async fn blocked_reopen_beyond_budget_is_503_not_upstream_504() {
    // Even with a generous cap, a reopen beyond the request
    // budget fails fast as the blocked 503 + Retry-After —
    // nothing was contacted, so it is not an upstream timeout.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let policy = Policy {
        request_budget: Duration::from_secs(5),
        max_blocked_wait: Duration::from_secs(60),
        ..Policy::default()
    };
    let r = health_router_policy(chains, HashMap::new(), health, policy);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let started = std::time::Instant::now();
    let err = r.route(body).await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2), "fails fast");
    assert_eq!(
        err.status(),
        503,
        "blocked, not timed out: {}",
        err.message()
    );
    let retry = err.retry_after_secs().expect("reopen advertised");
    assert!((1..=30).contains(&retry), "retry-after {retry}");
}

// -- wave 14 routing audit --------------------------------------------------

#[tokio::test]
async fn blocked_primary_served_by_fallback_is_not_cacheable() {
    // Primary cooling, fallback serves: fell_back_past must be
    // nonzero or the server caches the fallback answer as the
    // primary's for the whole TTL.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = health_router(chains, scripts, health);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(routed.fell_back_past, 1, "blocked primary counts");
}

#[tokio::test]
async fn all_error_finished_primary_fails_over_without_health_success() {
    // Wave 83 batch B: a 2xx whose choices all finished in
    // error (padded spelling) booked health success, never
    // failed over, and was cacheable as the primary's
    // answer. It fails over, books no success, and the
    // fallback serve is not cacheable as the primary's.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            200,
            serde_json::json!({"choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": " error ",
            }]}),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = health_router(chains, scripts, health.clone());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "error-finished primary fails over");
    assert_eq!(routed.fell_back_past, 1, "not cacheable as primary's");
    let entry = health
        .snapshot()
        .into_iter()
        .find(|e| e.model == "a/x")
        .expect("primary health entry");
    assert!(entry.last_success_at.is_none(), "no health success booked");
    assert!(entry.last_error.is_some(), "failure verdict booked");
}

#[tokio::test]
async fn capability_skipped_primary_served_by_fallback_is_not_cacheable() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let routed = r.route(tools_body()).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        routed.fell_back_past, 1,
        "capability-skipped primary counts"
    );
}

#[tokio::test]
async fn budget_skipped_primary_served_by_fallback_is_not_cacheable() {
    let (r, _upstream) = chain_router(&["a/x", "c/z", "b/y"], budget_metadata(), quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(true)));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        routed.fell_back_past, 2,
        "both budget-skipped candidates ahead of the server count"
    );
}

#[tokio::test]
async fn all_keys_cooling_wait_primary_serves_with_zero_fallbacks() {
    // Both members' keys cooling, wait pass, primary serves:
    // nothing was fallen back past, so the answer is cacheable.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(50)),
            Script::Json(200, ok_body("x")),
        ],
    );
    scripts.insert(
        "y".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(50)),
            Script::Json(200, ok_body("y")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a", "primary serves after the wait");
    assert_eq!(routed.fell_back_past, 0);
}

#[tokio::test]
async fn capability_filter_demotes_not_drops() {
    // Stated-incapable a/x is a last resort, not dropped: when
    // the capable candidate fails, a/x still gets its attempt.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let routed = r.route(tools_body()).await.unwrap();
    assert_eq!(
        routed.provider, "a",
        "demoted candidate serves as last resort"
    );
    assert_eq!(routed.fell_back_past, 1, "capable candidate failed first");
}

#[tokio::test]
async fn judge_retry_ordinal_rotates_past_second_candidate() {
    for (marker, want) in [
        (serde_json::json!(true), "b"),
        (serde_json::json!(1), "b"),
        (serde_json::json!(2), "c"),
        (serde_json::json!("2"), "c"),
    ] {
        let (r, _upstream) = chain_router(&["a/x", "b/y", "c/z"], HashMap::new(), quick_policy());
        let body = serde_json::json!({"model": "chain", "messages": [], "_vibe_retry": marker});
        let routed = r.route(body).await.unwrap();
        assert_eq!(routed.provider, want, "marker {marker}");
    }
}

#[tokio::test]
async fn mixed_blocked_terminal_retry_after_is_earliest_reopen() {
    // b/y blocked locally (all keys cooling, reopen ~5s), a/x
    // contacted and 429s: the terminal 429 must advertise the
    // earliest known reopen across blocked candidates.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["b/y".to_string(), "a/x".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "y".to_string(),
        vec![Script::LocalCooling(Duration::from_secs(5))],
    );
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(429, err_body("slow down"))],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429, "{}", err.message());
    let retry = err.retry_after_secs().expect("earliest reopen advertised");
    assert!((1..=5).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn budget_blocked_mixed_chain_retry_after_is_earliest_reopen() {
    // Budget trips between route start and the first attempt:
    // paid a/x is budget-blocked, free b/y is cooling ~30s. The
    // budget error's Retry-After is the cooling reopen (when a
    // free candidate can serve), not next UTC midnight.
    use std::sync::atomic::AtomicUsize as Counter;
    struct TripBudget(Counter);
    impl BudgetGate for TripBudget {
        fn over_budget(&self) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst) > 0
        }
    }
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(false)));
    metadata.insert("b/y".to_string(), (None, None, Some(true)));
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let r = Router::new(
        registry,
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(HashMap::new())),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(TripBudget(Counter::new(0))));
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.code(), "daily_budget_exceeded", "{}", err.message());
    let retry = err.retry_after_secs().expect("reopen advertised");
    assert!(
        (1..=30).contains(&retry),
        "retry-after {retry}, not midnight"
    );
}

#[tokio::test]
async fn wait_pass_retries_immediately_when_reopen_already_elapsed() {
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::LocalCooling(Duration::ZERO),
            Script::Json(200, ok_body("x")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(routed.fell_back_past, 0);
}

#[tokio::test]
async fn wait_pass_keeps_waiting_for_staggered_reopens_within_cap() {
    // a reopens at +50ms but its keys are still cooling for
    // another 50ms; b's reopen moves closer. One wait is not
    // enough: keep waiting (within the cap) until a serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(50)),
            Script::LocalCooling(Duration::from_millis(50)),
            Script::Json(200, ok_body("x")),
        ],
    );
    scripts.insert(
        "y".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(500)),
            Script::LocalCooling(Duration::from_millis(10)),
            Script::Json(200, ok_body("y")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(routed.fell_back_past, 0);
}

#[tokio::test]
async fn upstream_402_surfaces_as_402_not_generic_503() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(402, err_body("payment required"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains.clone(), scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 402, "got {}: {}", err.status(), err.message());

    // 429 still outranks 402.
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(402, err_body("payment required"))],
    );
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(429, err_body("slow down"))],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 429, "got {}: {}", err.status(), err.message());
}

#[tokio::test]
async fn latency_ordering_demotes_known_bad_without_latency_evidence() {
    // Known-bad (rate < 0.5 on enough total samples) demotes
    // below unknown even with too few success samples or no p50.
    for bad in [
        MeasuredStats {
            success_rate: 0.2,
            latency_p50_ms: None,
            samples: 10,
            success_samples: 2,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        },
        MeasuredStats {
            success_rate: 0.4,
            latency_p50_ms: Some(10),
            samples: 10,
            success_samples: 4,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        },
    ] {
        let mut stats = HashMap::new();
        stats.insert("a/x".to_string(), bad);
        let r = latency_router(&["a/x", "b/y"], stats, true);
        let body = serde_json::json!({"model": "chain", "messages": []});
        let routed = r.route(body).await.unwrap();
        assert_eq!(
            routed.provider, "b",
            "known-bad a/x demoted below unknown b/y"
        );
    }
}

#[tokio::test]
async fn same_candidate_retry_rechecks_health_gate() {
    // A concurrent failure cools a/x during the retry delay:
    // the retry must not send into the cooldown; fall over.
    struct CoolingUpstream {
        health: Arc<vibe_router_health::HealthState>,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl UpstreamClient for CoolingUpstream {
        async fn execute(&self, req: UpstreamRequest) -> UpstreamResponse {
            req.contact.mark_contacted();
            if req.model == "x" {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.health.record("a/x", Outcome::fallback(503));
                    return UpstreamResponse::Json {
                        status: 502,
                        body: err_body("bad gateway"),
                        usage: None,
                        retry_after: None,
                        dropped_fields: Vec::new(),
                        served_format: None,
                        served_allow_ollama_client_options: false,
                        rotation_exhausted: false,
                    };
                }
                return UpstreamResponse::Json {
                    status: 200,
                    body: ok_body("x"),
                    usage: None,
                    retry_after: None,
                    dropped_fields: Vec::new(),
                    served_format: None,
                    served_allow_ollama_client_options: false,
                    rotation_exhausted: false,
                };
            }
            UpstreamResponse::Json {
                status: 200,
                body: ok_body("y"),
                usage: None,
                retry_after: None,
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
                rotation_exhausted: false,
            }
        }
    }
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let upstream = Arc::new(CoolingUpstream {
        health: health.clone(),
        calls: AtomicUsize::new(0),
    });
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health,
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.provider, "b",
        "retry into a fresh cooldown is refused"
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1, "a/x sent once");
}

#[tokio::test]
async fn canary_retry_is_not_blocked_by_its_own_claim() {
    // Half-open canary: peek reports the busy probe as cooling,
    // but the claim owner may still retry its own candidate.
    use vibe_router_health::{CircuitState, HealthState};
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    health.record("a/x", Outcome::fallback(500));
    health.record("a/x", Outcome::fallback(500));
    assert_eq!(health.circuit_state("a"), CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(health.circuit_state("a"), CircuitState::HalfOpen);
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("x")),
        ],
    );
    let r = health_router(chains, scripts, health);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a", "canary retry proceeds");
}

#[tokio::test]
async fn duplicate_local_cooling_member_attempted_once_per_pass() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::LocalCooling(Duration::from_secs(30))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(routed.fell_back_past, 1, "duplicate counts once");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "a/x attempted once, then b/y"
    );
}

#[tokio::test]
async fn classifier_success_on_failure_falls_over_without_panic() {
    struct SuccessClassifier;
    impl ErrorClassifier for SuccessClassifier {
        fn classify(&self, _status: u16, _body: &str, _prev: u32) -> Outcome {
            Outcome::Success
        }
        fn retry_for(&self, _status: u16) -> Option<RetryHint> {
            None
        }
    }
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(SuccessClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.provider, "b",
        "bogus Success is a fallback, not a panic"
    );
    assert!(
        !health.peek("a/x").is_ready(),
        "bogus Success must not book a success verdict for a/x"
    );
}

#[tokio::test]
async fn huge_request_budget_and_retry_delay_do_not_panic() {
    // Instant + Duration overflow must saturate, never panic.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(200, ok_body("m"))]);
    let r = router_with(
        chains,
        scripts,
        Policy {
            request_budget: Duration::from_secs(u64::MAX / 2),
            ..Policy::default()
        },
    );
    let routed = route_ok(&r).await;
    assert_eq!(routed.provider, "p");

    struct HugeDelayClassifier;
    impl ErrorClassifier for HugeDelayClassifier {
        fn classify(&self, status: u16, _body: &str, _prev: u32) -> Outcome {
            Outcome::fallback(status)
        }
        fn retry_for(&self, _status: u16) -> Option<RetryHint> {
            Some(RetryHint {
                attempts: 1,
                delay: Duration::MAX,
            })
        }
    }
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        Arc::new(NoopHealth),
        Arc::new(HugeDelayClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 503, "huge delay overruns budget, 503 stands");
}

// -- wave 26 batch A: routing/health audit regressions ----------------------

#[tokio::test]
async fn latency_ordering_does_not_repromote_capability_demoted() {
    // Audit MED-HIGH: latency ordering ran on the whole list
    // after the capability partition, so a stated-incapable
    // candidate with the fastest p50 jumped back ahead of every
    // capable one. Ordering must stay within capability tiers.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(true), None, None));
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    metadata.insert("c/z".to_string(), (Some(true), None, None));
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(10, 10));
    stats.insert("c/z".to_string(), measured(100, 10));
    let mut scripts = HashMap::new();
    for m in ["x", "y", "z"] {
        scripts.insert(m.to_string(), vec![Script::Json(200, ok_body(m))]);
    }
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_measured(stats),
    );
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
    let body = serde_json::json!({
        "model": "chain",
        "messages": [],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.provider, "c",
        "fastest capable candidate serves; demoted b/y stays last resort"
    );
    assert_eq!(routed.fell_back_past, 1, "demoted b/y stood ahead of c/z");
}

#[tokio::test]
async fn budget_expiry_during_retry_sleep_keeps_contacted_verdict() {
    // Audit MED: the deadline check at the top of the retry
    // loop overwrote a contacted 429 with a breaker-counted
    // TimedOut/504 when the budget expired during the retry
    // sleep. The contacted verdict must stand, like the
    // adjacent retry-overrun / budget / peek paths.
    struct Retry429Classifier;
    impl ErrorClassifier for Retry429Classifier {
        fn classify(&self, status: u16, _body: &str, _prev: u32) -> Outcome {
            Outcome::fallback(status)
        }
        fn retry_for(&self, status: u16) -> Option<RetryHint> {
            (status == 429).then_some(RetryHint {
                attempts: 1,
                delay: Duration::from_millis(10),
            })
        }
    }
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::Json(429, err_body("rate limit"))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        1,
        Duration::from_secs(60),
    ));
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(Retry429Classifier),
        upstream.clone(),
        Policy {
            request_budget: Duration::from_millis(40),
            ..quick_policy()
        },
    );
    // Block the single-threaded runtime while the driver is in
    // its retry sleep, so the sleep wakes after the deadline
    // (scheduler overshoot under load, made deterministic).
    tokio::spawn(async {
        std::thread::sleep(Duration::from_millis(120));
    });
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(
        err.status(),
        429,
        "contacted 429 stands, not a fabricated 504: {}",
        err.message()
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1, "no second send");
    assert_eq!(
        health.circuit_state("p"),
        vibe_router_health::CircuitState::Closed,
        "a 429 verdict is liveness, never a breaker-counted timeout"
    );
}

#[tokio::test]
async fn same_candidate_retry_claims_half_open_canary() {
    // Audit MED: the retry re-check was a non-claiming peek, so
    // when the breaker half-opened during the retry delay the
    // retry sent as an unclaimed extra probe racing the real
    // canary. Re-admission must claim the canary atomically and
    // carry the claim into the send and the verdict.
    struct Retry502Classifier;
    impl ErrorClassifier for Retry502Classifier {
        fn classify(&self, status: u16, _body: &str, _prev: u32) -> Outcome {
            Outcome::fallback(status)
        }
        fn retry_for(&self, status: u16) -> Option<RetryHint> {
            (status == 502).then_some(RetryHint {
                attempts: 1,
                delay: Duration::from_millis(90),
            })
        }
    }
    struct TripThenSucceed {
        health: Arc<vibe_router_health::HealthState>,
        calls: AtomicUsize,
        retry_claim: Mutex<Option<Option<u64>>>,
        reserve_during_retry_ready: Mutex<Option<bool>>,
    }
    #[async_trait::async_trait]
    impl UpstreamClient for TripThenSucceed {
        async fn execute(&self, req: UpstreamRequest) -> UpstreamResponse {
            req.contact.mark_contacted();
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                // Concurrent failures trip the breaker (threshold
                // 2, recovery 40ms) while this attempt is in its
                // retry delay: by retry time it is HalfOpen with
                // no probe claimed.
                self.health.record("p/m", Outcome::fallback(500));
                self.health.record("p/m", Outcome::fallback(500));
                UpstreamResponse::Json {
                    status: 502,
                    body: err_body("bad gateway"),
                    usage: None,
                    retry_after: None,
                    dropped_fields: Vec::new(),
                    served_format: None,
                    served_allow_ollama_client_options: false,
                    rotation_exhausted: false,
                }
            } else {
                *self.retry_claim.lock() = Some(req.probe_claim);
                *self.reserve_during_retry_ready.lock() =
                    Some(self.health.reserve("p/other").is_ready());
                UpstreamResponse::Json {
                    status: 200,
                    body: ok_body("m"),
                    usage: Some(Usage::reported(1, 2)),
                    retry_after: None,
                    dropped_fields: Vec::new(),
                    served_format: None,
                    served_allow_ollama_client_options: false,
                    rotation_exhausted: false,
                }
            }
        }
    }
    let health = Arc::new(vibe_router_health::HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    let upstream = Arc::new(TripThenSucceed {
        health: health.clone(),
        calls: AtomicUsize::new(0),
        retry_claim: Mutex::new(None),
        reserve_during_retry_ready: Mutex::new(None),
    });
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["p/m".to_string()]);
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        health.clone(),
        Arc::new(Retry502Classifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.expect("retry serves");
    assert_eq!(routed.provider, "p");
    assert!(
        upstream.retry_claim.lock().expect("retry ran").is_some(),
        "retry send carries the claimed canary token"
    );
    assert_eq!(
        *upstream.reserve_during_retry_ready.lock(),
        Some(false),
        "single canary: no other reserve admitted during the retry"
    );
    assert_eq!(
        health.circuit_state("p"),
        vibe_router_health::CircuitState::Closed,
        "the claimed canary's success closes the breaker"
    );
}

// -- route explanation -------------------------------------------------------

use super::{AttemptOutcomeCode, RouteExplanation, VerdictCode};
use vibe_router_core::UpstreamOperation;
use vibe_router_health::HealthView;

async fn explained<H: HealthView>(
    r: &Router<MapRegistry, H, TestClassifier, ScriptedUpstream>,
    body: serde_json::Value,
) -> (Result<Routed, RouterError>, RouteExplanation) {
    let mut explain = None;
    let routed = r
        .route_operation(body, UpstreamOperation::Chat, None, &mut explain)
        .await;
    (routed, explain.expect("sink filled on every return"))
}

fn chain_body() -> serde_json::Value {
    serde_json::json!({"model": "chain", "messages": []})
}

fn outcomes(e: &RouteExplanation) -> Vec<&'static str> {
    e.attempts.iter().map(|a| a.outcome.as_str()).collect()
}

#[tokio::test]
async fn explanation_direct_success() {
    // No chain registered: `p/m` resolves direct, combo None.
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(200, ok_body("m"))]);
    let r = router_with(HashMap::new(), scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let (routed, e) = explained(&r, body).await;
    routed.unwrap();
    assert_eq!(e.combo, None);
    assert_eq!(e.chain_len, 1);
    assert_eq!(e.served.as_deref(), Some("p/m"));
    assert_eq!(e.fell_back_past, Some(0));
    assert_eq!(e.failovers, 0);
    assert!(!e.truncated);
    assert_eq!(outcomes(&e), ["served"]);
    let a = &e.attempts[0];
    assert_eq!(a.candidate, "p/m");
    assert_eq!(a.provider.as_deref(), Some("p"));
    assert_eq!(a.model.as_deref(), Some("m"));
    assert_eq!(a.index, 0);
    assert_eq!(a.status, Some(200));
    assert!(a.contacted);
    assert_eq!(a.verdict, Some(VerdictCode::Success));
    assert_eq!(a.sends, 1);
}

#[tokio::test]
async fn explanation_stream_open_books_no_verdict() {
    // Wave 34 audit M2: a stream that merely opened must
    // not book `verdict: success` — the pump judges it when
    // it ends, and the row may still finish 502/499.
    // `outcome: served` means opened.
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Stream]);
    let r = router_with(HashMap::new(), scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": [], "stream": true});
    let (routed, e) = explained(&r, body).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["served"]);
    let a = &e.attempts[0];
    assert!(a.contacted);
    assert_eq!(a.verdict, None, "stream-open books no verdict");
    assert_eq!(a.status, None, "an opened stream states no status here");
}

#[tokio::test]
async fn explanation_failover_trail_carries_no_detail_string() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            503,
            err_body("SENTINEL-KEY https://upstream.example/secret"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap().fell_back_past, 1);
    assert_eq!(e.combo.as_deref(), Some("chain"));
    assert_eq!(e.chain_len, 2);
    assert_eq!(e.served.as_deref(), Some("b/y"));
    assert_eq!(e.fell_back_past, Some(1));
    assert_eq!(e.failovers, 1);
    assert_eq!(outcomes(&e), ["failed", "served"]);
    assert_eq!(e.attempts[0].status, Some(503));
    assert_eq!(e.attempts[0].verdict, Some(VerdictCode::Fallback));
    assert_eq!(
        e.attempts[0].cooldown_ms, None,
        "none stated, none invented"
    );
    assert!(
        !format!("{e:?}").contains("SENTINEL"),
        "explanation must never carry upstream detail: {e:?}"
    );
}

#[tokio::test]
async fn explanation_blocked_cooldown_and_rate_limited() {
    // Cooldown-blocked primary, fallback serves.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = health_router(chains.clone(), scripts.clone(), health);
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap().fell_back_past, 1);
    assert_eq!(outcomes(&e), ["blocked_cooldown", "served"]);
    let blocked = &e.attempts[0];
    assert_eq!(blocked.status, None);
    assert!(!blocked.contacted);
    assert_eq!(blocked.sends, 0);
    assert!(
        blocked
            .blocked_for_ms
            .is_some_and(|ms| ms > 0 && ms <= 30_000),
        "blocked_for_ms {:?}",
        blocked.blocked_for_ms
    );

    // Rate-limited primary (full RPM window), fallback serves.
    let health = Arc::new(vibe_router_health::HealthState::default());
    health.set_rpm("a/x", 1, 100);
    assert!(health.reserve("a/x").is_ready());
    let r = health_router(chains, scripts, health);
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["blocked_rate_limited", "served"]);
    assert!(e.attempts[0].blocked_for_ms.is_some());
}

#[tokio::test]
async fn explanation_demoted_and_budget_skipped() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let (r, _u) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let (routed, e) = explained(&r, tools_body()).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["demoted_capability", "served"]);
    assert_eq!(e.attempts[0].index, 0);
    assert_eq!(e.failovers, 1);

    let (r, _u) = chain_router(&["a/x", "c/z", "b/y"], budget_metadata(), quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(true)));
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["skipped_budget", "skipped_budget", "served"]);
    assert_eq!(e.chain_len, 3);
    assert_eq!(e.fell_back_past, Some(2));
    assert_eq!(e.failovers, 2);
}

#[tokio::test]
async fn context_filter_demotes_stated_too_small_only() {
    // a/x states a tiny window; the request estimate exceeds
    // it, so b/y (unknown window, never demoted) serves first
    // and the trail says why.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 8u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let routed = routed.unwrap();
    assert_eq!(routed.candidate.model, "b/y");
    assert_eq!(outcomes(&e), ["demoted_context", "served"]);
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);

    // All stated-too-small: original order stands (estimate
    // alone never makes routing stricter).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 8u32);
    contexts.insert("b/y".to_string(), 9u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream,
        quick_policy(),
    );
    let (routed, _e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap().candidate.model, "a/x");
}

fn overflow_router(
    chain: &[&str],
    contexts: &[(&str, u32)],
    scripts: Vec<(&str, Script)>,
    policy: Policy,
) -> (
    Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream>,
    Arc<ScriptedUpstream>,
) {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        chain.iter().map(|m| m.to_string()).collect(),
    );
    let contexts: HashMap<String, u32> =
        contexts.iter().map(|(m, w)| (m.to_string(), *w)).collect();
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let scripts: HashMap<String, Vec<Script>> = scripts
        .into_iter()
        .map(|(m, s)| (m.to_string(), vec![s]))
        .collect();
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        policy,
    );
    (r, upstream)
}

#[tokio::test]
async fn context_overflow_fails_over_to_larger_window_first() {
    // Wave 43 batch A: a/x refuses for size; the untried tail
    // reorders larger-stated-first (c/z 128k before b/y 16k,
    // even though b/y stood ahead), the stated-too-small d/w
    // is demoted with an explanation entry, and c/z serves
    // without b/y or d/w being contacted.
    let (r, upstream) = overflow_router(
        &["a/x", "b/y", "c/z", "d/w"],
        &[
            ("a/x", 8_000),
            ("b/y", 16_000),
            ("c/z", 128_000),
            ("d/w", 4_000),
        ],
        vec![
            (
                "x",
                Script::Json(
                    400,
                    err_body("prompt is too long: 9000 tokens > 8000 maximum"),
                ),
            ),
            ("y", Script::Json(200, ok_body("y"))),
            ("z", Script::Json(200, ok_body("z"))),
            ("w", Script::Json(200, ok_body("w"))),
        ],
        quick_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let routed = routed.unwrap();
    assert_eq!(routed.candidate.model, "c/z");
    assert_eq!(
        outcomes(&e),
        ["context_overflow", "demoted_context", "served"]
    );
    assert_eq!(e.attempts[0].status, Some(400));
    assert_eq!(e.attempts[0].verdict, Some(VerdictCode::ContextOverflow));
    assert_eq!(e.attempts[1].candidate, "d/w");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn context_overflow_terminal_without_larger_window() {
    // No larger (or unknown) window remains — equal and
    // smaller stated windows are already ruled out by the
    // overflow evidence, so the honest terminal 400 answers
    // immediately instead of burning attempts on them.
    let (r, upstream) = overflow_router(
        &["a/x", "b/y", "c/z"],
        &[("a/x", 128_000), ("b/y", 8_000), ("c/z", 128_000)],
        vec![
            (
                "x",
                Script::Json(
                    400,
                    err_body("prompt is too long: 200000 tokens > 128000 maximum"),
                ),
            ),
            ("y", Script::Json(200, ok_body("y"))),
            ("z", Script::Json(200, ok_body("z"))),
        ],
        quick_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let err = routed.unwrap_err();
    assert_eq!(err.status(), 400);
    assert_eq!(
        err.message(),
        "prompt is too long: 200000 tokens > 128000 maximum"
    );
    assert_eq!(outcomes(&e), ["context_overflow"]);
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn context_overflow_unknown_window_tried_and_floor_holds() {
    // An unknown window may be larger, so b/y is tried after
    // a/x overflows; when b/y overflows too, the proven floor
    // (a/x's stated 128k) still rules out c/z's stated 8k —
    // terminal 400, c/z never contacted.
    let (r, upstream) = overflow_router(
        &["a/x", "b/y", "c/z"],
        &[("a/x", 128_000), ("c/z", 8_000)],
        vec![
            (
                "x",
                Script::Json(400, err_body("prompt is too long: 200000 > 128000")),
            ),
            (
                "y",
                Script::Json(400, err_body("prompt is too long: 200000 > 100000")),
            ),
            ("z", Script::Json(200, ok_body("z"))),
        ],
        quick_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let err = routed.unwrap_err();
    assert_eq!(err.status(), 400);
    assert_eq!(err.message(), "prompt is too long: 200000 > 100000");
    assert_eq!(
        outcomes(&e),
        ["context_overflow", "demoted_context", "context_overflow"]
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn context_overflow_bounded_by_attempt_cap() {
    // Each overflow would prefer the next larger window, but
    // the existing attempt cap bounds the walk exactly as it
    // bounds any other failover. c/z's window is unknown, so
    // it remains a candidate after both overflows — only the
    // cap stops the walk.
    let (r, upstream) = overflow_router(
        &["a/x", "b/y", "c/z"],
        &[("a/x", 8_000), ("b/y", 128_000)],
        vec![
            (
                "x",
                Script::Json(400, err_body("prompt is too long: 9 > 8")),
            ),
            (
                "y",
                Script::Json(400, err_body("prompt is too long: 200000 > 128000")),
            ),
            ("z", Script::Json(200, ok_body("z"))),
        ],
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let err = routed.unwrap_err();
    assert_eq!(err.status(), 400);
    assert!(
        err.message().contains("attempt cap 2 reached"),
        "{}",
        err.message()
    );
    assert_eq!(
        outcomes(&e),
        [
            "context_overflow",
            "context_overflow",
            "not_tried_attempt_cap"
        ]
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn latency_and_affinity_do_not_repromote_context_demoted() {
    // Wave 43 audit: latency ordering and affinity promotion
    // respected the capability tier but not the context
    // tier, so a fast / pinned stated-too-small candidate
    // jumped back ahead of every fit, undoing the demotion.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 8u32);
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(10, 10));
    stats.insert("b/y".to_string(), measured(900, 10));
    stats.insert("c/z".to_string(), measured(100, 10));
    let mut scripts = HashMap::new();
    for m in ["x", "y", "z"] {
        scripts.insert(m.to_string(), vec![Script::Json(200, ok_body(m))]);
    }
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_contexts(contexts)
            .with_measured(stats),
    );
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
    let routed = r.route(chain_body()).await.unwrap();
    assert_eq!(
        routed.candidate.model, "c/z",
        "fastest fit serves; context-demoted a/x stays last resort"
    );

    // Affinity: pin c/z is stated-too-small for this
    // request; the fit a/x serves, the pin reports blocked
    // and is kept for smaller requests.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("b/y".to_string(), 8u32);
    contexts.insert("c/z".to_string(), 9u32);
    let mut scripts = HashMap::new();
    for m in ["x", "y", "z"] {
        scripts.insert(m.to_string(), vec![Script::Json(200, ok_body(m))]);
    }
    let store = affinity_store_with(Some("c/z"));
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    )
    .with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "fit tier serves before the pin");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("c/z"),
        "context-demoted pin is kept, not overwritten"
    );
}

#[tokio::test]
async fn provider_order_not_overridden_by_latency_or_affinity() {
    // Wave 46 audit: the preference gate reordered the chain,
    // then latency ordering and affinity promotion reordered
    // it again — an explicit client `provider.order` was
    // silently defeated by operator heuristics. Order rank is
    // a segment boundary like the demotion tiers: latency and
    // affinity move candidates only inside their rank segment.
    let pref = |order: &[&str]| {
        vibe_router_core::ProviderPreference {
            order: order.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
        .canonical()
    };
    // Latency: a is fastest, but the client ordered b first.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(10, 10));
    stats.insert("b/y".to_string(), measured(900, 10));
    stats.insert("c/z".to_string(), measured(100, 10));
    let mut scripts = HashMap::new();
    for m in ["x", "y", "z"] {
        scripts.insert(m.to_string(), vec![Script::Json(200, ok_body(m))]);
    }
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
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref(&["b", "a"]));
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.candidate.model, "b/y",
        "explicit order beats latency ordering"
    );

    // Affinity: pin c/z is unlisted; ordered a serves, the
    // pin reports blocked and is kept.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut scripts = HashMap::new();
    for m in ["x", "y", "z"] {
        scripts.insert(m.to_string(), vec![Script::Json(200, ok_body(m))]);
    }
    let store = affinity_store_with(Some("c/z"));
    let r = router_with(chains, scripts, quick_policy()).with_affinity_store(store.clone());
    let mut body = affinity_body("chain");
    body["_vibe_provider_pref"] = serde_json::Value::String(pref(&["a", "b"]));
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "explicit order beats the pin");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("c/z"),
        "order-blocked pin is kept, not overwritten"
    );
}

#[tokio::test]
async fn context_estimate_counts_media_payload_by_allowance() {
    // Wave 43 audit: a base64 image counted at bytes/3
    // inflated the estimate past ordinary stated windows,
    // demoting them behind unknown windows on vision
    // requests. The payload counts a flat media allowance.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 8_000u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this?"},
            {"type": "image_url", "image_url": {
                "url": format!("data:image/png;base64,{}", "A".repeat(90_000))}},
        ]}],
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.candidate.model, "a/x",
        "stated 8k window fits the media allowance estimate"
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn context_overflow_blocked_larger_before_still_tries_tail() {
    // Wave 43 audit: a larger window blocked *ahead* of the
    // overflowing candidate did not count as remaining, so
    // the chain answered terminal 400 without the demoted
    // tail's last-resort attempt the same chain would get
    // with the blocked candidate behind.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["b/y".to_string(), "a/x".to_string(), "c/z".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("b/y".to_string(), 128_000u32);
    contexts.insert("a/x".to_string(), 8_000u32);
    contexts.insert("c/z".to_string(), 4_000u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("prompt is too long: 9000 tokens > 8000 maximum"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        health,
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let (routed, e) = explained(&r, chain_body()).await;
    let routed = routed.unwrap();
    assert_eq!(routed.candidate.model, "c/z");
    assert_eq!(
        outcomes(&e),
        [
            "blocked_cooldown",
            "context_overflow",
            "demoted_context",
            "served"
        ]
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn budget_gate_persisted_nonzero_rate_is_not_free() {
    // Wave 42 audit: stated-free + nonzero persisted rate
    // meter-bills, so over-budget it is skipped like paid.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("b/y".to_string(), (None, None, Some(true)));
    let mut persisted = HashMap::new();
    persisted.insert(
        "a/x".to_string(),
        vibe_router_core::PersistedRate {
            prompt_micros: 100,
            completion_micros: 100,
            cache_read_micros: None,
            cache_creation_micros: None,
            ..Default::default()
        },
    );
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_metadata(metadata)
            .with_persisted(persisted),
    );
    let mut scripts = HashMap::new();
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap().candidate.model, "b/y");
    assert_eq!(outcomes(&e), ["skipped_budget", "served"]);
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn explanation_budget_gate_early_return() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(false)));
    metadata.insert("c/z".to_string(), (None, None, None));
    let (r, _u) = chain_router(&["a/x", "c/z"], metadata, quick_policy());
    let r = r.with_budget_gate(Arc::new(FixedBudget(true)));
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap_err().status(), 429);
    assert_eq!(outcomes(&e), ["skipped_budget", "skipped_budget"]);
    assert_eq!(e.served, None);
    assert_eq!(e.fell_back_past, None);
    assert_eq!(e.failovers, 1);
}

#[tokio::test]
async fn explanation_malformed_member() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["bogus".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["malformed", "served"]);
    assert_eq!(e.attempts[0].candidate, "bogus");
    assert_eq!(e.attempts[0].provider, None);
    assert_eq!(e.attempts[0].model, None);
    assert_eq!(e.attempts[0].status, Some(404));
    assert!(!e.attempts[0].contacted);
    assert_eq!(e.failovers, 1);
}

#[tokio::test]
async fn explanation_attempt_cap_and_deadline_remainders() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let policy = Policy {
        max_attempts: 1,
        ..quick_policy()
    };
    let r = router_with(chains.clone(), scripts.clone(), policy);
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap_err();
    assert_eq!(
        outcomes(&e),
        ["failed", "not_tried_attempt_cap", "not_tried_attempt_cap"]
    );
    assert_eq!(e.attempts[1].status, None);
    assert_eq!(e.attempts[1].sends, 0);
    assert_eq!(e.failovers, 0, "the cap prevented the failover");
    assert_eq!(e.chain_len, 3);

    let policy = Policy {
        request_budget: Duration::ZERO,
        ..quick_policy()
    };
    let r = router_with(chains, scripts, policy);
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap_err().status(), 504);
    assert_eq!(
        outcomes(&e),
        [
            "not_tried_deadline",
            "not_tried_deadline",
            "not_tried_deadline"
        ]
    );
    assert_eq!(e.failovers, 0);
}

#[tokio::test]
async fn explanation_all_fail_and_client_error() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(500, err_body("boom"))]);
    let r = router_with(chains.clone(), scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap_err();
    assert_eq!(outcomes(&e), ["failed", "failed"]);
    assert_eq!(e.served, None);
    assert_eq!(e.fell_back_past, None);
    assert_eq!(e.failovers, 1, "one transition a -> b");

    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(400, err_body("bad"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap_err().status(), 400);
    assert_eq!(outcomes(&e), ["client_error"]);
    assert_eq!(e.attempts[0].status, Some(400));
    assert_eq!(e.attempts[0].verdict, Some(VerdictCode::ClientError));
    assert_eq!(e.chain_len, 2, "remainder implied by chain_len");
    assert_eq!(e.failovers, 0);
}

#[tokio::test]
async fn explanation_client_error_failovers_ignore_unreached_demoted() {
    // Wave 33 audit M3: the client-error path counted every
    // capability-demoted candidate as passed over, including
    // ones standing *behind* the terminal candidate that were
    // never reached — the success path only counts demoted
    // candidates ahead of the server. Parity: index < terminal.
    let build = |members: &[&str], demoted: &str, failing: &str| {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            members.iter().map(|m| m.to_string()).collect(),
        );
        let mut metadata = HashMap::new();
        metadata.insert(demoted.to_string(), (Some(false), None, None));
        let mut scripts = HashMap::new();
        for m in members {
            let upstream = m.split_once('/').unwrap().1;
            let script = if *m == failing {
                Script::Json(400, err_body("bad"))
            } else {
                Script::Json(200, ok_body(upstream))
            };
            scripts.insert(upstream.to_string(), vec![script]);
        }
        Router::new(
            Arc::new(MapRegistry::new(chains).with_metadata(metadata)),
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            Arc::new(ScriptedUpstream::new(scripts)),
            quick_policy(),
        )
    };

    // Capable a/x (index 0) client-errors; demoted b/y stood
    // behind it (index 1) and was never reached: 0 failovers.
    let r = build(&["a/x", "b/y"], "b/y", "a/x");
    let (routed, e) = explained(&r, tools_body()).await;
    assert_eq!(routed.unwrap_err().status(), 400);
    assert_eq!(e.failovers, 0, "unreached demoted candidate not counted");

    // Demoted a/x (index 0) stood ahead of capable b/y
    // (index 1), which client-errors: the demotion was a real
    // pass-over, exactly like the success path counts it.
    let r = build(&["a/x", "b/y"], "a/x", "b/y");
    let (routed, e) = explained(&r, tools_body()).await;
    assert_eq!(routed.unwrap_err().status(), 400);
    assert_eq!(e.failovers, 1, "demoted ahead of terminal counted");
}

#[tokio::test]
async fn explanation_retries_count_sends() {
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(502, err_body("bad gateway")),
            Script::Json(200, ok_body("x")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["served"]);
    assert_eq!(e.attempts[0].sends, 2, "retry is a second send");
}

#[tokio::test]
async fn explanation_format_mismatch_and_keys_cooling() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::FormatMismatch]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains.clone(), scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap();
    assert_eq!(outcomes(&e), ["format_mismatch", "served"]);
    assert_eq!(e.attempts[0].status, Some(400));
    assert!(!e.attempts[0].contacted);

    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::LocalCooling(Duration::from_secs(30))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap().fell_back_past, 1);
    assert_eq!(outcomes(&e), ["blocked_cooldown", "served"]);
    assert_eq!(e.attempts[0].blocked_for_ms, Some(30_000));
}

#[tokio::test]
async fn explanation_skipped_capability_side_gate() {
    let (r, _u) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    let mut explain = None;
    let routed = r
        .route_operation(
            chain_body(),
            UpstreamOperation::Embeddings,
            None,
            &mut explain,
        )
        .await;
    assert_eq!(routed.unwrap_err().status(), 404);
    let e = explain.expect("sink filled on the capability-gate return");
    assert_eq!(outcomes(&e), ["skipped_capability", "skipped_capability"]);
    assert_eq!(e.chain_len, 2);
    assert_eq!(e.failovers, 0, "ineligible members never count");
}

#[tokio::test]
async fn explanation_budget_blocked_mid_chain() {
    // Gate trips after the route-start and first-attempt checks:
    // a/x fails contacted, then paid b/y is budget-blocked.
    struct CountingBudget(std::sync::atomic::AtomicUsize);
    impl BudgetGate for CountingBudget {
        fn over_budget(&self) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst) >= 2
        }
    }
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("b/y".to_string(), (None, None, Some(false)));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    )
    .with_budget_gate(Arc::new(CountingBudget(
        std::sync::atomic::AtomicUsize::new(0),
    )));
    let (routed, e) = explained(&r, chain_body()).await;
    routed.unwrap_err();
    assert_eq!(outcomes(&e), ["failed", "budget_blocked"]);
    assert_eq!(e.attempts[1].status, Some(429));
    assert!(!e.attempts[1].contacted);
    assert_eq!(e.attempts[1].sends, 0);
    assert_eq!(e.failovers, 1);
}

#[tokio::test]
async fn explanation_truncates_trail_but_counts_stay_exact() {
    let members: Vec<String> = (0..40).map(|i| format!("bogus{i}")).collect();
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), members);
    let r = router_with(chains, HashMap::new(), quick_policy());
    let (routed, e) = explained(&r, chain_body()).await;
    assert_eq!(routed.unwrap_err().status(), 404);
    assert_eq!(e.chain_len, 40);
    assert_eq!(e.attempts.len(), super::MAX_EXPLAINED_ATTEMPTS);
    assert!(e.truncated);
    assert_eq!(e.failovers, 39, "exact despite the capped trail");
}

#[tokio::test]
async fn explanation_filled_on_early_returns() {
    let r = router_with(HashMap::new(), HashMap::new(), quick_policy());
    let (routed, e) = explained(&r, serde_json::json!({"messages": []})).await;
    assert_eq!(routed.unwrap_err().status(), 400);
    assert_eq!(e.chain_len, 0);
    assert!(e.attempts.is_empty());

    let (routed, e) = explained(&r, serde_json::json!({"model": "nope", "messages": []})).await;
    assert_eq!(routed.unwrap_err().status(), 404);
    assert_eq!(e.chain_len, 0);
    assert_eq!(e.served, None);
}

#[tokio::test]
async fn explanation_cooldown_ms_from_classifier() {
    struct CooldownClassifier;
    impl ErrorClassifier for CooldownClassifier {
        fn classify(&self, status: u16, _body: &str, _prev: u32) -> Outcome {
            Outcome::Fallback(
                vibe_router_core::Fallback::new(status).with_cooldown(Duration::from_secs(7)),
            )
        }
        fn retry_for(&self, _status: u16) -> Option<RetryHint> {
            None
        }
    }
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        Arc::new(NoopHealth),
        Arc::new(CooldownClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let mut explain = None;
    let routed = r
        .route_operation(chain_body(), UpstreamOperation::Chat, None, &mut explain)
        .await;
    routed.unwrap();
    let e = explain.unwrap();
    assert_eq!(e.attempts[0].outcome, AttemptOutcomeCode::Failed);
    assert_eq!(e.attempts[0].cooldown_ms, Some(7_000));
}

// -- cache-aware session affinity ------------------------------------------

use crate::affinity::{AffinityOutcome, AffinitySource, AffinityStore};
use vibe_router_core::UpstreamOperation as AffinityOp;

const AFF_KEY: [u8; 16] = [7; 16];

fn affinity_store_with(pin: Option<&str>) -> Arc<AffinityStore> {
    let store = Arc::new(AffinityStore::new(16));
    if let Some(pin) = pin {
        store.record(
            AFF_KEY,
            pin,
            Duration::from_secs(600),
            std::time::Instant::now(),
        );
    }
    store
}

fn affinity_body(model: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "_vibe_affinity": format!("{}:session_header:{model}", "07".repeat(16)),
    })
}

#[tokio::test]
async fn affinity_promotes_pin_to_chain_front() {
    let store = affinity_store_with(Some("b/y"));
    let (r, upstream) = chain_router(&["a/x", "b/y", "c/z"], HashMap::new(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b", "pinned member serves first");
    assert_eq!(routed.fell_back_past, 0);
    let affinity = explain.unwrap().affinity.expect("affinity engaged");
    assert_eq!(affinity.outcome, AffinityOutcome::Promoted);
    assert_eq!(affinity.source, AffinitySource::SessionHeader);
    assert_eq!(affinity.promoted_from_index, Some(1));
    assert_eq!(store.counters().promoted, 1);
    // The internal marker never reaches the upstream.
    let bodies = upstream.seen_bodies.lock();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].get("_vibe_affinity").is_none(), "{}", bodies[0]);
}

#[tokio::test]
async fn affinity_miss_records_then_hit() {
    let store = affinity_store_with(None);
    let (r, _upstream) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Miss
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "first success pins the session"
    );
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    let affinity = explain.unwrap().affinity.unwrap();
    assert_eq!(affinity.outcome, AffinityOutcome::Hit);
    assert_eq!(affinity.promoted_from_index, None);
    let counters = store.counters();
    assert_eq!(
        (counters.misses, counters.hits, counters.records),
        (1, 1, 2)
    );
}

#[tokio::test]
async fn affinity_contacted_failure_repins_to_server() {
    let store = affinity_store_with(Some("b/y"));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(503, err_body("overloaded"))],
    );
    let r = router_with(chains, scripts, quick_policy()).with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "failover after the pin failed");
    // Wave 37 audit: a contacted-and-failed pin reports
    // `failed`, never the promoted it used to claim.
    let affinity = explain.unwrap().affinity.unwrap();
    assert_eq!(affinity.outcome, AffinityOutcome::Failed);
    assert_eq!(affinity.promoted_from_index, Some(1));
    assert_eq!(store.counters().failed, 1);
    assert_eq!(store.counters().promoted, 0);
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "contacted failure overwrites the pin"
    );
}

#[tokio::test]
async fn affinity_blocked_pin_fails_over_and_keeps_pin() {
    let store = affinity_store_with(Some("b/y"));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = health_router(chains, scripts, health).with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "blocked pin fails over immediately");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("b/y"),
        "merely-blocked pin is kept, not overwritten"
    );
    assert_eq!(store.counters().blocked, 1);
}

#[tokio::test]
async fn affinity_promotes_only_within_capability_tier() {
    // a/x capable, b/y + c/z stated tool-incapable; pin c/z.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(true), None, None));
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    metadata.insert("c/z".to_string(), (Some(false), None, None));

    // Capable member serves: the demoted pin never jumps the
    // tier, reports blocked, and is kept.
    let store = affinity_store_with(Some("c/z"));
    let (r, upstream) = chain_router(&["a/x", "b/y", "c/z"], metadata.clone(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let mut body = tools_body();
    body["_vibe_affinity"] = affinity_body("chain")["_vibe_affinity"].clone();
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "capable tier still serves first");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("c/z")
    );

    // Capable member fails: the pin, promoted to the front of
    // the demoted tier, serves before the other demoted member.
    let store = affinity_store_with(Some("c/z"));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    )
    .with_affinity_store(store);
    let mut body = tools_body();
    body["_vibe_affinity"] = affinity_body("chain")["_vibe_affinity"].clone();
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "c", "pin leads its demoted tier");
    let affinity = explain.unwrap().affinity.unwrap();
    assert_eq!(affinity.outcome, AffinityOutcome::Promoted);
    assert_eq!(affinity.promoted_from_index, Some(2));
}

#[tokio::test]
async fn affinity_budget_skipped_pin_is_blocked_and_kept() {
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(false)));
    metadata.insert("b/y".to_string(), (None, None, Some(true)));
    let store = affinity_store_with(Some("a/x"));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], metadata, quick_policy());
    let r = r
        .with_budget_gate(Arc::new(FixedBudget(true)))
        .with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b", "only the known-free member may serve");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "budget-skipped pin survives the cap"
    );
}

#[tokio::test]
async fn affinity_wins_over_latency_ordering() {
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(100, 10));
    let store = affinity_store_with(Some("a/x"));
    let r = latency_router(&["a/x", "b/y"], stats, true).with_affinity_store(store);
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "warm cache beats faster cold prefill");
    let affinity = explain.unwrap().affinity.unwrap();
    assert_eq!(affinity.outcome, AffinityOutcome::Promoted);
    assert_eq!(affinity.promoted_from_index, Some(1));
}

#[tokio::test]
async fn affinity_exempts_cheap_and_tiered_ladders() {
    for ladder in ["auto/cheap", "auto/tiered"] {
        let mut stats = HashMap::new();
        stats.insert("a/x".to_string(), measured(900, 10));
        stats.insert("b/y".to_string(), measured(100, 10));
        let store = affinity_store_with(Some("b/y"));
        let r = latency_router_named(ladder, &["a/x", "b/y"], stats, true)
            .with_affinity_store(store.clone());
        let mut explain = None;
        let routed = r
            .route_operation(affinity_body(ladder), AffinityOp::Chat, None, &mut explain)
            .await
            .unwrap();
        assert_eq!(routed.provider, "a", "{ladder}: ladder order stands");
        assert!(
            explain.unwrap().affinity.is_none(),
            "{ladder}: affinity does not engage"
        );
        assert_eq!(
            store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
            Some("b/y"),
            "{ladder}: pin neither read nor overwritten"
        );
        assert_eq!(store.counters().records, 1, "only the seed record");
    }
}

#[tokio::test]
async fn affinity_direct_single_records_without_reorder() {
    let store = affinity_store_with(None);
    let (r, _upstream) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("a/x"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Miss
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x")
    );
    // Same session, direct to the other model: the pin is not
    // in this (single) chain, so it reads as a miss and the
    // success re-pins.
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("b/y"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Miss
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("b/y")
    );
}

#[tokio::test]
async fn affinity_judge_retry_turns_it_fully_off() {
    let store = affinity_store_with(Some("c/z"));
    let (r, _upstream) = chain_router(&["a/x", "b/y", "c/z"], HashMap::new(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let mut body = affinity_body("chain");
    body["_vibe_retry"] = serde_json::json!(1);
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b", "judge rotation decides, not the pin");
    assert!(explain.unwrap().affinity.is_none());
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("c/z"),
        "retry success does not re-pin"
    );
    let counters = store.counters();
    assert_eq!(
        (
            counters.hits,
            counters.promoted,
            counters.misses,
            counters.blocked
        ),
        (0, 0, 0, 0)
    );
}

#[tokio::test]
async fn affinity_no_record_on_client_error_or_total_failure() {
    // Client error on the promoted pin: chain stops, pin kept.
    let store = affinity_store_with(Some("b/y"));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(400, err_body("bad params"))],
    );
    let r = router_with(chains, scripts, quick_policy()).with_affinity_store(store.clone());
    let mut explain = None;
    let err = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap_err();
    assert_eq!(err.status(), 400);
    // Contacted and failed (client error): `failed`, and
    // with nothing served the pin is kept.
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Failed
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("b/y")
    );

    // Total failure with no pin: nothing recorded.
    let store = affinity_store_with(None);
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy()).with_affinity_store(store.clone());
    let mut explain = None;
    assert!(r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .is_err());
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Miss
    );
    assert_eq!(store.counters().entries, 0);
    assert_eq!(store.counters().records, 0);
}

#[tokio::test]
async fn affinity_pin_outside_chain_misses_and_repins() {
    let store = affinity_store_with(Some("d/w"));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Miss
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x")
    );
}

#[tokio::test]
async fn affinity_garbage_marker_and_side_operation_do_not_engage() {
    let store = affinity_store_with(Some("b/y"));
    let (r, _upstream) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    let r = r.with_affinity_store(store.clone());
    let body = serde_json::json!({
        "model": "chain", "messages": [], "_vibe_affinity": "garbage",
    });
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "unparsable marker: declared order");
    assert!(explain.unwrap().affinity.is_none());

    // Side endpoints never engage affinity (chat only).
    let mut explain = None;
    let _ = r
        .route_operation(
            affinity_body("chain"),
            AffinityOp::Embeddings,
            None,
            &mut explain,
        )
        .await;
    assert!(explain.unwrap().affinity.is_none());
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("b/y")
    );
}

// -- prefix-herding spill ----------------------------------------------

fn prefix_body(model: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "_vibe_affinity": format!("{}:prefix:{model}", "07".repeat(16)),
    })
}

fn source_body(model: &str, source: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "_vibe_affinity": format!("{}:{source}:{model}", "07".repeat(16)),
    })
}

/// Health with `pin_in_flight` attempts held open on the pin
/// (and `alt_in_flight` on the neighbour): reserves that
/// never record, exactly the herd the spill check reads.
fn loaded_health(
    pin: &str,
    pin_in_flight: u32,
    alt: Option<(&str, u32)>,
) -> Arc<vibe_router_health::HealthState> {
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    for _ in 0..pin_in_flight {
        assert!(health.reserve(pin).is_ready());
    }
    if let Some((alt, n)) = alt {
        for _ in 0..n {
            assert!(health.reserve(alt).is_ready());
        }
    }
    health
}

fn spill_router(
    members: &[&str],
    metadata: HashMap<String, StatedMetadata>,
    health: Arc<vibe_router_health::HealthState>,
    scripts: Option<HashMap<String, Vec<Script>>>,
) -> Router<MapRegistry, vibe_router_health::HealthState, TestClassifier, ScriptedUpstream> {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        members.iter().map(|m| m.to_string()).collect(),
    );
    let scripts = scripts.unwrap_or_else(|| {
        members
            .iter()
            .map(|m| {
                let upstream = m.split_once('/').unwrap().1;
                (
                    upstream.to_string(),
                    vec![Script::Json(200, ok_body(upstream))],
                )
            })
            .collect()
    });
    Router::new(
        Arc::new(MapRegistry::new(chains).with_metadata(metadata)),
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    )
}

#[tokio::test]
async fn prefix_spill_is_one_in_four_and_keeps_the_pin() {
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 8, None);
    let r = spill_router(&["a/x", "b/y"], HashMap::new(), health, None)
        .with_affinity_store(store.clone());
    // Herding persists across all five requests (the held
    // reserves never record): tickets 0 and 4 spill, 1-3
    // stay on the warm pin. Fully deterministic.
    let mut providers = Vec::new();
    let mut outcomes = Vec::new();
    for _ in 0..5 {
        let mut explain = None;
        let routed = r
            .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
            .await
            .unwrap();
        providers.push(routed.provider);
        outcomes.push(explain.unwrap().affinity.unwrap().outcome);
    }
    assert_eq!(providers, vec!["b", "a", "a", "a", "b"]);
    assert_eq!(
        outcomes,
        vec![
            AffinityOutcome::Spilled,
            AffinityOutcome::Hit,
            AffinityOutcome::Hit,
            AffinityOutcome::Hit,
            AffinityOutcome::Spilled,
        ]
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "spill serves keep the original pin"
    );
    let counters = store.counters();
    assert_eq!(counters.spilled, 2);
    assert_eq!(counters.hits, 3);
    // Seed record + three pin serves; spill serves record
    // nothing (they refresh the pin instead).
    assert_eq!(counters.records, 4);
}

#[tokio::test]
async fn explicit_session_and_cache_key_pins_never_spill() {
    for source in ["session_header", "prompt_cache_key"] {
        let store = affinity_store_with(Some("a/x"));
        let health = loaded_health("a/x", 64, None);
        let r = spill_router(&["a/x", "b/y"], HashMap::new(), health, None)
            .with_affinity_store(store.clone());
        let mut explain = None;
        let routed = r
            .route_operation(
                source_body("chain", source),
                AffinityOp::Chat,
                None,
                &mut explain,
            )
            .await
            .unwrap();
        assert_eq!(routed.provider, "a", "{source}: explicit pin never spills");
        assert_eq!(
            explain.unwrap().affinity.unwrap().outcome,
            AffinityOutcome::Hit
        );
        assert_eq!(store.counters().spilled, 0);
    }
}

#[tokio::test]
async fn prefix_spill_thresholds_are_exact() {
    // Below the in-flight floor: no spill however idle alt is.
    // At the floor but inside the ratio (8 < 2*4+4): no spill.
    // Exactly at the ratio (12 >= 2*4+4): spill.
    for (pin_load, alt_load, expect_spill) in [(7, 0, false), (8, 2, false), (12, 2, true)] {
        let store = affinity_store_with(Some("a/x"));
        let health = loaded_health("a/x", pin_load, Some(("b/y", alt_load)));
        let r = spill_router(&["a/x", "b/y"], HashMap::new(), health, None)
            .with_affinity_store(store.clone());
        let mut explain = None;
        let routed = r
            .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
            .await
            .unwrap();
        let outcome = explain.unwrap().affinity.unwrap().outcome;
        if expect_spill {
            assert_eq!(routed.provider, "b", "pin {pin_load} alt {alt_load}");
            assert_eq!(outcome, AffinityOutcome::Spilled);
        } else {
            assert_eq!(routed.provider, "a", "pin {pin_load} alt {alt_load}");
            assert_eq!(outcome, AffinityOutcome::Hit);
            assert_eq!(store.counters().spilled, 0);
        }
    }
}

#[tokio::test]
async fn prefix_spill_neighbour_must_be_eligible() {
    // Same provider behind the pin: spilling there does not
    // relieve the herd.
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 16, None);
    let r = spill_router(&["a/x", "a/y"], HashMap::new(), health, None)
        .with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(store.counters().spilled, 0);

    // Different stated free class: spill never spends past
    // a free/paid boundary.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("b/y".to_string(), (None, None, Some(false)));
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 16, None);
    let r =
        spill_router(&["a/x", "b/y"], metadata, health, None).with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "free pin does not spill to paid");
    assert_eq!(store.counters().spilled, 0);

    // Neighbour not Ready (cooling): no spill into a block.
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 16, None);
    health.record("b/y", Outcome::fallback(503));
    let r = spill_router(&["a/x", "b/y"], HashMap::new(), health, None)
        .with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(store.counters().spilled, 0);

    // Neighbour in the demoted capability tier: spill stays
    // inside the pin's tier.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(true), None, None));
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 16, None);
    let r =
        spill_router(&["a/x", "b/y"], metadata, health, None).with_affinity_store(store.clone());
    let mut body = tools_body();
    body["_vibe_affinity"] = prefix_body("chain")["_vibe_affinity"].clone();
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "no spill across the tier boundary");
    assert_eq!(store.counters().spilled, 0);
}

#[tokio::test]
async fn prefix_spill_alt_failure_falls_back_to_the_pin() {
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 8, None);
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(503, err_body("overloaded"))],
    );
    let r = spill_router(&["a/x", "b/y"], HashMap::new(), health, Some(scripts))
        .with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    // The pin was demoted exactly one position, so it is
    // the immediate fallback and serves normally: hit, not
    // spilled, and the pin records as usual.
    assert_eq!(routed.provider, "a");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Hit
    );
    assert_eq!(store.counters().spilled, 0);
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x")
    );
}

#[tokio::test]
async fn prewarm_never_spills_off_the_pin_it_warms() {
    // Regression (wave 38 audit): a pre-warm under a herding
    // prefix pin spilled to the neighbour, warming the wrong
    // candidate's prompt cache — the same reason it disables
    // judge retry. Herd + eligible neighbour + pre-warm: the
    // pin serves, no ticket is spent.
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 64, None);
    let r = spill_router(&["a/x", "b/y"], HashMap::new(), health, None)
        .with_affinity_store(store.clone());
    let mut body = prefix_body("chain");
    body["_vibe_prewarm"] = serde_json::json!(true);
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "pre-warm serves the pin it warms");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Hit
    );
    assert_eq!(store.counters().spilled, 0);
}

#[tokio::test]
async fn prefix_spill_applies_after_promotion() {
    // Pin starts behind the neighbour; promotion moves it
    // to the front, then spill demotes it one position
    // behind that same neighbour.
    let store = affinity_store_with(Some("a/x"));
    let health = loaded_health("a/x", 8, None);
    let r = spill_router(&["b/y", "a/x"], HashMap::new(), health, None)
        .with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(prefix_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    let affinity = explain.unwrap().affinity.unwrap();
    assert_eq!(affinity.outcome, AffinityOutcome::Spilled);
    assert_eq!(affinity.source, AffinitySource::Prefix);
    assert_eq!(affinity.promoted_from_index, Some(1));
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "original pin kept"
    );
}

// -- data-policy routing (wave 39 batch B) -----------------------------------

fn declared_policy(
    training: Option<bool>,
    retention: Option<vibe_router_core::Retention>,
) -> vibe_router_core::DataPolicy {
    vibe_router_core::DataPolicy {
        training,
        retention,
        ..Default::default()
    }
}

fn policy_router(
    members: &[&str],
    policies: HashMap<String, vibe_router_core::DataPolicy>,
    requirement: vibe_router_core::DataPolicyRequirement,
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
    let registry = Arc::new(MapRegistry::new(chains).with_policies(policies));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let router = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            data_policy_requirement: requirement,
            ..quick_policy()
        },
    );
    (router, upstream)
}

#[tokio::test]
async fn data_policy_gate_excludes_unknown_and_training_first() {
    use vibe_router_core::Retention;
    // a/x undeclared (unknown), b/y trains, c/z declared
    // no-train + zero retention: only c/z may serve.
    let mut policies = HashMap::new();
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(true), Some(Retention::Zero)),
    );
    policies.insert(
        "c/z".to_string(),
        declared_policy(Some(false), Some(Retention::Zero)),
    );
    let requirement = vibe_router_core::DataPolicyRequirement {
        require_no_training: true,
        max_retention: Some(Retention::Zero),
        regions: None,
    };
    let (r, upstream) = policy_router(&["a/x", "b/y", "c/z"], policies, requirement);
    let mut explain = None;
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r
        .route_operation(
            body,
            vibe_router_core::UpstreamOperation::Chat,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(routed.provider, "c");
    assert_eq!(routed.fell_back_past, 2, "excluded members count as passed");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        outcomes(&explain.unwrap()),
        ["skipped_data_policy", "skipped_data_policy", "served"]
    );
}

#[tokio::test]
async fn data_policy_empty_eligible_set_is_loud_403_with_counts() {
    use vibe_router_core::Retention;
    let mut policies = HashMap::new();
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(true), Some(Retention::Retained)),
    );
    let mut wrong_region = declared_policy(Some(false), Some(Retention::Zero));
    wrong_region.regions = Some(vec!["cn".into()]);
    policies.insert("c/z".to_string(), wrong_region);
    let requirement = vibe_router_core::DataPolicyRequirement {
        require_no_training: true,
        max_retention: Some(Retention::Zero),
        regions: Some(vec!["eu".into()]),
    };
    // a/x unknown, b/y trains, c/z wrong region.
    let (r, upstream) = policy_router(&["a/x", "b/y", "c/z"], policies, requirement);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 403);
    assert_eq!(err.code(), "data_policy");
    let message = err.message();
    assert!(
        message.contains("unknown 1, trains 1, retention 0, region 1"),
        "{message}"
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        0,
        "no silent fallback contact"
    );
}

#[tokio::test]
async fn data_policy_header_marker_tightens_but_never_loosens() {
    use vibe_router_core::Retention;
    // Operator floor: no-train only. a/x declares no-train but
    // retained; b/y declares no-train + zero. Without the
    // header a/x serves; the zdr marker excludes it.
    let mut policies = HashMap::new();
    policies.insert(
        "a/x".to_string(),
        declared_policy(Some(false), Some(Retention::Retained)),
    );
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(false), Some(Retention::Zero)),
    );
    let floor = vibe_router_core::DataPolicyRequirement {
        require_no_training: true,
        ..Default::default()
    };
    let (r, upstream) = policy_router(&["a/x", "b/y"], policies, floor);
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "floor alone admits retained");
    let routed = r
        .route(serde_json::json!({
            "model": "chain",
            "messages": [],
            "_vibe_data_policy": "retention<=zero",
        }))
        .await
        .unwrap();
    assert_eq!(routed.provider, "b", "header tightening excludes retained");
    // The marker never reaches the upstream body.
    let bodies = upstream.seen_bodies.lock();
    assert!(
        bodies.iter().all(|b| b.get("_vibe_data_policy").is_none()),
        "{bodies:?}"
    );
}

#[tokio::test]
async fn data_collection_deny_and_zdr_tighten_data_policy_gate() {
    use vibe_router_core::Retention;
    // Wave 49 batch B: `provider.data_collection: "deny"` is
    // the body spelling of `no-train`, `provider.zdr: true`
    // of `zdr` — same operator-declared gate, unknown
    // ineligible. a/x trains but retains zero; b/y no-train
    // but retained; c/z no-train + zero. No operator floor.
    let mut policies = HashMap::new();
    policies.insert(
        "a/x".to_string(),
        declared_policy(Some(true), Some(Retention::Zero)),
    );
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(false), Some(Retention::Retained)),
    );
    policies.insert(
        "c/z".to_string(),
        declared_policy(Some(false), Some(Retention::Zero)),
    );
    let (r, upstream) = policy_router(
        &["a/x", "b/y", "c/z"],
        policies,
        vibe_router_core::DataPolicyRequirement::default(),
    );
    let route_pref = |provider: serde_json::Value| {
        let r = &r;
        async move {
            let mut body = serde_json::json!({"model": "chain", "messages": []});
            body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(provider));
            r.route(body).await
        }
    };
    // deny alone: no-training required, retention uncapped.
    let routed = route_pref(serde_json::json!({"data_collection": "deny"}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "b", "deny excludes training a/x");
    // zdr alone: zero retention required, training unstated
    // as a rule — a/x serves despite training.
    let routed = route_pref(serde_json::json!({"zdr": true})).await.unwrap();
    assert_eq!(routed.provider, "a", "zdr alone states no training rule");
    // Both: only c/z satisfies both dimensions.
    let routed = route_pref(serde_json::json!({"data_collection": "deny", "zdr": true}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "c");
    // allow / zdr:false tighten nothing.
    let routed = route_pref(serde_json::json!({"data_collection": "allow", "zdr": false}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "allow/false state no restriction");
    // allow cannot loosen the header marker's no-train.
    let mut body = serde_json::json!({
        "model": "chain", "messages": [],
        "_vibe_data_policy": "no-train",
    });
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"data_collection": "allow", "zdr": false}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "allow never loosens the header");
    // The preference marker never reaches the upstream body.
    {
        let bodies = upstream.seen_bodies.lock();
        assert!(
            bodies
                .iter()
                .all(|b| b.get("_vibe_provider_pref").is_none() && b.get("provider").is_none()),
            "{bodies:?}"
        );
    }

    // Empty remainder under deny (only a training candidate,
    // plus an undeclared one): loud 403 data_policy, nobody
    // contacted — unknown is ineligible, never guessed.
    let mut policies = HashMap::new();
    policies.insert(
        "a/x".to_string(),
        declared_policy(Some(true), Some(Retention::Zero)),
    );
    let (r, upstream) = policy_router(
        &["a/x", "b/y"],
        policies,
        vibe_router_core::DataPolicyRequirement::default(),
    );
    let mut body = serde_json::json!({"model": "chain", "messages": []});
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"data_collection": "deny"})));
    let err = r.route(body).await.unwrap_err();
    assert_eq!(err.status(), 403);
    assert_eq!(err.code(), "data_policy");
    assert!(
        err.message().contains("unknown 1, trains 1"),
        "{}",
        err.message()
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);

    // allow cannot loosen the operator floor either.
    let mut policies = HashMap::new();
    policies.insert(
        "a/x".to_string(),
        declared_policy(Some(true), Some(Retention::Zero)),
    );
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(false), Some(Retention::Retained)),
    );
    let floor = vibe_router_core::DataPolicyRequirement {
        require_no_training: true,
        ..Default::default()
    };
    let (r, _upstream) = policy_router(&["a/x", "b/y"], policies, floor);
    let mut body = serde_json::json!({"model": "chain", "messages": []});
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"data_collection": "allow", "zdr": false}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "allow never loosens the floor");
}

#[tokio::test]
async fn count_tokens_data_collection_deny_never_forwards_to_training() {
    use super::CountTokensOutcome;
    use vibe_router_core::Retention;
    // Wave 49 batch B: count_tokens selection tightens like
    // the generating walk — a native count sends the prompt
    // upstream, so deny must skip the training head, and an
    // empty remainder estimates locally with no contact.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut policies = HashMap::new();
    policies.insert(
        "a/x".to_string(),
        declared_policy(Some(true), Some(Retention::Zero)),
    );
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(false), Some(Retention::Zero)),
    );
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    formats.insert("b/y".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_policies(policies)
            .with_formats(formats),
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 11}))],
    );
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 42}))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hello"}],
    });
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"data_collection": "deny"}}),
    )
    .unwrap();
    let outcome = r
        .count_tokens(
            body.clone(),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            pref,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            input_tokens,
            native,
            candidate,
            ..
        } => {
            assert_eq!(candidate, "b/y", "deny skips the training head");
            assert!(native);
            assert_eq!(input_tokens, 42);
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);

    // Deny + zdr against a chain whose only candidate trains:
    // local estimate, no native forward.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut policies = HashMap::new();
    policies.insert(
        "a/x".to_string(),
        declared_policy(Some(true), Some(Retention::Zero)),
    );
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_policies(policies)
            .with_formats(formats),
    );
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["x"])));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"data_collection": "deny", "zdr": true}}),
    )
    .unwrap();
    let outcome = r
        .count_tokens(
            body,
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            pref,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted { native, .. } => {
            assert!(!native, "empty remainder estimates, never forwards");
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn count_tokens_native_forward_obeys_member_cap_wave98() {
    use super::CountTokensOutcome;
    // Wave 98 batch B: the native count forward was the one
    // upstream send outside the per-member cap — its
    // deadline was the whole request budget (180s default,
    // 60s connect), so a hung Anthropic head held an
    // advisory count for the budget while the local
    // estimate alternative sat ready. The cap must cut
    // the forward and fall back to the estimate, exactly
    // as it hastens failover to a real alternative.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_secs(2),
            200,
            serde_json::json!({"input_tokens": 42}),
        )],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_member_elapsed: Some(Duration::from_millis(50)),
            ..quick_policy()
        },
    );
    let started = std::time::Instant::now();
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "chain",
                "messages": [{"role": "user", "content": "hello"}],
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "member cap must cut the native count forward, took {:?}",
        started.elapsed()
    );
    match outcome {
        CountTokensOutcome::Counted { native, .. } => {
            assert!(!native, "cut native count estimates locally");
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

/// Wave 119 batch B: the side-endpoint capability gate
/// judged a candidate whose capability only the catalog
/// states (the gate's own message names the catalog as
/// the source) with a terminal 404 while the catalog
/// snapshot replay was still pending — the wave-118
/// deferred residual of the waves-115/116 unknown-name
/// shape. The model resolves; only its capability
/// metadata has not landed. While pending the honest
/// answer is the retryable 503 + Retry-After; once the
/// replay lands, the same unstated capability is the
/// honest terminal 404 again, with zero upstream
/// contact either way.
#[tokio::test]
async fn side_capability_gate_retryable_while_replay_pending_wave119() {
    use vibe_router_core::UpstreamOperation;
    for (pending, status, retry_after) in [(true, 503, Some(1)), (false, 404, None)] {
        let registry =
            Arc::new(MapRegistry::new(HashMap::new()).with_catalog_replay_pending(pending));
        let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let mut explain = None;
        let err = r
            .route_operation(
                serde_json::json!({"model": "a/x", "input": "hi"}),
                UpstreamOperation::Embeddings,
                None,
                &mut explain,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.status(),
            status,
            "pending={pending}: capability verdict while replay pending: {err}"
        );
        assert_eq!(
            err.retry_after_secs(),
            retry_after,
            "pending={pending}: {err}"
        );
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
    }
}

/// Wave 120 batch B (the wave-119 deferred metadata
/// verdicts): the catalog overlay only fills metadata a
/// declaration left unknown, so an unknown price and an
/// unknown free flag are exactly what the pending replay
/// may state momentarily. A price-ceiling verdict whose
/// exclusions include unknown-price candidates, and a
/// daily-budget verdict whose skipped candidates include
/// unknown-free ones, are retryable 503 while the replay
/// is pending instead of terminal 403/429. Stated
/// verdicts stay terminal even while pending (an
/// over-ceiling stated price and a stated-paid candidate
/// are never overwritten by the overlay), and both
/// verdicts return unchanged once the replay lands.
#[tokio::test]
async fn unknown_price_and_free_retryable_while_replay_pending_wave120() {
    let ceiling = vibe_router_core::PriceCeiling {
        prompt_micros: Some(1_500_000),
        completion_micros: Some(6_000_000),
    };
    // (pending, b/y stated over-ceiling, expected status)
    for (pending, stated_over, status) in
        [(true, false, 503), (true, true, 403), (false, false, 403)]
    {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let mut prices = HashMap::new();
        if stated_over {
            prices.insert("a/x".to_string(), stated_price(50_000_000, 1_000_000));
            prices.insert("b/y".to_string(), stated_price(50_000_000, 1_000_000));
        } else {
            // a/x unknown-priced, b/y over the ceiling.
            prices.insert("b/y".to_string(), stated_price(50_000_000, 1_000_000));
        }
        let registry = Arc::new(
            MapRegistry::new(chains)
                .with_prices(prices)
                .with_catalog_replay_pending(pending),
        );
        let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            Policy {
                price_ceiling: ceiling,
                ..quick_policy()
            },
        );
        let err = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .unwrap_err();
        assert_eq!(
            err.status(),
            status,
            "pending={pending} stated_over={stated_over}: price verdict: {err}"
        );
        if status == 503 {
            assert_eq!(err.retry_after_secs(), Some(1), "{err}");
        }
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
    }
    // Daily budget: unknown-free skipped candidate.
    for (pending, unknown_free, status) in
        [(true, true, 503), (true, false, 429), (false, true, 429)]
    {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "c/z".to_string()],
        );
        let mut metadata = HashMap::new();
        metadata.insert("a/x".to_string(), (None, None, Some(false)));
        metadata.insert(
            "c/z".to_string(),
            (None, None, if unknown_free { None } else { Some(false) }),
        );
        let registry = Arc::new(
            MapRegistry::new(chains)
                .with_metadata(metadata)
                .with_catalog_replay_pending(pending),
        );
        let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            quick_policy(),
        )
        .with_budget_gate(Arc::new(FixedBudget(true)));
        let err = r
            .route(serde_json::json!({"model": "chain", "messages": []}))
            .await
            .unwrap_err();
        assert_eq!(
            err.status(),
            status,
            "pending={pending} unknown_free={unknown_free}: budget verdict: {err}"
        );
        if status == 503 {
            assert_eq!(err.retry_after_secs(), Some(1), "{err}");
        }
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
    }
}

/// Wave 127 batch B: the provider-preference gate was
/// the remaining replay-pending terminal verdict. An
/// `only`/`order` slug naming a catalog provider the
/// snapshot replay has not registered yet matched no
/// candidate and answered terminal 400, and an
/// `ignore` covering every standing member answered
/// the same 400 - while the unknown model (wave 115),
/// the side-endpoint capability (wave 119), and the
/// unknown price/free verdicts (wave 120) all answer
/// retryable 503 + Retry-After while pending, because
/// the replay may register the named provider (or a
/// further chain member) momentarily. Once the replay
/// lands, the terminal 400 returns unchanged.
#[tokio::test]
async fn provider_pref_retryable_while_replay_pending_wave127() {
    for (pending, pref, status) in [
        (true, serde_json::json!({"only": ["catpub"]}), 503),
        (true, serde_json::json!({"order": ["catpub", "a"]}), 503),
        (true, serde_json::json!({"ignore": ["a", "b"]}), 503),
        (false, serde_json::json!({"only": ["catpub"]}), 400),
        (false, serde_json::json!({"ignore": ["a", "b"]}), 400),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let registry = Arc::new(MapRegistry::new(chains).with_catalog_replay_pending(pending));
        let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let mut body = serde_json::json!({"model": "chain", "messages": []});
        body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(pref.clone()));
        let err = r.route(body).await.unwrap_err();
        assert_eq!(
            err.status(),
            status,
            "pending={pending} pref={pref}: preference verdict: {err}"
        );
        if status == 503 {
            assert_eq!(err.retry_after_secs(), Some(1), "{err}");
        }
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
    }
}

/// Wave 128 batch B: the count_tokens twin of the
/// wave-127 provider-preference verdict. The generating
/// walk answers retryable 503 + Retry-After while the
/// catalog replay is pending (the named provider may
/// register momentarily), but the count head selection
/// flattened the same preference refusal to a terminal
/// 400. Once the replay lands, the 400 returns.
#[tokio::test]
async fn count_tokens_provider_pref_retryable_while_replay_pending_wave128() {
    for (pending, pref, status) in [
        (true, serde_json::json!({"only": ["catpub"]}), 503),
        (true, serde_json::json!({"order": ["catpub", "a"]}), 503),
        (true, serde_json::json!({"ignore": ["a", "b"]}), 503),
        (false, serde_json::json!({"only": ["catpub"]}), 400),
        (false, serde_json::json!({"ignore": ["a", "b"]}), 400),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let registry = Arc::new(MapRegistry::new(chains).with_catalog_replay_pending(pending));
        let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let pref = vibe_router_core::ProviderPreference::parse_body_field(
            &serde_json::json!({ "provider": pref }),
        )
        .unwrap();
        let err = r
            .count_tokens(
                serde_json::json!({"model": "chain", "messages": []}),
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                pref,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.status(),
            status,
            "pending={pending}: count preference verdict: {err}"
        );
        if status == 503 {
            assert_eq!(err.retry_after_secs(), Some(1), "{err}");
        }
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn data_policy_gate_applies_to_direct_and_side_requests() {
    use vibe_router_core::{Capability, Retention, UpstreamOperation};
    // Direct provider/model: undeclared provider under a
    // no-train floor is a 403, not a silent serve.
    let requirement = vibe_router_core::DataPolicyRequirement {
        require_no_training: true,
        ..Default::default()
    };
    let (r, upstream) = policy_router(&["a/x"], HashMap::new(), requirement.clone());
    let err = r
        .route(serde_json::json!({"model": "a/x", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "data_policy");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);

    // Side endpoint: capability-stated but policy-unknown is
    // still excluded (the policy gate runs first).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let mut capabilities = HashMap::new();
    capabilities.insert("a/x".to_string(), vec![Capability::Embeddings]);
    capabilities.insert("b/y".to_string(), vec![Capability::Embeddings]);
    let mut policies = HashMap::new();
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(false), Some(Retention::Zero)),
    );
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_policies(policies)
            .with_capabilities(capabilities),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            data_policy_requirement: requirement,
            ..quick_policy()
        },
    );
    let mut explain = None;
    let routed = r
        .route_operation(
            serde_json::json!({"model": "chain", "input": "hi"}),
            UpstreamOperation::Embeddings,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        outcomes(&explain.unwrap()),
        ["skipped_data_policy", "served"]
    );
}

#[tokio::test]
async fn data_policy_excluded_affinity_pin_is_blocked_and_kept() {
    use vibe_router_core::Retention;
    // Pin a/x (undeclared); b/y declared no-train. Under the
    // floor the pin is excluded, b/y serves, pin kept.
    let mut policies = HashMap::new();
    policies.insert(
        "b/y".to_string(),
        declared_policy(Some(false), Some(Retention::Zero)),
    );
    let requirement = vibe_router_core::DataPolicyRequirement {
        require_no_training: true,
        ..Default::default()
    };
    let (r, _upstream) = policy_router(&["a/x", "b/y"], policies, requirement);
    let store = affinity_store_with(Some("a/x"));
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "policy-excluded pin is kept, not overwritten"
    );
}

#[tokio::test]
async fn no_data_policy_requirement_keeps_todays_behaviour() {
    // Default off: undeclared providers serve exactly as before.
    let (r, _upstream) = policy_router(
        &["a/x", "b/y"],
        HashMap::new(),
        vibe_router_core::DataPolicyRequirement::default(),
    );
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(routed.fell_back_past, 0);
}

// -- price-ceiling routing (wave 40 batch B) ---------------------------------

fn stated_price(prompt: u64, completion: u64) -> (Option<vibe_router_core::PriceMicros>, bool) {
    (
        Some(vibe_router_core::PriceMicros { prompt, completion }),
        false,
    )
}

fn ceiling_router(
    members: &[&str],
    prices: HashMap<String, (Option<vibe_router_core::PriceMicros>, bool)>,
    metadata: HashMap<String, StatedMetadata>,
    ceiling: vibe_router_core::PriceCeiling,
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
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_prices(prices)
            .with_metadata(metadata),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let router = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            price_ceiling: ceiling,
            ..quick_policy()
        },
    );
    (router, upstream)
}

#[tokio::test]
async fn price_ceiling_binds_every_failover_hop_not_just_the_primary() {
    // a/x cheap but failing, b/y expensive, c/z cheap: the
    // failover hop must skip b/y (never silently escalate
    // cost) and land on c/z. d/w unknown-priced is excluded
    // too — unknown is not cheap.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "a/x".to_string(),
            "b/y".to_string(),
            "d/w".to_string(),
            "c/z".to_string(),
        ],
    );
    let mut prices = HashMap::new();
    prices.insert("a/x".to_string(), stated_price(1_000_000, 2_000_000));
    prices.insert("b/y".to_string(), stated_price(50_000_000, 50_000_000));
    prices.insert("c/z".to_string(), stated_price(1_500_000, 6_000_000));
    // d/w: no stated price.
    let registry = Arc::new(MapRegistry::new(chains).with_prices(prices));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("w".to_string(), vec![Script::Json(200, ok_body("w"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            price_ceiling: vibe_router_core::PriceCeiling {
                prompt_micros: Some(1_500_000),
                completion_micros: Some(6_000_000),
            },
            ..quick_policy()
        },
    );
    let mut explain = None;
    let routed = r
        .route_operation(
            serde_json::json!({"model": "chain", "messages": []}),
            vibe_router_core::UpstreamOperation::Chat,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(
        routed.provider, "c",
        "expensive hop skipped, cheap hop serves"
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "a/x and c/z only");
    assert_eq!(
        outcomes(&explain.unwrap()),
        [
            "skipped_price_ceiling",
            "skipped_price_ceiling",
            "failed",
            "served"
        ]
    );
}

#[tokio::test]
async fn price_ceiling_empty_eligible_set_is_loud_403_with_counts() {
    // a/x over the ceiling, b/y unknown-priced: nothing may
    // serve, no upstream is contacted, and the error names
    // the ceiling and counts exclusions by reason.
    let mut prices = HashMap::new();
    prices.insert("a/x".to_string(), stated_price(50_000_000, 1_000_000));
    let ceiling = vibe_router_core::PriceCeiling {
        prompt_micros: Some(1_500_000),
        completion_micros: Some(6_000_000),
    };
    let (r, upstream) = ceiling_router(&["a/x", "b/y"], prices, HashMap::new(), ceiling);
    let err = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 403);
    assert_eq!(err.code(), "price_ceiling");
    let message = err.message();
    assert!(
        message.contains("input <= $1.5/MTok, output <= $6/MTok"),
        "{message}"
    );
    assert!(
        message.contains("over_ceiling 1, unknown_price 1"),
        "{message}"
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        0,
        "no silent fallback contact"
    );
}

#[tokio::test]
async fn price_ceiling_marker_tightens_but_never_loosens() {
    // Operator floor input <= $2: a/x at $1.5 serves without
    // a client ceiling; a client ceiling of $1 excludes it
    // (tighten); a client ceiling of $100 cannot loosen the
    // floor to admit b/y at $50 when a/x is capped out by
    // the tighter side... b/y is over the floor either way,
    // so the $100 request still serves a/x, never b/y.
    let mut prices = HashMap::new();
    prices.insert("a/x".to_string(), stated_price(1_500_000, 1_500_000));
    prices.insert("b/y".to_string(), stated_price(50_000_000, 50_000_000));
    prices.insert("c/z".to_string(), stated_price(500_000, 500_000));
    let floor = vibe_router_core::PriceCeiling {
        prompt_micros: Some(2_000_000),
        completion_micros: None,
    };
    let (r, upstream) = ceiling_router(&["a/x", "b/y", "c/z"], prices, HashMap::new(), floor);
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "floor alone admits a/x, excludes b/y");
    let routed = r
        .route(serde_json::json!({
            "model": "chain",
            "messages": [],
            "_vibe_max_price": "input<=1000000",
        }))
        .await
        .unwrap();
    assert_eq!(routed.provider, "c", "client tightening excludes a/x too");
    let routed = r
        .route(serde_json::json!({
            "model": "chain",
            "messages": [],
            "_vibe_max_price": "input<=100000000",
        }))
        .await
        .unwrap();
    assert_eq!(
        routed.provider, "a",
        "client ceiling never loosens the floor"
    );
    // The marker never reaches the upstream body.
    let bodies = upstream.seen_bodies.lock();
    assert!(
        bodies.iter().all(|b| b.get("_vibe_max_price").is_none()),
        "{bodies:?}"
    );
}

#[tokio::test]
async fn price_ceiling_free_and_subscription_pass_zero_ceiling() {
    // Zero ceiling generalizes auto_free_only: known-free
    // (no stated price) and subscription (stated list price
    // ignored) pass; priced and unknown do not.
    let mut prices = HashMap::new();
    prices.insert("a/x".to_string(), stated_price(1, 1));
    prices.insert(
        "c/z".to_string(),
        (
            Some(vibe_router_core::PriceMicros {
                prompt: 99_000_000,
                completion: 99_000_000,
            }),
            true,
        ),
    );
    let mut metadata = HashMap::new();
    metadata.insert("b/y".to_string(), (None, None, Some(true)));
    let zero = vibe_router_core::PriceCeiling {
        prompt_micros: Some(0),
        completion_micros: Some(0),
    };
    let (r, _upstream) = ceiling_router(&["a/x", "b/y", "c/z"], prices, metadata, zero);
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(
        routed.provider, "b",
        "known-free serves under a zero ceiling"
    );
    assert_eq!(routed.fell_back_past, 1);
    // Direct subscription request under the zero ceiling.
    let routed = r
        .route(serde_json::json!({"model": "c/z", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "c", "subscription is unmetered");
}

#[tokio::test]
async fn free_only_failover_never_lands_paid() {
    // Wave 88 quota-failover verification: under a zero
    // ceiling (free-only), a quota-failed free head fails
    // over past a paid member to the next free member —
    // failover pressure never lands on a paid candidate.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut prices = HashMap::new();
    prices.insert("b/y".to_string(), stated_price(5_000_000, 5_000_000));
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (None, None, Some(true)));
    metadata.insert("c/z".to_string(), (None, None, Some(true)));
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_prices(prices)
            .with_metadata(metadata),
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(429, err_body("quota exceeded"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            price_ceiling: vibe_router_core::PriceCeiling {
                prompt_micros: Some(0),
                completion_micros: Some(0),
            },
            ..quick_policy()
        },
    );
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "c", "next free member serves");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "paid member never contacted"
    );
}

#[tokio::test]
async fn price_ceiling_gate_applies_to_direct_side_and_prewarm() {
    use vibe_router_core::{Capability, UpstreamOperation};
    let ceiling = vibe_router_core::PriceCeiling {
        prompt_micros: Some(1_000_000),
        completion_micros: None,
    };
    // Direct provider/model over the ceiling: loud 403.
    let mut prices = HashMap::new();
    prices.insert("a/x".to_string(), stated_price(5_000_000, 5_000_000));
    let (r, upstream) = ceiling_router(&["a/x"], prices, HashMap::new(), ceiling);
    let err = r
        .route(serde_json::json!({"model": "a/x", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "price_ceiling");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
    // Pre-warm over the ceiling: same gate, no contact.
    let err = r
        .route(serde_json::json!({
            "model": "a/x",
            "messages": [],
            "max_tokens": 0,
            "_vibe_prewarm": true,
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "price_ceiling");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);

    // Side endpoint: capability-stated but unknown-priced is
    // excluded; the cheap stated-price member serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut capabilities = HashMap::new();
    capabilities.insert("a/x".to_string(), vec![Capability::Embeddings]);
    capabilities.insert("b/y".to_string(), vec![Capability::Embeddings]);
    let mut prices = HashMap::new();
    prices.insert("b/y".to_string(), stated_price(500_000, 0));
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_capabilities(capabilities)
            .with_prices(prices),
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream,
        Policy {
            price_ceiling: ceiling,
            ..quick_policy()
        },
    );
    let mut explain = None;
    let routed = r
        .route_operation(
            serde_json::json!({"model": "chain", "input": "hi"}),
            UpstreamOperation::Embeddings,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(
        outcomes(&explain.unwrap()),
        ["skipped_price_ceiling", "served"]
    );
}

#[tokio::test]
async fn no_price_ceiling_keeps_todays_behaviour() {
    // Default off: unknown-priced and expensive candidates
    // serve exactly as before.
    let (r, _upstream) = ceiling_router(
        &["a/x", "b/y"],
        HashMap::new(),
        HashMap::new(),
        vibe_router_core::PriceCeiling::default(),
    );
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "a");
    assert_eq!(routed.fell_back_past, 0);
}

#[tokio::test]
async fn price_ceiling_judges_persisted_operator_rate() {
    // Wave 41 audit: a/x declares cheap but its persisted
    // rate is over the ceiling; b/y is subscription with a
    // nonzero persisted rate over the ceiling; c/z states
    // no declared price but a persisted-only price under
    // it. Only c/z may serve.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut prices = HashMap::new();
    prices.insert("a/x".to_string(), stated_price(100_000, 100_000));
    prices.insert(
        "b/y".to_string(),
        (
            Some(vibe_router_core::PriceMicros {
                prompt: 99_000_000,
                completion: 99_000_000,
            }),
            true,
        ),
    );
    let rate = |prompt: u64, completion: u64| vibe_router_core::PersistedRate {
        prompt_micros: prompt,
        completion_micros: completion,
        cache_read_micros: None,
        cache_creation_micros: None,
        ..Default::default()
    };
    let persisted = HashMap::from([
        ("a/x".to_string(), rate(2_000_000, 0)),
        ("b/y".to_string(), rate(0, 9_000_000)),
        ("c/z".to_string(), rate(1_000_000, 2_000_000)),
    ]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_prices(prices)
            .with_persisted(persisted),
    );
    let mut scripts = HashMap::new();
    for upstream in ["x", "y", "z"] {
        scripts.insert(
            upstream.to_string(),
            vec![Script::Json(200, ok_body(upstream))],
        );
    }
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            price_ceiling: vibe_router_core::PriceCeiling {
                prompt_micros: Some(1_500_000),
                completion_micros: Some(6_000_000),
            },
            ..quick_policy()
        },
    );
    let mut explain = None;
    let routed = r
        .route_operation(
            serde_json::json!({"model": "chain", "messages": []}),
            vibe_router_core::UpstreamOperation::Chat,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(routed.provider, "c", "persisted-only under-ceiling serves");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1, "c/z only");
    assert_eq!(
        outcomes(&explain.unwrap()),
        ["skipped_price_ceiling", "skipped_price_ceiling", "served"]
    );
}

// -- wave 44 audit regressions ----------------------------------------------

#[tokio::test]
async fn affinity_pin_context_overflow_keeps_pin() {
    // Wave 44 audit B1: the pin overflowed for THIS request's
    // size; it is healthy for smaller ones. Both the
    // failover-to-larger path and the terminal path must
    // report the pin blocked (kept), never contacted-failed
    // (overwritten by whoever served).
    let store = affinity_store_with(Some("a/x"));
    let (r, _upstream) = overflow_router(
        &["a/x", "b/y"],
        &[("a/x", 8_000), ("b/y", 128_000)],
        vec![
            (
                "x",
                Script::Json(400, err_body("prompt is too long: 9000 > 8000")),
            ),
            ("y", Script::Json(200, ok_body("y"))),
        ],
        quick_policy(),
    );
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let routed = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "b/y");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked,
        "overflowed pin is blocked for this size, not failed"
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x"),
        "pin kept for smaller requests"
    );

    // Terminal path: no larger window remains.
    let store = affinity_store_with(Some("a/x"));
    let (r, _upstream) = overflow_router(
        &["a/x", "b/y"],
        &[("a/x", 128_000), ("b/y", 8_000)],
        vec![
            (
                "x",
                Script::Json(400, err_body("prompt is too long: 200000 > 128000")),
            ),
            ("y", Script::Json(200, ok_body("y"))),
        ],
        quick_policy(),
    );
    let r = r.with_affinity_store(store.clone());
    let mut explain = None;
    let err = r
        .route_operation(affinity_body("chain"), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap_err();
    assert_eq!(err.status(), 400);
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked,
        "terminal overflow also keeps the pin"
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("a/x")
    );
}

#[tokio::test]
async fn context_overflow_blocked_larger_waits_or_reports_blocked() {
    // Wave 44 audit B2: a larger window blocked ahead of the
    // overflowing candidate was forgotten at the terminal —
    // the contacted overflow suppressed the wait pass and
    // the 400 masked a candidate that could serve on reopen.
    // Short block: bounded wait, then it serves.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_millis(120),
        Duration::from_secs(60),
    ));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["b/y".to_string(), "a/x".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("b/y".to_string(), 128_000u32);
    contexts.insert("a/x".to_string(), 8_000u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("prompt is too long: 9000 tokens > 8000 maximum"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        health,
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let routed = r.route(chain_body()).await.unwrap();
    assert_eq!(
        routed.candidate.model, "b/y",
        "blocked larger window serves after the bounded wait"
    );

    // Long block beyond max_blocked_wait: blocked verdict
    // with Retry-After, not the terminal overflow 400.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["b/y".to_string(), "a/x".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("b/y".to_string(), 128_000u32);
    contexts.insert("a/x".to_string(), 8_000u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            400,
            err_body("prompt is too long: 9000 tokens > 8000 maximum"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = Router::new(
        registry,
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let err = r.route(chain_body()).await.unwrap_err();
    assert_eq!(
        err.status(),
        503,
        "blocked verdict, not overflow 400: {err:?}"
    );
    assert!(
        err.retry_after_secs().is_some_and(|secs| secs > 0),
        "Retry-After to the larger window's reopen"
    );
}

#[tokio::test]
async fn context_overflow_preserves_auto_ladder_order() {
    // Wave 44 audit B3: the overflow tail reorder sorted by
    // window size, breaking the auto ladders' price/billing
    // order (a fast/expensive 128k ahead of the cheaper 16k
    // that already fits). Ladder order stands within the
    // larger-window tier.
    for ladder in ["auto", "auto/cheap", "auto/tiered"] {
        let mut chains = HashMap::new();
        chains.insert(
            ladder.to_string(),
            vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
        );
        let mut contexts = HashMap::new();
        contexts.insert("a/x".to_string(), 8_000u32);
        contexts.insert("b/y".to_string(), 16_000u32);
        contexts.insert("c/z".to_string(), 128_000u32);
        let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::Json(
                400,
                err_body("prompt is too long: 9000 tokens > 8000 maximum"),
            )],
        );
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            Arc::new(ScriptedUpstream::new(scripts)),
            quick_policy(),
        );
        let body = serde_json::json!({"model": ladder, "messages": []});
        let routed = r.route(body).await.unwrap();
        assert_eq!(
            routed.candidate.model, "b/y",
            "{ladder}: next ladder member that fits serves, not the largest window"
        );
    }
}

#[tokio::test]
async fn context_estimate_counts_nested_input_audio_by_allowance() {
    // Wave 44 audit B6: canonical input_audio nests the
    // base64 under `input_audio.data` — the allowance only
    // matched a direct `data` sibling, so audio payloads
    // counted at bytes/3 and demoted stated windows.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 8_000u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "transcribe this"},
            {"type": "input_audio", "input_audio": {
                "data": "A".repeat(90_000), "format": "wav"}},
        ]}],
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.candidate.model, "a/x",
        "stated 8k window fits the audio allowance estimate"
    );
}

#[tokio::test]
async fn vision_and_tool_history_detection_demotes_incapable() {
    // Wave 44 audit B6: verbatim Anthropic `type: image`
    // blocks and image-carrying `type: file` parts did not
    // trigger the vision filter, and tool history without a
    // `tools` array did not trigger the tools filter — a
    // stated-incapable candidate burned the first attempt.
    let run = |metadata: HashMap<String, StatedMetadata>, body: serde_json::Value| async move {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["b/y".to_string(), "a/x".to_string()],
        );
        let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
        scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            Arc::new(ScriptedUpstream::new(scripts)),
            quick_policy(),
        );
        r.route(body).await.unwrap().candidate.model
    };
    let vision_false = |model: &str| {
        let mut metadata = HashMap::new();
        metadata.insert(model.to_string(), (None, Some(false), None));
        metadata
    };
    for part in [
        serde_json::json!({"type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": "AAAA"}}),
        serde_json::json!({"type": "image", "source": {
            "type": "file", "file_id": "file_1"}}),
        serde_json::json!({"type": "file", "file": {
            "file_data": "data:image/png;base64,AAAA", "filename": "x.png"}}),
        serde_json::json!({"type": "file", "file": {
            "file_id": "file_1", "filename": "photo.jpg"}}),
    ] {
        let body = serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": [part]}],
        });
        assert_eq!(
            run(vision_false("b/y"), body).await,
            "a/x",
            "vision-incapable candidate demoted"
        );
    }
    // Tool history, no tools array declared this turn.
    let mut metadata = HashMap::new();
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    let body = serde_json::json!({
        "model": "chain",
        "messages": [
            {"role": "user", "content": "weather?"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "lookup", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
            {"role": "user", "content": "thanks"},
        ],
    });
    assert_eq!(
        run(metadata, body).await,
        "a/x",
        "tools-incapable candidate demoted on tool history"
    );
}

// -- provider.sort / require_parameters (wave 47 batch B) ------------------

fn pref_marker(provider: serde_json::Value) -> String {
    vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({ "provider": provider }),
    )
    .unwrap()
    .unwrap()
    .canonical()
}

fn priced_map(
    entries: &[(&str, u64, u64)],
) -> HashMap<String, (Option<vibe_router_core::PriceMicros>, bool)> {
    entries
        .iter()
        .map(|(model, prompt, completion)| {
            (
                model.to_string(),
                (
                    Some(vibe_router_core::PriceMicros {
                        prompt: *prompt,
                        completion: *completion,
                    }),
                    false,
                ),
            )
        })
        .collect()
}

fn ok_scripts(models: &[&str]) -> HashMap<String, Vec<Script>> {
    models
        .iter()
        .map(|m| (m.to_string(), vec![Script::Json(200, ok_body(m))]))
        .collect()
}

#[tokio::test]
async fn sort_price_orders_by_stated_price_unknown_last() {
    // Chain order dear -> unknown -> cheap; sort:price must
    // try cheap first, then dear, unknown last (never $0).
    // Failovers prove the full order, not just the head.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "dear/d".to_string(),
            "unknown/u".to_string(),
            "cheap/c".to_string(),
        ],
    );
    let prices = priced_map(&[("dear/d", 3_000_000, 9_000_000), ("cheap/c", 1, 1)]);
    let registry = Arc::new(MapRegistry::new(chains).with_prices(prices));
    let mut scripts = HashMap::new();
    scripts.insert("c".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("d".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("u".to_string(), vec![Script::Json(200, ok_body("u"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "price"})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "unknown/u");
    let bodies = upstream.seen_bodies.lock();
    assert_eq!(bodies.len(), 3, "cheap, dear, then unknown");
    drop(bodies);
    assert_eq!(routed.fell_back_past, 2);
}

#[tokio::test]
async fn sort_latency_stated_only_and_beats_measured_ordering() {
    // Measured p50 says a is fastest; stated p50 says b is.
    // Explicit sort:latency uses stated figures only and the
    // operator measured-latency ordering must not re-sort it.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(10, 10));
    stats.insert("b/y".to_string(), measured(900, 10));
    let mut latencies = HashMap::new();
    latencies.insert("a/x".to_string(), 800u64);
    latencies.insert("b/y".to_string(), 100u64);
    // c/z unstated: last despite no measured data either.
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_measured(stats)
            .with_latencies(latencies),
    );
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y", "z"]))),
        Policy {
            combo_latency_ordering: true,
            ..quick_policy()
        },
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "latency"})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "b/y", "stated latency wins");
}

#[tokio::test]
async fn preferred_max_latency_tiers_and_never_excludes() {
    // Wave 61 batch B: chain miss -> unknown -> meet ->
    // meet2 under a 0.5s ceiling tries meet, meet2, unknown,
    // miss (failovers prove the full order); the stated-miss
    // head still serves last — a soft preference excludes
    // nobody. Explicit `order` stays a segment boundary:
    // ordered miss b serves before unlisted meet a.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "miss/a".to_string(),
            "unknown/b".to_string(),
            "meet/c".to_string(),
            "meet2/d".to_string(),
        ],
    );
    let mut latencies = HashMap::new();
    latencies.insert("miss/a".to_string(), 900u64);
    latencies.insert("meet/c".to_string(), 100u64);
    latencies.insert("meet2/d".to_string(), 400u64);
    let registry = Arc::new(MapRegistry::new(chains).with_latencies(latencies));
    let mut scripts = HashMap::new();
    for m in ["c", "d", "b"] {
        scripts.insert(m.to_string(), vec![Script::Json(503, err_body("down"))]);
    }
    scripts.insert("a".to_string(), vec![Script::Json(200, ok_body("a"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"preferred_max_latency": 0.5}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "miss/a", "miss still serves");
    assert_eq!(routed.fell_back_past, 3);
    let tried: Vec<String> = upstream
        .seen_bodies
        .lock()
        .iter()
        .filter_map(|b| b["model"].as_str().map(str::to_string))
        .collect();
    assert_eq!(tried, ["c", "d", "b", "a"], "meets, unknown, miss");

    // Order boundary: b stated-miss but explicitly ordered
    // first; the ceiling tiers only the unlisted segment.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut latencies = HashMap::new();
    latencies.insert("a/x".to_string(), 100u64);
    latencies.insert("b/y".to_string(), 900u64);
    let registry = Arc::new(MapRegistry::new(chains).with_latencies(latencies));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"order": ["b"], "preferred_max_latency": 0.5}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "b/y", "order beats ceiling");
}

#[tokio::test]
async fn preferred_max_latency_binds_count_tokens_head() {
    // The count head is the candidate a generating request
    // would try first: stated-miss Anthropic head yields to
    // the stated-meet candidate under the ceiling.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut latencies = HashMap::new();
    latencies.insert("a/x".to_string(), 900u64);
    latencies.insert("b/y".to_string(), 100u64);
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    formats.insert("b/y".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_latencies(latencies)
            .with_formats(formats),
    );
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"])));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"preferred_max_latency": {"p50": 0.5}}}),
    )
    .unwrap();
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "chain",
                "messages": [{"role": "user", "content": "hello"}],
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            pref,
            None,
        )
        .await
        .unwrap();
    match outcome {
        crate::CountTokensOutcome::Counted { candidate, .. } => {
            assert_eq!(candidate, "b/y", "ceiling binds count head");
        }
        other => panic!("expected counted, got {other:?}"),
    }
}

#[tokio::test]
async fn latency_ordering_ttft_class_beats_total_latency_fallback() {
    // Wave 63 batch B: b/y thinks long (total p50 5000) but
    // first token is fast (TTFT p50 50 on 5 samples); a/x has
    // only total evidence (100). TTFT class orders first.
    // c/z TTFT is faster still but on 4 samples: below the
    // evidence floor it falls back to its total tier behind
    // the TTFT-measured candidate.
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(100, 10));
    stats.insert("b/y".to_string(), measured_ttft(5000, 50, 5));
    stats.insert("c/z".to_string(), measured_ttft(60, 10, 4));
    let r = latency_router(&["a/x", "b/y", "c/z"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b", "TTFT-measured first");

    // Known-bad demotion unchanged: a fast TTFT must not
    // promote a candidate that usually fails.
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert(
        "b/y".to_string(),
        MeasuredStats {
            success_rate: 0.2,
            samples: 10,
            success_samples: 2,
            ..measured_ttft(5000, 10, 8)
        },
    );
    let r = latency_router(&["a/x", "b/y"], stats, true);
    let body = serde_json::json!({"model": "chain", "messages": []});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a", "known-bad stays demoted");
}

#[tokio::test]
async fn sort_throughput_measured_descending_unknown_last_segment_respect() {
    // Wave 63 batch B: sort:"throughput" judges measured
    // decode p50 descending; unknown/below-floor last in
    // chain order. Failovers prove the full order.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "slow/a".to_string(),
            "unknown/b".to_string(),
            "fast/c".to_string(),
            "thin/d".to_string(),
        ],
    );
    let mut stats = HashMap::new();
    stats.insert("slow/a".to_string(), measured_tps(10_000, 5));
    stats.insert("fast/c".to_string(), measured_tps(50_000, 5));
    // 100 tps on 4 samples is anecdote: unknown class.
    stats.insert("thin/d".to_string(), measured_tps(100_000, 4));
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    let mut scripts = HashMap::new();
    for m in ["c", "a", "b"] {
        scripts.insert(m.to_string(), vec![Script::Json(503, err_body("down"))]);
    }
    scripts.insert("d".to_string(), vec![Script::Json(200, ok_body("d"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "throughput"})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "thin/d");
    let tried: Vec<String> = upstream
        .seen_bodies
        .lock()
        .iter()
        .filter_map(|b| b["model"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        tried,
        ["c", "a", "b", "d"],
        "fast, slow, unknown chain order"
    );

    // Explicit order is a segment boundary the sort must not
    // defeat: ordered slow a serves before unlisted fast c.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "c/z".to_string()],
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured_tps(10_000, 5));
    stats.insert("c/z".to_string(), measured_tps(50_000, 5));
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "z"]))),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"order": ["a"], "sort": "throughput"}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "a/x", "order beats throughput sort");
}

#[tokio::test]
async fn preferred_min_throughput_tiers_and_never_excludes() {
    // Wave 63 batch B: chain miss -> unknown -> meet under a
    // 20 tps floor tries meet, unknown, miss; nobody is
    // excluded. Explicit order stays a segment boundary.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec![
            "miss/a".to_string(),
            "unknown/b".to_string(),
            "meet/c".to_string(),
        ],
    );
    let mut stats = HashMap::new();
    stats.insert("miss/a".to_string(), measured_tps(10_000, 5));
    stats.insert("meet/c".to_string(), measured_tps(50_000, 5));
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    let mut scripts = HashMap::new();
    for m in ["c", "b"] {
        scripts.insert(m.to_string(), vec![Script::Json(503, err_body("down"))]);
    }
    scripts.insert("a".to_string(), vec![Script::Json(200, ok_body("a"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"preferred_min_throughput": {"p50": 20}}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "miss/a", "miss still serves");
    let tried: Vec<String> = upstream
        .seen_bodies
        .lock()
        .iter()
        .filter_map(|b| b["model"].as_str().map(str::to_string))
        .collect();
    assert_eq!(tried, ["c", "b", "a"], "meet, unknown, miss");

    // Order boundary: ordered miss a serves before meet c.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "c/z".to_string()],
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured_tps(10_000, 5));
    stats.insert("c/z".to_string(), measured_tps(50_000, 5));
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "z"]))),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"order": ["a"], "preferred_min_throughput": 20}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "a/x", "order beats floor");
}

#[tokio::test]
async fn throughput_sort_inert_on_side_endpoints() {
    use vibe_router_core::Capability;
    // Side endpoints carry no TTFT/decode samples: the
    // throughput sort must not judge an embeddings chain by
    // chat decode speed. Chain order stands.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured_tps(10_000, 5));
    stats.insert("b/y".to_string(), measured_tps(50_000, 5));
    let mut capabilities = HashMap::new();
    capabilities.insert("a/x".to_string(), vec![Capability::Embeddings]);
    capabilities.insert("b/y".to_string(), vec![Capability::Embeddings]);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_measured(stats)
            .with_capabilities(capabilities),
    );
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    );
    let mut body = serde_json::json!({"model": "chain", "input": "hi"});
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "throughput"})));
    let mut explain = None;
    let routed = r
        .route_operation(body, UpstreamOperation::Embeddings, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "side sort inert, chain order stands");
}

#[tokio::test]
async fn affinity_pin_not_promoted_past_throughput_sort() {
    // An explicit throughput sort is a stated ordering:
    // affinity must not promote the pin past it (same rule
    // as price/latency sort and the latency ceiling).
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured_tps(50_000, 5));
    stats.insert("b/y".to_string(), measured_tps(10_000, 5));
    let registry = Arc::new(MapRegistry::new(chains).with_measured(stats));
    let store = affinity_store_with(Some("b/y"));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    )
    .with_affinity_store(store);
    let mut body = affinity_body("chain");
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "throughput"})));
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "sort head serves, pin not promoted");
}

#[tokio::test]
async fn failover_ttft_excludes_prior_attempt_time() {
    // Wave 63 batch B: a/x burns 300ms then 503s; b/y
    // streams with a 10ms first token. The serving send's
    // TTFT cell must read ~10ms, never 310ms: each send
    // gets a fresh cell timed from its own dispatch.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_millis(300),
            503,
            err_body("down"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Stream]);
    let registry = Arc::new(MapRegistry::new(chains));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let mut body = chain_body();
    body["stream"] = serde_json::json!(true);
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(routed.ttft.get_ms(), Some(10), "prior attempt excluded");
}

#[tokio::test]
async fn sort_applies_within_order_rank_segment_only() {
    // Explicit order [b] is a segment boundary sort must not
    // defeat: dear b serves before cheap unlisted a/c, and
    // the unlisted segment itself is price-sorted behind b.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let prices = priced_map(&[
        ("a/x", 2_000_000, 2_000_000),
        ("b/y", 9_000_000, 9_000_000),
        ("c/z", 1, 1),
    ]);
    let registry = Arc::new(MapRegistry::new(chains).with_prices(prices));
    let mut scripts = HashMap::new();
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let mut body = chain_body();
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"order": ["b"], "sort": "price"}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.candidate.model, "c/z",
        "b first (order), then cheapest unlisted"
    );
}

#[tokio::test]
async fn sort_does_not_defeat_capability_demotion_tier() {
    // Cheap but stated tool-incapable stays demoted behind a
    // dear capable candidate on a tools request: sort orders
    // inside tiers, never across them.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["cheap/c".to_string(), "dear/d".to_string()],
    );
    let prices = priced_map(&[("cheap/c", 1, 1), ("dear/d", 9_000_000, 9_000_000)]);
    let mut metadata = HashMap::new();
    metadata.insert("cheap/c".to_string(), (Some(false), None, None));
    metadata.insert("dear/d".to_string(), (Some(true), None, None));
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_prices(prices)
            .with_metadata(metadata),
    );
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["c", "d"]))),
        quick_policy(),
    );
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "price"})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "dear/d");
}

#[tokio::test]
async fn sort_blocks_affinity_promotion_and_keeps_pin() {
    // Pin is dear; sort:price puts cheap first. Affinity must
    // not promote the pin past the client's sort, and the pin
    // reports blocked and is kept.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["dear/d".to_string(), "cheap/c".to_string()],
    );
    let prices = priced_map(&[("dear/d", 9_000_000, 9_000_000), ("cheap/c", 1, 1)]);
    let registry = Arc::new(MapRegistry::new(chains).with_prices(prices));
    let store = affinity_store_with(Some("dear/d"));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["c", "d"]))),
        quick_policy(),
    )
    .with_affinity_store(store.clone());
    let mut body = affinity_body("chain");
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "price"})));
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "cheap/c", "sort beats the pin");
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("dear/d"),
        "sort-blocked pin is kept, not overwritten"
    );
}

#[tokio::test]
async fn require_parameters_excludes_stated_incapable_not_demotes() {
    // Tools request: stated-incapable a is excluded outright
    // (not last-resort demoted — b failing must not land on
    // a), unknown-metadata c is kept and serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"require_parameters": true})));
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(
        routed.candidate.model, "c/z",
        "unknown kept, incapable excluded"
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "a never contacted"
    );
    assert!(
        outcomes(&explain.unwrap()).contains(&"skipped_require_parameters"),
        "exclusion is explained"
    );
}

#[tokio::test]
async fn require_parameters_empty_remainder_is_loud_and_contacts_nobody() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"])));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"require_parameters": true})));
    let err = r.route(body).await.unwrap_err();
    let detail = format!("{err:?}");
    assert!(detail.contains("require_parameters"), "{detail}");
    assert!(detail.contains("tools 2"), "{detail}");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0, "no upstream call");

    // require_parameters: false keeps current behaviour: the
    // demotion safety valve serves the head when all are
    // stated-incapable.
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    body["_vibe_provider_pref"] = serde_json::Value::String(pref_marker(
        serde_json::json!({"require_parameters": false}),
    ));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "a/x");
}

#[tokio::test]
async fn require_parameters_judges_effort_response_format_and_context() {
    // Effort: stated subset without the requested level is
    // excluded instead of coerced; accepts-none too.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut efforts = HashMap::new();
    efforts.insert("a/x".to_string(), Some(vec!["low".to_string()]));
    efforts.insert("b/y".to_string(), Some(Vec::new()));
    efforts.insert(
        "c/z".to_string(),
        Some(vec!["low".to_string(), "high".to_string()]),
    );
    let registry = Arc::new(MapRegistry::new(chains).with_efforts(efforts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y", "z"]))),
        quick_policy(),
    );
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "reasoning_effort": "high",
    });
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"require_parameters": true})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "c/z");

    // response_format: json_object cannot be expressed toward
    // an Anthropic-format candidate; OpenAI-format serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    formats.insert("b/y".to_string(), vibe_router_core::WireFormat::OpenAi);
    let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    );
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hi"}],
        "response_format": {"type": "json_object"},
    });
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"require_parameters": true})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "b/y");

    // Context: a stated window below the estimate is excluded
    // instead of demoted to last resort.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 10u32);
    let registry = Arc::new(MapRegistry::new(chains).with_contexts(contexts));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hello there, a longer prompt"}],
    });
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"require_parameters": true})));
    let _err = r.route(body).await.unwrap_err();
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1, "only b contacted");
}

#[tokio::test]
async fn count_tokens_sort_and_require_parameters() {
    use super::CountTokensOutcome;
    // Head is dear OpenAI-format (estimate); cheap Anthropic
    // counts natively. sort:price selects the cheap head.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["dear/d".to_string(), "cheap/c".to_string()],
    );
    let prices = priced_map(&[("dear/d", 9_000_000, 9_000_000), ("cheap/c", 1, 1)]);
    let mut formats = HashMap::new();
    formats.insert(
        "cheap/c".to_string(),
        vibe_router_core::WireFormat::Anthropic,
    );
    formats.insert("dear/d".to_string(), vibe_router_core::WireFormat::OpenAi);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_prices(prices)
            .with_formats(formats),
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "c".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 42}))],
    );
    scripts.insert("d".to_string(), vec![Script::Json(200, ok_body("d"))]);
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hello"}],
    });
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"sort": "price"}}),
    )
    .unwrap();
    let outcome = r
        .count_tokens(
            body.clone(),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            pref,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            input_tokens,
            native,
            candidate,
            ..
        } => {
            assert_eq!(candidate, "cheap/c", "sort picks the head");
            assert!(native);
            assert_eq!(input_tokens, 42);
        }
        other => panic!("expected counted, got {other:?}"),
    }

    // require_parameters with tools and every candidate stated
    // tool-incapable: loud 400, not a silent estimate.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    let registry = Arc::new(MapRegistry::new(chains).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x"]))),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hello"}],
        "tools": [{"name": "f", "input_schema": {"type": "object"}}],
    });
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"require_parameters": true}}),
    )
    .unwrap();
    let err = r
        .count_tokens(
            body,
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            pref,
            None,
        )
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("require_parameters"), "{err:?}");
}

#[tokio::test]
async fn count_tokens_head_follows_combo_latency_ordering() {
    // Wave 51 audit: with combo latency ordering on, the
    // generating walk tries the measured-fast member first;
    // the count head must be that same candidate (a native
    // count sends the prompt to it), not the chain's stored
    // head. Before the fix the count ignored latency
    // ordering entirely.
    use super::CountTokensOutcome;
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["slow/s".to_string(), "fast/f".to_string()],
    );
    let mut formats = HashMap::new();
    formats.insert(
        "slow/s".to_string(),
        vibe_router_core::WireFormat::Anthropic,
    );
    formats.insert(
        "fast/f".to_string(),
        vibe_router_core::WireFormat::Anthropic,
    );
    let mut stats = HashMap::new();
    stats.insert("slow/s".to_string(), measured(900, 10));
    stats.insert("fast/f".to_string(), measured(100, 10));
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_formats(formats)
            .with_measured(stats),
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "s".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 11}))],
    );
    scripts.insert(
        "f".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 22}))],
    );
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
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hello"}],
    });
    let outcome = r
        .count_tokens(
            body,
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            input_tokens,
            native,
            candidate,
            ..
        } => {
            assert_eq!(candidate, "fast/f", "latency-ordered head counts");
            assert!(native);
            assert_eq!(input_tokens, 22);
        }
        other => panic!("expected counted, got {other:?}"),
    }
}

// -- client `models[]` fallback list (wave 48 batch B) ---------------------

fn list_marker(entries: &[&str]) -> String {
    vibe_router_core::ModelList::parse_body_field(&serde_json::json!({ "models": entries }))
        .unwrap()
        .unwrap()
        .canonical()
}

fn list_policy() -> Policy {
    Policy {
        allow_client_model_lists: true,
        ..quick_policy()
    }
}

fn list_body(entries: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "model": entries[0],
        "messages": [{"role": "user", "content": "hi"}],
        "_vibe_models": list_marker(entries),
    })
}

#[tokio::test]
async fn model_list_disabled_by_default_is_loud_and_contacts_nobody() {
    // Conservative default (design doc): opt-in off. The
    // list is a loud 400 naming the switch — never
    // forwarded, never silently dropped to `model` alone.
    let (r, upstream) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    let err = r.route(list_body(&["a/x", "b/y"])).await.unwrap_err();
    assert_eq!(err.status(), 400);
    assert!(
        err.message().contains("allow_client_model_lists"),
        "{}",
        err.message()
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn model_list_concatenates_entries_dedupes_and_falls_back_in_order() {
    // Entry 1 is a combo, entry 2 repeats a combo member
    // (deduped to its first occurrence), entry 3 is
    // concrete. Failover walks the concatenated chain in
    // list order; the marker never reaches an upstream; the
    // explanation labels the list.
    let mut chains = HashMap::new();
    chains.insert(
        "combo1".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        list_policy(),
    );
    let mut explain = None;
    let routed = r
        .route_operation(
            list_body(&["combo1", "b/y", "c/z"]),
            UpstreamOperation::Chat,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "c/z");
    assert_eq!(routed.fell_back_past, 2, "deduped b/y counted once");
    let e = explain.unwrap();
    assert_eq!(e.chain_len, 3);
    assert_eq!(e.combo.as_deref(), Some("combo1 (+2 fallback)"));
    assert_eq!(e.served.as_deref(), Some("c/z"));
    let bodies = upstream.seen_bodies.lock();
    assert_eq!(bodies.len(), 3);
    for body in bodies.iter() {
        assert!(body.get("_vibe_models").is_none(), "{body}");
        assert!(body.get("models").is_none(), "{body}");
    }
}

#[tokio::test]
async fn model_list_unknown_or_empty_entry_is_loud_400_naming_it() {
    // Silently skipping a typo'd fallback would hide the
    // failure the list exists to survive.
    let mut chains = HashMap::new();
    chains.insert("empty".to_string(), Vec::new());
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["x"])));
    let r = Router::new(
        Arc::new(MapRegistry::new(chains)),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        list_policy(),
    );
    for entries in [&["a/x", "nope"][..], &["a/x", "empty"][..]] {
        let err = r.route(list_body(entries)).await.unwrap_err();
        assert_eq!(err.status(), 400, "{entries:?}");
        assert!(
            err.message().contains(entries[1]),
            "{} should name {}",
            err.message(),
            entries[1]
        );
    }
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn model_list_gates_apply_per_candidate() {
    // Provider preference narrows the concatenated chain
    // exactly as a combo's: `only: [c]` leaves the third
    // entry, and the earlier entries are never contacted.
    let mut body = list_body(&["a/x", "b/y", "c/z"]);
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"only": ["c"]})));
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y", "z"])));
    let r = Router::new(
        Arc::new(MapRegistry::new(HashMap::new())),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        list_policy(),
    );
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "c/z");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);

    // Capability demotion crosses entries (a gate, not a
    // heuristic): a tools request demotes the stated
    // tool-incapable primary behind the capable fallback.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let registry = Arc::new(MapRegistry::new(HashMap::new()).with_metadata(metadata));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        list_policy(),
    );
    let mut body = list_body(&["a/x", "b/y"]);
    body["tools"] = serde_json::json!([{"type": "function", "function": {"name": "f"}}]);
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "b/y", "demotion is a gate");
}

#[tokio::test]
async fn wave63_model_list_budget_skipped_primary_counts_fell_back_past() {
    // Wave 63 audit: direct entries each resolve at index 0;
    // the concatenated chain must account globally or the
    // budget-skipped paid primary vanishes from
    // `fell_back_past` and the free fallback answer caches
    // as the primary's.
    let mut metadata = HashMap::new();
    metadata.insert("paid/model-a".to_string(), (None, None, Some(false)));
    metadata.insert("free/model-b".to_string(), (None, None, Some(true)));
    let registry = Arc::new(MapRegistry::new(HashMap::new()).with_metadata(metadata));
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["model-a", "model-b"])));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        list_policy(),
    )
    .with_budget_gate(Arc::new(FixedBudget(true)));
    let routed = r
        .route(list_body(&["paid/model-a", "free/model-b"]))
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "free/model-b");
    assert_eq!(routed.fell_back_past, 1, "budget-skipped primary counts");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn wave63_model_list_side_gate_preserves_pre_skipped_accounting() {
    // Wave 63 audit, side-operation half: a candidate
    // skipped by an earlier gate (provider preference here)
    // stood ahead of the server, so it counts toward
    // `fell_back_past` even though the side-endpoint
    // capability gate then filters the chain. Restamping
    // the eligible remainder to 0.. collided with the
    // recorded pre-skip index and undercounted to 0.
    use vibe_router_core::Capability;
    let mut capabilities = HashMap::new();
    capabilities.insert("paid/model-a".to_string(), vec![Capability::Embeddings]);
    capabilities.insert("free/model-b".to_string(), vec![Capability::Embeddings]);
    let registry = Arc::new(MapRegistry::new(HashMap::new()).with_capabilities(capabilities));
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["model-a", "model-b"])));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        list_policy(),
    );
    let mut body = list_body(&["paid/model-a", "free/model-b"]);
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"only": ["free"]})));
    body["input"] = serde_json::json!("hi");
    let mut explain = None;
    let routed = r
        .route_operation(body, UpstreamOperation::Embeddings, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "free/model-b");
    assert_eq!(
        routed.fell_back_past, 1,
        "preference-skipped primary counts past the side gate"
    );
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn model_list_order_beats_sort_latency_and_affinity_across_entries() {
    // provider.sort: price must not pull a cheaper later
    // entry ahead of the client's primary; it still sorts
    // inside one entry's combo chain.
    let prices = priced_map(&[("dear/d", 9_000_000, 9_000_000), ("cheap/c", 1, 1)]);
    let mut chains = HashMap::new();
    chains.insert(
        "combo1".to_string(),
        vec!["dear/d".to_string(), "cheap/c".to_string()],
    );
    let registry = Arc::new(MapRegistry::new(chains).with_prices(prices));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["d", "c"]))),
        list_policy(),
    );
    let mut body = list_body(&["dear/d", "cheap/c"]);
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "price"})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.candidate.model, "dear/d",
        "list order wins over sort"
    );
    let mut body = list_body(&["combo1"]);
    body["_vibe_provider_pref"] =
        serde_json::Value::String(pref_marker(serde_json::json!({"sort": "price"})));
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.candidate.model, "cheap/c",
        "sort still orders inside one entry"
    );

    // Measured-latency ordering likewise stays inside an
    // entry: the fast fallback never jumps the slow primary.
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(10, 10));
    let registry = Arc::new(MapRegistry::new(HashMap::new()).with_measured(stats));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        Policy {
            combo_latency_ordering: true,
            ..list_policy()
        },
    );
    let routed = r.route(list_body(&["a/x", "b/y"])).await.unwrap();
    assert_eq!(
        routed.candidate.model, "a/x",
        "list order wins over latency"
    );

    // Affinity: a pin in a later entry is blocked and kept,
    // never promoted ahead of the primary; a pin inside the
    // primary entry's combo still promotes within it.
    let store = affinity_store_with(Some("b/y"));
    let upstream = Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"])));
    let r = Router::new(
        Arc::new(MapRegistry::new(HashMap::new())),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream,
        list_policy(),
    )
    .with_affinity_store(store.clone());
    let mut body = list_body(&["a/x", "b/y"]);
    body["_vibe_affinity"] = affinity_body("a/x")["_vibe_affinity"].clone();
    let mut explain = None;
    let routed = r
        .route_operation(body, UpstreamOperation::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(
        routed.candidate.model, "a/x",
        "list order wins over affinity"
    );
    assert_eq!(
        explain.unwrap().affinity.unwrap().outcome,
        AffinityOutcome::Blocked
    );
    assert_eq!(
        store.lookup(&AFF_KEY, std::time::Instant::now()).as_deref(),
        Some("b/y"),
        "blocked pin is kept, not overwritten"
    );
}

#[tokio::test]
async fn model_list_side_operation_and_count_tokens() {
    use vibe_router_core::Capability;
    // Side endpoint: stated-capability gate over the
    // concatenated chain, fallback in list order.
    let mut capabilities = HashMap::new();
    capabilities.insert("a/x".to_string(), vec![Capability::Embeddings]);
    capabilities.insert("b/y".to_string(), vec![Capability::Embeddings]);
    let registry = Arc::new(MapRegistry::new(HashMap::new()).with_capabilities(capabilities));
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(503, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        list_policy(),
    );
    let mut body = list_body(&["a/x", "b/y"]);
    body["input"] = serde_json::json!("hi");
    let mut explain = None;
    let routed = r
        .route_operation(body, UpstreamOperation::Embeddings, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "b/y");

    // count_tokens: same opt-in, same concatenation; the
    // selected head is the primary entry's head.
    let list = vibe_router_core::ModelList::parse_body_field(
        &serde_json::json!({"models": ["a/x", "b/y"]}),
    )
    .unwrap();
    let body = serde_json::json!({
        "model": "a/x",
        "messages": [{"role": "user", "content": "hello"}],
    });
    let r = Router::new(
        Arc::new(MapRegistry::new(HashMap::new())),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    );
    let err = r
        .count_tokens(
            body.clone(),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            list.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), 400, "opt-in off binds count_tokens too");
    let r = Router::new(
        Arc::new(MapRegistry::new(HashMap::new())),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        list_policy(),
    );
    let outcome = r
        .count_tokens(
            body,
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            list,
        )
        .await
        .unwrap();
    match outcome {
        super::CountTokensOutcome::Counted { candidate, .. } => {
            assert_eq!(candidate, "a/x", "head of the concatenated chain");
        }
        other => panic!("expected counted, got {other:?}"),
    }
}

#[tokio::test]
async fn wave49_count_tokens_sort_stays_inside_model_list_entry() {
    // Wave 49 audit: count_tokens discarded the list-entry
    // ranks, so provider.sort pulled a cheaper later entry
    // ahead of the primary — the count head was not the
    // candidate a generating request would try first, and a
    // native count could send the prompt to the fallback
    // provider first. Sort still orders inside one entry.
    let prices = priced_map(&[("dear/d", 9_000_000, 9_000_000), ("cheap/c", 1, 1)]);
    let mut chains = HashMap::new();
    chains.insert(
        "combo1".to_string(),
        vec!["dear/d".to_string(), "cheap/c".to_string()],
    );
    let registry = Arc::new(MapRegistry::new(chains).with_prices(prices));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["d", "c"]))),
        list_policy(),
    );
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"sort": "price"}}),
    )
    .unwrap();
    for (entries, model, expected) in [
        (vec!["dear/d", "cheap/c"], "dear/d", "dear/d"),
        (vec!["combo1"], "combo1", "cheap/c"),
    ] {
        let list =
            vibe_router_core::ModelList::parse_body_field(&serde_json::json!({"models": entries}))
                .unwrap();
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "hello"}],
        });
        let outcome = r
            .count_tokens(
                body,
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                pref.clone(),
                list,
            )
            .await
            .unwrap();
        match outcome {
            super::CountTokensOutcome::Counted { candidate, .. } => {
                assert_eq!(candidate, expected, "entries {entries:?}");
            }
            other => panic!("expected counted, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn wave49_terminal_wait_is_earliest_stated_across_failures() {
    // Wave 49 audit: only a 429 pair merged stated waits.
    // Two 504s advertised the first (longer) wait, and a
    // stated 503 wait was lost when a later generic failure
    // replaced it as the terminal detail — a retry at the
    // earliest stated reopen may reach that candidate.
    for (first, second, expected_status, expected_wait) in [
        (
            Script::JsonRetryAfter(504, err_body("slow one"), Duration::from_secs(90)),
            Script::JsonRetryAfter(504, err_body("slow two"), Duration::from_secs(10)),
            504,
            10,
        ),
        (
            Script::JsonRetryAfter(503, err_body("overloaded"), Duration::from_secs(45)),
            Script::Json(502, err_body("empty")),
            503,
            45,
        ),
        (
            Script::JsonRetryAfter(503, err_body("overloaded"), Duration::from_secs(10)),
            Script::JsonRetryAfter(429, err_body("quota"), Duration::from_secs(3600)),
            429,
            10,
        ),
        // A chain-stopping client error after a stated wait:
        // the wait still names when a retry may reach the
        // first candidate.
        (
            Script::JsonRetryAfter(503, err_body("overloaded"), Duration::from_secs(10)),
            Script::Json(400, err_body("invalid request: bad field")),
            400,
            10,
        ),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![first]);
        scripts.insert("y".to_string(), vec![second]);
        let r = router_with(chains, scripts, quick_policy());
        let body = serde_json::json!({"model": "chain", "messages": []});
        let err = r.route(body).await.unwrap_err();
        assert_eq!(err.status(), expected_status, "{}", err.message());
        let retry = err.retry_after_secs().expect("stated wait advertised");
        assert!(
            retry <= expected_wait && retry + 10 >= expected_wait,
            "retry-after {retry}, expected ~{expected_wait}"
        );
    }
}

#[tokio::test]
async fn wave50_count_tokens_head_partitions_and_full_require_parameters() {
    use super::CountTokensOutcome;
    // Helper: count head candidate for a two-member chain.
    async fn head(
        registry: MapRegistry,
        body: serde_json::Value,
        pref: Option<vibe_router_core::ProviderPreference>,
    ) -> Result<String, vibe_router_core::RouterError> {
        let r = Router::new(
            Arc::new(registry),
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
            quick_policy(),
        );
        match r
            .count_tokens(
                body,
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                pref,
                None,
            )
            .await?
        {
            CountTokensOutcome::Counted { candidate, .. } => Ok(candidate),
            other => panic!("expected counted, got {other:?}"),
        }
    }
    fn chain() -> HashMap<String, Vec<String>> {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        chains
    }
    fn require_pref() -> Option<vibe_router_core::ProviderPreference> {
        vibe_router_core::ProviderPreference::parse_body_field(
            &serde_json::json!({"provider": {"require_parameters": true}}),
        )
        .unwrap()
    }

    // Capability partition (no require_parameters): a stated
    // tool-incapable head is demoted behind the capable
    // candidate, exactly as the generating walk demotes it.
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let candidate = head(
        MapRegistry::new(chain()).with_metadata(metadata),
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}],
        }),
        None,
    )
    .await
    .unwrap();
    assert_eq!(candidate, "b/y", "capability partition binds count head");

    // Context partition: a stated window below the estimate
    // (input + max_tokens reserve) is demoted behind a fit.
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 10u32);
    contexts.insert("b/y".to_string(), 200_000u32);
    let candidate = head(
        MapRegistry::new(chain()).with_contexts(contexts),
        serde_json::json!({
            "model": "chain",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hello there, a longer prompt"}],
        }),
        None,
    )
    .await
    .unwrap();
    assert_eq!(candidate, "b/y", "context partition binds count head");

    // Full require_parameters — effort: the Anthropic
    // spelling (`output_config.effort`) and the canonical
    // spelling both exclude a stated subset without it.
    for effort_body in [
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"effort": "high"},
        }),
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "high",
        }),
    ] {
        let mut efforts = HashMap::new();
        efforts.insert("a/x".to_string(), Some(vec!["low".to_string()]));
        efforts.insert(
            "b/y".to_string(),
            Some(vec!["low".to_string(), "high".to_string()]),
        );
        let candidate = head(
            MapRegistry::new(chain()).with_efforts(efforts),
            effort_body,
            require_pref(),
        )
        .await
        .unwrap();
        assert_eq!(candidate, "b/y", "require_parameters effort binds count");
    }

    // Full require_parameters — context: excluded, not merely
    // demoted; every candidate too small is a loud 400.
    let mut contexts = HashMap::new();
    contexts.insert("a/x".to_string(), 10u32);
    contexts.insert("b/y".to_string(), 10u32);
    let err = head(
        MapRegistry::new(chain()).with_contexts(contexts),
        serde_json::json!({
            "model": "chain",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hello there, a longer prompt"}],
        }),
        require_pref(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status(), 400, "{}", err.message());
    assert!(err.message().contains("context 2"), "{}", err.message());

    // Full require_parameters — response_format: json_object
    // toward an Anthropic-format head is inexpressible; the
    // OpenAI-format candidate serves the count head. The
    // Anthropic spelling (`output_config.format` json_schema
    // with a non-object schema) likewise excludes native.
    for format_body in [
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
            "response_format": {"type": "json_object"},
        }),
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"format": {"type": "json_schema", "schema": "object"}},
        }),
    ] {
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        formats.insert("b/y".to_string(), vibe_router_core::WireFormat::OpenAi);
        let candidate = head(
            MapRegistry::new(chain()).with_formats(formats),
            format_body,
            require_pref(),
        )
        .await
        .unwrap();
        assert_eq!(
            candidate, "b/y",
            "require_parameters response_format binds count"
        );
    }

    // Sort stays inside demotion tiers: sort:price must not
    // re-promote a stated tool-incapable cheap head ahead of
    // the capable candidate (the generating segment key).
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let prices = priced_map(&[("a/x", 1, 1), ("b/y", 9_000_000, 9_000_000)]);
    let pref = vibe_router_core::ProviderPreference::parse_body_field(
        &serde_json::json!({"provider": {"sort": "price"}}),
    )
    .unwrap();
    let candidate = head(
        MapRegistry::new(chain())
            .with_metadata(metadata)
            .with_prices(prices),
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}],
        }),
        pref,
    )
    .await
    .unwrap();
    assert_eq!(candidate, "b/y", "sort must not undo capability demotion");
}

#[tokio::test]
async fn wave50_terminal_4xx_merges_earliest_blocked_reopen() {
    // Wave 50 audit M4: the terminal 4xx arm advertised only
    // its own stated wait (or none), dropping a merely-blocked
    // candidate's earlier reopen — unlike the 429/504/503 arms.
    for (second, expected_wait) in [
        // No stated wait on the 404: the blocked reopen is
        // the Retry-After.
        (Script::Json(404, err_body("gone model")), 30),
        // A longer stated wait on the 404: the earlier
        // blocked reopen still wins.
        (
            Script::JsonRetryAfter(404, err_body("gone model"), Duration::from_secs(90)),
            30,
        ),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![Script::LocalCooling(Duration::from_secs(30))],
        );
        scripts.insert("y".to_string(), vec![second]);
        let r = router_with(chains, scripts, quick_policy());
        let body = serde_json::json!({"model": "chain", "messages": []});
        let err = r.route(body).await.unwrap_err();
        assert_eq!(err.status(), 404, "{}", err.message());
        let retry = err
            .retry_after_secs()
            .expect("blocked reopen advertised on terminal 4xx");
        assert!(
            retry <= expected_wait && retry + 10 >= expected_wait,
            "retry-after {retry}, expected ~{expected_wait}"
        );
    }
}

#[test]
fn wave50_require_parameters_non_string_response_format_type_is_inexpressible() {
    // Wave 50 audit L3: `response_format: {"type": 123}` read
    // as "no type" in the mirror and silently dropped on
    // native shapes; under require_parameters it is
    // inexpressible there. OpenAI forwards verbatim (the
    // upstream judges it) and unknown format states nothing.
    use super::response_format_inexpressible;
    use vibe_router_core::WireFormat;
    for type_value in [
        serde_json::json!(123),
        serde_json::json!(null),
        serde_json::json!(true),
        serde_json::json!({"kind": "json_object"}),
    ] {
        let body = serde_json::json!({"response_format": {"type": type_value}});
        for format in [
            WireFormat::Anthropic,
            WireFormat::Gemini,
            WireFormat::Ollama,
        ] {
            assert!(
                response_format_inexpressible(&body, Some(format)),
                "{format:?} cannot express non-string type {type_value}"
            );
        }
        assert!(!response_format_inexpressible(
            &body,
            Some(WireFormat::OpenAi)
        ));
        assert!(!response_format_inexpressible(&body, None));
    }
    // A missing type on an object stays the documented no-op.
    let body = serde_json::json!({"response_format": {}});
    for format in [
        WireFormat::Anthropic,
        WireFormat::Gemini,
        WireFormat::Ollama,
    ] {
        assert!(!response_format_inexpressible(&body, Some(format)));
    }
}

// -- combo round-robin strategy with sticky batch (wave 51 batch B) --------

fn rr_router(
    members: &[&str],
    sticky_limit: u32,
    scripts: HashMap<String, Vec<Script>>,
    policy: Policy,
) -> Router<MapRegistry, NoopHealth, TestClassifier, ScriptedUpstream> {
    let mut chains = HashMap::new();
    chains.insert(
        "spread".to_string(),
        members.iter().map(|m| m.to_string()).collect(),
    );
    let mut strategies = HashMap::new();
    strategies.insert(
        "spread".to_string(),
        vibe_router_core::ComboStrategy::RoundRobin { sticky_limit },
    );
    Router::new(
        Arc::new(MapRegistry::new(chains).with_strategies(strategies)),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(scripts)),
        policy,
    )
}

fn rr_body() -> serde_json::Value {
    serde_json::json!({"model": "spread", "messages": [{"role": "user", "content": "hi"}]})
}

#[tokio::test]
async fn round_robin_sticky_batch_rotates_after_limit_successes() {
    let r = rr_router(
        &["a/x", "b/y", "c/z"],
        3,
        ok_scripts(&["x", "y", "z"]),
        quick_policy(),
    );
    let mut served = Vec::new();
    for _ in 0..10 {
        let mut explain = None;
        let routed = r
            .route_operation(rr_body(), UpstreamOperation::Chat, None, &mut explain)
            .await
            .unwrap();
        // The cursor member serving is not a fallback: it
        // counts 0 passed over, so its answer caches as the
        // combo's own.
        assert_eq!(routed.fell_back_past, 0);
        let e = explain.unwrap();
        assert_eq!(
            e.combo_strategy,
            Some(vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 3 }),
            "explanation names the strategy"
        );
        served.push(routed.candidate.model);
    }
    assert_eq!(
        served,
        ["a/x", "a/x", "a/x", "b/y", "b/y", "b/y", "c/z", "c/z", "c/z", "a/x"],
        "batch of 3 per member, wrapping"
    );
}

#[tokio::test]
async fn round_robin_sticky_one_rotates_per_request() {
    let r = rr_router(&["a/x", "b/y"], 1, ok_scripts(&["x", "y"]), quick_policy());
    let mut served = Vec::new();
    for _ in 0..4 {
        served.push(r.route(rr_body()).await.unwrap().candidate.model);
    }
    assert_eq!(served, ["a/x", "b/y", "a/x", "b/y"]);
}

#[tokio::test]
async fn round_robin_duplicate_members_dedupe_for_rotation() {
    // Wave 52 audit: a stored combo declaring [a, a, b]
    // rotates over [a, b] — advancing past a lands on b,
    // not on the duplicate a slot.
    let r = rr_router(
        &["a/x", "a/x", "b/y"],
        1,
        ok_scripts(&["x", "y"]),
        quick_policy(),
    );
    let mut served = Vec::new();
    for _ in 0..4 {
        served.push(r.route(rr_body()).await.unwrap().candidate.model);
    }
    assert_eq!(served, ["a/x", "b/y", "a/x", "b/y"]);
}

#[tokio::test]
async fn fallback_combo_never_rotates_and_reports_no_strategy() {
    // The default is unchanged: declared order every time,
    // no strategy in the explanation.
    let (r, _upstream) = chain_router(&["a/x", "b/y"], HashMap::new(), quick_policy());
    for _ in 0..4 {
        let mut explain = None;
        let routed = r
            .route_operation(
                serde_json::json!({"model": "chain", "messages": []}),
                UpstreamOperation::Chat,
                None,
                &mut explain,
            )
            .await
            .unwrap();
        assert_eq!(routed.candidate.model, "a/x");
        assert_eq!(explain.unwrap().combo_strategy, None);
    }
}

#[tokio::test]
async fn round_robin_failure_fails_over_without_consuming_batch() {
    // a/x fails once, then recovers. Batch 2: the failover
    // serve makes b/y current with count 1 (the failure
    // consumed nothing and a/x's batch does not carry), one
    // more b/y completes the batch, c/z takes its batch,
    // then rotation wraps back to the recovered a/x.
    let mut scripts = ok_scripts(&["y", "z"]);
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(503, err_body("down")),
            Script::Json(200, ok_body("x")),
        ],
    );
    let r = rr_router(&["a/x", "b/y", "c/z"], 2, scripts, quick_policy());
    let mut served = Vec::new();
    for _ in 0..6 {
        served.push(r.route(rr_body()).await.unwrap().candidate.model);
    }
    assert_eq!(served, ["b/y", "b/y", "c/z", "c/z", "a/x", "a/x"]);
}

#[tokio::test]
async fn round_robin_wrap_around_tries_each_member_once() {
    // Cursor on c/z (after a batch), c/z and a/x both down:
    // the walk wraps c -> a -> b, each exactly once, and
    // b/y's serve becomes current.
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![
            Script::Json(200, ok_body("x")),
            Script::Json(503, err_body("down")),
        ],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert(
        "z".to_string(),
        vec![
            Script::Json(200, ok_body("z")),
            Script::Json(503, err_body("down")),
        ],
    );
    // sticky 1: a, then b would be next — serve a, fail b
    // over... simpler: drive cursor to c via two serves
    // where b fails over to c.
    scripts.insert(
        "y".to_string(),
        vec![
            Script::Json(503, err_body("down")),
            Script::Json(200, ok_body("y")),
        ],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let mut chains = HashMap::new();
    chains.insert(
        "spread".to_string(),
        vec!["a/x".to_string(), "b/y".to_string(), "c/z".to_string()],
    );
    let mut strategies = HashMap::new();
    strategies.insert(
        "spread".to_string(),
        vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 1 },
    );
    let r = Router::new(
        Arc::new(MapRegistry::new(chains).with_strategies(strategies)),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    // a/x serves (cursor -> b), b/y down -> c/z serves
    // (cursor -> a), a/x down -> b/y serves. Each request
    // contacts each member at most once.
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "a/x");
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "c/z");
    let calls_before = upstream.calls.load(Ordering::SeqCst);
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "b/y");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst) - calls_before,
        2,
        "a/x tried once, then b/y — no wrap-around retry of a/x"
    );
}

#[tokio::test]
async fn round_robin_skips_cooling_member_like_fallback() {
    // The cursor member is in health cooldown: the walk
    // skips it exactly as a fallback walk does, the next
    // member serves and becomes current.
    use vibe_router_health::{HealthState, Usability};
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("a/x", Outcome::fallback(429));
    assert!(
        !matches!(health.peek("a/x"), Usability::Ready),
        "precondition: a/x is cooling"
    );
    let mut chains = HashMap::new();
    chains.insert(
        "spread".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut strategies = HashMap::new();
    strategies.insert(
        "spread".to_string(),
        vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 3 },
    );
    let r = Router::new(
        Arc::new(MapRegistry::new(chains).with_strategies(strategies)),
        health,
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    );
    let routed = r.route(rr_body()).await.unwrap();
    assert_eq!(routed.candidate.model, "b/y");
    assert_eq!(
        routed.fell_back_past, 1,
        "cooling cursor member passed over"
    );
    assert_eq!(
        r.rotation_store().cursor("spread"),
        Some(("b/y".to_string(), 1)),
        "serving member becomes current; the block consumed no batch"
    );
}

#[tokio::test]
async fn round_robin_completion_counting_under_concurrency() {
    // Counting is at completion, ordering at dispatch: two
    // requests dispatched while the cursor is on a/x both
    // start (and serve) on a/x even with sticky_limit 1 —
    // a member can overshoot its batch under concurrency.
    // Once both complete, rotation has advanced and the
    // next dispatch starts on b/y.
    let mut scripts = ok_scripts(&["y"]);
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_millis(200),
            200,
            ok_body("x"),
        )],
    );
    let r = rr_router(&["a/x", "b/y"], 1, scripts, quick_policy());
    let (first, second) = tokio::join!(r.route(rr_body()), r.route(rr_body()));
    assert_eq!(first.unwrap().candidate.model, "a/x");
    assert_eq!(second.unwrap().candidate.model, "a/x");
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "b/y");
}

#[tokio::test]
async fn round_robin_exempt_from_latency_ordering_and_affinity() {
    // Latency ordering would pin the fast b/y at the head;
    // a round-robin combo's stated rotation wins, exactly
    // like the cost ladders.
    let mut chains = HashMap::new();
    chains.insert(
        "spread".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut strategies = HashMap::new();
    strategies.insert(
        "spread".to_string(),
        vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 1 },
    );
    let mut stats = HashMap::new();
    stats.insert("a/x".to_string(), measured(900, 10));
    stats.insert("b/y".to_string(), measured(100, 10));
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_strategies(strategies)
            .with_measured(stats),
    );
    let affinity = Arc::new(crate::affinity::AffinityStore::new(16));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        Policy {
            combo_latency_ordering: true,
            ..quick_policy()
        },
    )
    .with_affinity_store(affinity);
    // Rotation order stands despite b/y's faster p50.
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "a/x");
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "b/y");
    // An affinity marker does not engage on a round-robin
    // combo: no pin promotion, no affinity explanation.
    let mut body = rr_body();
    body["_vibe_affinity"] =
        serde_json::json!(format!("{}:session_header:spread", "07".repeat(16)));
    let mut explain = None;
    let routed = r
        .route_operation(body, UpstreamOperation::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.candidate.model, "a/x", "rotation, not the pin");
    assert!(explain.unwrap().affinity.is_none());
}

#[tokio::test]
async fn round_robin_inside_model_list_keeps_declared_order() {
    // A client models[] list never rotates, even when its
    // sole entry is a round-robin combo: list order is the
    // client's stated ranking.
    let r = rr_router(&["a/x", "b/y"], 1, ok_scripts(&["x", "y"]), list_policy());
    for _ in 0..3 {
        let routed = r.route(list_body(&["spread"])).await.unwrap();
        assert_eq!(routed.candidate.model, "a/x");
    }
    // And no rotation state was recorded by the list path.
    assert_eq!(r.rotation_store().cursor("spread"), None);
    // A direct combo request still rotates from the start.
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "a/x");
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "b/y");
}

#[tokio::test]
async fn round_robin_capability_demotion_still_applies() {
    // Rotation is the base order; a stated-incapable cursor
    // member still demotes behind a capable one for a tool
    // request, and the capable server becomes current.
    let mut chains = HashMap::new();
    chains.insert(
        "spread".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut strategies = HashMap::new();
    strategies.insert(
        "spread".to_string(),
        vibe_router_core::ComboStrategy::RoundRobin { sticky_limit: 3 },
    );
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let r = Router::new(
        Arc::new(
            MapRegistry::new(chains)
                .with_strategies(strategies)
                .with_metadata(metadata),
        ),
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        Arc::new(ScriptedUpstream::new(ok_scripts(&["x", "y"]))),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "spread",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "f"}}],
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.candidate.model, "b/y");
    assert_eq!(
        r.rotation_store().cursor("spread"),
        Some(("b/y".to_string(), 1))
    );
}

#[tokio::test]
async fn round_robin_count_tokens_head_follows_cursor_without_moving_it() {
    // The count head is the candidate a generating request
    // would try first — the cursor member — and counting
    // records no success.
    let r = rr_router(&["a/x", "b/y"], 1, ok_scripts(&["x", "y"]), quick_policy());
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "a/x");
    // Cursor now on b/y.
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "spread",
                "messages": [{"role": "user", "content": "hi"}],
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        super::CountTokensOutcome::Counted { candidate, .. } => {
            assert_eq!(candidate, "b/y", "count head follows the cursor");
        }
        other => panic!("expected counted, got {other:?}"),
    }
    // The count moved nothing: the next generating request
    // still starts on b/y.
    assert_eq!(r.route(rr_body()).await.unwrap().candidate.model, "b/y");
}

// -- modality proven-capability demotion (wave 68 batch B) ----------------

fn modality_router(
    members: &[&str],
    capabilities: HashMap<String, Vec<vibe_router_core::Capability>>,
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
    let registry = Arc::new(MapRegistry::new(chains).with_capabilities(capabilities));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let router = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    (router, upstream)
}

fn pdf_body() -> serde_json::Value {
    serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "summarize"},
            {"type": "file", "file": {"filename": "report.pdf",
             "file_data": "data:application/pdf;base64,AA=="}},
        ]}],
    })
}

#[test]
fn modality_detection_is_evidence_only() {
    use super::request_required_modalities;
    use vibe_router_core::Capability;
    let required = |part: serde_json::Value| {
        request_required_modalities(&serde_json::json!({
            "messages": [{"role": "user", "content": [part]}],
        }))
    };
    // PDF evidence: data URI, stated media type (nested
    // source), filename (flat and nested).
    for part in [
        serde_json::json!({"type": "input_file",
            "file_data": "data:application/pdf;base64,AA=="}),
        serde_json::json!({"type": "document", "source": {
            "type": "base64", "media_type": "application/pdf", "data": "AA=="}}),
        serde_json::json!({"type": "file", "file": {"filename": "a.PDF"}}),
        serde_json::json!({"type": "input_file", "filename": "a.pdf",
            "file_url": "https://example.test/a"}),
        // Mixed-case data URI scheme/media type still counts
        // (wave 69 batch A: bounded prefix check, same
        // semantics as the old whole-string lowercase).
        serde_json::json!({"type": "input_file",
            "file_data": "DATA:Application/PDF;base64,AA=="}),
        serde_json::json!({"type": "input_file",
            "file_data": "Data:APPLICATION/Pdf,AA=="}),
        // PDF by URL (wave 69 batch A): Anthropic document
        // url source and OpenAI file_url, query/fragment
        // stripped before the path-suffix check.
        serde_json::json!({"type": "document", "source": {
            "type": "url", "url": "https://example.test/x.pdf"}}),
        serde_json::json!({"type": "input_file",
            "file_url": "https://example.test/x.PDF?download=1"}),
        serde_json::json!({"type": "document", "source": {
            "type": "url", "url": "https://example.test/x.pdf#page=2"}}),
        serde_json::json!({"type": "file", "file": {
            "file_url": "https://example.test/dir/x.pdf?sig=abc#frag"}}),
    ] {
        assert_eq!(required(part), [Capability::Pdf]);
    }
    // A large payload is judged by its bounded prefix /
    // suffix alone and still detected (wave 69 batch A:
    // no whole-payload lowercase copy).
    let large = "A".repeat(1_000_000);
    assert_eq!(
        required(serde_json::json!({"type": "input_file",
            "file_data": format!("DATA:Application/PDF;base64,{large}")})),
        [Capability::Pdf]
    );
    assert_eq!(
        required(serde_json::json!({"type": "file", "file": {
            "filename": format!("{large}.PDF")}})),
        [Capability::Pdf]
    );
    // No evidence, no claim: bare file_id, other types,
    // empty payloads.
    for part in [
        serde_json::json!({"type": "input_file", "file_id": "file_1"}),
        serde_json::json!({"type": "document", "source": {
            "type": "file", "file_id": "file_1"}}),
        serde_json::json!({"type": "file", "file": {"filename": "a.txt",
            "file_data": "data:text/plain;base64,AA=="}}),
        serde_json::json!({"type": "input_audio", "input_audio": {"data": ""}}),
        serde_json::json!({"type": "input_audio"}),
        serde_json::json!({"type": "video_url", "video_url": {"url": ""}}),
        serde_json::json!({"type": "text", "text": "a.pdf and video_url"}),
        // PDF-by-URL negatives (wave 69 batch A): a non-pdf
        // path, and `.pdf` only in the query or fragment,
        // claim nothing.
        serde_json::json!({"type": "document", "source": {
            "type": "url", "url": "https://example.test/x.txt"}}),
        serde_json::json!({"type": "input_file",
            "file_url": "https://example.test/download?file=x.pdf"}),
        serde_json::json!({"type": "input_file",
            "file_url": "https://example.test/x#y.pdf"}),
        serde_json::json!({"type": "input_file",
            "file_url": "https://example.test/x.pdf/"}),
        // A data URI whose media type merely starts like
        // pdf but continues past the delimiter is not pdf.
        serde_json::json!({"type": "input_file",
            "file_data": "data:application/pdfx;base64,AA=="}),
    ] {
        assert_eq!(required(part), [], "no evidence claims nothing");
    }
    // Audio / video evidence shapes.
    assert_eq!(
        required(serde_json::json!({"type": "input_audio",
            "input_audio": {"data": "AAAA", "format": "wav"}})),
        [Capability::AudioInput]
    );
    assert_eq!(
        required(serde_json::json!({"type": "input_audio", "data": "AAAA"})),
        [Capability::AudioInput]
    );
    for part in [
        serde_json::json!({"type": "video_url",
            "video_url": {"url": "https://example.test/v.mp4"}}),
        serde_json::json!({"type": "input_video", "data": "AAAA"}),
        serde_json::json!({"type": "video", "url": "https://example.test/v"}),
        serde_json::json!({"type": "video_url",
            "video_url": "https://example.test/v.mp4"}),
    ] {
        assert_eq!(required(part), [Capability::VideoInput]);
    }
    // Whole history: an earlier turn and a nested
    // tool_result part both count; combined set is
    // deterministic.
    let body = serde_json::json!({"messages": [
        {"role": "user", "content": [
            {"type": "input_audio", "input_audio": {"data": "AAAA"}}]},
        {"role": "assistant", "content": "ok"},
        {"role": "user", "content": [
            {"type": "tool_result", "content": [
                {"type": "document", "title": "q3.pdf",
                 "source": {"type": "text", "media_type": "text/plain",
                            "data": "x"}}]}]},
    ]});
    assert_eq!(
        request_required_modalities(&body),
        [Capability::Pdf, Capability::AudioInput]
    );
}

#[tokio::test]
async fn modality_unproven_demotes_behind_proven_never_excluded() {
    use vibe_router_core::Capability;
    // a/x + c/z state nothing (unknown, kept), b/y proves
    // pdf: b serves first, demoted entries explain the
    // pass-over, and fell_back_past counts only the
    // demoted candidate ahead of the server.
    let mut capabilities = HashMap::new();
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    let (r, upstream) = modality_router(&["a/x", "b/y", "c/z"], capabilities);
    let mut explain = None;
    let routed = r
        .route_operation(pdf_body(), AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert_eq!(routed.fell_back_past, 1);
    let e = explain.unwrap();
    assert_eq!(
        outcomes(&e),
        ["demoted_modality", "demoted_modality", "served"]
    );
    assert_eq!(e.fell_back_past, Some(1));
}

#[tokio::test]
async fn modality_inert_when_none_or_all_proven_or_no_evidence() {
    use vibe_router_core::Capability;
    // None proven: original order stands (unknown is not
    // incapability, nobody is demoted).
    let (r, _u) = modality_router(&["a/x", "b/y"], HashMap::new());
    let routed = r.route(pdf_body()).await.unwrap();
    assert_eq!(routed.provider, "a", "none proven: order unchanged");
    // All proven: order unchanged.
    let mut capabilities = HashMap::new();
    capabilities.insert("a/x".to_string(), vec![Capability::Pdf]);
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    let (r, _u) = modality_router(&["a/x", "b/y"], capabilities);
    let routed = r.route(pdf_body()).await.unwrap();
    assert_eq!(routed.provider, "a", "all proven: order unchanged");
    // Partial proof is unproven: pdf+audio required, b/y
    // proves only pdf, c/z proves both.
    let mut capabilities = HashMap::new();
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    capabilities.insert(
        "c/z".to_string(),
        vec![Capability::Pdf, Capability::AudioInput],
    );
    let (r, _u) = modality_router(&["a/x", "b/y", "c/z"], capabilities);
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": [
            {"type": "input_file", "filename": "a.pdf",
             "file_data": "data:application/pdf;base64,AA=="},
            {"type": "input_audio", "input_audio": {"data": "AAAA"}},
        ]}],
    });
    let routed = r.route(body).await.unwrap();
    assert_eq!(
        routed.provider, "c",
        "only the fully proven candidate leads"
    );
    // No modality evidence: stated capabilities do not
    // reorder a plain request.
    let mut capabilities = HashMap::new();
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    let (r, _u) = modality_router(&["a/x", "b/y"], capabilities);
    let body = serde_json::json!({"model": "chain",
        "messages": [{"role": "user", "content": "hi"}]});
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "a");
}

#[tokio::test]
async fn modality_tier_is_least_significant_demotion_bit() {
    use vibe_router_core::Capability;
    // Tier = too_small*4 + incapable*2 + modality_unproven:
    // d/w proven+capable+fits (0), a/x unproven (1),
    // b/y proven but tool-incapable (2), c/z proven but
    // too-small (4). Fail d and a so the attempt order
    // proves a before b before c.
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
    scripts.insert("x".to_string(), vec![Script::Json(500, err_body("down"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    scripts.insert("w".to_string(), vec![Script::Json(500, err_body("down"))]);
    let mut capabilities = HashMap::new();
    for model in ["b/y", "c/z", "d/w"] {
        capabilities.insert(model.to_string(), vec![Capability::Pdf]);
    }
    let mut metadata = HashMap::new();
    metadata.insert("b/y".to_string(), (Some(false), None, None));
    let mut contexts = HashMap::new();
    contexts.insert("c/z".to_string(), 1u32);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_capabilities(capabilities)
            .with_metadata(metadata)
            .with_contexts(contexts),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let mut body = pdf_body();
    body["tools"] = serde_json::json!([{"type": "function", "function": {"name": "f"}}]);
    let routed = r.route(body).await.unwrap();
    assert_eq!(routed.provider, "b");
    let attempted: Vec<String> = upstream
        .seen_bodies
        .lock()
        .iter()
        .map(|b| b["model"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(attempted, ["w", "x", "y"], "tier order 0 < 1 < 2 < 4");
}

#[tokio::test]
async fn modality_pin_is_not_promoted_across_the_tier() {
    use vibe_router_core::Capability;
    // Affinity pin a/x is modality-unproven, b/y proven:
    // the pin stays in its tier, b serves.
    let mut capabilities = HashMap::new();
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    let (r, _u) = modality_router(&["a/x", "b/y"], capabilities);
    let store = affinity_store_with(Some("a/x"));
    let r = r.with_affinity_store(store);
    let mut body = pdf_body();
    body["_vibe_affinity"] = serde_json::json!(format!("{}:session_header:chain", "07".repeat(16)));
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b", "pin never crosses the modality tier");
}

#[tokio::test]
async fn modality_side_endpoint_is_inert() {
    use vibe_router_core::{Capability, UpstreamOperation};
    // Side endpoints keep the strict stated-capability
    // gate; chat modality evidence in the body does not
    // demote an embeddings-proven head that lacks pdf.
    let mut capabilities = HashMap::new();
    capabilities.insert("a/x".to_string(), vec![Capability::Embeddings]);
    capabilities.insert(
        "b/y".to_string(),
        vec![Capability::Embeddings, Capability::Pdf],
    );
    let (r, _u) = modality_router(&["a/x", "b/y"], capabilities);
    let mut explain = None;
    let routed = r
        .route_operation(
            serde_json::json!({"model": "chain", "input": "hi",
                "messages": [{"role": "user", "content": [
                    {"type": "input_file", "filename": "a.pdf",
                     "file_data": "data:application/pdf;base64,AA=="}]}]}),
            UpstreamOperation::Embeddings,
            None,
            &mut explain,
        )
        .await
        .unwrap();
    assert_eq!(routed.provider, "a", "side order unchanged by modality");
}

#[tokio::test]
async fn modality_count_tokens_head_mirrors_the_walk() {
    use super::CountTokensOutcome;
    use vibe_router_core::Capability;
    // Anthropic-shaped count body with a pdf document:
    // the proven candidate is the head, as in the walk.
    let mut capabilities = HashMap::new();
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    let (r, _u) = modality_router(&["a/x", "b/y"], capabilities);
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64",
             "media_type": "application/pdf", "data": "AA=="}},
            {"type": "text", "text": "summarize"},
        ]}],
    });
    let outcome = r
        .count_tokens(
            body,
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted { candidate, .. } => {
            assert_eq!(candidate, "b/y", "count head is the proven candidate");
        }
        other => panic!("expected counted, got {other:?}"),
    }
}

#[tokio::test]
async fn modality_and_capability_demotions_have_distinct_codes() {
    use vibe_router_core::Capability;
    // Wave 69 batch A: a/x is both modality-unproven (no
    // stated pdf) and stated tool-incapable; b/y proves pdf
    // and tools. The trail must carry each demotion reason
    // once for a/x, under distinct codes — before the fix
    // both entries read `demoted_capability` and were
    // indistinguishable.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::Json(200, ok_body("x"))]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let mut capabilities = HashMap::new();
    capabilities.insert("b/y".to_string(), vec![Capability::Pdf]);
    let mut metadata = HashMap::new();
    metadata.insert("a/x".to_string(), (Some(false), None, None));
    metadata.insert("b/y".to_string(), (Some(true), None, None));
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_capabilities(capabilities)
            .with_metadata(metadata),
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream,
        quick_policy(),
    );
    let mut body = pdf_body();
    body["tools"] = serde_json::json!([{"type": "function", "function": {"name": "f"}}]);
    let mut explain = None;
    let routed = r
        .route_operation(body, AffinityOp::Chat, None, &mut explain)
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");
    let e = explain.unwrap();
    assert_eq!(
        outcomes(&e),
        ["demoted_modality", "demoted_capability", "served"]
    );
    // Both demotion entries name the same candidate, once
    // per reason.
    assert_eq!(e.attempts[0].candidate, "a/x");
    assert_eq!(e.attempts[1].candidate, "a/x");
    assert_eq!(e.attempts[2].candidate, "b/y");
}

// -- client deadline (wave 72 batch B) --------------------------------------

async fn explained_deadline<C: ErrorClassifier>(
    r: &Router<MapRegistry, NoopHealth, C, ScriptedUpstream>,
    body: serde_json::Value,
    deadline: Option<vibe_router_core::ClientDeadline>,
) -> (Result<Routed, RouterError>, RouteExplanation) {
    let mut explain = None;
    let routed = r
        .route_operation_traced(
            body,
            vibe_router_core::UpstreamOperation::Chat,
            None,
            &mut explain,
            None,
            deadline,
        )
        .await;
    (routed, explain.expect("sink filled on every return"))
}

fn client_deadline(requested_ms: u64) -> Option<vibe_router_core::ClientDeadline> {
    // Operator budget in these tests is quick_policy's 5s
    // unless stated; resolve against it like ingress does.
    Some(vibe_router_core::ClientDeadline::resolve(
        requested_ms,
        5_000,
    ))
}

#[tokio::test]
async fn client_deadline_slow_primary_fast_backup_serves_inside_deadline() {
    // The per-member cap cuts the slow primary at 100ms;
    // the backup serves well inside the 2s client
    // deadline. min(member cap, client deadline) composes:
    // the member bound is the one that bound the primary.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_secs(2),
            200,
            ok_body("x"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_elapsed: Some(Duration::from_millis(100)),
            ..quick_policy()
        },
    );
    let started = std::time::Instant::now();
    let (routed, e) = explained_deadline(&r, chain_body(), client_deadline(2_000)).await;
    assert_eq!(routed.expect("backup serves").provider, "b");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        e.deadline_source,
        Some(vibe_router_core::DeadlineSource::Client)
    );
    assert_eq!(e.deadline_ms, Some(2_000));
    assert!(!e.deadline_exhausted, "served inside the deadline");
    assert!(e.attempts[0].member_budget_exhausted);
}

#[tokio::test]
async fn client_deadline_shorter_than_both_terminates_naming_the_deadline() {
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    for model in ["x", "y"] {
        scripts.insert(
            model.to_string(),
            vec![Script::DelayedJson(
                Duration::from_secs(2),
                200,
                ok_body(model),
            )],
        );
    }
    let r = router_with(chains, scripts, quick_policy());
    let started = std::time::Instant::now();
    let (routed, e) = explained_deadline(&r, chain_body(), client_deadline(200)).await;
    let err = routed.expect_err("deadline shorter than both is terminal");
    assert_eq!(err.status(), 504, "{}", err.message());
    assert!(
        err.message().contains("client deadline exhausted"),
        "terminal detail names the client deadline: {}",
        err.message()
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert!(e.deadline_exhausted);
    assert_eq!(
        outcomes(&e),
        ["failed", "not_tried_deadline"],
        "the backup was never contacted past the deadline"
    );
}

#[tokio::test]
async fn client_deadline_truncates_retry_sleep() {
    // A 500ms retry sleep that fits the 5s operator budget
    // but not the 200ms client deadline is not slept; the
    // contacted 503 stands (not misreported as a timeout).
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
        quick_policy(),
    );
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let started = std::time::Instant::now();
    let (routed, e) = explained_deadline(&r, body, client_deadline(200)).await;
    let err = routed.expect_err("retry sleep past the deadline is terminal here");
    assert_eq!(err.status(), 503, "{}", err.message());
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(e.attempts[0].sends, 1, "no retry send past the deadline");
    assert!(e.deadline_exhausted);
}

#[tokio::test]
async fn client_deadline_refuses_blocked_wait_crossing_it() {
    // Every candidate cooling for 5s: the wait fits the
    // 10s blocked-wait cap but crosses the 300ms client
    // deadline, so the walk fails fast instead of sleeping
    // past the bound the client stated.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    for model in ["x", "y"] {
        scripts.insert(
            model.to_string(),
            vec![Script::LocalCooling(Duration::from_secs(5))],
        );
    }
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_blocked_wait: Duration::from_secs(10),
            ..quick_policy()
        },
    );
    let started = std::time::Instant::now();
    let (routed, e) = explained_deadline(&r, chain_body(), client_deadline(300)).await;
    routed.expect_err("blocked past the deadline is terminal");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "did not sleep toward the reopen: {:?}",
        started.elapsed()
    );
    assert!(e.deadline_exhausted);
}

#[tokio::test]
async fn client_deadline_blocked_wait_inside_it_still_serves() {
    // A reopen inside both the blocked-wait cap and the
    // client deadline still waits and retries.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![
            Script::LocalCooling(Duration::from_millis(150)),
            Script::Json(200, ok_body("m")),
        ],
    );
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let started = std::time::Instant::now();
    let (routed, e) = explained_deadline(&r, body, client_deadline(2_000)).await;
    routed.expect("wait inside the deadline serves");
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "{:?}",
        started.elapsed()
    );
    assert!(!e.deadline_exhausted);
}

#[tokio::test]
async fn client_deadline_binds_below_a_larger_member_cap() {
    // min() the other way: member cap 5s, client deadline
    // 200ms — the deadline cuts the slow primary, the
    // backup is not tried, and the member flag does not
    // claim a bound that never bound.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::DelayedJson(
            Duration::from_secs(2),
            200,
            ok_body("x"),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(
        chains,
        scripts,
        Policy {
            max_member_elapsed: Some(Duration::from_secs(5)),
            ..quick_policy()
        },
    );
    let (routed, e) = explained_deadline(&r, chain_body(), client_deadline(200)).await;
    let err = routed.expect_err("deadline cuts the walk");
    assert!(
        err.message().contains("client deadline"),
        "{}",
        err.message()
    );
    assert!(e.deadline_exhausted);
    assert!(
        !e.attempts[0].member_budget_exhausted,
        "the member cap never bound"
    );
    assert_eq!(outcomes(&e), ["failed", "not_tried_deadline"]);
}

#[tokio::test]
async fn client_deadline_never_kills_an_opened_stream() {
    // The stream opens immediately, inside a 50ms client
    // deadline; routing returns it and the deadline
    // passing afterwards does not retroactively exhaust.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Stream]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": [], "stream": true});
    let (routed, e) = explained_deadline(&r, body, client_deadline(50)).await;
    let routed = routed.expect("stream opened inside the deadline");
    assert!(matches!(routed.response, UpstreamResponse::Stream { .. }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!e.deadline_exhausted);
    assert_eq!(e.deadline_ms, Some(50));
}

#[tokio::test]
async fn explanation_deadline_fields_only_when_client_set() {
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::Json(200, ok_body("m"))]);
    let r = router_with(chains, scripts, quick_policy());
    let body = serde_json::json!({"model": "p/m", "messages": []});
    let (routed, e) = explained_deadline(&r, body.clone(), None).await;
    routed.expect("serves");
    assert_eq!(e.deadline_source, None);
    assert_eq!(e.deadline_ms, None);
    assert!(!e.deadline_exhausted);

    // Clamped: asked past the operator budget, the
    // explanation states the operator source and the
    // effective (operator) bound.
    let clamped = Some(vibe_router_core::ClientDeadline::resolve(999_999, 5_000));
    let (routed, e) = explained_deadline(&r, body, clamped).await;
    routed.expect("serves");
    assert_eq!(
        e.deadline_source,
        Some(vibe_router_core::DeadlineSource::Operator)
    );
    assert_eq!(e.deadline_ms, Some(5_000));
    assert!(!e.deadline_exhausted);
}

// -- wave 81 batch A: upstream error fields + converter refusals -----------

#[tokio::test]
async fn upstream_error_fields_survive_terminal_selection() {
    // The upstream's stated code/param/type used to be
    // destroyed terminally: every failure read
    // `upstream_error` / `rate_limit_exceeded` with
    // `param: null`, so clients could not branch on
    // `insufficient_quota` vs a plain rate limit, or fix
    // the named parameter.
    let cases: [(
        u16,
        serde_json::Value,
        serde_json::Value,
        &str,
        serde_json::Value,
    ); 5] = [
        (
            400,
            serde_json::json!({"error": {"message": "temperature too high",
                "code": "invalid_value", "type": "invalid_request_error",
                "param": "temperature"}}),
            serde_json::json!("invalid_value"),
            "invalid_request_error",
            serde_json::json!("temperature"),
        ),
        (
            429,
            serde_json::json!({"error": {"message": "quota exhausted",
                "code": "insufficient_quota", "type": "insufficient_quota",
                "param": null}}),
            serde_json::json!("insufficient_quota"),
            "insufficient_quota",
            serde_json::Value::Null,
        ),
        (
            401,
            serde_json::json!({"error": {"message": "bad key",
                "code": "invalid_api_key", "type": "authentication_error"}}),
            serde_json::json!("invalid_api_key"),
            "authentication_error",
            serde_json::Value::Null,
        ),
        (
            404,
            serde_json::json!({"error": {"message": "no such model",
                "code": "model_not_found", "type": "invalid_request_error",
                "param": "model"}}),
            serde_json::json!("model_not_found"),
            "invalid_request_error",
            serde_json::json!("model"),
        ),
        // Gemini shape: numeric code, `status` carries the type.
        (
            429,
            serde_json::json!({"error": {"code": 429, "message": "quota",
                "status": "RESOURCE_EXHAUSTED"}}),
            serde_json::json!(429),
            "RESOURCE_EXHAUSTED",
            serde_json::Value::Null,
        ),
    ];
    for (status, body, code, err_type, param) in cases {
        let mut chains = HashMap::new();
        chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
        let mut scripts = HashMap::new();
        scripts.insert("m".to_string(), vec![Script::Json(status, body)]);
        let r = router_with(chains, scripts, quick_policy());
        let err = r
            .route(serde_json::json!({"model": "p/m", "messages": []}))
            .await
            .unwrap_err();
        assert_eq!(err.status(), status, "{}", err.message());
        let json = err.to_json();
        assert_eq!(json["error"]["code"], code, "{status}: {json}");
        assert_eq!(json["error"]["type"], err_type, "{status}: {json}");
        assert_eq!(json["error"]["param"], param, "{status}: {json}");
        // The classifier still sees the code appended to its
        // detail, but the client message must not duplicate
        // it once it rides structured.
        assert!(
            !err.message().contains("(code:"),
            "{status}: {}",
            err.message()
        );
    }
}

#[tokio::test]
async fn upstream_error_fields_are_the_terminal_winners_and_garbage_falls_back() {
    // Failover A 503 then B 429: the terminal fields are B's,
    // not A's and not the router defaults.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            503,
            serde_json::json!({"error": {"message": "overloaded",
                "code": "overloaded_a", "type": "server_error",
                "param": "a_param"}}),
        )],
    );
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(
            429,
            serde_json::json!({"error": {"message": "quota exhausted",
                "code": "insufficient_quota", "type": "insufficient_quota"}}),
        )],
    );
    let r = router_with(chains, scripts, quick_policy());
    let err = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 429);
    let json = err.to_json();
    assert_eq!(json["error"]["code"], "insufficient_quota", "{json}");
    assert_eq!(json["error"]["type"], "insufficient_quota", "{json}");
    assert_eq!(json["error"]["param"], serde_json::Value::Null, "{json}");

    // Garbage / markup / overlong stated fields fall back to
    // the router defaults instead of echoing upstream junk.
    let long = "x".repeat(200);
    for (status, code, err_type) in [
        (400, "upstream_error", "invalid_request_error"),
        (429, "rate_limit_exceeded", "rate_limit_error"),
    ] {
        let mut chains = HashMap::new();
        chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
        let mut scripts = HashMap::new();
        scripts.insert(
            "m".to_string(),
            vec![Script::Json(
                status,
                serde_json::json!({"error": {"message": "bad",
                    "code": "<script>alert(1)</script>",
                    "type": long,
                    "param": "a b<script>"}}),
            )],
        );
        let r = router_with(chains, scripts, quick_policy());
        let err = r
            .route(serde_json::json!({"model": "p/m", "messages": []}))
            .await
            .unwrap_err();
        let json = err.to_json();
        assert_eq!(json["error"]["code"], code, "{status}: {json}");
        assert_eq!(json["error"]["type"], err_type, "{status}: {json}");
        assert_eq!(json["error"]["param"], serde_json::Value::Null, "{json}");
    }
}

#[tokio::test]
async fn converter_refusal_chain_terminals() {
    // A chain where every candidate refuses locally because
    // the request cannot be expressed in its wire shape is a
    // 400, not a 503 availability failure.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert("m".to_string(), vec![Script::FormatMismatch]);
    let r = router_with(chains, scripts, quick_policy());
    let err = r
        .route(serde_json::json!({"model": "p/m", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 400, "{}", err.message());

    // Mixed chain: the refusal fails over and the capable
    // candidate serves.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::FormatMismatch]);
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    let r = router_with(chains, scripts, quick_policy());
    let routed = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap();
    assert_eq!(routed.provider, "b");

    // Refusal plus a merely-cooling candidate: the blocked
    // verdict with Retry-After is actionable, not the 400.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    health.record("b/y", Outcome::fallback(503));
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert("x".to_string(), vec![Script::FormatMismatch]);
    let r = health_router(chains, scripts, health);
    let err = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 503, "{}", err.message());
    assert!(
        err.retry_after_secs().is_some_and(|secs| secs > 0),
        "blocked reopen advertised"
    );

    // Wave 91 batch C H2: an Anthropic-only request, a
    // format refusal, and a merely-cooling sibling whose
    // format also cannot serve it: the 400 format refusal
    // is the verdict, not a 503 inviting a retry that can
    // never succeed. The mirror (cooling Anthropic
    // sibling, which could serve) stays 503 + Retry-After.
    for (sibling_format, want) in [
        (vibe_router_core::WireFormat::OpenAi, 400),
        (vibe_router_core::WireFormat::Anthropic, 503),
    ] {
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(60),
        ));
        health.record("b/y", Outcome::fallback(503));
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/y".to_string()],
        );
        let mut formats = HashMap::new();
        formats.insert("b/y".to_string(), sibling_format);
        let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::FormatMismatch]);
        let r = Router::new(
            registry,
            health,
            Arc::new(TestClassifier),
            Arc::new(ScriptedUpstream::new(scripts)),
            quick_policy(),
        );
        let err = r
            .route(serde_json::json!({
                "model": "chain", "messages": [],
                "_vibe_require_anthropic_format": true,
                "_vibe_require_anthropic_reason": "`mcp_servers`"
            }))
            .await
            .unwrap_err();
        assert_eq!(err.status(), want, "{sibling_format}: {}", err.message());
        if want == 503 {
            assert!(
                err.retry_after_secs().is_some_and(|secs| secs > 0),
                "blocked reopen advertised"
            );
        }
    }

    // A generic local refusal (SSRF block, missing secret)
    // stays 503: it is not the request's fault.
    let mut chains = HashMap::new();
    chains.insert("p/m".to_string(), vec!["p/m".to_string()]);
    let mut scripts = HashMap::new();
    scripts.insert(
        "m".to_string(),
        vec![Script::Local("SSRF guard blocked the target".into())],
    );
    let r = router_with(chains, scripts, quick_policy());
    let err = r
        .route(serde_json::json!({"model": "p/m", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 503, "{}", err.message());
}

#[tokio::test]
async fn count_tokens_native_forward_strips_generation_fields_wave84() {
    // Wave 84 batch A: the native count forward cloned
    // the generating body whole, leaking generation-only
    // fields and router metadata tags to an endpoint
    // whose schema has neither. The forwarded clone
    // strips them; metadata reduces to {user_id}.
    use super::CountTokensOutcome;
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 7}))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "chain",
                "messages": [{"role": "user", "content": "hello"}],
                "system": "sys",
                "max_tokens": 512,
                "max_completion_tokens": 512,
                "stream": true,
                "temperature": 0.5,
                "top_p": 0.9,
                "top_k": 40,
                "stop_sequences": ["END"],
                "metadata": {"user_id": "u-1", "tags": ["t1"]},
                "tools": [{"name": "f",
                           "input_schema": {"type": "object"}}]
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted { native, .. } => assert!(native),
        other => panic!("expected counted, got {other:?}"),
    }
    let bodies = upstream.seen_bodies.lock();
    assert_eq!(bodies.len(), 1);
    let forward = &bodies[0];
    for field in [
        "max_tokens",
        "max_completion_tokens",
        "stream",
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
    ] {
        assert!(forward.get(field).is_none(), "{field} leaked: {forward}");
    }
    assert_eq!(
        forward["metadata"],
        serde_json::json!({"user_id": "u-1"}),
        "{forward}"
    );
    // Count-relevant fields ride unchanged.
    assert_eq!(forward["model"], "x");
    assert_eq!(forward["system"], "sys");
    assert!(forward["tools"].is_array(), "{forward}");
    assert!(forward["messages"].is_array(), "{forward}");
}

#[tokio::test]
async fn count_tokens_native_forward_strips_nested_vibe_markers_wave87() {
    // Wave 87 batch A: only top-level `_vibe_*` markers
    // were stripped before a native count forward, so a
    // marker nested in a message, tool, or metadata
    // object rode verbatim upstream. The forward strips
    // recursively; `openai-beta` signals as dropped on
    // the native count, and both betas signal on a
    // local estimate.
    use super::CountTokensOutcome;
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 7}))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "_vibe_top": 1,
        "messages": [{"role": "user", "_vibe_turn": 0,
                      "content": [{"type": "text", "text": "hello",
                                   "_vibe_block": true}]}],
        "tools": [{"name": "f", "_vibe_anthropic_tool": {"name": "f"},
                   "input_schema": {"type": "object",
                                    "properties": {"_vibe_prop": {"type": "string"}}}}],
        "metadata": {"user_id": "u-1", "_vibe_tags": ["t"]}
    });
    let outcome = r
        .count_tokens_traced(
            body.clone(),
            Some("flag-a-2025-01-01".to_string()),
            None,
            Some("assistants=v2".to_string()),
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
            None,
            None,
            0,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            native,
            dropped_fields,
            ..
        } => {
            assert!(native);
            assert_eq!(dropped_fields, ["openai-beta"]);
        }
        other => panic!("expected counted, got {other:?}"),
    }
    {
        let bodies = upstream.seen_bodies.lock();
        assert_eq!(bodies.len(), 1);
        assert!(
            !bodies[0].to_string().contains("_vibe_"),
            "nested marker leaked: {}",
            bodies[0]
        );
    }
    // Guardrails applying (allow_native false): estimate,
    // both betas and the version signalled dropped
    // (wave 89 batch A), nobody contacted.
    let outcome = r
        .count_tokens_traced(
            body,
            Some("flag-a-2025-01-01".to_string()),
            Some("2024-10-22".to_string()),
            Some("assistants=v2".to_string()),
            vibe_router_core::DataPolicyRequirement::default(),
            false,
            None,
            None,
            None,
            None,
            0,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            native,
            dropped_fields,
            ..
        } => {
            assert!(!native);
            assert_eq!(
                dropped_fields,
                ["anthropic-beta", "anthropic-version", "openai-beta"]
            );
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(
        upstream.seen_bodies.lock().len(),
        1,
        "estimate contacts nobody"
    );
}

#[tokio::test]
async fn count_tokens_estimate_signals_unread_body_fields_wave97() {
    // Wave 97 batch C: the local estimate reads only
    // system/messages/tools, so an unknown top-level
    // field (or an Anthropic-only known field) vanished
    // with no signal — while the same body on
    // /v1/messages refuses this candidate by name. The
    // estimate now names every body field it did not
    // read that a generating request would bag or
    // require an Anthropic candidate for; inert
    // generating fields (wave 94) stay unsignalled.
    use super::CountTokensOutcome;
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    // No format stated: not Anthropic, so the count
    // estimates locally and contacts nobody.
    let registry = Arc::new(MapRegistry::new(chains));
    let upstream = Arc::new(ScriptedUpstream::new(HashMap::new()));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "chain",
                "messages": [{"role": "user", "content": "hello"}],
                "max_tokens": 512,
                "temperature": 0.5,
                "tool_choice": {"type": "auto"},
                "frobnicate_xyz": 1,
                "cache_control": {"type": "ephemeral"},
                "service_tier": "standard_only",
                "container": {"id": "c1"},
                "thinking": {"type": "between_tools"},
                "output_config": {"effort": "high", "vendor_knob": true},
                "empty_unknown": {},
                "null_unknown": null
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            native,
            dropped_fields,
            ..
        } => {
            assert!(!native);
            assert_eq!(
                dropped_fields,
                [
                    "cache_control",
                    "container",
                    "frobnicate_xyz",
                    "output_config",
                    "service_tier",
                    "thinking"
                ]
            );
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(upstream.seen_bodies.lock().len(), 0);
    // Standard mapped forms stay unsignalled: a plain
    // count shape drops nothing.
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "chain",
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": {"type": "enabled", "budget_tokens": 1024},
                "output_config": {"effort": "high"},
                "service_tier": "auto"
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted { dropped_fields, .. } => {
            assert!(dropped_fields.is_empty(), "{dropped_fields:?}");
        }
        other => panic!("expected counted, got {other:?}"),
    }
}

#[tokio::test]
async fn single_account_402_sibling_not_contacted_wave90() {
    // Wave 90 batch A (F3): a single-account provider
    // (pool-less, or a one-key pool — resolve stamps both
    // `provider_pool_less`) stating a 402 billing fault
    // has no second key/account for a sibling to serve
    // on: the sibling is skipped without a send or cap
    // charge and a distinct provider serves. The pooled
    // multi-key twin stays `pooled_402_sibling_still_contacted`.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "a/y".to_string(), "b/z".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(402, err_body("insufficient credits"))],
    );
    scripts.insert("y".to_string(), vec![Script::Json(200, ok_body("y"))]);
    scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
    let registry =
        Arc::new(MapRegistry::new(chains).with_pool_less_providers(vec!["a".to_string()]));
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(1800),
    ));
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        Policy {
            max_attempts: 2,
            ..quick_policy()
        },
    );
    let (routed, explain) =
        explained(&r, serde_json::json!({"model": "chain", "messages": []})).await;
    let routed = routed.expect("distinct provider serves");
    assert_eq!(routed.candidate.model, "b/z");
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "single-account 402 sibling not contacted"
    );
    assert!(
        outcomes(&explain).contains(&"blocked_cooldown"),
        "sibling explained blocked_cooldown: {:?}",
        outcomes(&explain)
    );
    assert!(
        !health.peek("a/y").is_ready(),
        "provider cooling blocks the sibling next request too"
    );
}

#[tokio::test]
async fn body_only_stated_wait_survives_terminal_wave90() {
    // Wave 90 batch A (F4): a 429 stating its wait only in
    // the body (`error.retry_after`, no header/field on
    // the response) keeps it as the terminal Retry-After;
    // a later generic 503 does not mask it.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            429,
            serde_json::json!({"error": {
                "message": "slow down",
                "type": "rate_limit_error",
                "retry_after": 3600
            }}),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy());
    let err = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 429, "got {}: {}", err.status(), err.message());
    let retry = err.retry_after_secs().expect("body-stated wait advertised");
    assert!((3500..=3600).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn all_error_finished_keeps_typed_retry_after_wave90() {
    // Wave 90 batch A (F4): a 2xx whose choices all
    // finished in a typed rate-limit error stating
    // `retry_after` in the choice error keeps that wait
    // through the driver's all-error-finished verdict.
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(
            200,
            serde_json::json!({"choices": [{
                "message": {"content": ""},
                "finish_reason": "error",
                "error": {
                    "message": "slow down",
                    "type": "rate_limit_error",
                    "retry_after": 3600
                }
            }]}),
        )],
    );
    scripts.insert("y".to_string(), vec![Script::Json(503, err_body("down"))]);
    let r = router_with(chains, scripts, quick_policy());
    let err = r
        .route(serde_json::json!({"model": "chain", "messages": []}))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 429, "got {}: {}", err.status(), err.message());
    let retry = err.retry_after_secs().expect("typed wait advertised");
    assert!((3500..=3600).contains(&retry), "retry-after {retry}");
}

#[tokio::test]
async fn count_tokens_skips_known_dead_head_wave90() {
    // Wave 90 batch B (F1): count_tokens forwarded to the
    // eligible head even when health knew it dead
    // (provider-scope cooling), every call, never failing
    // over. The count walk must skip cooldown-blocked
    // candidates (RPM alone does not skip: owner call) and
    // estimate locally with zero contact when all are
    // blocked, booking nothing either way.
    use super::CountTokensOutcome;
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    formats.insert("b/y".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 11}))],
    );
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 22}))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(1800),
    ));
    // Provider-scope cooling on a/x: the whole provider is
    // known dead, not just the model.
    health.record(
        "a/x",
        Outcome::Fallback(
            vibe_router_core::Fallback::new(429)
                .with_scope(vibe_router_core::CooldownScope::Provider)
                .with_cooldown(Duration::from_secs(600)),
        ),
    );
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let body = serde_json::json!({
        "model": "chain",
        "messages": [{"role": "user", "content": "hello"}]
    });
    let outcome = r
        .count_tokens(
            body.clone(),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            input_tokens,
            native,
            candidate,
            ..
        } => {
            assert!(native, "healthy second counts natively");
            assert_eq!(input_tokens, 22);
            assert_eq!(candidate, "b/y");
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "known-dead head never contacted"
    );
    assert_eq!(upstream.seen_bodies.lock()[0]["model"], "y");

    // Sole candidate cooling: local estimate, zero contact,
    // repeated calls stay zero-contact (nothing booked, the
    // cooldown is not refreshed by counting).
    let mut chains = HashMap::new();
    chains.insert("solo".to_string(), vec!["a/x".to_string()]);
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(MapRegistry::new(chains).with_formats(formats));
    let r = Router::new(
        registry,
        health.clone(),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    for _ in 0..3 {
        let outcome = r
            .count_tokens(
                serde_json::json!({
                    "model": "solo",
                    "messages": [{"role": "user", "content": "hello"}]
                }),
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                None,
                None,
            )
            .await
            .unwrap();
        match outcome {
            CountTokensOutcome::Counted { native, .. } => {
                assert!(!native, "all blocked estimates locally")
            }
            other => panic!("expected counted, got {other:?}"),
        }
    }
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "sole cooling candidate never contacted"
    );
}

#[tokio::test]
async fn count_tokens_pooled_all_keys_cooled_forwards_second_wave90() {
    // Wave 90 batch B (F1, pooled twin): the head's whole
    // key pool cooling (credential not servable) skips to
    // the healthy second Anthropic candidate natively;
    // the head is never contacted.
    use super::CountTokensOutcome;
    let mut chains = HashMap::new();
    chains.insert(
        "chain".to_string(),
        vec!["a/x".to_string(), "b/y".to_string()],
    );
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    formats.insert("b/y".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = Arc::new(
        MapRegistry::new(chains)
            .with_formats(formats)
            .with_credential_blocked_providers(vec!["a".to_string()]),
    );
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 11}))],
    );
    scripts.insert(
        "y".to_string(),
        vec![Script::Json(200, serde_json::json!({"input_tokens": 22}))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let r = Router::new(
        registry,
        Arc::new(NoopHealth),
        Arc::new(TestClassifier),
        upstream.clone(),
        quick_policy(),
    );
    let outcome = r
        .count_tokens(
            serde_json::json!({
                "model": "chain",
                "messages": [{"role": "user", "content": "hello"}]
            }),
            None,
            vibe_router_core::DataPolicyRequirement::default(),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    match outcome {
        CountTokensOutcome::Counted {
            input_tokens,
            native,
            candidate,
            ..
        } => {
            assert!(native);
            assert_eq!(input_tokens, 22);
            assert_eq!(candidate, "b/y");
        }
        other => panic!("expected counted, got {other:?}"),
    }
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert_eq!(upstream.seen_bodies.lock()[0]["model"], "y");
}

#[tokio::test]
async fn typed_rate_overload_auth_on_client_status_fail_over_wave93() {
    // Wave 93 batch A finding 1: a typed rate-limit /
    // overload / auth verdict on HTTP 400/409/422 stopped
    // the chain (terminal client error) while the same
    // verdict in-stream maps to 429/529/401 and fails
    // over. The driver remaps the effective status from
    // the typed/text verdict, so the tail serves; a
    // generic 400 stays terminal (pinned in wave 91).
    for (status, body) in [
        (
            400u16,
            serde_json::json!({"error": {"message": "request failed", "type": "rate_limit_error"}}),
        ),
        (409, err_body("rate limit exceeded, slow down")),
        (
            422,
            serde_json::json!({"error": {"message": "request failed", "code": "overloaded_error"}}),
        ),
        (400, err_body("the model is overloaded")),
        (
            422,
            serde_json::json!({"error": {"message": "request failed", "type": "authentication_error"}}),
        ),
        (409, err_body("invalid api key provided")),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body.clone())]);
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let r = router_with(chains, scripts, quick_policy());
        let routed = r
            .route(chain_body())
            .await
            .unwrap_or_else(|e| panic!("{status} {body} fails over: {}", e.message()));
        assert_eq!(routed.candidate.model, "b/z", "{status} {body}");
    }
    // Terminal parity: a sole typed verdict surfaces its
    // effective status, not the generic envelope's.
    for (body, want) in [
        (
            serde_json::json!({"error": {"message": "request failed", "type": "rate_limit_error"}}),
            429u16,
        ),
        (
            // Effective 529, surfaced as the terminal 503
            // an actual upstream 529 surfaces as.
            serde_json::json!({"error": {"message": "request failed", "type": "overloaded_error"}}),
            503,
        ),
        (
            serde_json::json!({"error": {"message": "request failed", "code": "invalid_api_key"}}),
            401,
        ),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(400, body.clone())]);
        let r = router_with(chains, scripts, quick_policy());
        let err = r.route(chain_body()).await.unwrap_err();
        assert_eq!(err.status(), want, "{body}: {}", err.message());
        if want == 503 {
            assert!(
                err.message().contains("529"),
                "overload verdict judged at its effective status: {}",
                err.message()
            );
        }
    }
}

#[tokio::test]
async fn quota_account_billing_wording_suppresses_same_candidate_retry_wave93() {
    // Wave 93 batch A finding 6: same-candidate retry
    // judged only the status against the retry table, so
    // a quota/account/billing verdict re-sent to the same
    // dead allowance before failing over. That wording
    // suppresses the retry whatever the table says; a
    // generic 429 still retries the same candidate.
    struct RetryClassifier;
    impl ErrorClassifier for RetryClassifier {
        fn classify(&self, status: u16, body: &str, prev: u32) -> Outcome {
            TestClassifier.classify(status, body, prev)
        }
        fn retry_for(&self, status: u16) -> Option<RetryHint> {
            matches!(status, 429 | 503).then_some(RetryHint {
                attempts: 2,
                delay: Duration::from_millis(1),
            })
        }
    }
    for (status, msg, same_candidate_serves) in [
        (429u16, "insufficient_quota: no quota left", false),
        (429, "free allowance exhausted", false),
        (503, "billing_error: payment required", false),
        (503, "account suspended", false),
        (429, "rate limit exceeded, slow down", true),
        (503, "upstream overloaded", true),
    ] {
        let mut chains = HashMap::new();
        chains.insert(
            "chain".to_string(),
            vec!["a/x".to_string(), "b/z".to_string()],
        );
        let mut scripts = HashMap::new();
        scripts.insert(
            "x".to_string(),
            vec![
                Script::Json(status, err_body(msg)),
                Script::Json(200, ok_body("x")),
            ],
        );
        scripts.insert("z".to_string(), vec![Script::Json(200, ok_body("z"))]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let r = Router::new(
            Arc::new(MapRegistry::new(chains)),
            Arc::new(NoopHealth),
            Arc::new(RetryClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let routed = r.route(chain_body()).await.expect("someone serves");
        let want = if same_candidate_serves { "a/x" } else { "b/z" };
        assert_eq!(routed.candidate.model, want, "{status} {msg}");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            2,
            "{status} {msg}: exactly one re-send or one failover"
        );
    }
}

#[tokio::test]
async fn count_tokens_records_failure_verdicts_only_wave93() {
    // Wave 93 batch A finding 5 (clearly-correct slice):
    // a native count that met a pool-less generic auth
    // verdict, a dead model, or a 429/quota verdict
    // recorded nothing, so every later count (and the
    // generating walk's head choice) re-contacted the
    // known-dead head. Record those failure verdicts
    // asymmetrically: success still records nothing, and
    // no usage/RPM/rotation state moves.
    use super::CountTokensOutcome;
    // (status, body, pool_empty, model_cooling_after)
    for (status, body, pool_empty, cooling) in [
        (401u16, err_body("invalid api key"), true, true),
        (403, err_body("invalid api key"), true, true),
        // Pooled generic auth: the transport owns key
        // rotation; the transport marks the tried key
        // (wave 99), so the model must not cool for one
        // key's verdict.
        (401, err_body("invalid api key"), false, false),
        (404, err_body("model_not_found: x"), false, true),
        (410, err_body("gone"), false, true),
        (
            429,
            serde_json::json!({"error": {"message": "insufficient_quota", "retry_after": 900}}),
            false,
            true,
        ),
        (429, err_body("rate limit exceeded"), false, true),
        // Success records nothing: no cooldown, and the
        // health entry must not read as proven by a count.
        (200, serde_json::json!({"input_tokens": 7}), true, false),
        // Generic client error: the request, not the
        // candidate; passes through, records nothing.
        (400, err_body("bad params"), true, false),
        // Wave 94 batch A: a bare 402 and clear
        // account/billing wording record the same
        // failure verdict a generating attempt books;
        // before, the count re-contacted the dead head.
        (402, err_body("nope"), false, true),
        (400, err_body("billing_error"), false, true),
        (503, err_body("account suspended"), false, true),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        let mut registry = MapRegistry::new(chains).with_formats(formats);
        if pool_empty {
            registry = registry
                .with_pool_less_providers(vec!["a".to_string()])
                .with_pool_empty_providers(vec!["a".to_string()]);
        }
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body.clone())]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let outcome = r
            .count_tokens(
                serde_json::json!({
                    "model": "chain",
                    "messages": [{"role": "user", "content": "hello"}]
                }),
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                None,
                None,
            )
            .await
            .unwrap();
        match (&outcome, status) {
            (CountTokensOutcome::Counted { native, .. }, 200) => {
                assert!(*native, "native count serves")
            }
            (CountTokensOutcome::Counted { native, .. }, _) => {
                assert!(!*native, "{status} falls back to estimate")
            }
            (CountTokensOutcome::UpstreamError { status: s, .. }, 400) => {
                assert_eq!(*s, 400, "generic 400 passes through")
            }
            (other, _) => panic!("{status} {body}: unexpected {other:?}"),
        }
        assert_eq!(
            !health.peek("a/x").is_ready(),
            cooling,
            "{status} {body} pool_empty={pool_empty}: model cooling"
        );
        if status == 200 {
            let evidence = health.evidence("a/x");
            assert!(
                evidence.last_success_age.is_none(),
                "count success proves nothing"
            );
        }
        if status == 429 && body.to_string().contains("insufficient_quota") {
            let entry = health
                .snapshot()
                .into_iter()
                .find(|m| m.model == "a/x")
                .expect("health entry");
            let remaining = entry
                .cooling_until
                .map(|until| until.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or_default();
            assert!(
                remaining > Duration::from_secs(60),
                "429/quota count verdict cools past the transient window: {remaining:?}"
            );
        }
    }
}

#[tokio::test]
async fn count_tokens_records_pooled_quota_overload_invalid_model_wave95() {
    // Wave 95 batch A: the asymmetric count verdict had
    // holes a generating attempt does not — a pooled
    // 401/403 stating quota/account/billing wording, a
    // bare 408/529, and a classifier invalid-model
    // 400/409/422 recorded nothing, so every later count
    // re-contacted the known-dead head (and the
    // invalid-model 400 surfaced terminally instead of
    // estimating). Each records at model scope (pooled
    // provider-scope verdicts downgrade; siblings stay
    // ready) and the second count is zero-contact.
    // Generic pooled auth and a generic 400 are unchanged.
    use super::CountTokensOutcome;
    for (status, body) in [
        (403u16, err_body("insufficient_quota: no quota left")),
        (401, err_body("account suspended")),
        (408, err_body("request timed out")),
        (529, err_body("overloaded_error")),
        (400, err_body("model_not_found: x")),
        (409, err_body("unknown model: x")),
        (422, err_body("invalid model: x")),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        let registry = MapRegistry::new(chains).with_formats(formats);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body.clone())]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            upstream.clone(),
            quick_policy(),
        );
        for round in 0..2 {
            let outcome = r
                .count_tokens(
                    serde_json::json!({
                        "model": "chain",
                        "messages": [{"role": "user", "content": "hello"}]
                    }),
                    None,
                    vibe_router_core::DataPolicyRequirement::default(),
                    true,
                    None,
                    None,
                )
                .await
                .unwrap();
            match outcome {
                CountTokensOutcome::Counted { native, .. } => {
                    assert!(!native, "{status} {body} round {round}: estimate")
                }
                other => panic!("{status} {body} round {round}: expected estimate, got {other:?}"),
            }
        }
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            1,
            "{status} {body}: second count zero-contact"
        );
        assert!(
            !health.peek("a/x").is_ready(),
            "{status} {body}: model cooling"
        );
        assert!(
            health.peek("a/z").is_ready(),
            "{status} {body}: pooled verdict stays model scope, sibling ready"
        );
    }
    // Unchanged at this layer: generic pooled auth
    // records nothing at model scope (the transport
    // marks the tried key, wave 99; this scripted
    // upstream has no pool), so the second count
    // contacts again.
    let mut chains = HashMap::new();
    chains.insert("chain".to_string(), vec!["a/x".to_string()]);
    let mut formats = HashMap::new();
    formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
    let registry = MapRegistry::new(chains).with_formats(formats);
    let mut scripts = HashMap::new();
    scripts.insert(
        "x".to_string(),
        vec![Script::Json(401, err_body("invalid api key"))],
    );
    let upstream = Arc::new(ScriptedUpstream::new(scripts));
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(1800),
    ));
    let r = Router::new(
        Arc::new(registry),
        health.clone(),
        Arc::new(GenericAuthClassifier),
        upstream.clone(),
        quick_policy(),
    );
    for _ in 0..2 {
        let outcome = r
            .count_tokens(
                serde_json::json!({
                    "model": "chain",
                    "messages": [{"role": "user", "content": "hello"}]
                }),
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, CountTokensOutcome::Counted { native: false, .. }),
            "generic pooled 401 estimates: {outcome:?}"
        );
    }
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
    assert!(
        health.peek("a/x").is_ready(),
        "generic pooled 401 cools nothing"
    );
}

#[tokio::test]
async fn count_tokens_records_503_overloaded_wording_wave96() {
    // Wave 96 batch A: a bare 529 records its overload
    // verdict (wave 95), but the same overloaded verdict
    // stated on a 503 recorded nothing, so every later
    // count re-contacted the overloaded head. A generic
    // 503 without overload wording stays unrecorded
    // (it may be the count endpoint alone).
    use super::CountTokensOutcome;
    // Wave 98 batch A: the same stated overload /
    // rate-limit verdict on the other 5xx envelopes
    // (500/502/504) recorded nothing either, so every
    // later count re-contacted the overloaded/limited
    // head. A generic 5xx without the stated verdict
    // stays unrecorded, exactly as generic 503 does.
    for (status, body, cooling) in [
        (503u16, err_body("overloaded_error: model overloaded"), true),
        (503, err_body("service unavailable"), false),
        (500, err_body("overloaded_error: model overloaded"), true),
        (
            502,
            err_body("rate limit exceeded, retry in 60 seconds"),
            true,
        ),
        (504, err_body("too many requests"), true),
        (500, err_body("internal error"), false),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        let registry = MapRegistry::new(chains).with_formats(formats);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body.clone())]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            upstream.clone(),
            quick_policy(),
        );
        for round in 0..2 {
            let outcome = r
                .count_tokens(
                    serde_json::json!({
                        "model": "chain",
                        "messages": [{"role": "user", "content": "hello"}]
                    }),
                    None,
                    vibe_router_core::DataPolicyRequirement::default(),
                    true,
                    None,
                    None,
                )
                .await
                .unwrap();
            assert!(
                matches!(outcome, CountTokensOutcome::Counted { native: false, .. }),
                "{status} {body} round {round}: estimate, got {outcome:?}"
            );
        }
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            if cooling { 1 } else { 2 },
            "{status} {body}: second count contact"
        );
        assert_eq!(
            !health.peek("a/x").is_ready(),
            cooling,
            "{status} {body}: cooling"
        );
    }
}

#[tokio::test]
async fn count_tokens_records_contacted_transport_failure_wave105() {
    // Wave 105 batch A: the asymmetric count verdict
    // recorded every stated HTTP fault (waves 93-98)
    // but a contacted transport failure (connect
    // refused / timeout, the generating walk's 502/504
    // fallback) recorded nothing, so every later count
    // re-contacted the known-dead head and paid the
    // connect/member-cap wait again instead of
    // estimating zero-contact. A local no-contact
    // refusal still records nothing: no upstream
    // evidence exists.
    use super::CountTokensOutcome;
    for (script, cooling) in [
        (
            Script::Transport {
                timeout: false,
                msg: "connect refused".to_string(),
            },
            true,
        ),
        (
            Script::Transport {
                timeout: true,
                msg: "timed out".to_string(),
            },
            true,
        ),
        (Script::Local("provider vanished".to_string()), false),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        let registry = MapRegistry::new(chains).with_formats(formats);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![script]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            upstream.clone(),
            quick_policy(),
        );
        for round in 0..2 {
            let outcome = r
                .count_tokens(
                    serde_json::json!({
                        "model": "chain",
                        "messages": [{"role": "user", "content": "hello"}]
                    }),
                    None,
                    vibe_router_core::DataPolicyRequirement::default(),
                    true,
                    None,
                    None,
                )
                .await
                .unwrap();
            assert!(
                matches!(outcome, CountTokensOutcome::Counted { native: false, .. }),
                "round {round}: estimate, got {outcome:?}"
            );
        }
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            if cooling { 1 } else { 2 },
            "second count contact (cooling={cooling})"
        );
        assert_eq!(
            !health.peek("a/x").is_ready(),
            cooling,
            "model cooling (cooling={cooling})"
        );
        assert!(
            health.peek("a/z").is_ready(),
            "transport verdict stays model scope, sibling ready"
        );
    }
}

#[tokio::test]
async fn member_cap_not_armed_by_metered_free_only_tail_wave93() {
    // Wave 93 batch A finding 9: has_alternative judged
    // the tail's free state only for the daily-budget
    // gate; a generated free-only (require_unmetered)
    // chain whose tail is metered armed the member cap
    // and cut the only serve to fail over to a candidate
    // execution would refuse. An unmetered tail (known-
    // free or subscription, no nonzero persisted rate)
    // still arms it.
    for (tail_free, tail_subscription, primary_serves) in [
        (Some(false), false, true),
        (None, false, true),
        (Some(true), false, false),
        (None, true, false),
    ] {
        let mut metadata = HashMap::new();
        metadata.insert("a/x".to_string(), (None, None, Some(true)));
        metadata.insert("b/y".to_string(), (None, None, tail_free));
        let mut prices = HashMap::new();
        prices.insert("b/y".to_string(), (None, tail_subscription));
        let registry = Arc::new(
            MapRegistry::new(slow_primary_chains())
                .with_metadata(metadata)
                .with_prices(prices)
                .with_require_unmetered_models(vec!["a/x".to_string(), "b/y".to_string()]),
        );
        let r = Router::new(
            registry,
            Arc::new(NoopHealth),
            Arc::new(TestClassifier),
            Arc::new(ScriptedUpstream::new(slow_primary_scripts())),
            member_cap_policy(),
        );
        let (routed, e) = explained(&r, chain_body()).await;
        let routed = routed.expect("someone serves");
        if primary_serves {
            assert_eq!(routed.provider, "a", "metered tail arms no cap");
            assert!(!e.attempts[0].member_budget_exhausted);
        } else {
            assert_eq!(routed.provider, "b", "unmetered tail arms the cap");
        }
    }
}

#[test]
fn terminal_rank_529_overload_not_masked_by_generic_wave106() {
    // Wave 106 batch A (wave-105 deferred, clearly
    // correct part): a 529 overload ranked with the
    // generic 502/503 class, so a later generic
    // failure replaced it as the terminal verdict and
    // the client lost the explicit overload signal
    // (the earliest stated wait was preserved, the
    // status/detail were not). An explicit overload
    // refusal outranks a generic failure and still
    // yields to the actionable 429/auth/402/timeout
    // verdicts.
    fn failure(status: u16) -> super::TerminalFailure {
        super::TerminalFailure {
            status,
            detail: format!("status {status}"),
            malformed: false,
            budget: false,
            format_mismatch: false,
            context_overflow: false,
            retry_after: None,
            upstream: vibe_router_core::UpstreamErrorFields::default(),
        }
    }
    let winner = |statuses: &[u16]| {
        let mut best = None;
        let mut failures = 0;
        let mut all_malformed = true;
        let mut all_format = true;
        for status in statuses {
            super::record_failure(
                &mut best,
                &mut failures,
                &mut all_malformed,
                &mut all_format,
                failure(*status),
            );
        }
        best.expect("a winner").status
    };
    assert_eq!(winner(&[529, 502]), 529);
    assert_eq!(winner(&[502, 529]), 529);
    assert_eq!(winner(&[529, 503]), 529);
    assert_eq!(winner(&[529, 429]), 429);
    assert_eq!(winner(&[529, 401]), 401);
    assert_eq!(winner(&[529, 504]), 504);
    // Generic failures keep last-wins among themselves.
    assert_eq!(winner(&[502, 503]), 503);
}

#[test]
fn terminal_rank_stated_wording_not_masked_wave116() {
    // Wave 116 batch A: a stated quota/auth/rate
    // verdict riding a generic envelope (503 rate
    // wording, 400 quota wording, 503 auth wording)
    // ranked by its envelope alone, so a later
    // generic 502/503 replaced it as the terminal
    // verdict and masked the actionable signal the
    // in-stream twin books as 429/401/402. The
    // wording verdict ranks just below the same
    // verdict stated as its own status.
    fn failure(status: u16, detail: &str) -> super::TerminalFailure {
        super::TerminalFailure {
            status,
            detail: detail.to_string(),
            malformed: false,
            budget: false,
            format_mismatch: false,
            context_overflow: false,
            retry_after: None,
            upstream: vibe_router_core::UpstreamErrorFields::default(),
        }
    }
    let winner = |failures: Vec<super::TerminalFailure>| {
        let mut best = None;
        let mut count = 0;
        let mut all_malformed = true;
        let mut all_format = true;
        for f in failures {
            super::record_failure(
                &mut best,
                &mut count,
                &mut all_malformed,
                &mut all_format,
                f,
            );
        }
        best.expect("a winner").status
    };
    // Rate/quota wording on a generic envelope is
    // not masked by a later generic failure, and
    // still yields to a real 429.
    assert_eq!(
        winner(vec![
            failure(503, "rate limit exceeded, retry in 60 seconds"),
            failure(502, "bad gateway"),
        ]),
        503
    );
    assert_eq!(
        winner(vec![
            failure(400, "insufficient_quota: no quota left"),
            failure(503, "service unavailable"),
        ]),
        400
    );
    assert_eq!(
        winner(vec![
            failure(503, "rate limit exceeded"),
            failure(429, "too many requests"),
        ]),
        429
    );
    // Auth wording on a generic envelope outranks
    // generic and explicit-4xx failures, yields to
    // a real 401.
    assert_eq!(
        winner(vec![
            failure(503, "invalid api key"),
            failure(502, "bad gateway"),
        ]),
        503
    );
    assert_eq!(
        winner(vec![
            failure(503, "invalid api key"),
            failure(404, "model_not_found: x"),
        ]),
        503
    );
    assert_eq!(
        winner(vec![
            failure(503, "invalid api key"),
            failure(401, "unauthorized"),
        ]),
        401
    );
    // Billing wording outranks a timeout, yields
    // to a real 402; overload wording ranks with
    // the explicit refusals.
    assert_eq!(
        winner(vec![
            failure(503, "billing_error: payment required"),
            failure(504, "timed out"),
        ]),
        503
    );
    assert_eq!(
        winner(vec![
            failure(503, "billing_error: payment required"),
            failure(402, "payment required"),
        ]),
        402
    );
    assert_eq!(
        winner(vec![
            failure(503, "overloaded_error: model overloaded"),
            failure(502, "bad gateway"),
        ]),
        503
    );
    // Generic failures keep last-wins among
    // themselves, wording-free. A stated transient
    // verdict (wave 126 batch A: the bad-gateway
    // reason phrase) ranks above a generic failure,
    // as the wave-117 transient wording does.
    assert_eq!(
        winner(vec![failure(502, "boom"), failure(503, "unavailable")]),
        503
    );
    assert_eq!(
        winner(vec![
            failure(502, "bad gateway"),
            failure(503, "unavailable")
        ]),
        502
    );
}

#[tokio::test]
async fn count_tokens_quota_on_client_envelope_estimates_wave116() {
    // Wave 116 batch A: a quota/account verdict
    // stated on a 409/422 envelope estimates like
    // its 402/429/503 twins, a generic 409/422
    // client error passes through like its 400
    // twin, and a pool-less
    // auth verdict on a 503 recorded nothing, so
    // every later count re-contacted the dead head.
    use super::CountTokensOutcome;
    // (status, body, pool_empty, want_upstream_error, cooling)
    for (status, body, pool_empty, upstream_error, cooling) in [
        (
            422u16,
            err_body("insufficient_quota: no quota left"),
            false,
            false,
            true,
        ),
        (
            409,
            err_body("billing_error: payment required"),
            false,
            false,
            true,
        ),
        // The 400 quota relay pin stands (wave 116):
        // the count relays the upstream 400 and still
        // records the cooling verdict.
        (
            400,
            err_body("insufficient_quota: no quota left"),
            false,
            true,
            true,
        ),
        (422, err_body("bad params"), true, true, false),
        (409, err_body("bad params"), true, true, false),
        (503, err_body("invalid api key"), true, false, true),
        // Pooled auth on a 503: the transport marks
        // the tried key; the model must not cool.
        (503, err_body("invalid api key"), false, false, false),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        let mut registry = MapRegistry::new(chains).with_formats(formats);
        if pool_empty {
            registry = registry
                .with_pool_less_providers(vec!["a".to_string()])
                .with_pool_empty_providers(vec!["a".to_string()]);
        }
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(status, body.clone())]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let outcome = r
            .count_tokens(
                serde_json::json!({
                    "model": "chain",
                    "messages": [{"role": "user", "content": "hello"}]
                }),
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                None,
                None,
            )
            .await
            .unwrap();
        if upstream_error {
            assert!(
                matches!(outcome, CountTokensOutcome::UpstreamError { status: s, .. } if s == status),
                "{status} {body}: generic client error passes through: {outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, CountTokensOutcome::Counted { native: false, .. }),
                "{status} {body}: advisory count estimates: {outcome:?}"
            );
        }
        assert_eq!(
            !health.peek("a/x").is_ready(),
            cooling,
            "{status} {body} pool_empty={pool_empty}: model cooling"
        );
    }
}

#[tokio::test]
async fn count_tokens_transient_on_client_envelope_estimates_wave117() {
    // Wave 117 batch A: a typed transient upstream
    // verdict (server_error / deadline_exceeded)
    // stated on a 400 envelope passed through as a
    // terminal client error and recorded nothing, so
    // every later count re-contacted the known-dead
    // head; it estimates and records like its
    // 502/504 twins.
    use super::CountTokensOutcome;
    for body in [
        serde_json::json!({"error": {"message": "boom", "code": "server_error"}}),
        serde_json::json!({"error": {"message": "boom", "code": "deadline_exceeded"}}),
        serde_json::json!({"error": {"message": "boom", "code": "model_not_ready"}}),
    ] {
        let mut chains = HashMap::new();
        chains.insert("chain".to_string(), vec!["a/x".to_string()]);
        let mut formats = HashMap::new();
        formats.insert("a/x".to_string(), vibe_router_core::WireFormat::Anthropic);
        let registry = MapRegistry::new(chains).with_formats(formats);
        let mut scripts = HashMap::new();
        scripts.insert("x".to_string(), vec![Script::Json(400, body.clone())]);
        let upstream = Arc::new(ScriptedUpstream::new(scripts));
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(1800),
        ));
        let r = Router::new(
            Arc::new(registry),
            health.clone(),
            Arc::new(GenericAuthClassifier),
            upstream.clone(),
            quick_policy(),
        );
        let outcome = r
            .count_tokens(
                serde_json::json!({
                    "model": "chain",
                    "messages": [{"role": "user", "content": "hello"}]
                }),
                None,
                vibe_router_core::DataPolicyRequirement::default(),
                true,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, CountTokensOutcome::Counted { native: false, .. }),
            "{body}: advisory count estimates: {outcome:?}"
        );
        assert!(
            !health.peek("a/x").is_ready(),
            "{body}: model cooling after the recorded verdict"
        );
    }
}
