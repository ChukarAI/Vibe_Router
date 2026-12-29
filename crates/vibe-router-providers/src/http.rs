//! The generic upstream HTTP transport.
//!
//! One implementation of [`UpstreamClient`] serves every configured provider.
//! Providers are *data* (`ProviderConfig` records); this code path knows nothing
//! about which brand sits at a base URL. It honors the provider's configured
//! wire format (OpenAI, Anthropic, Gemini, or Ollama), routes through a sticky tagged proxy when
//! one is registered, and rotates a multi-key pool on 429.
//!
//! Secrets are resolved at request time from their `SecretRef` — an env var is
//! re-read on every call, so a rotated key is picked up without a reload.
//!
//! Timeout semantics:
//!   * non-streaming: headers + body share ONE `connect_timeout`
//!     budget (they used to get a full timeout each, doubling the
//!     worst case);
//!   * streaming: `connect_timeout` covers headers (and a pre-stream
//!     error body), `first_chunk_timeout` covers time from request
//!     start to the first usable converted chunk — the header wait
//!     is charged against it, not added before it — and
//!     `chunk_stall_timeout` the gap between usable converted
//!     chunks. Comments, envelope frames, and partial lines are
//!     transport bytes, not output, and move neither deadline
//!     (wave 87 batch B);
//!   * when the request carries a deadline (the client request
//!     budget), every phase above and every key-rotation attempt is
//!     additionally capped at the time remaining until it, so one
//!     `execute` cannot overrun the budget by keys × timeouts. The
//!     request budget never kills an opened stream;
//!   * the opt-in total stream timeout
//!     (`strategy.stream_total_timeout_ms`, absent = disabled) is
//!     the separate cap that does: measured from stream open, it
//!     bounds every chunk wait and every forward to the client,
//!     so a trickling stream — or a slow client backing the pump
//!     up — cannot hold the stream (and its key slot) past it.
//!
//! Redirects are never followed (see `default_client`): a 3xx
//! surfaces as an ordinary upstream response for the classifier to
//! fail over on. Following one would re-send the body and any
//! custom-header credentials to a host the SSRF check never vetted.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use vibe_router_config::ConfigClassifier;
use vibe_router_core::{
    anthropic_body_usable, body_has_top_level_error, body_stated_wait_at, error_detail,
    gemini_body_usable, in_stream_error_detail, in_stream_error_status, is_account_billing_wording,
    is_auth_verdict_on_pacing_envelope, is_auth_wording, is_clear_account_wording,
    is_content_filter_error, is_content_filter_only_wording, is_context_overflow_only_wording,
    is_dead_model_only_wording, is_non_json_gateway_detail, is_overloaded_wording,
    is_permission_wording, is_quota_account_wording, is_quota_wording, is_rate_limit_wording,
    key_cooldown_floor, key_cooldown_floor_for_status, ollama_body_usable, openai_body_usable,
    openai_choice_error, openai_choice_error_finished, openai_choice_usable, read_canonical_usage,
    scrub_exact_secrets, scrub_upstream_error_message, token_field_unreadable,
    transient_upstream_status, typed_numeric_status, Auth, ChoiceFrameMode, ChoiceTracker,
    ContactSignal, ErrorClassifier, HeaderScheme, MultipartPart, Outcome, PostTerminalBound,
    ProviderEvent, ProviderEventKind, ProviderEventSink, SecretRef, StreamEvent, TransportError,
    TransportErrorKind, TtftSignal, UpstreamClient, UpstreamOperation, UpstreamRequest,
    UpstreamResponse, Usage, WireFormat,
};
use vibe_router_health::{
    parse_retry_after_ms, parse_retry_after_ms_value, HealthState, ObservedLimit,
    MAX_OBSERVED_COOLDOWN_MS,
};
use vibe_router_translate::{chunk_is_pure_trailing_usage, NdjsonDecoder, SseDecoder};

use crate::pool::InFlightGuard;
use crate::proxy::{
    no_proxy_entries_from_env, redact_proxy_url, should_bypass_proxy, ProxyEntry, ProxyOrigin,
    ProxyTag,
};
use crate::{ConfigProvider, ProviderBilling, Registry};

/// RAII owner of an extra RPM slot booked for a key-rotation
/// send. Refunds on drop only when that send never dispatched
/// (its contact signal unmarked): an unusable secret, or
/// cancellation before dispatch. A dispatched send — including
/// one abandoned by a client disconnect mid-flight — keeps its
/// charge, exactly like the driver's first-send slot. The refund
/// is RPM-only (`refund_additional`): the extra charge never
/// incremented the attempt's in-flight count.
struct ExtraSendGuard {
    health: Option<Arc<HealthState>>,
    model_id: String,
    generation: Option<u64>,
    contact: ContactSignal,
}

impl Drop for ExtraSendGuard {
    fn drop(&mut self) {
        if let (Some(health), Some(generation)) = (&self.health, self.generation) {
            if !self.contact.is_contacted() {
                health.refund_additional(&self.model_id, generation);
            }
        }
    }
}

/// RAII owner of a half-open canary claim acquired by key
/// rotation re-admission (`HealthState::charge_retry`): the
/// breaker half-opened after this attempt was admitted, so the
/// rotation send claims the single probe instead of sending
/// unclaimed past the gate. Released neutrally on drop — the
/// attempt's verdict is recorded by the driver tokenless, so
/// the breaker stays HalfOpen for the next probe — unless the
/// claim is handed to a stream pump (which records the verdict
/// with it), in which case the guard is disarmed.
struct RotationClaimGuard {
    health: Option<Arc<HealthState>>,
    model_id: String,
    claim: Option<u64>,
}

impl Drop for RotationClaimGuard {
    fn drop(&mut self) {
        if let (Some(health), Some(claim)) = (&self.health, self.claim) {
            health.release_probe_claim(&self.model_id, Some(claim));
        }
    }
}

/// Attach the pool's earliest cooling-key reopen to a terminal
/// local (no-contact) error that does not already carry one:
/// when one key's secret is unusable and the only other keys
/// are cooling, the bare missing-secret fault masked the known
/// reopen from the driver's wait-and-retry / `Retry-After`
/// path. Contacted errors are returned untouched — their
/// verdict stands on its own.
fn attach_cooling_reopen(
    resp: UpstreamResponse,
    pool: &crate::ProviderKeyPool,
) -> UpstreamResponse {
    match resp {
        UpstreamResponse::Transport(mut e) if e.retry_after.is_none() => {
            e.retry_after = pool.earliest_cooldown();
            UpstreamResponse::Transport(e)
        }
        other => other,
    }
}

/// How many buffered chunks a slow client may lag behind the upstream before
/// backpressure pauses the read.
const STREAM_BUFFER: usize = 32;

/// Hard cap on a single upstream JSON body (32 MiB, matching the inbound
/// client body limit). The old code read the whole body with
/// `response.text()`: a malicious or broken upstream could OOM the router
/// with one response.
const MAX_UPSTREAM_JSON_BYTES: usize = 32 * 1024 * 1024;
/// Error bodies need far less: 64 KiB is ample for any error message.
const MAX_UPSTREAM_ERROR_BYTES: usize = 64 * 1024;
/// Budget for the pre-request DNS safety check (S-G2); a slow resolver must
/// not stall the request indefinitely.
const DNS_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Bounds on the transport's retained caches. Proxy URLs and
/// provider ids are operator/feed-controlled strings; without a
/// cap, a feed minting distinct proxy URLs (each retaining a
/// reqwest client with its connection pool) or provider ids grew
/// both caches for the life of the process. 64 proxy clients is
/// far beyond any real proxy pool; eviction is least-recently-used
/// and only drops the cached pool — in-flight requests hold their
/// own client clone, and the next use rebuilds.
const MAX_PROXY_CLIENTS: usize = 64;

/// Per-proxy-URL clients with LRU eviction order (front = least
/// recently used). `order` and `clients` always hold the same keys.
#[derive(Default)]
struct ProxyClientCache {
    clients: HashMap<String, reqwest::Client>,
    order: VecDeque<String>,
}

impl ProxyClientCache {
    fn get(&mut self, url: &str) -> Option<reqwest::Client> {
        let client = self.clients.get(url)?.clone();
        // Mark most-recently-used. The cache is capped at
        // MAX_PROXY_CLIENTS, so the linear scan is trivial.
        self.order.retain(|u| u != url);
        self.order.push_back(url.to_string());
        Some(client)
    }

    fn insert(&mut self, url: String, client: reqwest::Client) {
        if self.clients.insert(url.clone(), client).is_none() {
            self.order.push_back(url);
        }
        while self.clients.len() > MAX_PROXY_CLIENTS {
            match self.order.pop_front() {
                Some(evicted) => {
                    self.clients.remove(&evicted);
                }
                None => break,
            }
        }
    }
}

pub struct HttpUpstream {
    client: reqwest::Client,
    registry: Arc<Registry>,
    /// Per-proxy-URL clients (reqwest binds a proxy at client build time).
    proxy_clients: Mutex<ProxyClientCache>,
    /// Health tracker that receives provider-reported rate limits
    /// (`ObservedLimit`) and proactive pacing cooldowns. Optional so the
    /// transport stays usable standalone (tests, tooling).
    health: Option<Arc<HealthState>>,
    /// Sink for provider transition events (key retired on
    /// an auth fault, pool left with no healthy keys),
    /// emitted where the mark happens. Optional so the
    /// transport stays usable standalone; emission is
    /// non-blocking by trait contract and never affects the
    /// request outcome.
    provider_events: Option<Arc<dyn ProviderEventSink>>,
    /// When true, runtime-authored providers/proxies may target
    /// loopback/link-local/private networks (operator opt-in for
    /// trusted local upstreams). Shared with the server state so
    /// a config reload is observed here and at admin validation
    /// at the same instant, not one router generation apart.
    allow_local_upstreams: Arc<AtomicBool>,
    /// The operator's error classifier (the same instance the
    /// driver books pre-stream verdicts with): a typed error
    /// landing after first content is judged by it in the
    /// stream pump, so verdict, cooldown, backoff escalation,
    /// and custom `[[error_rules]]` are identical pre/post
    /// content (wave 77 batch C). Defaults to the built-in
    /// rule table for standalone transport use.
    classifier: Arc<dyn ErrorClassifier>,
}

impl HttpUpstream {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self::with_client(registry, default_client())
    }

    pub fn with_client(registry: Arc<Registry>, client: reqwest::Client) -> Self {
        Self {
            client,
            registry,
            proxy_clients: Mutex::new(ProxyClientCache::default()),
            health: None,
            provider_events: None,
            allow_local_upstreams: Arc::new(AtomicBool::new(false)),
            classifier: Arc::new({
                let cfg = vibe_router_config::RouterConfig::default();
                ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone())
            }),
        }
    }

    /// Wire the operator's error classifier: the server
    /// passes the same `Arc` the routing driver holds, so a
    /// mid-stream typed error books exactly the verdict the
    /// same error would pre-stream (custom rules included).
    pub fn with_classifier(mut self, classifier: Arc<dyn ErrorClassifier>) -> Self {
        self.classifier = classifier;
        self
    }

    /// Wire the shared health tracker: upstream rate-limit headers are
    /// recorded into it, and single-key providers are paced through it.
    pub fn with_health(mut self, health: Arc<HealthState>) -> Self {
        self.health = Some(health);
        self
    }

    /// The operator cooldown ceiling
    /// (`limits.cooldown.max_ms`, carried by the health
    /// bounds) for observed/hinted key cooldowns, when
    /// health is wired (wave 80 audit). Standalone
    /// transport use keeps the fixed observed ceiling.
    fn operator_cooldown_max(&self) -> Option<Duration> {
        self.health.as_ref().map(|h| h.cooldown_bounds().1)
    }

    /// Wire the provider-event sink (the server's alert
    /// sink): key-pool transition marks are reported to it
    /// inline, non-blocking, exactly where they happen.
    pub fn with_provider_event_sink(mut self, sink: Arc<dyn ProviderEventSink>) -> Self {
        self.provider_events = Some(sink);
        self
    }

    /// Report the transition(s) one pool mark caused,
    /// snapshotting the pool after the mark: an auth
    /// retirement always reports `provider.auth_failed`,
    /// and any mark (auth, 429 cooldown, proactive pacing)
    /// that leaves zero healthy keys also reports
    /// `provider.exhausted`. Called only after a mark was
    /// actually recorded — pool-less attempts record no mark
    /// and emit nothing. (Missing-secret rotations emit
    /// `provider.secret_unresolvable` instead; see
    /// `emit_secret_unresolvable`.)
    /// The payload carries counts and the earliest reopen
    /// only: never a key index, identity, or secret.
    fn emit_after_mark(
        &self,
        provider: &ConfigProvider,
        upstream_status: Option<u16>,
        auth_failed: bool,
    ) {
        let Some(sink) = &self.provider_events else {
            return;
        };
        emit_pool_transition(
            sink,
            &provider.id,
            &provider.key_pool,
            upstream_status,
            auth_failed,
        );
    }

    /// Report one unresolvable-secret attempt (wave 59
    /// pooled, wave 60 pool-less): no mark was recorded,
    /// so this is its own emit path — reusing the mark
    /// transition would fabricate an exhaustion when
    /// healthy keys read zero for unrelated cooldowns.
    /// Healthy counts exclude unresolvable keys (wave 75
    /// batch A); a pool-less configured header secret
    /// snapshots 0/0.
    /// Gated by the caller so `count_tokens` emits
    /// nothing. The event carries no env var name or file
    /// path by construction.
    fn emit_secret_unresolvable(&self, provider: &ConfigProvider) {
        let Some(sink) = &self.provider_events else {
            return;
        };
        sink.provider_event(ProviderEvent {
            kind: ProviderEventKind::SecretUnresolvable,
            provider_id: provider.id.clone(),
            upstream_status: None,
            healthy_keys: provider.key_pool.healthy_keys(),
            total_keys: provider.key_pool.total_keys(),
            reopen_after: provider.key_pool.earliest_cooldown(),
        });
    }

    /// Allow runtime-authored providers to target loopback/link-local/
    /// private networks (mirrors `server.allow_local_upstreams`).
    pub fn with_allow_local_upstreams(mut self, allow: bool) -> Self {
        self.allow_local_upstreams = Arc::new(AtomicBool::new(allow));
        self
    }

    /// Share the server's live `allow_local_upstreams` atomic:
    /// reloads store into it and every router generation's
    /// transport reads the same value.
    pub fn with_allow_local_upstreams_shared(mut self, allow: Arc<AtomicBool>) -> Self {
        self.allow_local_upstreams = allow;
        self
    }

    fn allow_local_upstreams(&self) -> bool {
        self.allow_local_upstreams.load(Ordering::Relaxed)
    }

    /// Parse rate-limit headers off a response and record the observation
    /// into health (when wired). Returns the parsed limit for the caller's
    /// own cooldown decisions (key pool pacing / 429 hints).
    fn observe_headers(
        &self,
        req: &UpstreamRequest,
        headers: &reqwest::header::HeaderMap,
    ) -> Option<ObservedLimit> {
        let pairs: Vec<(String, String)> = headers
            .iter()
            .map(|(n, v)| (n.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        let observed = ObservedLimit::from_headers(
            pairs.iter().map(|(n, v)| (n.as_str(), v.as_str())),
            now_ms(),
        )?;
        // count_tokens records no observed-limit state:
        // the parsed observation still returns for the
        // caller's in-request decisions.
        if req.operation != UpstreamOperation::CountTokens {
            if let Some(health) = &self.health {
                health.record_observed_limit(&req.health_key(), observed.clone());
            }
        }
        Some(observed)
    }

    /// The wait an upstream stated on an error response, for
    /// terminal-error fidelity: a parseable `Retry-After`
    /// header as stated (unclamped by the health-cooldown
    /// ceiling — a 429 asking for an hour must not reach the
    /// client as the router's shorter local cooldown) and
    /// the observed rate-limit reset hint, longest wins
    /// (wave 94 batch A: a short positive `Retry-After`
    /// suppressed the longer stated reset).
    /// `Retry-After: 0` ("retry now") does not suppress a
    /// positive reset hint.
    fn upstream_stated_wait(
        headers: &reqwest::header::HeaderMap,
        observed: Option<&ObservedLimit>,
    ) -> Option<Duration> {
        // Duplicate `Retry-After` headers: the longest
        // stated wait wins (wave 95 batch A: the first
        // parseable value understated the wait a short
        // duplicate stated beside a longer one).
        let mut header_wait = None;
        // The `x-` prefixed spellings state the same
        // wait (wave 103 batch A), and the
        // `retry-after-seconds` spelling too (wave 105
        // batch A: it joined the observed parser in
        // wave 104, but here only the clamped observed
        // hint carried it, understating a long stated
        // wait to the client).
        for name in [
            "retry-after",
            "x-retry-after",
            "retry-after-seconds",
            "x-retry-after-seconds",
        ] {
            for value in headers.get_all(name) {
                if let Ok(raw) = value.to_str() {
                    if let Some(ms) = parse_retry_after_ms(raw, now_ms()) {
                        header_wait = header_wait.max(Some(Duration::from_millis(ms)));
                    }
                }
            }
        }
        // The millisecond spelling states the same wait
        // unclamped (wave 98 batch A): the observed hint
        // alone would cap it at the cooldown ceiling.
        for name in ["retry-after-ms", "x-retry-after-ms"] {
            for value in headers.get_all(name) {
                if let Ok(raw) = value.to_str() {
                    if let Some(ms) = parse_retry_after_ms_value(raw, now_ms()) {
                        header_wait = header_wait.max(Some(Duration::from_millis(ms)));
                    }
                }
            }
        }
        header_wait
            .max(
                observed
                    .and_then(|o| o.cooldown_hint_ms())
                    .map(Duration::from_millis),
            )
            .filter(|wait| !wait.is_zero())
    }

    /// Request-time SSRF check for a runtime-authored (non-file) provider:
    /// resolve the base URL's host and reject when any resolved address is
    /// loopback, link-local, private, or unspecified. The literal check at
    /// creation time cannot see DNS rebinding — a hostname that resolved
    /// publicly when the provider was added may later resolve privately —
    /// so this runs on every request, milliseconds before connect. File
    /// providers are trusted by the operator (local Ollama / Vibe Local are
    /// the primary use case) and are exempt; so are deployments that opted
    /// into `allow_local_upstreams`. An unresolvable host or a slow
    /// resolver fails closed.
    ///
    /// Discovery-owned registrations are the one runtime exception,
    /// and a narrow one: a provider carrying discovery's claim mark
    /// (see [`ConfigProvider::discovery_claim_base`]) whose URL
    /// still matches the peer-validated local claim may resolve to
    /// loopback/private/ULA addresses — that is the whole point of
    /// discovering LAN nodes, which otherwise registered and listed
    /// but could never execute under the default policy. The
    /// exemption is exact: a marked registration whose URL no
    /// longer matches its claim is blocked outright, a claim that
    /// is not itself local (public fallback, link-local/metadata
    /// range) gets no exemption, and every resolved address must
    /// be discovery-local, so `localhost` resolving to a metadata
    /// or public address still fails closed.
    ///
    /// Known gap, left deliberately: when a forward proxy or the
    /// cf-worker relay resolves the target, this check still
    /// resolves the base host locally (it can false-block a name
    /// only the proxy can resolve, and it cannot see what the
    /// relay resolves to). The target host itself remains the
    /// operator/feed-stated base URL either way — the proxy does
    /// not get to choose a different destination — so the check
    /// still bounds *which* host is contacted; only the final
    /// address selection is delegated. Closing the relay-side gap
    /// needs relay cooperation, not a local check.
    async fn runtime_target_is_blocked(
        &self,
        provider: &ConfigProvider,
        is_file_provider: bool,
        budget: Duration,
    ) -> bool {
        // `is_file_provider` and the discovery claim mark are
        // captured atomically with the provider snapshot whose
        // `base_url` this is: re-reading the registry here could
        // apply a newer generation's trust decision to this
        // generation's endpoint.
        if self.allow_local_upstreams() || is_file_provider {
            return false;
        }
        let base_url = &provider.transport.base_url;
        // Discovery exemption (see fn docs): only a marked
        // registration still pointing at its validated local
        // claim, and then only to discovery-local addresses.
        let discovery_exempt = match &provider.discovery_claim_base {
            Some(claim) => {
                if base_url != &format!("{claim}/v1/chat/completions") {
                    // Claim mismatch: some writer cloned the mark
                    // onto a different endpoint. Block rather than
                    // exempt the new target or reclassify it.
                    return true;
                }
                crate::discovery::claimed_base_is_exempt_local(claim)
            }
            None => false,
        };
        let Ok(url) = url::Url::parse(base_url) else {
            return true;
        };
        let Some(host) = url.host_str() else {
            return true;
        };
        let port = url.port_or_known_default().unwrap_or(443);
        // The safety check is charged against the request budget
        // like everything else; a slow resolver must not spend time
        // the deadline does not have. Wave 106 batch B: the
        // lookup also rides the shared DNS gate (see
        // `ssrf::resolve_host_bounded`) — uncapped, a wedged
        // resolver plus a send herd queued unbounded
        // blocking-pool lookups behind callers that had
        // already timed out and failed closed. Gate-full
        // past the budget fails closed exactly like a
        // lookup timeout already did.
        let lookup =
            crate::ssrf::resolve_host_bounded(host, port, DNS_CHECK_TIMEOUT.min(budget)).await;
        match lookup {
            Some(addrs) => {
                if discovery_exempt {
                    !addrs
                        .iter()
                        .all(|a| crate::ssrf::is_discovery_local_ip(&a.ip()))
                } else if host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok()
                {
                    // The URL itself names an IP literal: the full
                    // table applies, fake-IP placeholders included.
                    // (The resolver echoes the literal back, so
                    // without this branch a literal 198.18.x base
                    // URL would ride the resolved exemption.)
                    addrs.iter().any(|a| crate::ssrf::is_blocked_ip(&a.ip()))
                } else {
                    // DNS answers: fake-IP placeholders (198.18/15,
                    // documentation ranges) are allowed, every
                    // reachable non-public range stays blocked.
                    addrs
                        .iter()
                        .any(|a| crate::ssrf::is_blocked_resolved_ip(&a.ip()))
                }
            }
            _ => true,
        }
    }

    /// A client bound to a forward proxy, cached per URL. Falls back to the
    /// direct client if the proxy URL is unusable.
    ///
    /// Local targets bypass the proxy (see `should_bypass_proxy`):
    /// loopback/private/link-local/`.local` upstreams and `NO_PROXY`
    /// hosts go direct, because an egress proxy cannot reach the
    /// operator's own loopback/LAN — a local key-relay behind
    /// `Proxy::all` failed every request with a connect error that
    /// looked like the upstream was down, `NO_PROXY` notwithstanding
    /// (`Proxy::all` ignores it). Public hosts proxy exactly as
    /// before. The `NO_PROXY` entries are captured at client build;
    /// changing them needs a restart, like the direct client's
    /// system-proxy handling.
    ///
    /// Fail-open is deliberate for now (a product decision, parked):
    /// a typo'd proxy must not take every provider down. But it
    /// defeats the operator's egress intent, so the log line says
    /// so unambiguously — and the URL is redacted, because proxy
    /// URLs routinely embed `user:pass@` and the raw URL used to
    /// land in the log. The error text is scrubbed the same way:
    /// reqwest errors can embed the proxy URL.
    fn client_for_proxy(&self, url: &str) -> reqwest::Client {
        let mut cache = self.proxy_clients.lock();
        if let Some(c) = cache.get(url) {
            return c;
        }
        let redacted = redact_proxy_url(url);
        // `Proxy::all` only validates here (scheme/shape), keeping
        // the invalid-URL fail-open behavior identical; the client
        // itself gets a custom per-URL decision so local targets
        // bypass. The parsed URL carries any proxy credentials to
        // reqwest exactly as `Proxy::all` would.
        let proxy_url = match reqwest::Proxy::all(url) {
            // The parse cannot fail after `Proxy::all` accepted the
            // URL; the fallback keeps it on the same redacted
            // fail-open path instead of unwrapping.
            Ok(_) => match url::Url::parse(url) {
                Ok(u) => u,
                Err(e) => {
                    let detail = e.to_string().replace(url, &redacted);
                    tracing::warn!(
                        proxy = %redacted,
                        "invalid proxy URL: FAILING OPEN to a DIRECT connection (proxy bypassed): {detail}"
                    );
                    return self.client.clone();
                }
            },
            Err(e) => {
                let detail = e.to_string().replace(url, &redacted);
                tracing::warn!(
                    proxy = %redacted,
                    "invalid proxy URL: FAILING OPEN to a DIRECT connection (proxy bypassed): {detail}"
                );
                return self.client.clone();
            }
        };
        let no_proxy = no_proxy_entries_from_env();
        let proxy = reqwest::Proxy::custom(move |target| {
            if should_bypass_proxy(target, &no_proxy) {
                None
            } else {
                Some(proxy_url.clone())
            }
        });
        match reqwest::Client::builder()
            .pool_max_idle_per_host(8)
            // Same no-redirect policy as the direct client: the
            // proxy resolving the target does not make a 3xx to an
            // unvetted host safe to follow with credentials.
            .redirect(reqwest::redirect::Policy::none())
            .proxy(proxy)
            .build()
        {
            Ok(c) => {
                cache.insert(url.to_string(), c.clone());
                c
            }
            Err(e) => {
                let detail = e.to_string().replace(url, &redacted);
                tracing::warn!(
                    proxy = %redacted,
                    "cannot build proxy client: FAILING OPEN to a DIRECT connection (proxy bypassed): {detail}"
                );
                self.client.clone()
            }
        }
    }

    /// Use-time literal SSRF re-check for a selected proxy.
    /// Stored proxies were validated at creation, but a reload
    /// can tighten `allow_local_upstreams` afterwards — and
    /// restored entries were never re-validated against the
    /// current flag at all — so a stored proxy naming a
    /// loopback/private/link-local literal (or `localhost`)
    /// is refused here when the flag is off. Discovered
    /// proxies (env / local VPN probes) are local by
    /// construction and exempt. Literal-only, deliberately:
    /// no per-request DNS for the proxy host, so a stored
    /// hostname that rebinds to a private address stays a
    /// deferred residual (creation-time validation resolved
    /// it once). An unparseable URL is not literal-blocked;
    /// the existing invalid-proxy handling decides it.
    /// Refusal is a NotContacted transport error at the
    /// selection sites — the driver fails over to the next
    /// candidate; there is never a silent direct-egress
    /// fallback past a refused proxy.
    fn stored_proxy_is_blocked(&self, proxy: &ProxyEntry) -> bool {
        if proxy.origin != ProxyOrigin::Stored || self.allow_local_upstreams() {
            return false;
        }
        let Ok(url) = url::Url::parse(&proxy.url) else {
            return false;
        };
        match url.host() {
            Some(url::Host::Ipv4(ip)) => crate::ssrf::is_blocked_ip(&std::net::IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => crate::ssrf::is_blocked_ip(&std::net::IpAddr::V6(ip)),
            Some(url::Host::Domain(domain)) => {
                let domain = domain.trim_end_matches('.').to_ascii_lowercase();
                domain == "localhost" || domain.ends_with(".localhost")
            }
            None => false,
        }
    }

    fn blocked_proxy_error(&self, proxy: &ProxyEntry) -> UpstreamResponse {
        UpstreamResponse::Transport(transport(
            TransportErrorKind::NotContacted,
            format!(
                "stored proxy `{}` targets a local/private address and \
                 allow_local_upstreams is off; refusing to use it \
                 (no direct fallback)",
                proxy.id
            ),
        ))
    }

    /// Resolve (client, request URL, optional reverse-relay target) for a proxy.
    /// `cf-worker` entries are reverse relays (X-Target-URL); other tags are
    /// forward proxies bound into the client.
    fn route_for(
        &self,
        proxy: Option<&ProxyEntry>,
        base_url: &str,
    ) -> (reqwest::Client, String, Option<String>) {
        match proxy {
            None => (self.client.clone(), base_url.to_string(), None),
            Some(p) if p.tag == ProxyTag::CfWorker => (
                self.client.clone(),
                p.url.clone(),
                Some(base_url.to_string()),
            ),
            Some(p) => (self.client_for_proxy(&p.url), base_url.to_string(), None),
        }
    }

    /// Build one attempt's request from the caller's provider
    /// snapshot. Deliberately no registry lookup here: the URL, key
    /// pool, format, headers, and auth scheme of an attempt must all
    /// come from the same generation, even when a reload/sync swaps
    /// the registry between key attempts.
    #[allow(clippy::too_many_arguments)]
    fn build_request(
        &self,
        provider: &ConfigProvider,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
    ) -> Result<(reqwest::RequestBuilder, Vec<String>), TransportError> {
        let t = &provider.transport;
        // Multipart (transcriptions): re-encode the parsed parts
        // under a fresh boundary with this candidate's model id.
        // The transport owns Content-Type here — a configured
        // static value would not carry the boundary and the
        // upstream could not parse the form — so the header loop
        // below skips a configured `content-type` for multipart.
        // Exact secrets presented on this attempt (wave
        // 91 batch C H1): auth, secret-reference headers,
        // and the relay secret, so an upstream echoing
        // one in an error is scrubbed exactly at this
        // layer, whatever its shape or length. Wave 93
        // batch A finding 8: literal credential-named
        // header values and the request/relay URL's
        // userinfo + query values ride the same list —
        // they were presented exactly as surely, and an
        // echo of one leaked verbatim.
        let mut presented_secrets: Vec<String> = Vec::new();
        push_url_secrets(&mut presented_secrets, url);
        if let Some(target) = relay_target {
            push_url_secrets(&mut presented_secrets, target);
        }
        let mut builder = match &req.multipart {
            Some(parts) => {
                let (content_type, bytes) = encode_multipart(parts, &req.model);
                client
                    .post(url)
                    .header(reqwest::header::CONTENT_TYPE, content_type)
                    .body(bytes)
            }
            None => client.post(url).json(&req.body),
        };
        // Forward the client's `anthropic-beta` header to
        // Anthropic-shaped upstreams (beta features are opt-in per
        // request through it), unless the provider config already
        // pins its own value. Never sent to other formats.
        // `anthropic-version` follows the same rule (wave 83
        // batch A): the operator's config pin is deliberate and
        // wins; the client's stated version fills only when the
        // config states none.
        match format {
            WireFormat::Anthropic => {
                if let Some(value) = &req.anthropic_beta {
                    let configured = t
                        .headers
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case("anthropic-beta"));
                    if !configured {
                        builder = set_header(builder, "anthropic-beta", value)?;
                    }
                }
                // `anthropic-version` precedence (wave 87
                // batch A): config pin (set by the header
                // loop below) > client value > the
                // long-standing default `2023-06-01`, so an
                // Anthropic-format upstream never receives
                // a versionless request.
                let configured = t
                    .headers
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case("anthropic-version"));
                if !configured {
                    let version = req.anthropic_version.as_deref().unwrap_or("2023-06-01");
                    builder = set_header(builder, "anthropic-version", version)?;
                }
            }
            WireFormat::OpenAi => {
                // `openai-beta` (wave 87 batch A): forward
                // to OpenAI-shaped upstreams only, config
                // pin wins, exactly the anthropic-beta rule.
                if let Some(value) = &req.openai_beta {
                    let configured = t
                        .headers
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case("openai-beta"));
                    if !configured {
                        builder = set_header(builder, "openai-beta", value)?;
                    }
                }
            }
            WireFormat::Gemini | WireFormat::Ollama => {}
        }
        // W3C trace-context propagation (wave 71 batch B):
        // the client's validated trace rides every attempt
        // and every wire format (OpenAI/Anthropic/Gemini/
        // Ollama, multipart included) as ordinary headers,
        // so proxy/relay hops carry them too. A
        // provider-configured static `traceparent` /
        // `tracestate` header wins over propagation (the
        // anthropic-beta precedent): the operator pinned
        // that hop's identity deliberately. Tracing is
        // never on the failure path: a value the header
        // layer rejects is dropped and the attempt
        // proceeds untraced rather than failing inference.
        for (name, value) in [
            ("traceparent", &req.traceparent),
            ("tracestate", &req.tracestate),
        ] {
            if let Some(value) = value {
                let configured = t.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
                if !configured {
                    // Pre-validate, then set: a rejected
                    // value drops the header and the attempt
                    // proceeds (set_header consumes the
                    // builder, so rejection must be decided
                    // before handing it over).
                    if let Ok(parsed) = reqwest::header::HeaderValue::from_str(value) {
                        builder = builder.header(name, parsed);
                    }
                }
            }
        }
        for (name, value) in &t.headers {
            if req.multipart.is_some() && name.eq_ignore_ascii_case("content-type") {
                continue;
            }
            // Header values may carry a secret reference (`env:VAR` / `file:path`)
            // resolved at request time, so a credential is never stored literally
            // in the registry. The shared parser trims and matches
            // the scheme case-insensitively, exactly like auth
            // secrets — `" env:KEY"`/`"ENV:KEY"` used to go out
            // literally. A reference that cannot resolve (missing
            // variable/file, empty remainder, empty value) is a
            // NoCredential error like an auth secret, never a
            // silently omitted header: dropping a credential
            // header produces a confusing upstream 401, or success
            // without the credential the operator configured.
            match vibe_router_core::parse_secret_reference(value) {
                Some(reference) => {
                    let resolved = resolve_secret(&reference).map_err(|e| {
                        transport(e.kind, format!("header `{name}`: {}", e.message))
                    })?;
                    // Whole value plus any scheme token
                    // (wave 97 batch A): a secret reference
                    // resolving to `Bearer <token>` echoed
                    // as the token alone leaked, where the
                    // literal-header path already split it.
                    push_presented_secret(&mut presented_secrets, &resolved);
                    builder = set_header(builder, name, &resolved)?;
                }
                None => {
                    if credential_named_header(name) {
                        push_presented_secret(&mut presented_secrets, value);
                    }
                    builder = set_header(builder, name, value)?;
                }
            }
        }
        if let Some(target) = relay_target {
            builder = set_header(builder, "X-Target-URL", target)?;
            // The relay script fails closed without a shared secret; the
            // operator sets the same value as the Worker's RELAY_SECRET
            // and this process's VIBE_ROUTER_RELAY_SECRET.
            if let Ok(secret) = std::env::var("VIBE_ROUTER_RELAY_SECRET") {
                if !secret.is_empty() {
                    presented_secrets.push(secret.clone());
                    builder = set_header(builder, "X-Relay-Secret", &secret)?;
                }
            }
        }

        let (secret, scheme) = match (&provider.auth, key) {
            (Auth::None, _) => return Ok((builder, presented_secrets)),
            (Auth::Bearer { .. }, Some(k)) => (resolve_secret(k)?, HeaderScheme::Bearer),
            (Auth::Bearer { key_pool }, None) => {
                let Some(k) = key_pool.first() else {
                    return Err(no_credential_configured(&req.provider_id));
                };
                (resolve_secret(k)?, HeaderScheme::Bearer)
            }
            (Auth::Header { scheme, .. }, Some(k)) => (resolve_secret(k)?, *scheme),
            (
                Auth::Header {
                    key_pool, scheme, ..
                },
                None,
            ) => {
                let Some(k) = key_pool.first() else {
                    return Err(no_credential_configured(&req.provider_id));
                };
                (resolve_secret(k)?, *scheme)
            }
        };

        // The secret came from env/file/literal config: a stray
        // newline or non-ASCII byte in it must be a transport error
        // (NoCredential — this key is unusable, rotate past it),
        // never a panic in the request task.
        match (&provider.auth, scheme) {
            (Auth::Bearer { .. }, _) => {
                builder = set_secret_header(builder, "Authorization", &format!("Bearer {secret}"))?;
            }
            (Auth::Header { name, .. }, HeaderScheme::Raw) => {
                builder = set_secret_header(builder, name, &secret)?;
            }
            (Auth::Header { name, .. }, HeaderScheme::Bearer) => {
                builder = set_secret_header(builder, name, &format!("Bearer {secret}"))?;
            }
            (Auth::None, _) => {}
        }
        // Whole value plus any scheme token (wave 98
        // batch A): a secret stating `Bearer <token>`
        // echoed as the token alone leaked, where the
        // header-secret path already split it.
        push_presented_secret(&mut presented_secrets, &secret);
        Ok((builder, presented_secrets))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_json(
        &self,
        provider: &ConfigProvider,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
        contact: &ContactSignal,
        dropped_fields: &[String],
    ) -> (UpstreamResponse, Option<ObservedLimit>) {
        let (builder, presented_secrets) =
            match self.build_request(provider, client, req, key, url, relay_target, format) {
                Ok(pair) => pair,
                Err(e) => return (UpstreamResponse::Transport(e), None),
            };
        // Headers + body share one budget: the phase timeout capped
        // at the request deadline, spent from here. The body read
        // below gets only what the headers left over — the old code
        // gave each a full `connect_timeout`, doubling the worst
        // case inside one key attempt.
        let budget = capped(req, req.connect_timeout);
        let started = Instant::now();
        // Dispatch point: from here the send may reach the
        // upstream, so its RPM slot is spent even if the client
        // disconnects mid-flight. Everything before this —
        // re-validation, SSRF check, translation, secret
        // resolution in `build_request` — is local and refundable.
        contact.mark_contacted();
        let sent = tokio::time::timeout(budget, builder.send()).await;
        let response = match sent {
            Err(_) => {
                return (
                    UpstreamResponse::Transport(transport(
                        TransportErrorKind::Timeout,
                        "upstream did not return response headers in time",
                    )),
                    None,
                )
            }
            Ok(Err(e)) => {
                return (
                    UpstreamResponse::Transport(scrub_transport_error(
                        map_reqwest_error(&e),
                        &presented_secrets,
                    )),
                    None,
                )
            }
            Ok(Ok(r)) => r,
        };
        let status = response.status().as_u16();
        // Rate-limit headers ride on 2xx and 429 alike; capture them before
        // the body is consumed.
        let observed = self.observe_headers(req, response.headers());
        let stated_wait = Self::upstream_stated_wait(response.headers(), observed.as_ref());
        let is_success = (200..300).contains(&status);
        let response_content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body_budget = budget.saturating_sub(started.elapsed());
        let bytes = if is_success {
            match tokio::time::timeout(
                body_budget,
                read_capped_bytes(response, MAX_UPSTREAM_JSON_BYTES),
            )
            .await
            {
                Err(_) => {
                    return (
                        UpstreamResponse::Transport(transport(
                            TransportErrorKind::Timeout,
                            "upstream stalled while sending the response body",
                        )),
                        observed,
                    )
                }
                Ok(Err(ReadBodyError::OverCap)) => {
                    return (
                        UpstreamResponse::Transport(transport(
                            TransportErrorKind::Connect,
                            "upstream response body exceeded the size cap",
                        )),
                        observed,
                    )
                }
                Ok(Err(ReadBodyError::Io(e))) => {
                    return (
                        UpstreamResponse::Transport(scrub_transport_error(
                            map_reqwest_error(&e),
                            &presented_secrets,
                        )),
                        observed,
                    )
                }
                Ok(Ok(t)) => t,
            }
        } else {
            // Error status semantics must survive an oversized or
            // slow error body: a 429/401 with a >64KiB (or
            // slow-dripping) body used to surface as a transport
            // error, so the key never cooled and rotation never
            // happened. The body is capped/truncated and whatever
            // arrived within the budget is kept; status and the
            // already-observed headers carry the verdict.
            read_error_body(response, body_budget).await.into_bytes()
        };
        // Side-endpoint success shapes: synthesized audio is
        // bytes, a plain-text transcription is bytes, everything
        // else must be usable JSON for its operation (below).
        // An empty audio body is a broken upstream, not a silent
        // success; a JSON body where audio was asked for is the
        // same. Both surface as 502 so the driver fails over.
        if is_success && req.operation != UpstreamOperation::Chat {
            let content_type = response_content_type
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_json =
                content_type.contains("application/json") || content_type.contains("+json");
            if req.operation.expects_binary() {
                if bytes.is_empty()
                    || is_json
                    || !side_binary_content_type_usable(
                        req.operation,
                        response_content_type.as_deref(),
                    )
                {
                    return (unusable_side_response(req.operation), observed);
                }
                return (
                    UpstreamResponse::Binary(Box::new(vibe_router_core::BinaryResponse {
                        status,
                        content_type: response_content_type,
                        body: bytes,
                        usage: None,
                    })),
                    observed,
                );
            }
            // Transcriptions/translations answer JSON or
            // plain text by `response_format`; edits answer
            // JSON only (a non-JSON 2xx there is unusable
            // below, never binary passthrough).
            if matches!(
                req.operation,
                UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations
            ) && !is_json
            {
                if bytes.is_empty()
                    || !side_binary_content_type_usable(
                        req.operation,
                        response_content_type.as_deref(),
                    )
                {
                    return (unusable_side_response(req.operation), observed);
                }
                return (
                    UpstreamResponse::Binary(Box::new(vibe_router_core::BinaryResponse {
                        status,
                        content_type: response_content_type,
                        body: bytes,
                        usage: None,
                    })),
                    observed,
                );
            }
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut body: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => serde_json::Value::String(scrub_then_truncate(&text, &presented_secrets)),
        };
        if !is_success || error_bearing(&body) {
            scrub_error_value(&mut body, &presented_secrets);
        }

        if is_success {
            // A 2xx that is not a usable completion is a broken upstream,
            // not a success: the old code delivered an unparseable body as
            // a 200 (and, for Anthropic providers, fabricated an empty
            // completion out of garbage) — and the server even cached it.
            // Surfacing a 502 instead lets the driver fail over.
            // Envelope is not a completion: `{"choices":[{}]}` and
            // `{"type":"message","content":[]}` used to pass a
            // shape-only gate and become fabricated empty successes
            // (booked 200, cached, synthesized into empty Anthropic
            // messages). Require usable payload (core predicate).
            if req.operation == UpstreamOperation::Chat {
                // A top-level error beside a usable payload
                // classifies by that error, never as success
                // (wave 75 batch A; the stream gate already
                // checked error first).
                if let Some(error) = top_level_error_response(&body, dropped_fields, stated_wait) {
                    return (error, observed);
                }
                if let Some(error) = error_finished_response(&body, dropped_fields, stated_wait) {
                    return (error, observed);
                }
                if !usable_json_completion(format, &body, &req.model)
                    && !prewarm_empty_success(req.prewarm, format, &body)
                {
                    // The unusable verdict quotes upstream
                    // text (Gemini block / Ollama error):
                    // scrub before it becomes the detail.
                    scrub_error_value(&mut body, &presented_secrets);
                    return (unusable_json_response(format, &body), observed);
                }
            } else if !usable_side_json(req.operation, &req.body, req.multipart.as_deref(), &body) {
                return (unusable_side_response(req.operation), observed);
            }
        }

        // A successful native-format response is converted to
        // OpenAI shape so the router's usage extraction and
        // classification stay format-agnostic.
        if is_success {
            let converted = if req.operation == UpstreamOperation::Chat {
                convert_json_response(format, &body, &req.model)
            } else {
                body.clone()
            };
            let usage = extract_usage_for(req.operation, &converted);
            return (
                UpstreamResponse::Json {
                    status,
                    body: converted,
                    usage,
                    retry_after: None,
                    dropped_fields: dropped_fields.to_vec(),
                    served_format: Some(format),
                    served_allow_ollama_client_options: provider.allow_ollama_client_options,
                    rotation_exhausted: false,
                },
                observed,
            );
        }

        let usage = extract_usage_for(req.operation, &body);
        (
            UpstreamResponse::Json {
                status,
                body: body.clone(),
                usage,
                // Header/observed stated wait and the wait
                // stated in the error body itself (wave 90
                // batch A): the longer stated wait wins.
                retry_after: stated_wait.max(body_stated_wait_at(&body, now_ms() / 1000)),
                dropped_fields: dropped_fields.to_vec(),
                served_format: None,
                served_allow_ollama_client_options: false,
                rotation_exhausted: false,
            },
            observed,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_stream(
        &self,
        provider: &ConfigProvider,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
        completion: Option<Arc<StreamCompletion>>,
        contact: &ContactSignal,
        dropped_fields: &[String],
    ) -> (UpstreamResponse, Option<ObservedLimit>) {
        let (builder, presented_secrets) =
            match self.build_request(provider, client, req, key, url, relay_target, format) {
                Ok(pair) => pair,
                Err(e) => return (UpstreamResponse::Transport(e), None),
            };
        // Header wait is charged against both the connect budget
        // and the first-chunk budget (time to first SSE byte from
        // request start): the two used to run sequentially at full
        // length, so a slow-headers stream got connect + first-chunk
        // before any byte had to arrive.
        let started = Instant::now();
        let header_budget = capped(req, req.connect_timeout);
        // Dispatch point (see execute_json): slot spent from here.
        contact.mark_contacted();
        let response = match tokio::time::timeout(header_budget, builder.send()).await {
            Err(_) => {
                return (
                    UpstreamResponse::Transport(transport(
                        TransportErrorKind::Timeout,
                        "upstream did not return response headers in time",
                    )),
                    None,
                )
            }
            Ok(Err(e)) => {
                return (
                    UpstreamResponse::Transport(scrub_transport_error(
                        map_reqwest_error(&e),
                        &presented_secrets,
                    )),
                    None,
                )
            }
            Ok(Ok(r)) => r,
        };
        let status = response.status().as_u16();
        // Headers are complete at this point on both the streaming (2xx)
        // and pre-stream error paths; observe before the body moves.
        let observed = self.observe_headers(req, response.headers());
        let stated_wait = Self::upstream_stated_wait(response.headers(), observed.as_ref());
        if !(200..300).contains(&status) {
            // An error before the first byte: the error body shares
            // the connect budget the headers already spent, then
            // classify. (A slow-dripping error body per key is how
            // rotation used to multiply past the request budget.)
            // Oversized/slow bodies truncate to what arrived; the
            // status verdict is preserved either way.
            let body_budget = header_budget.saturating_sub(started.elapsed());
            let text = read_error_body(response, body_budget).await;
            let mut body: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => serde_json::Value::String(scrub_then_truncate(&text, &presented_secrets)),
            };
            scrub_error_value(&mut body, &presented_secrets);
            return (
                UpstreamResponse::Json {
                    status,
                    body: body.clone(),
                    usage: None,
                    // Header/observed and body-stated waits,
                    // longer wins (wave 90 batch A).
                    retry_after: stated_wait.max(body_stated_wait_at(&body, now_ms() / 1000)),
                    dropped_fields: dropped_fields.to_vec(),
                    served_format: None,
                    served_allow_ollama_client_options: false,
                    rotation_exhausted: false,
                },
                observed,
            );
        }

        // A 2xx `application/json` answer to a stream request: the
        // upstream ignored `stream: true` and sent a complete
        // completion. Feeding it to the SSE decoder used to yield
        // an empty stream and a spurious "ended without any
        // content" failure; read it as the JSON it is (same shape
        // gate as the non-streaming path) and let the server
        // replay it to the streaming client.
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("application/json") || content_type.contains("+json") {
            let body_budget = capped(
                req,
                req.first_chunk_timeout.saturating_sub(started.elapsed()),
            );
            let text = match tokio::time::timeout(
                body_budget,
                read_capped_text(response, MAX_UPSTREAM_JSON_BYTES),
            )
            .await
            {
                Err(_) => {
                    return (
                        UpstreamResponse::Transport(transport(
                            TransportErrorKind::Timeout,
                            "upstream stalled while sending the response body",
                        )),
                        observed,
                    )
                }
                Ok(Err(ReadBodyError::OverCap)) => {
                    return (
                        UpstreamResponse::Transport(transport(
                            TransportErrorKind::Connect,
                            "upstream response body exceeded the size cap",
                        )),
                        observed,
                    )
                }
                Ok(Err(ReadBodyError::Io(e))) => {
                    return (
                        UpstreamResponse::Transport(scrub_transport_error(
                            map_reqwest_error(&e),
                            &presented_secrets,
                        )),
                        observed,
                    )
                }
                Ok(Ok(t)) => t,
            };
            let mut body: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => serde_json::Value::String(scrub_then_truncate(&text, &presented_secrets)),
            };
            if error_bearing(&body) {
                scrub_error_value(&mut body, &presented_secrets);
            }
            if req.operation == UpstreamOperation::Chat {
                if let Some(error) = top_level_error_response(&body, dropped_fields, stated_wait) {
                    return (error, observed);
                }
                if let Some(error) = error_finished_response(&body, dropped_fields, stated_wait) {
                    return (error, observed);
                }
                if !usable_json_completion(format, &body, &req.model)
                    && !prewarm_empty_success(req.prewarm, format, &body)
                {
                    // The unusable verdict quotes upstream
                    // text (Gemini block / Ollama error):
                    // scrub before it becomes the detail.
                    scrub_error_value(&mut body, &presented_secrets);
                    return (unusable_json_response(format, &body), observed);
                }
            } else if !usable_side_json(req.operation, &req.body, req.multipart.as_deref(), &body) {
                return (unusable_side_response(req.operation), observed);
            }
            let converted = if req.operation == UpstreamOperation::Chat {
                convert_json_response(format, &body, &req.model)
            } else {
                body.clone()
            };
            let usage = extract_usage_for(req.operation, &converted);
            return (
                UpstreamResponse::Json {
                    status,
                    body: converted,
                    usage,
                    retry_after: None,
                    dropped_fields: dropped_fields.to_vec(),
                    served_format: Some(format),
                    served_allow_ollama_client_options: provider.allow_ollama_client_options,
                    rotation_exhausted: false,
                },
                observed,
            );
        }

        // What is left of the first-chunk budget after the header
        // wait, also capped at the request deadline. Zero means the
        // budget was spent getting headers: surface a timeout the
        // driver can fail over on instead of opening a stream that
        // is already out of budget. (The completion guard drops
        // here, releasing the in-flight slot.)
        let first_chunk_budget = capped(
            req,
            req.first_chunk_timeout.saturating_sub(started.elapsed()),
        );
        if first_chunk_budget.is_zero() {
            return (
                UpstreamResponse::Transport(transport(
                    TransportErrorKind::Timeout,
                    "upstream headers arrived but the first-chunk budget was already spent",
                )),
                observed,
            );
        }
        // Pre-first-content commit gate (wave 69 batch B):
        // streaming chat (never side operations, never a
        // cache pre-warm) holds the attempt uncommitted until
        // the first usable converted chunk. A terminal
        // failure before it — in-stream error payload, empty
        // stream, stall — returns as an ordinary attempt
        // failure the driver can retry/fail over on, instead
        // of a committed 200 SSE stream carrying an error
        // frame for content that never arrived.
        let gate = req.operation == UpstreamOperation::Chat && !req.prewarm;
        let gate_completion = completion.clone();
        let (tx, rx) = mpsc::channel(STREAM_BUFFER);
        tokio::spawn(pump_stream(
            response,
            tx,
            PumpParams {
                first_chunk_timeout: first_chunk_budget,
                stall_timeout: req.chunk_stall_timeout,
                gate,
                // The total cap runs from stream open (headers just
                // received), not from request start: header wait is
                // already bounded by connect/first-chunk/request
                // budgets, and charging it here would shorten the
                // generation allowance by however slow the provider
                // was to answer.
                deadline: StreamDeadline::from_timeout(req.stream_total_timeout),
                format,
                model: req.model.clone(),
                attempt_started: started,
                ttft: req.ttft.clone(),
                presented_secrets,
            },
            completion,
        ));
        if !gate {
            return (
                UpstreamResponse::Stream {
                    status,
                    events: rx,
                    dropped_fields: dropped_fields.to_vec(),
                    served_format: Some(format),
                    served_allow_ollama_client_options: provider.allow_ollama_client_options,
                },
                observed,
            );
        }
        // The pump owns in-flight/claim release while the
        // gate holds (a client disconnect cancelling this
        // future drops the gate receiver; the pump abandons
        // neutrally). A gate failure hands ownership back
        // to the driver before returning.
        contact.mark_pump_owns();
        match gate_stream(rx, req.deadline, gate_completion.as_ref(), dropped_fields).await {
            Ok(events) => (
                UpstreamResponse::Stream {
                    status,
                    events,
                    dropped_fields: dropped_fields.to_vec(),
                    served_format: Some(format),
                    served_allow_ollama_client_options: provider.allow_ollama_client_options,
                },
                observed,
            ),
            Err(resp) => {
                contact.clear_pump_owns();
                (*resp, observed)
            }
        }
    }
}

/// Envelope chunks the commit gate buffers before the first
/// usable chunk: role/ping/usage-only frames are a handful in
/// every real protocol; a flood past these bounds is a
/// malformed attempt, not a slow first token.
const GATE_MAX_ENVELOPE_CHUNKS: usize = 1024;
const GATE_MAX_ENVELOPE_BYTES: usize = 1024 * 1024;

/// Hold a just-opened chat stream uncommitted until its first
/// usable converted chunk (core's `openai_body_usable`, so
/// Anthropic/Gemini/Ollama upstreams are judged on the same
/// canonical chunks the client surfaces consume; a refusal is
/// an answer and commits). Envelope chunks buffer in order
/// and replay intact ahead of the live stream on release.
///
/// A choice-level error before release is a *pending*
/// verdict, not an immediate failure (wave 86 batch A):
/// the mixed good+error verdict is order-independent, so
/// an error-finished choice buffers like envelope and a
/// usable sibling in any later frame releases the gate
/// with the error frame replayed as stated. Only when
/// the stream ends ([DONE]/EOF), stalls, crosses the
/// envelope bound, or the request deadline expires with
/// no usable sibling does the gate return the typed
/// choice failure (429 + stated wait, key rotation,
/// failover — wave 84 batch B), with the typed error
/// remembered per choice across split frames. A
/// top-level error still fails at once.
///
/// A terminal failure before release returns the ordinary
/// attempt failure the driver already knows how to retry,
/// fail over, classify, and book: an in-stream error payload
/// as a JSON error carrying its derived status, an
/// empty/closed stream as a 502, a stall/first-chunk/total
/// timeout (or the request/member deadline expiring with no
/// usable content) as a transport timeout. Health is booked
/// exactly once, by the driver's classifier verdict on that
/// failure — the pump suppresses its own verdict for a
/// gated-out stream (see `PumpOutcome::Failed::gated`), so
/// cooldown/backoff/retry semantics match a pre-stream error
/// of the same status instead of a generic stream death.
async fn gate_stream(
    mut events: mpsc::Receiver<StreamEvent>,
    deadline: Option<Instant>,
    completion: Option<&Arc<StreamCompletion>>,
    dropped_fields: &[String],
) -> Result<mpsc::Receiver<StreamEvent>, Box<UpstreamResponse>> {
    let mut buffered: Vec<StreamEvent> = Vec::new();
    let mut buffered_bytes = 0usize;
    // Shared mixed-verdict tracker: remembers a typed
    // choice error stated in any frame and whether a
    // usable non-error choice has arrived.
    let mut choices = ChoiceTracker::new();
    // The pending typed choice failure, returned only
    // when no usable sibling releases the gate.
    let pending_failure = |choices: &ChoiceTracker| -> Option<Box<UpstreamResponse>> {
        choices
            .typed_choice_error()
            .or_else(|| choices.stated_typed_error())
            .map(|error| Box::new(typed_choice_error_response(error, dropped_fields, None)))
    };
    loop {
        let next = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    if let Some(c) = completion {
                        c.suppress_neutral_release();
                    }
                    if let Some(failure) = pending_failure(&choices) {
                        return Err(failure);
                    }
                    return Err(Box::new(UpstreamResponse::Transport(transport(
                        TransportErrorKind::Timeout,
                        "upstream sent no usable content before the request budget expired",
                    ))));
                }
                match tokio::time::timeout(remaining, events.recv()).await {
                    Ok(next) => next,
                    Err(_) => {
                        if let Some(c) = completion {
                            c.suppress_neutral_release();
                        }
                        if let Some(failure) = pending_failure(&choices) {
                            return Err(failure);
                        }
                        return Err(Box::new(UpstreamResponse::Transport(transport(
                            TransportErrorKind::Timeout,
                            "upstream sent no usable content before the request budget expired",
                        ))));
                    }
                }
            }
            None => events.recv().await,
        };
        match next {
            Some(StreamEvent::Chunk(data)) => {
                if data.trim() == "[DONE]" {
                    if let Some(failure) = pending_failure(&choices) {
                        return Err(failure);
                    }
                    return Err(Box::new(gate_json_failure(
                        502,
                        "upstream stream ended without any content",
                        dropped_fields,
                    )));
                }
                let parsed = serde_json::from_str::<serde_json::Value>(&data).ok();
                if let Some(value) = &parsed {
                    // Shared top-level-error predicate (wave
                    // 78 audit): a bare `type: "error"` chunk
                    // fails the gate like the JSON path, and
                    // `error: false` beside usable content
                    // releases it.
                    if let Some(error) = top_level_error_response(value, dropped_fields, None) {
                        return Err(Box::new(error));
                    }
                    let mut tracked = value.clone();
                    let outcome = choices.process_frame(&mut tracked, ChoiceFrameMode::RelayAll);
                    if outcome.usable_good || choices.has_usable_good() {
                        // Release: replay the buffered envelope
                        // (a pending error-choice frame
                        // included, as stated)
                        // and this chunk ahead of the live
                        // stream, preserving backpressure and
                        // the disconnect signal (a dropped
                        // receiver fails the forwarder's send,
                        // which drops the pump's receiver).
                        buffered.push(StreamEvent::Chunk(data));
                        let (tx, rx) = mpsc::channel(STREAM_BUFFER);
                        tokio::spawn(async move {
                            for event in buffered {
                                if tx.send(event).await.is_err() {
                                    return;
                                }
                            }
                            loop {
                                // A dropped receiver tears the
                                // pump down at once (dropping
                                // `events`), even while the
                                // upstream is silent.
                                let event = tokio::select! {
                                    biased;
                                    event = events.recv() => event,
                                    _ = tx.closed() => return,
                                };
                                match event {
                                    Some(event) => {
                                        if tx.send(event).await.is_err() {
                                            return;
                                        }
                                    }
                                    None => return,
                                }
                            }
                        });
                        return Ok(rx);
                    }
                    // No usable sibling yet: a choice error
                    // frame buffers as the pending verdict
                    // (bounded like envelope below) instead
                    // of exhausting the key pool on a stream
                    // whose good choice simply arrives later.
                }
                buffered_bytes = buffered_bytes.saturating_add(data.len());
                buffered.push(StreamEvent::Chunk(data));
                if buffered.len() > GATE_MAX_ENVELOPE_CHUNKS
                    || buffered_bytes > GATE_MAX_ENVELOPE_BYTES
                {
                    // Cutting the stream here abandons the
                    // pump; its neutral release must not run —
                    // the driver's verdict on this failure
                    // owns the in-flight/claim release.
                    if let Some(c) = completion {
                        c.suppress_neutral_release();
                    }
                    if let Some(failure) = pending_failure(&choices) {
                        return Err(failure);
                    }
                    return Err(Box::new(gate_json_failure(
                        502,
                        "upstream stream sent only envelope chunks before the commit gate bound",
                        dropped_fields,
                    )));
                }
            }
            Some(StreamEvent::Done) => {
                if let Some(failure) = pending_failure(&choices) {
                    return Err(failure);
                }
                return Err(Box::new(gate_json_failure(
                    502,
                    "upstream stream ended without any content",
                    dropped_fields,
                )));
            }
            Some(StreamEvent::Truncated(message)) => {
                if let Some(failure) = pending_failure(&choices) {
                    return Err(failure);
                }
                // Unreachable in practice (truncation requires
                // usable content, which releases the gate), but
                // a gated attempt must never hang on it.
                return Err(Box::new(gate_json_failure(502, &message, dropped_fields)));
            }
            Some(StreamEvent::Error(message)) => {
                // A stall after a stated choice error is
                // that typed failure, not a generic
                // timeout the key pool cannot classify.
                if let Some(failure) = pending_failure(&choices) {
                    return Err(failure);
                }
                let lower = message.to_ascii_lowercase();
                if lower.contains("timeout") || lower.contains("stalled") {
                    return Err(Box::new(UpstreamResponse::Transport(transport(
                        TransportErrorKind::Timeout,
                        message,
                    ))));
                }
                return Err(Box::new(gate_json_failure(502, &message, dropped_fields)));
            }
            None => {
                if let Some(failure) = pending_failure(&choices) {
                    return Err(failure);
                }
                return Err(Box::new(gate_json_failure(
                    502,
                    "upstream stream ended without any content",
                    dropped_fields,
                )));
            }
        }
    }
}

fn gate_json_failure(status: u16, message: &str, dropped_fields: &[String]) -> UpstreamResponse {
    // Router-synthesized, not upstream-stated (wave 93
    // batch C): no fabricated `type`/`code` for the
    // driver to echo as the upstream's own — an empty
    // stream's terminal 503 then carries the same
    // `service_unavailable` / `server_error` envelope
    // as its all-unavailable siblings, not `api_error`.
    UpstreamResponse::Json {
        status,
        body: serde_json::json!({"error": {"message": message}}),
        usage: None,
        retry_after: None,
        dropped_fields: dropped_fields.to_vec(),
        served_format: None,
        served_allow_ollama_client_options: false,
        rotation_exhausted: false,
    }
}

/// Scrub an upstream error body in place (wave 91
/// batch C H1): every string (keys included) loses the
/// exact presented secret(s) and any credential shape,
/// so the terminal body, driver detail, logs, and the
/// count_tokens relay never carry the candidate's key.
/// Success content is never scrubbed: only error
/// bodies and error-bearing 2xx bodies pass through.
fn scrub_error_value(value: &mut serde_json::Value, presented_secrets: &[String]) {
    match value {
        serde_json::Value::String(text) => {
            *text = scrub_upstream_error_message(&scrub_exact_secrets(text, presented_secrets));
        }
        serde_json::Value::Array(items) => {
            for item in items {
                scrub_error_value(item, presented_secrets);
            }
        }
        serde_json::Value::Object(map) => {
            let old = std::mem::take(map);
            for (key, mut item) in old {
                scrub_error_value(&mut item, presented_secrets);
                let key =
                    scrub_upstream_error_message(&scrub_exact_secrets(&key, presented_secrets));
                map.insert(key, item);
            }
        }
        _ => {}
    }
}

/// Whether a 2xx body states an error (top-level or a
/// typed choice error) whose text must be scrubbed
/// before it becomes the terminal verdict.
fn error_bearing(body: &serde_json::Value) -> bool {
    body_has_top_level_error(body) || openai_choice_error(body).is_some()
}

/// Scrub a converted stream chunk when it carries an
/// error (wave 91 batch C H1): a committed stream's
/// error frame reaches every client surface verbatim,
/// so the exact presented secret goes here; content
/// chunks pass untouched.
fn scrub_error_chunk(chunk: String, presented_secrets: &[String]) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&chunk) else {
        return chunk;
    };
    let choice_error = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|choices| {
            choices
                .iter()
                .any(|choice| choice.get("error").is_some_and(|error| !error.is_null()))
        });
    if error_bearing(&value) || choice_error {
        scrub_error_value(&mut value, presented_secrets);
        value.to_string()
    } else {
        chunk
    }
}

/// A 2xx JSON body is a usable completion only when it carries
/// payload (core's usable-payload predicate for the provider's
/// format). Shared by the non-streaming path and the
/// stream-request-answered-with-JSON path so the two gates cannot
/// drift.
fn usable_json_completion(format: WireFormat, body: &serde_json::Value, model: &str) -> bool {
    let native = match format {
        WireFormat::OpenAi => openai_body_usable(body),
        WireFormat::Anthropic => anthropic_body_usable(body),
        WireFormat::Gemini => gemini_body_usable(body),
        WireFormat::Ollama => ollama_body_usable(body),
    };
    // The converted canonical body must carry a non-error
    // usable choice too (wave 83 batch B): a native body
    // whose conversion lands only error-finished (or empty)
    // choices is not a success the driver may book, cache,
    // or serve, whatever the native shape claimed.
    native
        && (format == WireFormat::OpenAi
            || openai_body_usable(&convert_json_response(format, body, model)))
}

/// The classified failure for a 2xx JSON body whose choices
/// all finished in error and one states a typed choice-level
/// error (wave 83 batch B): classify by that error (a
/// rate-limit choice cools the key and fails over as 429),
/// never as success. `None` when a non-error usable choice
/// serves (mixed good+error), or when no choice states a
/// typed error — the unusable-body 502 then applies.
fn error_finished_response(
    body: &serde_json::Value,
    dropped_fields: &[String],
    stated_wait: Option<Duration>,
) -> Option<UpstreamResponse> {
    let choices = body.get("choices").and_then(serde_json::Value::as_array)?;
    if choices.is_empty()
        || choices
            .iter()
            .any(|choice| !openai_choice_error_finished(choice) && openai_choice_usable(choice))
    {
        return None;
    }
    let error = openai_choice_error(body)?;
    // Wave 100 batch A: a wait beside the choice error
    // (body or choice level) was lost in reconstruction.
    let beside_wait =
        stated_wait_in_body(body).max(choices.iter().filter_map(stated_wait_in_body).max());
    Some(typed_choice_error_response(
        error,
        dropped_fields,
        stated_wait.max(beside_wait),
    ))
}

/// The classified JSON failure for one typed choice
/// error object (see [`error_finished_response`]; the
/// commit gate's pending verdict builds the same
/// response from its remembered error).
fn typed_choice_error_response(
    error: serde_json::Value,
    dropped_fields: &[String],
    stated_wait: Option<Duration>,
) -> UpstreamResponse {
    let (status, retry_after) = in_stream_error_status(&error);
    let retry_after = retry_after.max(stated_wait);
    let mut error = error;
    if error.get("code").is_none() {
        if let Some(err_type) = error.get("type").and_then(serde_json::Value::as_str) {
            error["code"] = serde_json::Value::String(err_type.to_string());
        }
    }
    UpstreamResponse::Json {
        status,
        body: serde_json::json!({"error": error}),
        usage: None,
        retry_after,
        dropped_fields: dropped_fields.to_vec(),
        served_format: None,
        served_allow_ollama_client_options: false,
        rotation_exhausted: false,
    }
}

/// The classified failure for a 2xx JSON body stating a
/// top-level error (wave 75 batch A), or `None` when it
/// states none. The status/retry verdict is the in-stream
/// error classification, so an `overloaded_error` beside a
/// partial payload fails over exactly like the same error
/// pre-stream; the body rides along (with `error.code`
/// filled from `error.type` when unstated, as the stream
/// gate does) so the driver's classifier sees the same
/// text. A string `error` (Ollama spelling) or a bare
/// `type: "error"` envelope is normalized to an error
/// object the classifier can read.
fn top_level_error_response(
    body: &serde_json::Value,
    dropped_fields: &[String],
    stated_wait: Option<Duration>,
) -> Option<UpstreamResponse> {
    if !body_has_top_level_error(body) {
        return None;
    }
    let mut body = body.clone();
    // Wave 108 batch A: an `error` array keeps its
    // stated verdict, and an `errors` container with
    // no `error` field is judged on the whole body —
    // normalizing either to a generic `api_error`
    // read 502 and neither rotated nor marked a key.
    let judge_whole_body = match body.get("error") {
        Some(serde_json::Value::Object(_)) | Some(serde_json::Value::Array(_)) => false,
        Some(serde_json::Value::String(message)) => {
            let message = message.clone();
            body["error"] = serde_json::json!({"message": message});
            false
        }
        _ => {
            if body.get("errors").is_some() {
                true
            } else {
                body["error"] = serde_json::json!({
                    "message": "upstream returned an error",
                    "type": "api_error",
                });
                false
            }
        }
    };
    let error = if judge_whole_body {
        body.clone()
    } else {
        body.get("error").cloned().unwrap_or_default()
    };
    let (status, retry_after) = in_stream_error_status(&error);
    let retry_after = retry_after.max(stated_wait);
    if body.pointer("/error/code").is_none() {
        if let Some(err_type) = error.get("type").and_then(serde_json::Value::as_str) {
            body["error"]["code"] = serde_json::Value::String(err_type.to_string());
        }
    }
    Some(UpstreamResponse::Json {
        status,
        body,
        usage: None,
        retry_after,
        dropped_fields: dropped_fields.to_vec(),
        served_format: None,
        served_allow_ollama_client_options: false,
        rotation_exhausted: false,
    })
}

/// The expected answer to an Anthropic cache pre-warm: a
/// message with empty content stopped by `max_tokens` (the
/// zero the client asked for). Only a request the driver
/// marked `prewarm`, only from an Anthropic-format upstream,
/// and only that exact shape — an empty `end_turn`, a
/// shapeless body, or the same body answering an ordinary
/// request stays an unusable 2xx the driver fails over from.
/// Usage, when present, is preserved by the conversion and
/// extraction below; its absence is handled there too.
fn prewarm_empty_success(prewarm: bool, format: WireFormat, body: &serde_json::Value) -> bool {
    prewarm
        && format == WireFormat::Anthropic
        && matches!(
            body.get("type").and_then(serde_json::Value::as_str),
            None | Some("message")
        )
        && body
            .get("content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|blocks| blocks.is_empty())
        && body
            .get("stop_reason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            == Some("max_tokens")
}

/// Convert a successful native-format JSON body to OpenAI shape
/// (identity for OpenAI upstreams).
fn convert_json_response(
    format: WireFormat,
    body: &serde_json::Value,
    model: &str,
) -> serde_json::Value {
    match format {
        WireFormat::OpenAi => body.clone(),
        WireFormat::Anthropic => vibe_router_translate::anthropic_to_openai_response(body, model),
        WireFormat::Gemini => vibe_router_translate::gemini_to_openai_response(body, model),
        WireFormat::Ollama => vibe_router_translate::ollama_to_openai_response(body, model),
    }
}

/// The 502 for a 2xx without usable payload. A Gemini blocked
/// prompt keeps its block reason (and message) in the error so
/// the failover verdict is diagnosable; an Ollama `error` body
/// likewise.
fn unusable_json_response(format: WireFormat, body: &serde_json::Value) -> UpstreamResponse {
    let message = match format {
        WireFormat::Gemini => {
            let feedback = body.get("promptFeedback");
            match feedback
                .and_then(|f| f.get("blockReason"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                Some(reason) => {
                    let detail = feedback
                        .and_then(|f| f.get("blockReasonMessage"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty());
                    match detail {
                        Some(detail) => {
                            format!("upstream Gemini prompt was blocked ({reason}): {detail}")
                        }
                        None => format!("upstream Gemini prompt was blocked ({reason})"),
                    }
                }
                None => {
                    "upstream returned a 2xx response without a usable chat completion".to_string()
                }
            }
        }
        WireFormat::Ollama => match body
            .get("error")
            .and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("message").and_then(serde_json::Value::as_str))
            })
            .filter(|s| !s.trim().is_empty())
        {
            Some(error) => format!("upstream Ollama returned an error: {error}"),
            None => "upstream returned a 2xx response without a usable chat completion".to_string(),
        },
        WireFormat::OpenAi | WireFormat::Anthropic => {
            "upstream returned a 2xx response without a usable chat completion".to_string()
        }
    };
    UpstreamResponse::Json {
        status: 502,
        body: serde_json::json!({"error": {
            "message": message,
            "type": "upstream_error",
        }}),
        usage: None,
        retry_after: None,
        dropped_fields: Vec::new(),
        served_format: None,
        served_allow_ollama_client_options: false,
        rotation_exhausted: false,
    }
}

/// A configured header whose name states a credential
/// (wave 93 batch A finding 8): segment match on `-`/`_`
/// so `x-api-key`/`proxy-authorization` count and a
/// `monkey` header does not.
pub(crate) fn credential_named_header(name: &str) -> bool {
    // Wave 96 batch A: session/signature/hmac/jwt/passwd/
    // bearer segments and separator-less compounds
    // (`accesstoken`, `sessionid`) state a credential
    // exactly as `x-api-key` does; their literal values
    // were presented but never exact-scrubbed.
    let normalized: String = name
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "accesstoken"
            | "authtoken"
            | "refreshtoken"
            | "idtoken"
            | "sessionid"
            | "privatekey"
            | "clientsecret"
            // Wave 103 batch A: the remaining
            // separator-less compounds (`secretkey`,
            // `sessiontoken`, …) state a credential
            // exactly as `accesstoken` does; their
            // literal values were presented but never
            // exact-scrubbed.
            | "secretkey"
            | "accesskey"
            | "sessiontoken"
            | "bearertoken"
            | "csrftoken"
            | "apisecret"
            | "authkey"
            | "xapikey"
            | "personalaccesstoken"
            // Wave 107 batch A: the Azure/camelCase
            // credential names wave 106 added to the
            // shape scrubber, and the OAuth/API-token
            // compounds beside them.
            | "accountkey"
            | "masterkey"
            | "servicekey"
            | "sharedaccesskey"
            | "connectionstring"
            | "subscriptionkey"
            | "apitoken"
            | "xapitoken"
            | "privatetoken"
            | "secrettoken"
            | "ocpapimsubscriptionkey"
            | "xrapidapikey"
            | "oauthtoken"
            | "accesskeyid"
            | "encryptionkey"
            | "signingkey"
    ) {
        return true;
    }
    name.split(['-', '_']).any(|segment| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            "authorization"
                | "auth"
                | "token"
                | "secret"
                | "password"
                | "passwd"
                | "credential"
                | "credentials"
                | "cookie"
                | "key"
                | "apikey"
                | "session"
                | "signature"
                | "hmac"
                | "jwt"
                | "bearer"
        )
    })
}

/// Push a presented credential value for exact scrubbing:
/// the whole value, plus the token after an auth scheme
/// (`Bearer <token>` echoed as the token alone).
fn push_presented_secret(secrets: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    secrets.push(value.to_string());
    if let Some((scheme, token)) = value.split_once(' ') {
        let token = token.trim();
        if !token.is_empty()
            && matches!(
                scheme.to_ascii_lowercase().as_str(),
                "bearer" | "basic" | "token" | "apikey" | "api-key" | "signature" | "hmac"
            )
        {
            secrets.push(token.to_string());
        }
    }
}

/// Push a URL's userinfo and query values for exact
/// scrubbing (wave 93 batch A finding 8), raw and
/// percent-decoded: an upstream echo may carry either
/// form. Query values ride whole, credential-named or
/// not — the operator put them in the presented URL,
/// and judging which query keys are secret is exactly
/// the guess that leaked `?api_key=`.
fn push_url_secrets(secrets: &mut Vec<String>, url: &str) {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if let Some((userinfo, _)) = authority.rsplit_once('@') {
        for part in userinfo.split(':') {
            push_url_secret_value(secrets, part);
        }
    }
    // Query and fragment values ride whole (wave 98
    // batch A: a fragment credential and a bare
    // `?token` pair with no `=` were presented but
    // never exact-scrubbed).
    for part in url.split(['?', '#']).skip(1) {
        for pair in part.split('&') {
            let value = pair.split_once('=').map_or(pair, |(_, value)| value);
            push_url_secret_value(secrets, value);
        }
    }
}

fn push_url_secret_value(secrets: &mut Vec<String>, value: &str) {
    if value.is_empty() {
        return;
    }
    secrets.push(value.to_string());
    let decoded = percent_decode(value);
    if decoded != value && !decoded.is_empty() {
        secrets.push(decoded);
    }
}

/// Minimal percent-decoding for scrub candidates (no
/// new dependency): `%XX` hex and `+` as space; a
/// malformed escape stays literal.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push(hi * 16 + lo);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// HTTP 429 is the signal to cool a specific key (short backoff) and try the
/// next one. Pre-SSE streaming errors arrive as `Json`, so this covers both the
/// non-streaming and streaming paths. Wave 93 batch A finding 1: a
/// typed/text rate-limit verdict riding a 400/409/422 envelope is the
/// same pacing fault (in-stream parity) and rotates/marks the same
/// way; a generic 400 and a content-filter refusal do not.
/// A candidate-scoped-only verdict (wave 110 batch A):
/// dead model / context overflow stated alone, the
/// content-filter exemption's sibling — every pooled
/// key states it identically, so it rotates, retires,
/// and paces no key whatever envelope carries it.
fn is_candidate_scoped_only_detail(detail: &str) -> bool {
    is_dead_model_only_wording(detail) || is_context_overflow_only_wording(detail)
}

fn is_rate_limited(resp: &UpstreamResponse) -> bool {
    let UpstreamResponse::Json { status, body, .. } = resp else {
        return false;
    };
    let detail = error_detail(body, *status);
    // A content-only verdict is a content fault, not
    // pacing (wave 97 batch A): rotating cooled every
    // pooled key for a refusal every key states
    // identically, whatever envelope or typed code
    // carries it.
    if is_content_filter_only_wording(&detail) || is_candidate_scoped_only_detail(&detail) {
        return false;
    }
    // A typed numeric verdict is the verdict the
    // upstream stated, on any envelope (wave 102 batch
    // A): a gateway wrapping the downstream 429 in a
    // 503/408 stated the same pacing fault the
    // mid-stream twin books from the code, but the
    // tried key was neither rotated past nor marked.
    // A typed auth verdict on a 429 envelope is the key
    // fault below, not pacing. A 402 envelope never
    // rotates (owner decision), typed code or not.
    match typed_numeric_status(body) {
        Some(429) if *status != 429 => return *status != 402,
        // Wave 121 batch A: a typed candidate numeric
        // code (404/410/…) beside a rate/quota verdict
        // is the pacing fault the in-stream twin books
        // as 429; judged at the typed code the tried
        // key was neither rotated past nor marked.
        // Clear-account wording keeps its
        // mark-without-rotation policy below, except
        // on a genuine pacing envelope, where it
        // rotates as the same wording without the
        // typed code does.
        Some(typed)
            if typed != *status
                && matches!(
                    typed,
                    404 | 405
                        | 406
                        | 407
                        | 410
                        | 413
                        | 414
                        | 415
                        | 417
                        | 421
                        | 424
                        | 425
                        | 426
                        | 431
                        | 451
                ) =>
        {
            return *status != 402
                && (is_rate_limit_wording(&detail)
                    || (is_quota_wording(&detail)
                        && (*status == 429
                            || (!is_clear_account_wording(&detail)
                                && !is_account_billing_wording(&detail)))));
        }
        // Any other typed verdict (auth, overload,
        // billing, a plain 5xx) governs over a
        // contradicting envelope: it is not pacing,
        // whatever the envelope states. A typed code
        // merely restating the envelope status states
        // nothing new (wave 107 batch A): the wording
        // verdict beside it judges exactly as the
        // same envelope without the redundant code.
        Some(typed) if typed != *status => return false,
        _ => {}
    }
    match status {
        // Wave 106 batch A: an auth/permission verdict
        // stated only in words on the pacing envelope
        // is the key fault below, not pacing.
        429 => !is_auth_verdict_on_pacing_envelope(&detail),
        // Rate wording on a client-error envelope
        // (wave 93 batch A), a 408/5xx envelope
        // (wave 102 batch A), or a candidate-fault
        // envelope (wave 103 batch A: 404/410 dead
        // catalog, 405/413/415/421/424/426/451
        // candidate-scoped — the classifier judges it
        // pacing there, but no key rotated or marked,
        // so siblings re-burned the limited key).
        400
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
        | 500..=599 => {
            // Wave 111 batch A: content beside the
            // pacing fault is not content-only (waves
            // 98/100); exempting any content-stating
            // body left the limited key unpaced and
            // unrotated on these envelopes.
            // Wave 120 batch A: a quota-only verdict
            // (no rate wording beside it) on these
            // envelopes is the same pacing fault its
            // 429 twin rotates and marks for, and the
            // in-stream twin books 429; clear-account
            // wording keeps its mark-without-rotation
            // sibling policy below.
            !is_content_filter_only_wording(&detail)
                && (is_rate_limit_wording(&detail)
                    || (is_quota_wording(&detail)
                        && !is_clear_account_wording(&detail)
                        && !is_account_billing_wording(&detail)))
        }
        _ => false,
    }
}

/// A response that counts as the upstream serving the request: a 2xx JSON
/// body or an opened stream.
fn is_success(resp: &UpstreamResponse) -> bool {
    match resp {
        UpstreamResponse::Json { status, .. } => (200..300).contains(status),
        UpstreamResponse::Binary(binary) => (200..300).contains(&binary.status),
        UpstreamResponse::Stream { .. } => true,
        UpstreamResponse::Transport(_) => false,
    }
}

/// The proactive cooldown implied by an observation: a window is
/// exhausted (`remaining_requests == 0` or, wave 95 batch A,
/// `remaining_tokens == 0`) and the provider named a positive
/// reset/retry delay. The delay is clamped to
/// `[100ms, MAX_OBSERVED_COOLDOWN_MS]` — long enough to matter, never long
/// enough to brick a key — and to the operator max when
/// stated (`limits.cooldown.max_ms`, "never longer";
/// wave 80 audit), which also overrides the 100ms floor.
/// Anything else (no headers, remaining > 0, no or
/// zero hint) yields `None`: zero behavioral impact.
fn proactive_cooldown(
    observed: Option<&ObservedLimit>,
    operator_max: Option<Duration>,
) -> Option<Duration> {
    let observed = observed?;
    if observed.remaining_requests != Some(0) && observed.remaining_tokens != Some(0) {
        return None;
    }
    let hint_ms = observed.cooldown_hint_ms()?;
    if hint_ms == 0 {
        return None;
    }
    let upper_ms = operator_max
        .map(|max| u64::try_from(max.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(MAX_OBSERVED_COOLDOWN_MS)
        .min(MAX_OBSERVED_COOLDOWN_MS);
    if upper_ms == 0 {
        return None;
    }
    Some(Duration::from_millis(
        hint_ms.clamp(100.min(upper_ms), upper_ms),
    ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The wait an error body states in its own fields or
/// message text (wave 88 quota-failover message shapes;
/// wave 90 batch A field shapes), shared core verdict.
fn stated_wait_in_body(body: &serde_json::Value) -> Option<Duration> {
    body_stated_wait_at(body, now_ms() / 1000)
}

/// HTTP 401/403 is a *key* fault (a dead/invalid
/// credential), not a request fault: retire that key for
/// the long auth cooldown and rotate to the next healthy
/// key. Like 429, pre-SSE streaming errors arrive as
/// `Json`, so both paths are covered. Request-scoped
/// errors (generic 400/404/422) are neither key faults
/// nor rate limits — they fail fast without rotating
/// keys. Wave 93 batch A finding 1: a typed/text auth or
/// permission verdict riding a 400/409/422 envelope is
/// the same key fault (in-stream parity). A
/// content-filter 401/403 is a content fault, not a key
/// fault (wave 90 batch A): it returns immediately for
/// driver failover with every key untouched, instead of
/// rotating through and retiring the whole pool on a
/// refusal every key would state identically.
fn is_key_fault(resp: &UpstreamResponse) -> bool {
    // Wave 110 batch A: a candidate-scoped-only verdict
    // retires no key on any envelope or typed code.
    if is_candidate_scoped_only_detail(&response_detail(resp)) {
        return false;
    }
    // Typed numeric verdict on any envelope (wave 102
    // batch A), mirroring `is_rate_limited`: a typed
    // 401/403 wrapped in 503/408/404 is the dead-key
    // verdict the mid-stream twin books from the code,
    // and a typed 429 on an auth envelope is pacing,
    // not a retirement. A 402 envelope never rotates
    // (owner decision); its tried key still books the
    // clear-account mark below.
    if let UpstreamResponse::Json { status, body, .. } = resp {
        match typed_numeric_status(body) {
            Some(typed @ (401 | 403)) if typed != *status => {
                return *status != 402
                    && !is_content_filter_only_wording(&error_detail(body, *status));
            }
            // Wave 121 batch A: a typed candidate
            // numeric code beside an auth/permission
            // verdict is the dead-key fault the
            // in-stream twin books as 401/403; judged
            // at the typed code no key retired. A
            // rate/quota verdict beside it keeps the
            // pacing arm above (the rotation loop's
            // order), and clear-account wording on an
            // auth envelope rotates with its quota
            // mark as the same wording without the
            // typed code does.
            Some(typed)
                if typed != *status
                    && matches!(
                        typed,
                        404 | 405
                            | 406
                            | 407
                            | 410
                            | 413
                            | 414
                            | 415
                            | 417
                            | 421
                            | 424
                            | 425
                            | 426
                            | 431
                            | 451
                    ) =>
            {
                let detail = error_detail(body, *status);
                let pacing = is_rate_limit_wording(&detail)
                    || (is_quota_wording(&detail)
                        && !is_clear_account_wording(&detail)
                        && !is_account_billing_wording(&detail));
                return *status != 402
                    && !is_content_filter_only_wording(&detail)
                    && !pacing
                    && (is_auth_wording(&detail)
                        || is_permission_wording(&detail)
                        || (matches!(*status, 401 | 403)
                            && (is_clear_account_wording(&detail)
                                || is_account_billing_wording(&detail))));
            }
            // Any other typed verdict (pacing, overload,
            // billing, a plain 5xx) governs over a
            // contradicting envelope: no key retires
            // for it. A redundant typed code restating
            // the envelope falls through to the wording
            // verdict below (wave 107 batch A).
            Some(typed) if typed != *status => return false,
            _ => {}
        }
    }
    match resp {
        UpstreamResponse::Json {
            status: status @ (401 | 403),
            body,
            ..
        } => {
            // Content wording exempts only a content-only
            // verdict (wave 98 batch A): quota/account or
            // auth/permission wording beside it is the
            // key/account fault the envelope states, and
            // exempting it left the tried key unmarked
            // and unrotated. Explicit pacing wording
            // beside it is likewise not content-only
            // (wave 100 batch A; wave 101 batch A: this
            // exemption still judged it content-only, so
            // a content+overload 403 neither rotated nor
            // marked while the classifier cooled the
            // model and the mid-stream twin marked the
            // key). The choice-level content verdict
            // counts too (`is_content_filter_error`
            // reads fields the detail may not carry).
            let detail = error_detail(body, *status);
            !(is_content_filter_error(body)
                && !is_quota_wording(&detail)
                && !is_clear_account_wording(&detail)
                && !is_account_billing_wording(&detail)
                && !is_auth_wording(&detail)
                && !is_permission_wording(&detail)
                && !is_rate_limit_wording(&detail)
                && !is_overloaded_wording(&detail)
                && transient_upstream_status(&detail).is_none())
        }
        // Wave 106 batch A: auth/permission wording on
        // the pacing envelope retires the key, exactly
        // as a typed numeric 401 on it already does;
        // rate/quota wording beside it keeps pacing.
        UpstreamResponse::Json {
            status: 429, body, ..
        } => is_auth_verdict_on_pacing_envelope(&error_detail(body, 429)),
        // Auth/permission wording on a client-error
        // envelope (wave 93 batch A), a 408/5xx
        // envelope (wave 102 batch A), or a
        // candidate-fault envelope (wave 103 batch A):
        // a gateway wrapping the downstream auth
        // verdict stated the dead key in words, and it
        // was neither rotated past nor retired.
        UpstreamResponse::Json {
            status:
                status @ (400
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
                | 500..=599),
            body,
            ..
        } => {
            // Wave 111 batch A: as the pacing arm
            // above, content beside the auth fault
            // keeps the key verdict.
            let detail = error_detail(body, *status);
            !is_content_filter_only_wording(&detail)
                && (is_auth_wording(&detail) || is_permission_wording(&detail))
        }
        _ => false,
    }
}

/// Classifier detail of a JSON error response, for the
/// wording judgements below (shared core builder, wave 91
/// batch A). Empty for non-JSON responses.
fn response_detail(resp: &UpstreamResponse) -> String {
    match resp {
        UpstreamResponse::Json { status, body, .. } => error_detail(body, *status),
        _ => String::new(),
    }
}

/// The stated wait a JSON error response carries: header/
/// field value, body fields/message, or the observed
/// rate-limit reset hint, longest wins.
fn response_stated_wait(
    resp: &UpstreamResponse,
    observed: Option<&ObservedLimit>,
) -> Option<Duration> {
    observed
        .and_then(|o| o.cooldown_hint_ms())
        .map(Duration::from_millis)
        .max(match resp {
            UpstreamResponse::Json {
                retry_after, body, ..
            } => (*retry_after).max(stated_wait_in_body(body)),
            _ => None,
        })
}

/// Clear account wording on a non-rotating status (wave
/// 91 batch A, H2): the tried key is marked and the
/// response returns without rotating. Bare 5xx with no
/// such wording keeps its key. Wave 92 batch A widens
/// the mark to the classifier's provider-scope
/// account/billing wording (account suspended,
/// insufficient credits/balance, billing disabled): the
/// classifier already scopes that evidence to the
/// account, and the tried key is that account. Wave 93
/// batch A finding 4: a bare 402 marks the tried key
/// too — the classifier already treats bare 402 as
/// provider-scope billing, so the unmarked key was
/// re-selected while its siblings cooled. Rotation is
/// unchanged (owner decision): exactly one request, no
/// rotate on 402. Pooled sibling policy is unchanged.
fn is_clear_account_error(resp: &UpstreamResponse) -> bool {
    // A content-only verdict marks no key on any
    // envelope (wave 97 batch A), 402 included; a
    // candidate-scoped-only verdict likewise (wave 110
    // batch A: a dead model on 402 is not billing).
    let detail = response_detail(resp);
    if is_content_filter_only_wording(&detail) || is_candidate_scoped_only_detail(&detail) {
        return false;
    }
    if matches!(resp, UpstreamResponse::Json { status: 402, .. }) {
        return true;
    }
    // A typed 402 stated on another envelope is the
    // same billing verdict (wave 102 batch A): mark
    // the tried key, rotate nothing.
    if let UpstreamResponse::Json { body, .. } = resp {
        if typed_numeric_status(body) == Some(402) {
            return true;
        }
        // Wave 121 batch A: clear-account/billing
        // wording beside a typed candidate numeric
        // code marks the tried key on any envelope
        // (a 429/401 envelope carrying it marked
        // nothing, where the in-stream twin books
        // the account verdict and marks the serving
        // key); rotation policy is unchanged.
        if matches!(
            typed_numeric_status(body),
            Some(
                404 | 405
                    | 406
                    | 407
                    | 410
                    | 413
                    | 414
                    | 415
                    | 417
                    | 421
                    | 424
                    | 425
                    | 426
                    | 431
                    | 451
            )
        ) && (is_clear_account_wording(&detail) || is_account_billing_wording(&detail))
        {
            return true;
        }
    }
    if !matches!(
        resp,
        UpstreamResponse::Json {
            // 408 included (wave 98 batch A) and the
            // candidate-fault envelopes (wave 103 batch
            // A): the classifier books clear account
            // wording there as the same provider-scope
            // account verdict, but the tried key was
            // never marked.
            status: 400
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
                | 500..=599,
            ..
        }
    ) {
        return false;
    }
    let detail = response_detail(resp);
    is_clear_account_wording(&detail) || is_account_billing_wording(&detail)
}

/// The upstream HTTP status of a response, when it has one
/// (a stream has opened; a transport error never arrived).
fn response_status(resp: &UpstreamResponse) -> Option<u16> {
    match resp {
        UpstreamResponse::Json { status, .. } => Some(*status),
        UpstreamResponse::Binary(binary) => Some(binary.status),
        UpstreamResponse::Stream { .. } | UpstreamResponse::Transport(_) => None,
    }
}

/// Shared emission for the rotation loop and the stream
/// pump: snapshot the pool once after the mark, then report
/// the auth transition (when the mark was a retirement)
/// and/or exhaustion (when no healthy key remains). A pool
/// observed empty is the only exhaustion there is — a mark
/// that leaves a healthy key reports no exhaustion, and a
/// pool-less attempt never reaches here.
fn emit_pool_transition(
    sink: &Arc<dyn ProviderEventSink>,
    provider_id: &str,
    pool: &crate::ProviderKeyPool,
    upstream_status: Option<u16>,
    auth_failed: bool,
) {
    // Proven count for the event field; the known
    // verdict decides exhaustion (wave 103 batch B):
    // a cold file-secret verdict is unknown, not
    // proven-dead, and must neither park this worker
    // judging it nor fabricate an Exhausted event
    // while its background refresh lands.
    let (healthy_keys, healthy_unknown) = pool.healthy_keys_verdict();
    let healthy_known = (!healthy_unknown).then_some(healthy_keys);
    let total_keys = pool.total_keys();
    if total_keys == 0 {
        return;
    }
    let reopen_after = pool.earliest_cooldown();
    if auth_failed {
        sink.provider_event(ProviderEvent {
            kind: ProviderEventKind::AuthFailed,
            provider_id: provider_id.to_string(),
            upstream_status,
            healthy_keys,
            total_keys,
            reopen_after,
        });
    }
    if healthy_known == Some(0) {
        sink.provider_event(ProviderEvent {
            kind: ProviderEventKind::Exhausted,
            provider_id: provider_id.to_string(),
            upstream_status,
            healthy_keys,
            total_keys,
            reopen_after,
        });
    }
}

/// A key whose secret cannot be resolved or cannot be sent
/// (missing env var, unreadable file, invalid header bytes).
fn is_no_credential(resp: &UpstreamResponse) -> bool {
    matches!(
        resp,
        UpstreamResponse::Transport(e) if e.kind == TransportErrorKind::NoCredential
    )
}

/// A stable identifier for sticky proxy affinity, derived from the credential.
/// Whether any secret this provider sends is a host
/// `env:`/`file:` reference (auth pool or a static header
/// value) rather than a literal (wave 79 batch C). Such a
/// provider is excluded from the stored (runtime/admin-
/// added) proxy pool: its resolved host secret must never
/// transit an admin-chosen relay. Discovered host proxies
/// stay eligible; literal-key providers are unchanged.
fn provider_has_host_secret_refs(provider: &ConfigProvider) -> bool {
    let auth_ref = provider.auth.key_pool().is_some_and(|pool| {
        pool.keys
            .iter()
            .any(|k| matches!(k, SecretRef::Env(_) | SecretRef::File(_)))
    });
    auth_ref
        || provider.transport.headers.iter().any(|(_, value)| {
            matches!(
                vibe_router_core::parse_secret_reference(value),
                Some(SecretRef::Env(_) | SecretRef::File(_))
            )
        })
}

fn secret_identifier(secret: &SecretRef) -> String {
    match secret {
        SecretRef::Env(name) => format!("env:{name}"),
        SecretRef::File(path) => format!("file:{path}"),
        SecretRef::Literal(value) => value.clone(),
        SecretRef::Empty => String::new(),
    }
}

/// Beta/version-header drops toward this candidate
/// (wave 87 batch A; `anthropic-version` mirrors the
/// beta rule, wave 89 batch A): `anthropic-beta` /
/// `anthropic-version` present but the format is not
/// Anthropic, `openai-beta` present but the format is
/// not OpenAI, or the format matches but a
/// provider-config pin states a different value than
/// the client's (the pin wins on the wire, so the
/// client's value is the drop). Flag sets compare
/// order/spacing-insensitively; a version pin compares
/// exactly (one token, no set to normalize). A pin
/// stated as a secret reference resolves for the
/// comparison only (the value is never logged or
/// signalled), and an unresolvable pin counts as
/// differing (the attempt itself fails in
/// `build_request` before any success could signal).
fn beta_dropped_fields(
    format: WireFormat,
    req: &UpstreamRequest,
    provider: &ConfigProvider,
) -> Vec<String> {
    fn flag_set(value: &str) -> Vec<&str> {
        let mut flags: Vec<&str> = value
            .split(',')
            .map(str::trim)
            .filter(|flag| !flag.is_empty())
            .collect();
        flags.sort_unstable();
        flags.dedup();
        flags
    }
    let mut dropped = Vec::new();
    for (name, client, carries) in [
        (
            "anthropic-beta",
            &req.anthropic_beta,
            format == WireFormat::Anthropic,
        ),
        (
            "anthropic-version",
            &req.anthropic_version,
            format == WireFormat::Anthropic,
        ),
        (
            "openai-beta",
            &req.openai_beta,
            format == WireFormat::OpenAi,
        ),
    ] {
        let Some(client) = client else { continue };
        if !carries {
            dropped.push(name.to_string());
            continue;
        }
        let mut pinned: Vec<String> = Vec::new();
        let mut unresolvable = false;
        for (header_name, value) in &provider.transport.headers {
            if !header_name.eq_ignore_ascii_case(name) {
                continue;
            }
            match vibe_router_core::parse_secret_reference(value) {
                Some(reference) => match resolve_secret(&reference) {
                    Ok(resolved) => pinned.push(resolved),
                    Err(_) => unresolvable = true,
                },
                None => pinned.push(value.clone()),
            }
        }
        if unresolvable {
            dropped.push(name.to_string());
        } else if !pinned.is_empty() {
            let differs = if name == "anthropic-version" {
                // Exact pin compare: the client's version
                // forwards only when the single pinned
                // value is that version.
                pinned.len() != 1 || pinned[0] != *client
            } else {
                let pinned_joined = pinned.join(",");
                flag_set(&pinned_joined) != flag_set(client)
            };
            if differs {
                dropped.push(name.to_string());
            }
        }
    }
    dropped
}

#[async_trait]
impl UpstreamClient for HttpUpstream {
    async fn execute(&self, mut req: UpstreamRequest) -> UpstreamResponse {
        // A zero send budget refuses locally, pre-contact
        // (wave 80 audit): the driver's attempt caps are
        // already exhausted, so no key may be tried.
        if req.send_budget == Some(0) {
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::NotContacted,
                "send budget exhausted before key attempt",
            ));
        }
        // One snapshot for the whole request — format, effort
        // clamping, base URL, key pool, headers, auth, and the SSRF
        // trust flag all come from this generation, however the
        // registry changes while the request (or its key rotation)
        // is in flight.
        let (provider, is_file_provider) = match self.registry.provider_snapshot(&req.provider_id) {
            Some(snapshot) => snapshot,
            None => {
                return UpstreamResponse::Transport(transport(
                    TransportErrorKind::NotContacted,
                    format!("provider `{}` vanished from registry", req.provider_id),
                ))
            }
        };
        let format = provider.transport.format;

        // A pre-warm is Anthropic-only by definition, whatever
        // the require flag says, and never streams or serves a
        // side operation: refuse locally, pre-contact, so the
        // driver skips to an Anthropic candidate (or surfaces
        // the 400) instead of another shape reinterpreting
        // `max_tokens: 0`.
        if req.prewarm
            && (format != WireFormat::Anthropic
                || req.stream
                || req.operation != UpstreamOperation::Chat)
        {
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::FormatMismatch,
                format!(
                    "execution refused for `{}/{}`: an Anthropic `max_tokens: 0` cache \
                     pre-warm requires a non-streaming Anthropic-format candidate and \
                     this candidate is {format}-format",
                    req.provider_id, req.model
                ),
            ));
        }
        // Anthropic-only features (server tools,
        // mcp_servers/container/context_management, server-tool
        // history, Files-API file_id blocks, url-sourced
        // documents, assistant-turn image/document blocks) have
        // no OpenAI shape: toward a non-Anthropic candidate
        // they would silently degrade, so refuse locally before
        // any contact — the driver fails over to an Anthropic
        // candidate, and a chain with none surfaces a 400.
        // Checked against this generation's format, like the
        // re-validation below.
        if req.require_anthropic_format && format != WireFormat::Anthropic {
            // Name the actual offending field(s) (wave 79
            // audit): the old message listed every
            // Anthropic-only family, misnaming the cause
            // for e.g. a `service_tier`-only request.
            let reason = req
                .anthropic_only_reason
                .as_deref()
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or("Anthropic-only features");
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::FormatMismatch,
                format!(
                    "execution refused for `{}/{}`: request carries {reason}, \
                     which only an Anthropic-format candidate can serve, \
                     and this candidate is {format}-format",
                    req.provider_id, req.model
                ),
            ));
        }

        // count_tokens forwards to an Anthropic-format
        // upstream only (generating-only fields stripped
        // below, wave 94 batch C); any other dialect
        // refuses locally,
        // pre-contact (the routing layer estimates instead of
        // selecting such a candidate, so this is the second
        // lock against a generation swap).
        if req.operation == UpstreamOperation::CountTokens && format != WireFormat::Anthropic {
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::FormatMismatch,
                format!(
                    "execution refused for `{}/{}`: POST /v1/messages/count_tokens \
                     is served only by Anthropic-format providers and this \
                     candidate is {format}-format",
                    req.provider_id, req.model
                ),
            ));
        }

        // Side endpoints: OpenAI-format providers only, and the
        // executing generation's declaration must still state
        // the capability (the candidate was resolved against an
        // earlier generation; a reload/sync may have withdrawn
        // the statement). Refusal is local — no contact, no
        // health verdict — and the driver fails over; a chain
        // with no OpenAI-format candidate surfaces as a 400.
        if let Some(required) = req.operation.required_capability() {
            if format != WireFormat::OpenAi {
                return UpstreamResponse::Transport(transport(
                    TransportErrorKind::FormatMismatch,
                    format!(
                        "execution refused for `{}/{}`: POST /v1/{} is served                          only by OpenAI-format providers and this candidate                          is {format}-format",
                        req.provider_id,
                        req.model,
                        req.operation.name()
                    ),
                ));
            }
            let stated = provider
                .models
                .iter()
                .find(|m| m.id == req.model)
                .is_some_and(|m| m.capabilities.contains(&required));
            if !stated {
                return UpstreamResponse::Transport(transport(
                    TransportErrorKind::NotContacted,
                    format!(
                        "execution refused for `{}/{}`: this generation no                          longer states the `{}` capability",
                        req.provider_id,
                        req.model,
                        required.as_str()
                    ),
                ));
            }
        }

        // Execution-time re-validation against this generation:
        // the candidate was resolved (free/tools/vision filtered)
        // against an earlier registry generation, and the
        // provider may have been replaced since — an over-budget
        // request must not execute a now-paid provider, and a
        // tool/image request must not land on a now-incapable
        // one. Refusal is local: no upstream contacted, no
        // health verdict, the driver fails over.
        if req.require_free || req.require_unmetered || req.require_tools || req.require_vision {
            let spec = provider.models.iter().find(|m| m.id == req.model);
            let refused = if req.require_free
                && (spec.and_then(|m| m.effective_free()) != Some(true)
                    || self
                        .registry
                        .persisted_rate(&req.provider_id, &req.model)
                        .is_some_and(|rate| rate.is_nonzero()))
            {
                Some("provider is no longer known-free")
            } else if req.require_unmetered
                && (spec.is_some_and(|m| m.offer_blocks_known_free())
                    || (spec.and_then(|m| m.effective_free()) != Some(true)
                        && provider.billing != Some(ProviderBilling::Subscription))
                    || self
                        .registry
                        .persisted_rate(&req.provider_id, &req.model)
                        .is_some_and(|rate| rate.is_nonzero()))
            {
                // Generated free-only chain (wave 92 batch
                // A): subscription billing is unmetered
                // exactly as at resolve time; anything
                // else that stopped being known-free, or a
                // nonzero persisted operator rate, refuses
                // locally with no upstream contact.
                Some("provider is no longer unmetered")
            } else if req.require_tools
                && spec.and_then(|m| m.effective_supports_tools()) == Some(false)
            {
                Some("provider no longer states tool support")
            } else if req.require_vision
                && spec.and_then(|m| m.effective_supports_vision()) == Some(false)
            {
                Some("provider no longer states vision support")
            } else {
                None
            };
            if let Some(reason) = refused {
                return UpstreamResponse::Transport(transport(
                    TransportErrorKind::NotContacted,
                    format!(
                        "execution refused for `{}/{}`: {reason}",
                        req.provider_id, req.model
                    ),
                ));
            }
        }

        // Data-policy re-validation against this generation,
        // same discipline: the candidate was gated at resolve
        // time against an earlier declaration, and a provider
        // whose declaration was removed/weakened since must
        // not serve a constrained request. Local refusal, no
        // contact, no health verdict; the driver fails over.
        if !req.data_policy_requirement.is_empty()
            && req
                .data_policy_requirement
                .check(provider.data_policy.as_deref())
                .is_err()
        {
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::NotContacted,
                format!(
                    "execution refused for `{}/{}`: provider no longer declares a \
                     data policy satisfying the requirement",
                    req.provider_id, req.model
                ),
            ));
        }

        // Price-ceiling re-validation against this
        // generation, same discipline: the candidate was
        // gated at resolve time against an earlier stated
        // price, and a provider whose price rose above the
        // ceiling (or whose price/free/subscription statement
        // was removed) since must not serve a capped request
        // — failover must never silently escalate cost.
        // Local refusal, no contact, no health verdict; the
        // driver fails over.
        if !req.price_ceiling.is_empty() {
            let spec = provider.models.iter().find(|m| m.id == req.model);
            let subscription = provider.billing == Some(ProviderBilling::Subscription);
            if req
                .price_ceiling
                .check_judged_for_operation(
                    spec.and_then(|m| m.effective_price_micros()),
                    // The persisted rate is re-read live too:
                    // a rate set (or raised) after resolve
                    // must not serve a capped request. An
                    // all-zero rate beside a one-time grant
                    // states the grant window, not free.
                    self.registry
                        .persisted_rate(&req.provider_id, &req.model)
                        .filter(|rate| {
                            !(spec.is_some_and(|m| m.offer_blocks_known_free())
                                && !rate.is_nonzero())
                        }),
                    spec.and_then(|m| m.effective_free()),
                    subscription && !spec.is_some_and(|m| m.offer_blocks_known_free()),
                    req.operation,
                )
                .is_err()
            {
                return UpstreamResponse::Transport(transport(
                    TransportErrorKind::NotContacted,
                    format!(
                        "execution refused for `{}/{}`: provider no longer states a \
                         price at or under the request's price ceiling",
                        req.provider_id, req.model
                    ),
                ));
            }
        }

        // Request-time SSRF check (DNS rebinding): a runtime-authored
        // provider's hostname is re-resolved immediately before connect.
        // File providers are operator-trusted and exempt.
        if self
            .runtime_target_is_blocked(
                &provider,
                is_file_provider,
                remaining_budget(&req).unwrap_or(DNS_CHECK_TIMEOUT),
            )
            .await
        {
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::NotContacted,
                "upstream target failed the local-network safety check",
            ));
        }

        // Defense in depth on reasoning effort: when the concrete target
        // model's supported levels are known, clamp or strip an explicit
        // `reasoning_effort` the model is known to reject (a combo may
        // have landed on a member weaker than the one the client aimed
        // at). Unknown capability — undeclared model, or no declaration —
        // passes the client's field through untouched. Applied to the
        // OpenAI-shaped body before format conversion; the Anthropic
        // converter drops the field for its own wire format anyway.
        // Take the body out instead of cloning it: `req` is rebuilt
        // below with the shaped body, so the pre-shape copy would
        // otherwise sit alive (a full extra Value tree) for the
        // whole send.
        let mut request_body = std::mem::replace(&mut req.body, serde_json::Value::Null);
        // Side bodies forward verbatim (model already rewritten
        // by the driver): no effort clamping, no chat
        // translation, no stream-field ownership — only the
        // derived endpoint URL differs. Everything below (SSRF
        // already checked, key pool rotation, RPM accounting,
        // health verdicts) is the shared attempt machinery.
        // Fields translation toward this candidate's format
        // drops silently (names only), signalled to the client
        // on success. Side operations forward verbatim apart
        // from the router-owned strip below.
        //
        // Router-owned fields strip before EVERY upstream
        // (wave 79 batch C, live Codex blocker): Codex sends
        // `prompt_cache_key` and Groq 400s the whole request
        // ("property 'prompt_cache_key' is unsupported");
        // caching/affinity are the Router's, and
        // `safety_identifier` is the same class. Affinity and
        // cache identity were derived from the canonical body
        // before transport, and the Responses response echo
        // is server-side, so neither is affected. Signalled
        // via dropped_fields like any other drop. Stripping
        // here (before shaping) also means native converters
        // no longer fail over on these fields.
        let mut dropped_fields: Vec<String> = Vec::new();
        if let Some(obj) = request_body.as_object_mut() {
            for field in ["prompt_cache_key", "safety_identifier"] {
                if obj.remove(field).is_some_and(|v| !v.is_null()) {
                    dropped_fields.push(field.to_string());
                }
            }
        }
        // Beta headers the serving format cannot carry, or
        // whose client value a differing config pin
        // overrides, are drops and signal like any other
        // (wave 87 batch A: `anthropic-beta` toward a
        // non-Anthropic candidate silently disabled the
        // feature the client opted into; `openai-beta`
        // was dropped everywhere). Names only.
        dropped_fields.extend(beta_dropped_fields(format, &req, &provider));
        dropped_fields = vibe_router_translate::cap_dropped_fields(dropped_fields, false);
        let (body, base_url) = if req.operation != UpstreamOperation::Chat {
            let derived = if req.operation == UpstreamOperation::CountTokens {
                count_tokens_url(&provider.transport.base_url)
            } else {
                side_endpoint_url(&provider.transport.base_url, req.operation)
            };
            let url = match derived {
                Some(url) => url,
                None => {
                    return UpstreamResponse::Transport(transport(
                        TransportErrorKind::FormatMismatch,
                        format!(
                            "execution refused for `{}/{}`: cannot derive a \
                             /v1/{} URL from the configured base_url (expected \
                             a `.../chat/completions` endpoint or a `.../v1` base)",
                            req.provider_id,
                            req.model,
                            req.operation.name()
                        ),
                    ));
                }
            };
            // A native count defines no generating fields
            // (wave 94 batch C): the cap spellings, `stream`
            // and the sampling knobs a client may have
            // stated (type-checked at ingress, inert on a
            // count) strip here, so the Anthropic count
            // endpoint never receives fields it does not
            // define. The counting fields ride untouched.
            let mut request_body = request_body;
            if req.operation == UpstreamOperation::CountTokens {
                if let Some(obj) = request_body.as_object_mut() {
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
                }
            }
            (request_body, url)
        } else {
            // Merge with the router-owned strip above (the
            // body no longer carries those fields, so the
            // converter-side list cannot name them).
            dropped_fields.extend(vibe_router_translate::dropped_fields(
                format,
                &request_body,
                provider.allow_ollama_client_options,
            ));
            // Cap through the sentinel discipline (wave 85
            // batch A): sort+truncate lost entries at the
            // cap with no `+more`, and displaced an
            // existing sentinel from the last slot.
            dropped_fields = vibe_router_translate::cap_dropped_fields(dropped_fields, false);
            if let Some(levels) = provider
                .models
                .iter()
                .find(|m| m.id == req.model)
                .and_then(|m| m.effort_levels.as_ref())
            {
                // Effort coercion strips a level no supported
                // level sits at or below, across every effort
                // spelling: that strip is a drop and signals
                // like any other (a clamp to a supported level
                // is an alteration, not a drop).
                let stripped =
                    vibe_router_translate::coerce_reasoning_effort(&mut request_body, levels);
                for field in &stripped {
                    if !dropped_fields.iter().any(|f| f == field) {
                        dropped_fields.push(field.to_string());
                    }
                }
                if !stripped.is_empty() {
                    dropped_fields =
                        vibe_router_translate::cap_dropped_fields(dropped_fields, false);
                }
            }

            // Shape the outgoing body for the provider's wire format.
            // Content a native format cannot express (audio input
            // toward Anthropic, an http image toward Gemini/Ollama,
            // …) is never contacted, no health verdict, and the
            // driver fails over to a candidate that can serve it
            // instead of sending a mutilated request upstream.
            let shaped = match format {
                WireFormat::OpenAi => Ok(vibe_router_translate::translate_request(
                    WireFormat::OpenAi,
                    WireFormat::OpenAi,
                    request_body,
                    req.stream,
                )),
                WireFormat::Anthropic => {
                    vibe_router_translate::openai_to_anthropic_request(&request_body)
                }
                WireFormat::Gemini => {
                    vibe_router_translate::openai_to_gemini_request(&request_body)
                }
                WireFormat::Ollama => {
                    vibe_router_translate::openai_to_ollama_request_with_client_options(
                        &request_body,
                        provider.allow_ollama_client_options,
                    )
                }
            };
            let mut body = match shaped {
                Ok(body) => body,
                Err(message) => {
                    // A converter refusal is the request's
                    // fault for this candidate's wire shape
                    // (wave 81 batch A): FormatMismatch, like
                    // the side-endpoint refusals, so a chain
                    // of only such candidates terminally reads
                    // 400, not a 503 availability failure.
                    return UpstreamResponse::Transport(transport(
                        TransportErrorKind::FormatMismatch,
                        format!("request cannot be expressed in {format} shape: {message}"),
                    ));
                }
            };
            // Stream-field ownership is per format: Gemini carries
            // model/stream in the URL (no body fields), Ollama
            // streams by default so `stream` is explicit both ways,
            // OpenAI/Anthropic get `stream: true` when streaming.
            match format {
                WireFormat::Gemini => {
                    if let Some(obj) = body.as_object_mut() {
                        obj.remove("model");
                        obj.remove("stream");
                    }
                }
                WireFormat::Ollama => {
                    body["stream"] = serde_json::Value::Bool(req.stream);
                }
                WireFormat::OpenAi | WireFormat::Anthropic => {
                    if req.stream {
                        body["stream"] = serde_json::Value::Bool(true);
                    }
                }
            }
            let base_url = match format {
                WireFormat::Gemini => match vibe_router_core::gemini_effective_url(
                    &provider.transport.base_url,
                    &req.model,
                    req.stream,
                ) {
                    Ok(url) => url,
                    Err(message) => {
                        return UpstreamResponse::Transport(transport(
                            TransportErrorKind::NotContacted,
                            message,
                        ));
                    }
                },
                WireFormat::OpenAi | WireFormat::Anthropic => {
                    chat_endpoint_url(&provider.transport.base_url, format)
                }
                WireFormat::Ollama => provider.transport.base_url.clone(),
            };
            (body, base_url)
        };
        let req = UpstreamRequest { body, ..req };

        // No pool (no credential, or an empty one): single attempt, still
        // routed through a sticky proxy when one is registered.
        if provider.key_pool.is_empty() {
            let proxy = self.registry.proxies().select_sticky_filtered(
                &provider.id,
                None,
                !provider_has_host_secret_refs(&provider),
            );
            if let Some(proxy) = &proxy {
                if self.stored_proxy_is_blocked(proxy) {
                    return self.blocked_proxy_error(proxy);
                }
            }
            let (client, url, relay) = self.route_for(proxy.as_ref(), &base_url);
            // No key slot to own, but the stream's terminal outcome still
            // belongs in health (it used to be booked as a success at open).
            let completion = if req.stream {
                Some(Arc::new(StreamCompletion {
                    started: Instant::now(),
                    probe_claim: req.probe_claim,
                    in_flight_owned: req.in_flight_owned,
                    guard: None,
                    health: self.health.clone(),
                    model: req.health_key().into_owned(),
                    provider_id: req.provider_id.clone(),
                    provider_events: self.provider_events.clone(),
                    classifier: self.classifier.clone(),
                    suppress_neutral: AtomicBool::new(false),
                }))
            } else {
                None
            };
            let contact = req.contact.child();
            let (resp, observed) = self
                .run_once(
                    &provider,
                    &client,
                    &req,
                    None,
                    &url,
                    relay.as_deref(),
                    format,
                    completion,
                    &contact,
                    &dropped_fields,
                )
                .await;
            // Wave 60 audit: a pool-less configured secret
            // (a header `env:`/`file:` reference, or an auth
            // scheme with no key) that cannot resolve is
            // the same operator fact as a pooled one — emit
            // once instead of leaving the dead reference
            // invisible. `count_tokens` records nothing and
            // stays silent.
            if is_no_credential(&resp) && req.operation != UpstreamOperation::CountTokens {
                self.emit_secret_unresolvable(&provider);
            }
            // Single-key pacing: there is no other key to rotate to, so an
            // exhausted window paces the *model* through health instead —
            // the router's wait-and-retry then honors the reset without
            // changing single-key retry semantics.
            if is_success(&resp) {
                if let Some(cooldown) =
                    proactive_cooldown(observed.as_ref(), self.operator_cooldown_max())
                {
                    self.pace_model(&req, cooldown);
                }
            }
            return resp;
        }

        // Multi-key pool: try healthy keys in order, each through its sticky
        // proxy. A 429 (short backoff) or 401/403 (long auth cooldown) cools
        // that specific key and we retry the next one transparently. Only when
        // every key is exhausted does the last key-fault status surface.
        let mut attempted: Vec<usize> = Vec::new();
        let mut last_key_error: Option<UpstreamResponse> = None;
        // Per-send RPM accounting: the driver's reserve booked
        // the first send. Once a send has actually contacted the
        // upstream, every rotation to another key is another
        // send and books another slot (refunded if that key's
        // secret turns out unusable and nothing was sent). A
        // full window stops rotation with the last contacted
        // verdict instead of an uncharged send. Without wired
        // health (standalone transport) there is no accounting
        // to charge — the server always wires it.
        let mut contacted = false;
        // Contacted sends dispatched by this execute, for
        // the driver's send budget (wave 80 audit): key
        // rotation stops at the cap instead of rotating
        // through every key past it. Local no-contact
        // rotations (unusable secret) dispatch nothing
        // and do not consume the budget.
        let mut contacted_sends = 0u32;
        // Last error from a send that actually contacted the
        // upstream. Terminal returns prefer it over a later
        // no-contact key fault: returning the local fault would
        // tell the driver nothing was sent (refund + no verdict)
        // when a 429/401 already happened.
        let mut last_contacted_error: Option<UpstreamResponse> = None;
        let model_id = req.health_key().into_owned();
        // Canary claim acquired by rotation re-admission, when
        // the breaker half-opened after admission (see
        // `RotationClaimGuard`).
        let mut rotation_claim = RotationClaimGuard {
            health: self.health.clone(),
            model_id: model_id.clone(),
            claim: None,
        };
        // The claim this attempt currently carries: the
        // driver's, replaced by whatever `charge_retry`
        // returns (wave 83 batch B: a stolen/stale driver
        // token re-enters the gate and may come back as a
        // fresh claim or none — carrying the superseded
        // token into the pump verdict was the bug).
        let mut effective_claim = req.probe_claim;

        loop {
            if req
                .send_budget
                .is_some_and(|budget| contacted_sends >= budget)
            {
                return last_contacted_error
                    .or_else(|| {
                        last_key_error.map(|e| attach_cooling_reopen(e, &provider.key_pool))
                    })
                    .unwrap_or_else(|| {
                        UpstreamResponse::Transport(transport(
                            TransportErrorKind::NotContacted,
                            "send budget exhausted before key attempt",
                        ))
                    });
            }
            // The rotation loop itself is deadline-bound: without
            // this, N keys each slow-dripping an error body spent
            // N × timeouts inside one driver attempt and failover
            // never got its chance inside the budget. Per-key phase
            // timeouts are capped at the remaining budget inside
            // execute_json/execute_stream; this check stops starting
            // a fresh key with nothing left.
            if remaining_budget(&req).is_some_and(|r| r.is_zero()) {
                return last_contacted_error
                    .or_else(|| {
                        last_key_error.map(|e| attach_cooling_reopen(e, &provider.key_pool))
                    })
                    .unwrap_or_else(|| {
                        UpstreamResponse::Transport(transport(
                            TransportErrorKind::Timeout,
                            "request budget exhausted before key attempt",
                        ))
                    });
            }
            // Advisory count_tokens (wave 92 batch A)
            // selects without moving the rotation counters
            // it records nothing against; generation
            // selection is unchanged.
            let selection = if req.operation == UpstreamOperation::CountTokens {
                provider.key_pool.select_healthy_except_advisory(&attempted)
            } else {
                provider.key_pool.select_healthy_except(&attempted)
            };
            let Some((idx, secret_ref)) = selection else {
                // Every healthy key was tried (the rest are
                // cooling): rotation-exhaustion evidence for
                // the driver's sibling skip (wave 91 batch
                // A, M1). Budget/deadline/gate stops above
                // and below carry no such evidence.
                return last_contacted_error
                    .map(|e| e.with_rotation_exhausted(true))
                    .or_else(|| {
                        last_key_error.map(|e| attach_cooling_reopen(e, &provider.key_pool))
                    })
                    .unwrap_or_else(|| {
                        // Every key is cooling: surface the earliest
                        // reopen so the driver can wait for it /
                        // advertise Retry-After, instead of a bare
                        // 503 with the wait pass suppressed.
                        UpstreamResponse::Transport(transport_after(
                            TransportErrorKind::NoCredential,
                            "all API keys in the pool are cooling down or exhausted".to_string(),
                            provider.key_pool.earliest_cooldown(),
                        ))
                    });
            };
            attempted.push(idx);
            // Per-send dispatch signal: marking it also marks
            // the driver's parent signal, while this iteration's
            // extra-slot guard consults only its own send.
            let contact = req.contact.child();
            // Charge this send if a previous key already
            // contacted the upstream (see `contacted` above).
            // The guard refunds the extra slot iff this send
            // never dispatches (unusable secret, cancellation
            // before dispatch); a dispatched send keeps it.
            let mut extra_generation = None;
            // count_tokens books no RPM/health slot, rotation
            // included: it records nothing.
            if attempted.len() > 1 && req.operation != UpstreamOperation::CountTokens {
                if let Some(health) = &self.health {
                    // Re-admit every rotation send through the
                    // health gate, not just the RPM window:
                    // rotation used to send past an open breaker
                    // / another request's canary claim, and
                    // unclaimed when the breaker had half-opened
                    // with no probe. `charge_retry` refuses in
                    // the first cases (the last verdict stands)
                    // and claims the canary in the last (held by
                    // `rotation_claim`). The RPM slot is charged
                    // only once a previous key contacted: before
                    // that (rotation past an unusable secret)
                    // the driver's reserve already covers the
                    // first contacted send.
                    match health.charge_retry(&model_id, effective_claim, contacted) {
                        Ok((claim, generation)) => {
                            effective_claim = claim;
                            // The guard owns only a claim
                            // rotation acquired; the driver's
                            // original token stays the
                            // driver's to record/release.
                            rotation_claim.claim =
                                claim.filter(|claim| Some(*claim) != req.probe_claim);
                            extra_generation = generation;
                        }
                        Err(_) => {
                            tracing::debug!(
                                provider = %provider.id,
                                "health gate refused rotation send: stopping key rotation"
                            );
                            return last_contacted_error
                                .or_else(|| {
                                    last_key_error
                                        .map(|e| attach_cooling_reopen(e, &provider.key_pool))
                                })
                                .expect("rotation implies a previous key fault was kept");
                        }
                    }
                }
            }
            let _extra_guard = ExtraSendGuard {
                health: self.health.clone(),
                model_id: model_id.clone(),
                generation: extra_generation,
                contact: contact.clone(),
            };
            let started = Instant::now();
            // RAII slot owner from selection on: dropped at the end
            // of this iteration for non-streaming, transferred to
            // the pump (inside StreamCompletion) for a stream that
            // opens, and dropped with the completion on every
            // pre-stream failure / cancellation / panic path. The
            // hand-released version leaked on exactly those paths.
            let guard = InFlightGuard::new(Arc::clone(&provider.key_pool), idx);

            let proxy = self.registry.proxies().select_sticky_filtered(
                &secret_identifier(&secret_ref),
                None,
                !provider_has_host_secret_refs(&provider),
            );
            if let Some(proxy) = &proxy {
                if self.stored_proxy_is_blocked(proxy) {
                    // A previous key already contacted the
                    // upstream: its verdict stands, exactly as
                    // when the health gate refuses rotation —
                    // a local NotContacted here would mask it.
                    if let Some(contacted_error) = last_contacted_error {
                        return contacted_error;
                    }
                    return self.blocked_proxy_error(proxy);
                }
            }
            let (client, url, relay) = self.route_for(proxy.as_ref(), &base_url);
            // For streams the outcome is reported by the pump when the
            // stream ends, not at open — and the pump owns the in-flight
            // slot until then, so LeastLoaded sees live streams.
            let (completion, _held_guard) = if req.stream {
                (
                    Some(Arc::new(StreamCompletion {
                        started,
                        probe_claim: effective_claim,
                        in_flight_owned: req.in_flight_owned,
                        guard: Some(guard),
                        health: self.health.clone(),
                        model: req.health_key().into_owned(),
                        provider_id: req.provider_id.clone(),
                        provider_events: self.provider_events.clone(),
                        classifier: self.classifier.clone(),
                        suppress_neutral: AtomicBool::new(false),
                    })),
                    None,
                )
            } else {
                (None, Some(guard))
            };
            let (resp, observed) = self
                .run_once(
                    &provider,
                    &client,
                    &req,
                    Some(&secret_ref),
                    &url,
                    relay.as_deref(),
                    format,
                    completion,
                    &contact,
                    &dropped_fields,
                )
                .await;

            if matches!(resp, UpstreamResponse::Stream { .. }) {
                // The pump owns the rotation-acquired canary
                // claim from here (it records the verdict with
                // it); the guard must not release it neutrally.
                rotation_claim.claim = None;
            }

            // Nothing was sent with an unusable key: the extra
            // slot booked for it is refunded by `_extra_guard`
            // on drop (its contact signal was never marked).
            if !is_no_credential(&resp) {
                contacted = true;
            }
            contacted_sends = contacted_sends.saturating_add(contact.contacted_sends());

            // count_tokens contacts at most one key (wave
            // 92 batch A): the first contacted verdict
            // stands and the driver falls back to its
            // local estimate instead of the count rotating
            // through every pooled key uncharged. Rotation
            // past an unusable secret (no contact) below
            // still applies. The tried key still books the
            // key verdict it met (wave 99 batch A: a
            // generic pooled 401/429/402 account fault
            // marked nothing, advisory selection never
            // advances, so every later count re-contacted
            // the same known-dead key and the pool read
            // fully healthy); success/proactive pacing and
            // the secret-unresolvable event stay
            // generating-only, as before.
            let generating = req.operation != UpstreamOperation::CountTokens;
            if is_rate_limited(&resp) {
                // Server-guided cooldown: when the 429 carries a valid
                // Retry-After / reset hint, wait at least that long
                // (capped) instead of under-waiting and hammering.
                // The response's own stated wait counts too
                // (wave 84 batch B: an in-stream typed error's
                // `retry_after` rides the gate failure, with no
                // header hint beside it); the longer stated
                // wait wins. Wave 88 quota-failover: a wait
                // stated only in the message text ("retry in
                // 19618 seconds") counts the same, so the key
                // does not reopen inside the quota window.
                let hint = response_stated_wait(&resp, observed.as_ref());
                // Quota/free-allowance wording (wave 92
                // batch A) is an allowance window, not a
                // pacing window: the key honours a long
                // stated wait past the observed-hint cap
                // and floors at the quota/account cooldown,
                // exactly as the model verdict does.
                // Generic 429 pacing keeps the hinted cap.
                let detail = response_detail(&resp);
                if is_quota_wording(&detail)
                    || is_clear_account_wording(&detail)
                    || is_account_billing_wording(&detail)
                {
                    provider.key_pool.mark_cooldown_stated(
                        idx,
                        hint,
                        key_cooldown_floor(&detail),
                        self.operator_cooldown_max(),
                    );
                } else {
                    provider
                        .key_pool
                        .mark_cooldown_hinted(idx, hint, self.operator_cooldown_max());
                }
                self.emit_after_mark(&provider, Some(429), false);
                tracing::warn!(
                    provider = %provider.id,
                    key_index = idx,
                    server_hint = ?hint,
                    rotating = generating,
                    "upstream 429: key cooled down"
                );
                if !generating {
                    return resp;
                }
                last_contacted_error = Some(resp);
                continue;
            }

            if is_key_fault(&resp) {
                // Quota/account wording on 401/403 (wave 91
                // batch A, M3) is the account's quota state,
                // not a dead credential: hinted cooldown by
                // the stated wait, no auth-failure event.
                // Generic invalid-key wording retires the
                // key, floored by any stated wait. A
                // generating attempt then rotates; a count
                // returns. Log only the key
                // index, never the key material.
                let hint = response_stated_wait(&resp, observed.as_ref());
                let detail = response_detail(&resp);
                let quota = is_quota_account_wording(&detail);
                // Overload wording on an auth envelope
                // (wave 101 batch A) is the pacing verdict
                // a 529 states, not a dead credential: it
                // retired every tried key for the auth
                // cooldown where the same wording on 429
                // cools hinted. Auth/permission wording
                // beside it still retires; quota wording
                // above keeps its stated mark.
                let pacing = !quota
                    && (is_overloaded_wording(&detail)
                        // Wave 117 batch A: a typed
                        // transient verdict on an auth
                        // envelope is the same pacing
                        // mark, not an auth retirement.
                        || transient_upstream_status(&detail).is_some())
                    && !is_auth_wording(&detail)
                    && !is_permission_wording(&detail);
                if quota {
                    provider.key_pool.mark_cooldown_stated(
                        idx,
                        hint,
                        key_cooldown_floor(&detail),
                        self.operator_cooldown_max(),
                    );
                } else if pacing {
                    provider
                        .key_pool
                        .mark_cooldown_hinted(idx, hint, self.operator_cooldown_max());
                } else {
                    provider.key_pool.mark_auth_fault_floored(
                        idx,
                        hint,
                        self.operator_cooldown_max(),
                    );
                }
                self.emit_after_mark(&provider, response_status(&resp), !quota && !pacing);
                tracing::warn!(
                    provider = %provider.id,
                    key_index = idx,
                    quota,
                    rotating = generating,
                    "upstream auth fault (401/403): key cooled"
                );
                if !generating {
                    return resp;
                }
                last_contacted_error = Some(resp);
                continue;
            }

            if is_clear_account_error(&resp) {
                // Clear account wording on a non-rotating
                // status (wave 91 batch A, H2), widened
                // wave 92 batch A to the classifier's
                // provider-scope account/billing wording:
                // mark the tried key, floored at the
                // quota/account cooldown, and return
                // without rotating (rotate-on-402 generally
                // and pooled sibling policy stay undecided;
                // this is the key mark only). The driver
                // skips siblings on the narrower clear
                // wording alone. A count marks the tried
                // key the same way (wave 99 batch A).
                let hint = response_stated_wait(&resp, observed.as_ref());
                provider.key_pool.mark_cooldown_stated(
                    idx,
                    hint,
                    // The floor judges the stated verdict:
                    // a typed 402 on a 503 envelope floors
                    // at the account scale, as a bare 402
                    // does (wave 102 batch A).
                    key_cooldown_floor_for_status(
                        match &resp {
                            UpstreamResponse::Json { status: 402, .. } => 402,
                            UpstreamResponse::Json { status, body, .. } => {
                                typed_numeric_status(body).unwrap_or(*status)
                            }
                            _ => response_status(&resp).unwrap_or(0),
                        },
                        &response_detail(&resp),
                    ),
                    self.operator_cooldown_max(),
                );
                self.emit_after_mark(&provider, response_status(&resp), false);
                return resp;
            }

            if is_no_credential(&resp) {
                // This key's secret cannot be resolved (stale env
                // reference, unreadable secret file, invalid header
                // bytes). That is a per-key fault exactly like
                // 401/403 — rotate to the next key instead of
                // downing the whole provider. No cooldown: the
                // failure is local and instant (no network spent),
                // env secrets are re-read per request so setting
                // the variable heals the key immediately, and a
                // cooldown would mask the specific missing-secret
                // message behind a generic "all keys cooling".
                if generating {
                    self.emit_secret_unresolvable(&provider);
                }
                tracing::warn!(
                    provider = %provider.id,
                    key_index = idx,
                    "key secret unusable, retrying with next key"
                );
                last_key_error = Some(resp);
                continue;
            }

            // Only a 2xx resets the key's cooldown/backoff; a 5xx or a
            // request-scoped 4xx must not clear it. For streams the
            // success is recorded by the pump when the stream ends, not
            // at open — booking it here would clear the cooldown before
            // a single byte arrived.
            if is_success(&resp) {
                if !req.stream && generating {
                    provider.key_pool.mark_success_since(idx, Some(started));
                }
                // Proactive exhaustion rotation: the response succeeded
                // but its headers say this key's window is now empty until
                // the reset. Cool *this key* so the next request rotates
                // immediately instead of colliding with a guaranteed 429.
                // With no healthy alternative key, pace the model through
                // health instead of stranding the only key.
                if let Some(cooldown) =
                    proactive_cooldown(observed.as_ref(), self.operator_cooldown_max())
                {
                    if provider.key_pool.has_healthy_except(&[idx]) {
                        if generating {
                            provider.key_pool.mark_proactive_cooldown(
                                idx,
                                cooldown,
                                self.operator_cooldown_max(),
                            );
                            self.emit_after_mark(&provider, response_status(&resp), false);
                        }
                        tracing::info!(
                            provider = %provider.id,
                            key_index = idx,
                            cooldown_ms = cooldown.as_millis() as u64,
                            "upstream window exhausted (remaining=0): key proactively cooled"
                        );
                    } else {
                        self.pace_model(&req, cooldown);
                    }
                }
            }
            return resp;
        }
    }
}

impl HttpUpstream {
    /// Pace a `provider/model` through the health tracker (single-key
    /// providers have no pool to rotate within).
    fn pace_model(&self, req: &UpstreamRequest, cooldown: Duration) {
        // count_tokens records no cooldown (see core docs).
        if req.operation == UpstreamOperation::CountTokens {
            return;
        }
        if let Some(health) = &self.health {
            health.apply_observed_cooldown(&req.health_key(), cooldown);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_once(
        &self,
        provider: &ConfigProvider,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
        completion: Option<Arc<StreamCompletion>>,
        contact: &ContactSignal,
        dropped_fields: &[String],
    ) -> (UpstreamResponse, Option<ObservedLimit>) {
        if req.stream {
            self.execute_stream(
                provider,
                client,
                req,
                key,
                url,
                relay_target,
                format,
                completion,
                contact,
                dropped_fields,
            )
            .await
        } else {
            self.execute_json(
                provider,
                client,
                req,
                key,
                url,
                relay_target,
                format,
                contact,
                dropped_fields,
            )
            .await
        }
    }
}

/// Copy bytes off the upstream, decode its framing (SSE, or NDJSON
/// for Ollama), and forward payloads converted to OpenAI chunks.
/// The wrapper reports the stream's terminal outcome (success, failure, or
/// client disconnect) through `completion` and releases the key's in-flight
/// slot on every exit path.
/// Pump budgets and shape for one opened stream.
struct PumpParams {
    first_chunk_timeout: Duration,
    stall_timeout: Duration,
    /// The pre-first-content commit gate holds this stream:
    /// a failure with zero usable *converted* chunks (the
    /// same predicate the gate releases on, wave 72 audit)
    /// is the gate's to return and the driver's to book, so
    /// the pump must not book its own generic verdict for
    /// it.
    gate: bool,
    deadline: StreamDeadline,
    format: WireFormat,
    model: String,
    /// Dispatch instant of this send (the same `started` the
    /// first-chunk budget is charged from): TTFT is timed
    /// from here, so key rotation and failover time before
    /// the serving send never enter the figure.
    attempt_started: Instant,
    /// Measured-TTFT cell stamped at the first
    /// content-bearing canonical chunk (wave 63 batch B).
    ttft: TtftSignal,
    /// Exact secrets presented on this attempt (wave 91
    /// batch C H1), scrubbed from error frames and the
    /// typed verdict detail.
    presented_secrets: Vec<String>,
}

/// Stamp measured TTFT when a canonical chunk first carries
/// content: non-empty content/reasoning/refusal or a tool
/// delta (core's usable-payload predicate — the same one the
/// stream verdict uses). Role-only, keep-alive, usage-only,
/// finish-only, error, and `[DONE]` chunks do not stamp; a
/// reasoning-only stream stamps at its first reasoning
/// delta. Checked only until stamped, so the parse cost is
/// bounded by the envelope chunks before first content.
fn stamp_ttft(ttft: &TtftSignal, attempt_started: Instant, chunk: &str) {
    if ttft.is_stamped() || chunk.trim() == "[DONE]" {
        return;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(chunk) else {
        return;
    };
    if body_has_top_level_error(&value) {
        return;
    }
    if openai_body_usable(&value) {
        ttft.stamp(attempt_started.elapsed());
    }
}

async fn pump_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    params: PumpParams,
    completion: Option<Arc<StreamCompletion>>,
) {
    let outcome = pump_stream_inner(response, tx, params).await;
    if let Some(c) = &completion {
        match outcome {
            PumpOutcome::Done => c.success(),
            PumpOutcome::Failed {
                timeout: _,
                gated: true,
                typed: _,
            } => c.gate_failure(),
            PumpOutcome::Failed {
                timeout,
                gated: false,
                typed,
            } => c.failure(timeout, typed),
            // Client went away: book the verdict snapshot
            // already known (wave 86 batch A), else release
            // neutrally so a half-open canary claim and the
            // in-flight slot never strand.
            PumpOutcome::Abandoned(verdict) => c.abandoned(verdict),
        }
        // The in-flight guard inside `completion` releases the slot
        // when this Arc drops at the end of the pump task.
    }
}

/// What the pump has actually seen, for the terminal verdict.
///
/// EOF used to mean `Done` unconditionally: a provider that
/// accepted and immediately closed, or sent an in-stream error
/// event, was booked as a health Success with the breaker closed —
/// a dead provider looked perfectly healthy and kept winning
/// failover. The verdict now requires evidence:
///   * a top-level in-stream error event is a failure,
///     whatever follows; a choice-level error is the
///     shared mixed verdict (wave 86 batch A): a usable
///     non-error choice seen by the terminal succeeds in
///     any order, and the typed choice error punishes
///     only when no such choice exists;
///   * usable is judged on the *converted* canonical chunks
///     (wave 72 audit), the same chunks and predicate the
///     commit gate releases on: judging the native frames
///     instead let the two disagree in both directions (an
///     Anthropic citations-only block the converter dropped
///     gate-failed while the pump booked success; a Gemini
///     unknown part's placeholder text committed the gate
///     while its EOF failure was gate-suppressed and booked
///     no health). Terminal/error evidence stays native,
///     where the formats state it;
///   * zero *usable* payload chunks is a failure, terminal marker
///     (`[DONE]` / `message_stop`) or not — envelope is not
///     content: `{"choices":[{}]}`, an empty/role delta, a bare
///     `finish_reason`, a garbage `content_block_delta`, and a
///     nameless tool block all delivered no completion, and a
///     model that truly returns only a finish reason with empty
///     content is a failure by the same rule (the terminal-only
///     precedent), not a clean empty success;
///   * some usable chunks then EOF with zero terminal
///     evidence is truncation on every format (wave 69
///     batch B, extending wave 31 M2's Gemini/Ollama rule):
///     terminal evidence is `[DONE]` or any non-null
///     `finish_reason` (OpenAI), `message_stop` or a
///     `message_delta` stop_reason (Anthropic),
///     `finishReason` (Gemini), `done: true` (Ollama).
///     Providers that close right after their finish chunk
///     stay successes; content then a bare EOF is a failure
///     verdict and the client gets an error frame, never a
///     fabricated `[DONE]`/`stop`/`response.completed`.
///     Stray malformed chunks beside real content are
///     tolerated: counted for logging, never fatal alone.
#[derive(Default)]
struct StreamVerdict {
    format: Option<WireFormat>,
    usable_chunks: usize,
    malformed_chunks: usize,
    /// Clean terminal evidence: `[DONE]`, a clean
    /// finish, or the native terminal marker.
    saw_terminal: bool,
    saw_done_token: bool,
    /// A top-level error statement (never a choice
    /// error: that is the tracker's mixed verdict).
    saw_error: bool,
    /// The error was stated as an OpenAI `finish_reason:
    /// "error"` (keeps its own terminal label, wave 72).
    saw_error_finish: bool,
    /// The typed classification of a top-level in-stream
    /// error payload (wave 76 audit), so health/key
    /// accounting books a mid-stream 429/401 as itself
    /// instead of a generic 502.
    error_status: Option<TypedStreamError>,
    /// The typed classification of a choice-level error
    /// (wave 84/86): pending while a usable sibling may
    /// still arrive; applied only with no usable
    /// non-error choice.
    choice_error_status: Option<TypedStreamError>,
    /// The shared per-choice mixed-verdict tracker,
    /// fed every converted canonical chunk.
    choices: ChoiceTracker,
    /// Exact presented secrets (wave 91 batch C H1):
    /// the typed detail is scrubbed with them before it
    /// books health/logs or reaches a client surface.
    presented_secrets: Vec<String>,
}

/// What the pump does with one converted chunk after
/// the shared choice processing (wave 86 batch A).
enum ConvertedDisposition {
    /// Forward this (possibly stripped) chunk.
    Forward(String),
    /// Nothing live remains: drop the frame whole,
    /// usage included.
    Drop,
    /// The identity cap overflowed: forward none of
    /// the frame, finish from prior evidence.
    Overflow,
}

impl StreamVerdict {
    fn has_good(&self) -> bool {
        self.choices.has_usable_good()
    }

    /// The typed classification that actually punishes:
    /// the top-level error always; the choice error
    /// only when no usable non-error choice exists.
    fn typed_error(&self) -> Option<TypedStreamError> {
        if self.saw_error {
            return self.error_status.clone();
        }
        if !self.has_good() {
            return self.choice_error_status.clone();
        }
        None
    }

    /// The verdict snapshot a client disconnect books
    /// (wave 86 batch A): a stated error with no usable
    /// good choice is the failure it stated, a complete
    /// clean/mixed terminal is success, anything else
    /// (content only, a sibling still live) is neutral.
    fn abandoned_verdict(&self) -> AbandonedVerdict {
        if self.saw_error {
            return AbandonedVerdict::Failure(self.error_status.clone());
        }
        if !self.has_good()
            && (self.choices.has_error_finish() || self.choices.has_stated_typed_error())
        {
            return AbandonedVerdict::Failure(self.choice_error_status.clone());
        }
        if self.has_good() && (self.saw_done_token || self.choices.all_finished()) {
            return AbandonedVerdict::Success;
        }
        AbandonedVerdict::Neutral
    }

    fn note_typed(
        slot: &mut Option<TypedStreamError>,
        error: &serde_json::Value,
        presented_secrets: &[String],
    ) {
        let (status, retry_after) = in_stream_error_status(error);
        let candidate = TypedStreamError {
            status,
            retry_after,
            detail: scrub_exact_secrets(&in_stream_error_detail(error, status), presented_secrets),
        };
        match slot {
            None => *slot = Some(candidate),
            Some(prev) if prev.status == 502 && candidate.status != 502 => *slot = Some(candidate),
            Some(prev)
                if prev.status == candidate.status
                    && prev.retry_after.is_none()
                    && candidate.retry_after.is_some() =>
            {
                *slot = Some(candidate)
            }
            Some(_) => {}
        }
    }

    /// Record a typed top-level in-stream error payload.
    /// The native frame is observed before its converted
    /// chunk, and the native spelling is the richer one
    /// (a Gemini numeric `code`, an Anthropic
    /// `retry_after` the converter drops): the first
    /// classification stands, upgraded only from the
    /// generic 502 by a typed converted spelling, or
    /// with a stated wait the first spelling lacked.
    fn note_error(&mut self, error: &serde_json::Value) {
        self.saw_error = true;
        Self::note_typed(&mut self.error_status, error, &self.presented_secrets);
    }

    /// Record a chunk's top-level error under the shared
    /// predicate (wave 78 audit): a bare `type: "error"`
    /// chunk and an Ollama error object are failures;
    /// empty/false/blank `error` beside usable payload is
    /// a success envelope. Returns whether an error was
    /// stated.
    fn note_top_level_error(&mut self, body: &serde_json::Value) -> bool {
        if !body_has_top_level_error(body) {
            return false;
        }
        match body.get("error") {
            Some(error) => self.note_error(error),
            // Bare `type: "error"` envelope or an
            // `errors` container (wave 108 batch A):
            // judge the whole body, whose typed
            // verdict the collector reads; a bare
            // envelope still reads generic.
            None => self.note_error(body),
        }
        true
    }

    fn observe(&mut self, format: WireFormat, event: Option<&str>, data: &str) {
        self.format = Some(format);
        match format {
            WireFormat::Anthropic => self.observe_anthropic(event, data),
            WireFormat::OpenAi => {
                if data.trim() == "[DONE]" {
                    self.saw_terminal = true;
                    self.saw_done_token = true;
                } else {
                    match serde_json::from_str::<serde_json::Value>(data) {
                        Ok(v) => {
                            // Top-level error evidence stays
                            // native; choice finishes, usable
                            // payload, and the typed choice
                            // error are judged on the
                            // converted chunk through the
                            // shared tracker (wave 86 batch
                            // A), so a duplicate terminal or
                            // an error sibling beside a good
                            // choice cannot move the verdict
                            // here first.
                            self.note_top_level_error(&v);
                        }
                        Err(_) => self.malformed_chunks += 1,
                    }
                }
            }
            WireFormat::Gemini => {
                // A blocked prompt or an error object is a
                // failure however much preceded it; a
                // `finishReason` chunk is terminal. Payload is
                // judged on the converted chunk (see the
                // verdict doc), not the native parts.
                match serde_json::from_str::<serde_json::Value>(data) {
                    Ok(v) => {
                        if self.note_top_level_error(&v) {
                        } else if v
                            .get("promptFeedback")
                            .and_then(|f| f.get("blockReason"))
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            // A content block is a candidate-scoped
                            // 502 (see core's verdict), never a
                            // client-error classification.
                            self.note_error(&serde_json::json!({"type": "content_filter"}));
                        } else {
                            if v.get("candidates")
                                .and_then(serde_json::Value::as_array)
                                .and_then(|c| c.first())
                                .and_then(|c| c.get("finishReason"))
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty())
                            {
                                self.saw_terminal = true;
                            }
                        }
                    }
                    Err(_) => self.malformed_chunks += 1,
                }
            }
            WireFormat::Ollama => {
                // An `error` line is a failure; `done: true` is
                // terminal. Payload is judged on the converted
                // chunk (see the verdict doc).
                match serde_json::from_str::<serde_json::Value>(data) {
                    Ok(v) => {
                        if self.note_top_level_error(&v) {
                        } else {
                            if v.get("done").and_then(serde_json::Value::as_bool) == Some(true) {
                                self.saw_terminal = true;
                            }
                        }
                    }
                    Err(_) => self.malformed_chunks += 1,
                }
            }
        }
        // Anything else (ping/keepalive/comment-shaped payloads,
        // role/empty/finish-only chunks, usage-only chunks) is
        // neither usable nor terminal: a stream of only those is a
        // dead provider, not a success.
    }

    fn observe_anthropic(&mut self, event: Option<&str>, data: &str) {
        // The event kind may ride the SSE `event:` field, the
        // payload `type`, or both (some Anthropic-shaped
        // providers send data-only frames). Either source counts
        // — parsed, never substring-matched, so a `message_stop`
        // mentioned inside a text delta cannot end the stream.
        let payload: Option<serde_json::Value> = serde_json::from_str(data).ok();
        if payload.is_none() {
            self.malformed_chunks += 1;
        }
        let payload_type = payload
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(|t| t.as_str());
        let kind = match (event, payload_type) {
            (Some("message_stop"), _) | (_, Some("message_stop")) => Some("message_stop"),
            (Some("error"), _) | (_, Some("error")) => Some("error"),
            (Some(e), _) => Some(e),
            (None, t) => t,
        };
        match kind {
            Some("message_stop") => self.saw_terminal = true,
            // `message_delta` with a stop_reason is terminal
            // evidence even when `message_stop` never arrives
            // (providers closing right after the delta).
            Some("message_delta")
                if payload
                    .as_ref()
                    .and_then(|v| v.get("delta"))
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|r| !r.trim().is_empty()) =>
            {
                self.saw_terminal = true;
            }
            Some("error") => {
                // The typed payload rides `error` beside
                // `type: "error"`; a bare error event with no
                // payload still fails, generically.
                match payload
                    .as_ref()
                    .and_then(|v| v.get("error"))
                    .filter(|e| !e.is_null())
                {
                    Some(error) => self.note_error(error),
                    None => self.saw_error = true,
                }
            }
            Some("content_block_delta") => {
                // Payload is judged on the converted chunk
                // (see the verdict doc); a delta carrying no
                // payload field at all is malformed evidence
                // for the log line.
                let usable = payload
                    .as_ref()
                    .and_then(|v| v.get("delta"))
                    .is_some_and(vibe_router_core::anthropic_delta_usable);
                if !usable {
                    self.malformed_chunks += 1;
                }
            }
            Some("content_block_start") => {
                // Payload is judged on the converted chunk
                // (see the verdict doc): a named tool_use, a
                // citations-bearing text block, redacted
                // thinking, and server-tool blocks all convert
                // to usable canonical carriers, and a header
                // with none of those converts to nothing.
                if payload
                    .as_ref()
                    .and_then(|v| v.get("content_block"))
                    .is_none()
                {
                    self.malformed_chunks += 1;
                }
            }
            _ => {}
        }
    }

    /// Process one converted canonical chunk through
    /// the shared choice tracker (wave 86 batch A):
    /// already-finished choices strip, a typed choice
    /// error is remembered per choice, and usable is
    /// judged on the stripped frame — the same chunks
    /// and predicate the commit gate releases on, so
    /// gate and pump cannot disagree about whether
    /// content arrived (wave 72 audit). A top-level
    /// error payload is never usable and is failure
    /// evidence (a converter-minted cap error the client
    /// already received must not book as health success
    /// at the terminal marker), and `[DONE]` is terminal
    /// evidence, not content.
    fn process_converted(&mut self, chunk: &str) -> ConvertedDisposition {
        if chunk.trim() == "[DONE]" {
            self.saw_terminal = true;
            self.saw_done_token = true;
            return ConvertedDisposition::Forward(chunk.to_string());
        }
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(chunk) else {
            return ConvertedDisposition::Forward(chunk.to_string());
        };
        if self.note_top_level_error(&value) {
            return ConvertedDisposition::Forward(chunk.to_string());
        }
        let pure_trailing_usage = chunk_is_pure_trailing_usage(&value);
        let outcome = self
            .choices
            .process_frame(&mut value, ChoiceFrameMode::RelayAll);
        if outcome.overflow {
            return ConvertedDisposition::Overflow;
        }
        if outcome.all_choices_stripped && !pure_trailing_usage {
            // Nothing live remains: the frame (and any
            // usage riding a duplicate terminal) drops
            // whole and moves no verdict.
            return ConvertedDisposition::Drop;
        }
        if outcome.usable_good {
            self.usable_chunks += 1;
        }
        if outcome.clean_finish {
            self.saw_terminal = true;
        }
        if outcome.error_finish {
            self.saw_error_finish = true;
        }
        if let Some(error) = &outcome.typed_error {
            Self::note_typed(
                &mut self.choice_error_status,
                error,
                &self.presented_secrets,
            );
        } else if let Some(error) = self.choices.stated_typed_error() {
            // A stated typed error whose finish has not
            // arrived yet is already the pending
            // classification a disconnect/stall books.
            Self::note_typed(
                &mut self.choice_error_status,
                &error,
                &self.presented_secrets,
            );
        }
        ConvertedDisposition::Forward(value.to_string())
    }

    /// Observe one converted chunk without forwarding
    /// it (the verdict tests' mirror of the pump).
    #[cfg(test)]
    fn observe_converted(&mut self, chunk: &str) {
        let _ = self.process_converted(chunk);
    }

    /// EOF with usable content and zero terminal evidence:
    /// truncation, on every format (wave 69 batch B extends
    /// the wave-31 Gemini/Ollama rule to OpenAI/Anthropic,
    /// whose content-then-EOF used to mask as clean success).
    /// Meaningful only at EOF: mid-stream the marker simply
    /// has not arrived yet. Zero usable content is the
    /// empty-stream failure, not truncation; every seen
    /// choice finished (a mixed good+error pair included)
    /// is terminal evidence, not truncation.
    fn is_truncated(&self) -> bool {
        self.has_good() && !self.saw_terminal && !self.saw_error && !self.choices.all_finished()
    }

    fn is_failure(&self) -> bool {
        // No usable non-error choice is failure even with
        // a terminal marker: a bare `[DONE]` /
        // `message_stop` stream, a shapeless stream, and
        // an all-error-finished stream delivered no
        // completion, and booking any as success poisons
        // health and the stream cache. A top-level error
        // beside good content and a truncated stream are
        // failures too; an error sibling beside a usable
        // good choice is not (wave 86 batch A).
        self.saw_error || !self.has_good() || self.is_truncated()
    }
}

/// The Anthropic event kind of one SSE frame, from the `event:`
/// field or the payload `type` (data-only frames). Parsed, never
/// substring-matched.
fn anthropic_event_kind(event: Option<&str>, data: &str) -> Option<String> {
    if let Some(e) = event {
        if e == "message_stop" || e == "error" {
            return Some(e.to_string());
        }
    }
    let payload_type = serde_json::from_str::<serde_json::Value>(data)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string));
    match payload_type.as_deref() {
        Some("message_stop") | Some("error") => payload_type,
        _ => event.map(str::to_string),
    }
}

/// An OpenAI-shaped in-stream error event, under the
/// shared top-level-error predicate (wave 78 audit): a bare
/// `type: "error"` chunk is terminal error; empty/false/
/// blank `error` beside usable payload is not.
fn is_error_payload(data: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(data)
        .ok()
        .is_some_and(|v| body_has_top_level_error(&v))
}

/// How one upstream frame terminates the stream, per format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameTerminal {
    /// Not terminal: keep reading.
    None,
    /// Clean terminal marker (`[DONE]`, `message_stop`, a Gemini
    /// `finishReason`, Ollama `done: true`).
    Finish,
    /// In-stream error (an error event/object/line, a Gemini
    /// blocked prompt): terminal failure however much preceded it.
    Error,
}

/// Classify one frame's termination for its format. Parsed,
/// never substring-matched, so a marker mentioned inside content
/// cannot end the stream.
fn frame_terminal(format: WireFormat, event: Option<&str>, data: &str) -> FrameTerminal {
    match format {
        WireFormat::OpenAi => {
            if data.trim() == "[DONE]" {
                FrameTerminal::Finish
            } else if is_error_payload(data) {
                FrameTerminal::Error
            } else {
                FrameTerminal::None
            }
        }
        WireFormat::Anthropic => match anthropic_event_kind(event, data).as_deref() {
            Some("message_stop") => FrameTerminal::Finish,
            Some("error") => FrameTerminal::Error,
            _ => FrameTerminal::None,
        },
        WireFormat::Gemini => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                return FrameTerminal::None;
            };
            if body_has_top_level_error(&v)
                || v.get("promptFeedback")
                    .and_then(|f| f.get("blockReason"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                FrameTerminal::Error
            } else if v
                .get("candidates")
                .and_then(serde_json::Value::as_array)
                .and_then(|c| c.first())
                .and_then(|c| c.get("finishReason"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                FrameTerminal::Finish
            } else {
                FrameTerminal::None
            }
        }
        WireFormat::Ollama => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                return FrameTerminal::None;
            };
            if body_has_top_level_error(&v) {
                FrameTerminal::Error
            } else if v.get("done").and_then(serde_json::Value::as_bool) == Some(true) {
                FrameTerminal::Finish
            } else {
                FrameTerminal::None
            }
        }
    }
}

/// The frame decoder for a format: SSE for OpenAI/Anthropic/
/// Gemini (`alt=sse`), NDJSON lines for Ollama.
enum PumpDecoder {
    Sse(SseDecoder),
    Ndjson(NdjsonDecoder),
}

impl PumpDecoder {
    fn new(format: WireFormat) -> Self {
        match format {
            WireFormat::OpenAi | WireFormat::Anthropic | WireFormat::Gemini => {
                PumpDecoder::Sse(SseDecoder::default())
            }
            WireFormat::Ollama => PumpDecoder::Ndjson(NdjsonDecoder::default()),
        }
    }

    /// Feed bytes; return `(event, data)` frames completed.
    fn push(&mut self, bytes: &[u8]) -> Vec<(Option<String>, String)> {
        match self {
            PumpDecoder::Sse(decoder) => decoder
                .push(bytes)
                .into_iter()
                .map(|ev| (ev.event, ev.data))
                .collect(),
            PumpDecoder::Ndjson(decoder) => decoder
                .push(bytes)
                .into_iter()
                .map(|line| (None, line))
                .collect(),
        }
    }

    fn finish(&mut self) -> Vec<(Option<String>, String)> {
        match self {
            PumpDecoder::Sse(decoder) => decoder
                .finish()
                .into_iter()
                .map(|ev| (ev.event, ev.data))
                .collect(),
            PumpDecoder::Ndjson(decoder) => decoder
                .finish()
                .into_iter()
                .map(|line| (None, line))
                .collect(),
        }
    }

    fn overflowed(&self) -> bool {
        match self {
            PumpDecoder::Sse(decoder) => decoder.overflowed(),
            PumpDecoder::Ndjson(decoder) => decoder.overflowed(),
        }
    }

    fn failure_message(&self) -> String {
        match self {
            PumpDecoder::Sse(decoder) => decoder
                .failure()
                .map(|f| f.message().to_string())
                .unwrap_or_else(|| "upstream SSE stream exceeded the buffer cap".to_string()),
            PumpDecoder::Ndjson(decoder) => decoder
                .failure()
                .map(|f| f.message().to_string())
                .unwrap_or_else(|| "upstream NDJSON stream exceeded the buffer cap".to_string()),
        }
    }
}

/// The per-format stream converter to OpenAI chunks (identity
/// for OpenAI upstreams).
enum UpstreamStream {
    OpenAi,
    Anthropic(Box<vibe_router_translate::AnthropicToOpenAiStream>),
    Gemini(vibe_router_translate::GeminiToOpenAiStream),
    Ollama(vibe_router_translate::OllamaToOpenAiStream),
}

impl UpstreamStream {
    fn new(format: WireFormat, model: String) -> Self {
        match format {
            WireFormat::OpenAi => UpstreamStream::OpenAi,
            WireFormat::Anthropic => UpstreamStream::Anthropic(Box::new(
                vibe_router_translate::AnthropicToOpenAiStream::new(model),
            )),
            WireFormat::Gemini => {
                UpstreamStream::Gemini(vibe_router_translate::GeminiToOpenAiStream::new(model))
            }
            WireFormat::Ollama => {
                UpstreamStream::Ollama(vibe_router_translate::OllamaToOpenAiStream::new(model))
            }
        }
    }

    fn push(&mut self, data: &str) -> Vec<String> {
        match self {
            UpstreamStream::OpenAi => vec![data.to_string()],
            UpstreamStream::Anthropic(stream) => stream.push(data),
            UpstreamStream::Gemini(stream) => stream.push(data),
            UpstreamStream::Ollama(stream) => stream.push(data),
        }
    }

    /// Terminal chunks for an EOF without a terminal marker.
    fn finish(&mut self) -> Vec<String> {
        match self {
            UpstreamStream::OpenAi => Vec::new(),
            UpstreamStream::Anthropic(stream) => stream.finish(),
            UpstreamStream::Gemini(stream) => stream.finish(),
            UpstreamStream::Ollama(stream) => stream.finish(),
        }
    }

    /// Terminal chunks for a truncated EOF (content, no
    /// terminal evidence): Anthropic keeps its reported usage
    /// but fabricates no finish chunk; Gemini/Ollama keep
    /// their known usage beside the converter error payload
    /// (wave 78 audit); OpenAI has nothing to add.
    fn finish_truncated(&mut self) -> Vec<String> {
        match self {
            UpstreamStream::OpenAi => Vec::new(),
            UpstreamStream::Anthropic(stream) => stream.finish_truncated(),
            UpstreamStream::Gemini(stream) => stream.finish_truncated(),
            UpstreamStream::Ollama(stream) => stream.finish_truncated(),
        }
    }
}

/// Converted-frame facts the post-terminal bound
/// classifies on (wave 83 batch B), aggregated over the
/// chunks one native frame converted to, judged against
/// the tracker state before the frame (wave 86 batch
/// A: a duplicate error terminal is not preserved, a
/// typed-error upgrade for an error-finished choice
/// is).
struct ConvertedFrameInfo {
    choices: Vec<((bool, u64), bool)>,
    is_error: bool,
    has_unseen: bool,
    typed_upgrade: bool,
    pure_trailing_usage: bool,
    has_stated_usage: bool,
    /// Which usage sides the frame stated (wave 85
    /// batch A split terminal usage).
    prompt_stated: bool,
    completion_stated: bool,
}

fn converted_frame_info(converted: &[String], tracker: &ChoiceTracker) -> ConvertedFrameInfo {
    let mut info = ConvertedFrameInfo {
        choices: Vec::new(),
        is_error: false,
        has_unseen: false,
        typed_upgrade: false,
        pure_trailing_usage: false,
        has_stated_usage: false,
        prompt_stated: false,
        completion_stated: false,
    };
    for chunk in converted {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(chunk) else {
            continue;
        };
        info.is_error |= body_has_top_level_error(&value);
        info.pure_trailing_usage |= chunk_is_pure_trailing_usage(&value);
        if let Some(usage) = value
            .get("usage")
            .filter(|usage| usage.is_object())
            .map(read_canonical_usage)
        {
            info.has_stated_usage |= usage.stated;
            info.prompt_stated |= usage.prompt_stated;
            info.completion_stated |= usage.completion_stated;
        }
        if let Some(choices) = value.get("choices").and_then(serde_json::Value::as_array) {
            for (position, choice) in choices.iter().enumerate() {
                let identity = vibe_router_core::stream_choice_identity(position, choice);
                let finish = choice
                    .get("finish_reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|finish| !finish.is_empty());
                info.has_unseen |= !tracker.is_seen(identity);
                info.typed_upgrade |= tracker.is_error_finished(identity)
                    && !tracker.has_typed_error_for(identity)
                    && vibe_router_core::openai_choice_stated_error(choice).is_some();
                info.choices.push((identity, finish.is_some()));
            }
        }
    }
    info
}

/// Finish a stream the post-terminal bound cut (wave 83
/// batch B), honestly from the verdict evidence held:
/// clean terminal evidence completes (`[DONE]` for native
/// formats, then `Done`); an error finish / error payload
/// / shapeless stream ends as the failure it stated. No
/// truncation label over stated terminal evidence, and
/// no fabricated clean end over an incomplete one.
async fn bound_finish(
    tx: &mpsc::Sender<StreamEvent>,
    deadline: StreamDeadline,
    format: WireFormat,
    verdict: &StreamVerdict,
    gated: bool,
) -> PumpOutcome {
    if verdict.is_failure() {
        let message = if verdict.saw_error_finish && !verdict.has_good() {
            "upstream stream ended with an error finish_reason"
        } else if verdict.saw_error {
            "upstream stream ended with an error"
        } else {
            "upstream stream ended without any content"
        };
        send_terminal(tx, StreamEvent::Error(message.to_string()), deadline).await;
        return PumpOutcome::Failed {
            timeout: false,
            gated,
            typed: verdict.typed_error(),
        };
    }
    if format != WireFormat::OpenAi {
        match forward(tx, "[DONE]".to_string(), deadline).await {
            Ok(()) => {}
            Err(ForwardError::Abandoned) => {
                return PumpOutcome::Abandoned(verdict.abandoned_verdict())
            }
            Err(ForwardError::TotalTimeout) => {
                return total_timeout_kill(tx, deadline, gated, verdict.typed_error()).await;
            }
        }
    }
    send_terminal(tx, StreamEvent::Done, deadline).await;
    PumpOutcome::Done
}

async fn pump_stream_inner(
    mut response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    params: PumpParams,
) -> PumpOutcome {
    let PumpParams {
        first_chunk_timeout,
        stall_timeout,
        gate,
        deadline,
        format,
        model,
        attempt_started,
        ttft,
        presented_secrets,
    } = params;
    // A failure before any usable converted chunk on a
    // gated stream books no pump verdict (see `gate`): the
    // gate never released, so its failure is the driver's
    // to book, exactly once. Once a converted usable chunk
    // exists the gate has committed and the pump owns the
    // verdict.
    let gated = |verdict: &StreamVerdict| gate && verdict.usable_chunks == 0;
    let mut decoder = PumpDecoder::new(format);
    let mut converter = UpstreamStream::new(format, model);
    let mut verdict = StreamVerdict {
        presented_secrets: presented_secrets.clone(),
        ..StreamVerdict::default()
    };
    // Phase deadline anchored to meaningful output
    // (wave 87 batch B): the first-chunk budget runs
    // until the first usable converted chunk, then the
    // stall budget runs from each usable converted
    // chunk. Transport bytes that convert to nothing
    // usable — SSE comments, envelope/role/usage frames,
    // a partial line trickling in pieces — never move
    // it; each used to reset the per-read timeout, so a
    // comment-only stream held the commit gate (and the
    // key slot) forever and never failed over.
    let mut phase_deadline = Instant::now().checked_add(first_chunk_timeout);
    // Post-terminal pin bound (wave 83 batch B),
    // choice-scoped like the chat relay: once every seen
    // converted choice has finished, ignored/no-output
    // frames (junk content for a finished choice, pings,
    // repeat finishes) are dropped and bounded by count
    // and elapsed instead of resetting the stall timeout
    // forever. Trailing usage, error payloads/finishes,
    // and unseen choices are preserved within the bound;
    // an unseen choice reopens the stream.
    let mut post_terminal = PostTerminalBound::new();
    // The shared core tracker lives in the verdict
    // (wave 84/86): the 4097th distinct choice is
    // malformed and finishes from the evidence held,
    // never an unseen reset forever.
    // Sides the terminal frame(s) stated (wave 85
    // batch A): a pure trailing chunk stating only the
    // missing side completes a split terminal bill.
    let mut terminal_usage_sides = (false, false);
    // One processing loop for transport chunks and the decoder's
    // EOF flush alike, so a terminal frame in the trailing bytes
    // terminates exactly like one mid-stream.
    'read: loop {
        // Wait only until the phase deadline (anchored to
        // usable output, above), capped at the total
        // deadline's remainder: a trickling stream that
        // never produces content still dies at the phase
        // deadline, and one that never stalls still dies
        // at the total cap. A phase budget beyond
        // `Instant`'s range is indistinguishable from no
        // phase deadline; the wait is still bounded to a
        // sane timer span.
        let phase_budget = match phase_deadline {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None => Duration::from_secs(30 * 24 * 3600),
        };
        let budget = deadline.cap(phase_budget);
        // A dropped receiver (client disconnect, gate cut)
        // tears the upstream down at once instead of at the
        // next chunk or stall timeout: the neutral release
        // (in-flight, canary claim, key slot) must not wait
        // out a silent upstream.
        let next = tokio::select! {
            biased;
            next = tokio::time::timeout(budget, response.chunk()) => next,
            _ = tx.closed() => return PumpOutcome::Abandoned(verdict.abandoned_verdict()),
        };
        let (frames, eof) = match next {
            Err(_) => {
                if deadline.expired() {
                    return total_timeout_kill(
                        &tx,
                        deadline,
                        gated(&verdict),
                        verdict.typed_error(),
                    )
                    .await;
                }
                send_terminal(
                    &tx,
                    StreamEvent::Error(if verdict.usable_chunks == 0 {
                        "upstream sent no usable content before the first-chunk timeout".to_string()
                    } else {
                        "upstream stream stalled past the chunk timeout".to_string()
                    }),
                    deadline,
                )
                .await;
                return PumpOutcome::Failed {
                    timeout: true,
                    gated: gated(&verdict),
                    typed: verdict.typed_error(),
                };
            }
            Ok(Err(e)) => {
                send_terminal(
                    &tx,
                    // Wave 100 batch A: raw reqwest display
                    // embeds the request URL (host/path and
                    // any credential in it); map+scrub like
                    // the pre-stream path.
                    StreamEvent::Error(
                        scrub_transport_error(map_reqwest_error(&e), &presented_secrets).message,
                    ),
                    deadline,
                )
                .await;
                return PumpOutcome::Failed {
                    timeout: false,
                    gated: gated(&verdict),
                    typed: verdict.typed_error(),
                };
            }
            Ok(Ok(None)) => (decoder.finish(), true),
            Ok(Ok(Some(bytes))) => (decoder.push(&bytes), false),
        };
        for (event, data) in frames {
            let terminal = frame_terminal(format, event.as_deref(), &data);
            // Convert before the terminal verdict: usable is
            // judged on the converted chunks (wave 72 audit),
            // and a terminal frame may itself carry the
            // content (a Gemini finishReason beside its text
            // part, an Ollama done beside its message).
            let mut converted = converter.push(&data);
            if format == WireFormat::OpenAi {
                // The stated-prompt marker is internal
                // (wave 85 batch A): only the Anthropic
                // converter may state it, so an
                // OpenAI-format upstream cannot forge a
                // prompt bill into booking.
                for chunk in &mut converted {
                    if chunk.contains("_vibe_stated_prompt") {
                        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(chunk) {
                            if let Some(obj) = value.as_object_mut() {
                                obj.remove("_vibe_stated_prompt");
                                *chunk = value.to_string();
                            }
                        }
                    }
                }
            }
            // Post-terminal classification (wave 83 batch
            // B) before the verdict observes the frame: an
            // ignored frame's content/error must not move
            // the verdict it is being ignored under. A
            // duplicate terminal strips in processing and
            // is not preserved; a typed-error upgrade and
            // an unseen live choice are (wave 86 batch A).
            let info = converted_frame_info(&converted, &verdict.choices);
            if verdict.choices.would_overflow(&info.choices) {
                // Malformed stream (wave 84 batch B):
                // forward none of the overflow frame and
                // finish from the existing evidence, the
                // ignored-frame bound's verdict.
                return bound_finish(&tx, deadline, format, &verdict, gated(&verdict)).await;
            }
            let all_finished_before = verdict.choices.all_finished();
            if terminal == FrameTerminal::None && all_finished_before {
                let preserved = info.is_error
                    || info.typed_upgrade
                    || info.has_unseen
                    || (info.pure_trailing_usage
                        && ((info.prompt_stated && !terminal_usage_sides.0)
                            || (info.completion_stated && !terminal_usage_sides.1)));
                if !preserved {
                    if tx.is_closed() {
                        return PumpOutcome::Abandoned(verdict.abandoned_verdict());
                    }
                    if post_terminal.note_ignored(Instant::now()) {
                        return bound_finish(&tx, deadline, format, &verdict, gated(&verdict))
                            .await;
                    }
                    continue;
                }
                if post_terminal.note_preserved(Instant::now()) {
                    return bound_finish(&tx, deadline, format, &verdict, gated(&verdict)).await;
                }
                if info.has_unseen {
                    post_terminal.reset();
                    terminal_usage_sides = (false, false);
                }
            }
            verdict.observe(format, event.as_deref(), &data);
            // Process converted chunks through the shared
            // tracker: stripped frames forward as stripped,
            // a frame with nothing live drops whole (and
            // counts toward the ignored-frame bound, so
            // post-finish junk beside a live sibling
            // cannot pin the pump either).
            let usable_before = verdict.usable_chunks;
            let mut forwarded: Vec<String> = Vec::with_capacity(converted.len());
            for chunk in &converted {
                match verdict.process_converted(chunk) {
                    ConvertedDisposition::Forward(chunk) => forwarded.push(chunk),
                    ConvertedDisposition::Drop => {}
                    ConvertedDisposition::Overflow => {
                        return bound_finish(&tx, deadline, format, &verdict, gated(&verdict))
                            .await;
                    }
                }
            }
            if forwarded.is_empty() && !converted.is_empty() && terminal == FrameTerminal::None {
                if tx.is_closed() {
                    return PumpOutcome::Abandoned(verdict.abandoned_verdict());
                }
                if post_terminal.note_ignored(Instant::now()) {
                    return bound_finish(&tx, deadline, format, &verdict, gated(&verdict)).await;
                }
                continue;
            }
            if !all_finished_before && !forwarded.is_empty() {
                // A live frame resets the dropped-junk
                // bound; terminal evidence below re-arms
                // it when every choice has finished.
                post_terminal.reset();
            }
            if terminal == FrameTerminal::Finish && verdict.is_failure() {
                // Terminal marker over a shapeless/all-error
                // stream: the converted finish/usage chunks
                // (or a bare `[DONE]`) must not present an
                // empty success while health books a
                // failure. The client gets an error instead;
                // garbage already forwarded stands. A stated
                // error finish with no good sibling keeps
                // its own label: `[DONE]` after it is not
                // "without any content" when content plainly
                // arrived. A mixed good+error stream is not
                // a failure here: `[DONE]` forwards below.
                tracing::warn!(
                    malformed_chunks = verdict.malformed_chunks,
                    "stream ended without any usable content"
                );
                let message = if verdict.saw_error_finish && !verdict.has_good() {
                    "upstream stream ended with an error finish_reason"
                } else if verdict.saw_error {
                    "upstream stream ended with an error"
                } else {
                    "upstream stream ended without any content"
                };
                send_terminal(&tx, StreamEvent::Error(message.to_string()), deadline).await;
                return PumpOutcome::Failed {
                    timeout: false,
                    gated: gated(&verdict),
                    typed: verdict.typed_error(),
                };
            }
            for chunk in forwarded {
                let chunk = scrub_error_chunk(chunk, &presented_secrets);
                stamp_ttft(&ttft, attempt_started, &chunk);
                match forward(&tx, chunk, deadline).await {
                    Ok(()) => {}
                    Err(ForwardError::Abandoned) => {
                        return PumpOutcome::Abandoned(verdict.abandoned_verdict())
                    }
                    Err(ForwardError::TotalTimeout) => {
                        return total_timeout_kill(
                            &tx,
                            deadline,
                            gated(&verdict),
                            verdict.typed_error(),
                        )
                        .await;
                    }
                }
            }
            if verdict.usable_chunks > usable_before {
                // Meaningful converted output reached the
                // client channel: the stall budget re-anchors
                // here (wave 87 batch B). Envelope, comment,
                // and partial-line bytes never reach this.
                phase_deadline = Instant::now().checked_add(stall_timeout);
            }
            if verdict.choices.all_finished() {
                post_terminal.observe_terminal(Instant::now());
                if info.has_stated_usage || info.pure_trailing_usage {
                    terminal_usage_sides.0 |= info.prompt_stated;
                    terminal_usage_sides.1 |= info.completion_stated;
                }
            }
            match terminal {
                FrameTerminal::Error => {
                    // Terminal: nothing after an in-stream error
                    // is forwarded, and the verdict is failure
                    // however much content preceded it. The client
                    // already has the (converted) error payload.
                    send_terminal(&tx, StreamEvent::Done, deadline).await;
                    return PumpOutcome::Failed {
                        timeout: false,
                        gated: gated(&verdict),
                        typed: verdict.typed_error(),
                    };
                }
                FrameTerminal::Finish => {
                    // The stream is complete now, even if the
                    // upstream keeps the connection open. Native
                    // formats get the `[DONE]` their converted
                    // chunks do not carry; an OpenAI `[DONE]`
                    // already forwarded as itself above.
                    match format {
                        WireFormat::Anthropic | WireFormat::Gemini | WireFormat::Ollama => {
                            match forward(&tx, "[DONE]".to_string(), deadline).await {
                                Ok(()) => {}
                                Err(ForwardError::Abandoned) => {
                                    return PumpOutcome::Abandoned(verdict.abandoned_verdict());
                                }
                                Err(ForwardError::TotalTimeout) => {
                                    return total_timeout_kill(
                                        &tx,
                                        deadline,
                                        gated(&verdict),
                                        verdict.typed_error(),
                                    )
                                    .await;
                                }
                            }
                        }
                        WireFormat::OpenAi => {}
                    }
                    send_terminal(&tx, StreamEvent::Done, deadline).await;
                    return PumpOutcome::Done;
                }
                FrameTerminal::None => {}
            }
        }
        if decoder.overflowed() {
            send_terminal(&tx, StreamEvent::Error(decoder.failure_message()), deadline).await;
            return PumpOutcome::Failed {
                timeout: false,
                gated: gated(&verdict),
                typed: verdict.typed_error(),
            };
        }
        if eof {
            break 'read;
        }
    }
    // EOF without terminal evidence after usable content is
    // truncation on every format (wave 69 batch B; Gemini/
    // Ollama since wave 31 M2): forward the converter's
    // truncated terminal chunks (Anthropic usage only, no
    // fabricated finish; Gemini/Ollama error payload), then a
    // terminal Truncated so every client surface ends in an
    // error frame (never a synthesized `[DONE]`/stop/
    // `response.completed`), and book the health failure.
    if verdict.is_truncated() {
        tracing::warn!(
            format = %format,
            usable_chunks = verdict.usable_chunks,
            "upstream stream truncated: EOF without terminal marker"
        );
        for chunk in converter.finish_truncated() {
            stamp_ttft(&ttft, attempt_started, &chunk);
            match forward(&tx, chunk, deadline).await {
                Ok(()) => {}
                // Truncation is a known failure verdict: a
                // disconnect on its terminal chunks books
                // it, never neutral.
                Err(ForwardError::Abandoned) => {
                    return PumpOutcome::Abandoned(AbandonedVerdict::Failure(verdict.typed_error()))
                }
                Err(ForwardError::TotalTimeout) => {
                    return total_timeout_kill(
                        &tx,
                        deadline,
                        gated(&verdict),
                        verdict.typed_error(),
                    )
                    .await;
                }
            }
        }
        send_terminal(
            &tx,
            StreamEvent::Truncated(format!(
                "upstream {format} stream truncated: connection closed without a terminal marker"
            )),
            deadline,
        )
        .await;
        return PumpOutcome::Failed {
            timeout: false,
            gated: gated(&verdict),
            typed: verdict.typed_error(),
        };
    }
    if format == WireFormat::Anthropic && verdict.has_good() && !verdict.saw_error {
        for chunk in converter.finish() {
            stamp_ttft(&ttft, attempt_started, &chunk);
            match forward(&tx, chunk, deadline).await {
                Ok(()) => {}
                Err(ForwardError::Abandoned) => {
                    return PumpOutcome::Abandoned(verdict.abandoned_verdict())
                }
                Err(ForwardError::TotalTimeout) => {
                    return total_timeout_kill(
                        &tx,
                        deadline,
                        gated(&verdict),
                        verdict.typed_error(),
                    )
                    .await;
                }
            }
        }
    }
    if verdict.is_failure() {
        if !verdict.has_good() && !verdict.saw_error && !verdict.saw_error_finish {
            tracing::warn!(
                malformed_chunks = verdict.malformed_chunks,
                saw_terminal = verdict.saw_terminal,
                "stream ended without any usable content"
            );
            // The client received nothing at all: say so, instead of
            // a clean Done over an empty completion. (When an error
            // event was forwarded, the client already has the
            // provider's own error payload; only the health
            // verdict changes.)
            send_terminal(
                &tx,
                StreamEvent::Error("upstream stream ended without any content".to_string()),
                deadline,
            )
            .await;
        } else {
            send_terminal(&tx, StreamEvent::Done, deadline).await;
        }
        return PumpOutcome::Failed {
            timeout: false,
            gated: gated(&verdict),
            typed: verdict.typed_error(),
        };
    }
    send_terminal(&tx, StreamEvent::Done, deadline).await;
    PumpOutcome::Done
}

/// The opt-in total stream deadline (see
/// `UpstreamRequest::stream_total_timeout`). `None` inside =
/// disabled, and every operation below is then exactly the
/// pre-existing unbounded behaviour.
#[derive(Debug, Clone, Copy)]
struct StreamDeadline(Option<Instant>);

impl StreamDeadline {
    fn from_timeout(timeout: Option<Duration>) -> Self {
        // A cap beyond Instant's range is indistinguishable from
        // no cap; checked_add keeps an absurd config value from
        // panicking the pump spawn.
        Self(timeout.and_then(|t| Instant::now().checked_add(t)))
    }

    fn remaining(self) -> Option<Duration> {
        self.0.map(|d| d.saturating_duration_since(Instant::now()))
    }

    fn expired(self) -> bool {
        self.0.is_some_and(|d| Instant::now() >= d)
    }

    /// A phase timeout capped at the time left until the deadline.
    fn cap(self, phase: Duration) -> Duration {
        match self.remaining() {
            Some(remaining) => phase.min(remaining),
            None => phase,
        }
    }
}

/// Why a forward to the client did not complete.
enum ForwardError {
    /// The receiver is gone: client disconnect, no health verdict.
    Abandoned,
    /// The total stream deadline passed first (slow client or a
    /// chunk arriving after the cap): a timeout verdict.
    TotalTimeout,
}

/// Forward one chunk, bounded by the total deadline: a slow
/// client must not block the pump (and its key slot) past the
/// cap, and a chunk that only becomes forwardable after the cap
/// is not delivered — the stream is cut instead.
async fn forward(
    tx: &mpsc::Sender<StreamEvent>,
    data: String,
    deadline: StreamDeadline,
) -> Result<(), ForwardError> {
    if deadline.expired() {
        return Err(ForwardError::TotalTimeout);
    }
    match deadline.remaining() {
        None => tx
            .send(StreamEvent::Chunk(data))
            .await
            .map_err(|_| ForwardError::Abandoned),
        Some(remaining) => {
            match tokio::time::timeout(remaining, tx.send(StreamEvent::Chunk(data))).await {
                Err(_) => Err(ForwardError::TotalTimeout),
                Ok(Err(_)) => Err(ForwardError::Abandoned),
                Ok(Ok(())) => Ok(()),
            }
        }
    }
}

/// Send a terminal event (`Done`/`Error`), bounded by the total
/// deadline. At/past the deadline this degrades to `try_send`:
/// delivered when the channel has room, dropped when a slow
/// client has it full — in which case the channel closing after
/// the buffered partial stream (no `[DONE]`) is the truncation
/// signal, and the pump still exits on time. Delivery past a
/// full buffer and a hard deadline cannot both be honoured; the
/// deadline wins, which is what the operator opted into.
async fn send_terminal(
    tx: &mpsc::Sender<StreamEvent>,
    event: StreamEvent,
    deadline: StreamDeadline,
) {
    match deadline.remaining() {
        None => {
            let _ = tx.send(event).await;
        }
        Some(remaining) if remaining.is_zero() => {
            let _ = tx.try_send(event);
        }
        Some(remaining) => {
            let _ = tokio::time::timeout(remaining, tx.send(event)).await;
        }
    }
}

/// Cut the stream at the total deadline: partial content already
/// forwarded stands, the client gets a terminal error instead of
/// `[DONE]`, and the verdict is a timeout (health `TimedOut`,
/// breaker counts it) — the existing incomplete-stream paths
/// record the usage row once as 502 partial.
async fn total_timeout_kill(
    tx: &mpsc::Sender<StreamEvent>,
    deadline: StreamDeadline,
    gated: bool,
    typed: Option<TypedStreamError>,
) -> PumpOutcome {
    send_terminal(
        tx,
        StreamEvent::Error("upstream stream exceeded the total stream timeout".to_string()),
        deadline,
    )
    .await;
    PumpOutcome::Failed {
        timeout: true,
        gated,
        // A typed error already stated before the cap
        // keeps its classification (wave 86 batch A).
        typed,
    }
}

/// Set a header fallibly. `RequestBuilder::header` panics on an
/// invalid name/value; configured names, env/file-resolved values,
/// and secrets are all operator-controlled strings that were never
/// validated on this path, so one bad byte crashed the request task
/// (and leaked the in-flight slot and canary claim with it).
/// Configured-header failures are NotContacted-class (the request cannot
/// be built as configured); secret failures are NoCredential (this
/// key is unusable — the pool rotates past it like a missing env
/// var). Error messages name the header, never the value.
fn set_header(
    builder: reqwest::RequestBuilder,
    name: &str,
    value: &str,
) -> Result<reqwest::RequestBuilder, TransportError> {
    // A request that cannot even be built never contacts the
    // upstream: local failure, no health verdict.
    set_header_as(builder, name, value, TransportErrorKind::NotContacted)
}

fn set_secret_header(
    builder: reqwest::RequestBuilder,
    name: &str,
    value: &str,
) -> Result<reqwest::RequestBuilder, TransportError> {
    set_header_as(builder, name, value, TransportErrorKind::NoCredential)
}

fn set_header_as(
    builder: reqwest::RequestBuilder,
    name: &str,
    value: &str,
    kind: TransportErrorKind,
) -> Result<reqwest::RequestBuilder, TransportError> {
    let name_parsed = reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
        transport(
            kind,
            format!("invalid header name `{name}` in provider config"),
        )
    })?;
    let value_parsed = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
        transport(
            kind,
            format!("value for header `{name}` is not a valid HTTP header value (check the secret/config for stray newlines or non-ASCII bytes)"),
        )
    })?;
    Ok(builder.header(name_parsed, value_parsed))
}

/// Time left until the request deadline, if one was set. `Some(0)`
/// means the budget is already spent.
fn remaining_budget(req: &UpstreamRequest) -> Option<Duration> {
    req.deadline
        .map(|d| d.saturating_duration_since(Instant::now()))
}

/// A phase timeout capped at the remaining request budget.
fn capped(req: &UpstreamRequest, phase: Duration) -> Duration {
    match remaining_budget(req) {
        Some(remaining) => phase.min(remaining),
        None => phase,
    }
}

/// A Bearer/Header scheme with an empty key pool: the provider
/// declares it needs a credential and none is configured. That is a
/// local no-credential fault, reported as such — the request used
/// to go out unauthenticated, so the operator saw whatever the
/// network produced (an upstream 401 at best, a connect error when
/// the host was unreachable) instead of the actual config problem.
/// Anonymous/keyless upstreams are `Auth::None` (every config and
/// catalog path that means keyless builds exactly that), so no
/// working keyless setup is affected.
fn no_credential_configured(provider_id: &str) -> TransportError {
    transport(
        TransportErrorKind::NoCredential,
        format!("provider `{provider_id}` requires a credential but none is configured"),
    )
}

/// Read a `file:` secret through the shared core reader:
/// regular files only (a FIFO/device is refused before
/// open, wave 80 batch C, instead of blocking the request
/// path forever), 64 KiB cap, trimmed. Errors name the
/// path, never the contents.
fn read_secret_file(path: &str) -> Result<String, TransportError> {
    vibe_router_core::read_secret_file(path)
        .map(|raw| raw.trim().to_string())
        .map_err(|e| transport(TransportErrorKind::NoCredential, e.to_string()))
}

fn resolve_secret(r: &SecretRef) -> Result<String, TransportError> {
    let secret = match r {
        // Trimmed like the file branch (wave 81 batch C):
        // a padded env value used to go out verbatim, so
        // the upstream saw `Bearer   sk-…  ` and rejected
        // a key validate had accepted.
        SecretRef::Env(name) => {
            // A name that cannot exist (`env:A=B` in a
            // stored/code-built pool) is the local
            // no-credential fault, never a lookup with a
            // rejected name (wave 88 batch A); the name
            // never echoes (control characters).
            if !vibe_router_core::valid_env_name(name) {
                return Err(transport(
                    TransportErrorKind::NoCredential,
                    "provider secret names a variable that is not a valid \
                     environment variable name"
                        .to_string(),
                ));
            }
            vibe_router_core::lookup_env_var(name)
                .map(|value| value.trim().to_string())
                .ok_or_else(|| {
                    transport(
                        TransportErrorKind::NoCredential,
                        format!("environment variable `{name}` is not set"),
                    )
                })?
        }
        SecretRef::File(path) => read_secret_file(path)?,
        SecretRef::Literal(value) => value.clone(),
        SecretRef::Empty => {
            return Err(transport(
                TransportErrorKind::NoCredential,
                "provider requires a secret but none is configured",
            ))
        }
    };
    // A reference that resolves to nothing (env var set but empty,
    // empty secret file, empty literal) is no credential, not a
    // credential: sending `Bearer ` would surface as an upstream
    // auth failure — or a connect error when the host is down —
    // instead of the local config fault it is.
    if secret.trim().is_empty() {
        return Err(transport(
            TransportErrorKind::NoCredential,
            "provider requires a secret but the configured secret is empty",
        ));
    }
    Ok(secret)
}

/// Unit-billing quantities stated/known on a side-operation
/// answer (wave 58 batch B): returned images, transcription
/// milliseconds, rerank search micro-units. Speech characters
/// are request-side and set by the server. Each field is
/// `Some` only when the answer states/knows the quantity;
/// absent is unknown, never zero.
#[derive(Debug, Clone, Copy, Default)]
struct UnitQuantities {
    images_returned: Option<u32>,
    transcription_millis: Option<u64>,
    search_units_micro: Option<u64>,
    /// A stated unit quantity above its sanity cap (wave 82
    /// batch C): the capped value is kept for display, but
    /// the bill is unreadable and books unpriced, never
    /// priced at the clamp.
    absurd: bool,
    /// A stated unit quantity in an unreadable spelling
    /// (wave 88 batch C): the quantity itself is unknown,
    /// but a readable token bill beside it is kept and
    /// flagged unreadable instead of discarded whole.
    unreadable: bool,
}

impl UnitQuantities {
    fn any(&self) -> bool {
        self.images_returned.is_some()
            || self.transcription_millis.is_some()
            || self.search_units_micro.is_some()
    }

    fn attach(&self, usage: &mut Usage) {
        usage.images_returned = self.images_returned;
        usage.transcription_millis = self.transcription_millis;
        usage.search_units_micro = self.search_units_micro;
        if self.absurd || self.unreadable {
            usage.estimated = true;
            usage.unreadable = true;
        }
    }
}

/// Parse one stated unit quantity in the spellings upstreams
/// use — number (`1`, `1.0`, `0.5`) or numeric string (`"1"`,
/// `" 2 "`) — scaled (`seconds` x 1,000 to milliseconds,
/// `search_units` x 1,000,000 to micro-units) and rounded to
/// the nearest scaled unit. Absent/`null` states nothing
/// (`Ok(None)`); a stated spelling that cannot be read as a
/// finite non-negative quantity (negative, boolean, object,
/// non-numeric string) is a stated bill the router cannot
/// price (`Err`), never a zero. A magnitude above `cap`
/// (the sanity bound: ~10 years of audio / 1e9 search
/// units, far above any real bill) is absurd (wave 82
/// batch C): the capped value is kept for display with
/// the absurd flag set, and the row books unpriced like
/// any unreadable bill — never priced at the clamp,
/// which fabricated an astronomical-but-exact charge.
fn parse_unit_quantity(
    field: Option<&serde_json::Value>,
    scale: f64,
    cap: u64,
) -> Result<(Option<u64>, bool), ()> {
    let value = match field {
        None | Some(serde_json::Value::Null) => return Ok((None, false)),
        Some(serde_json::Value::Number(n)) => n.as_f64().ok_or(())?,
        Some(serde_json::Value::String(text)) => text.trim().parse::<f64>().map_err(|_| ())?,
        Some(_) => return Err(()),
    };
    if !value.is_finite() || value < 0.0 {
        return Err(());
    }
    let scaled = (value * scale).round();
    if scaled > cap as f64 {
        return Ok((Some(cap), true));
    }
    Ok((Some(scaled as u64), false))
}

/// The unit quantity one side answer states, by operation.
/// Images price the returned `data[]` length (never the
/// requested `n`); transcription/translation price stated
/// `usage.seconds` (millis internally); rerank prices stated
/// `search_units` — Cohere-shape `meta.billed_units` first
/// (authoritative), else a top-level `usage.search_units`.
/// A stated unit bill in an unreadable spelling sets
/// `unreadable` (wave 88 batch C): the row stays unpriced,
/// but a readable token bill beside it is kept.
fn extract_unit_quantities(
    operation: UpstreamOperation,
    body: &serde_json::Value,
) -> UnitQuantities {
    // ~10 years of audio / 1e9 search units: far above any
    // real bill, far below overflow in pricing arithmetic.
    const MAX_TRANSCRIPTION_MILLIS: u64 = 315_576_000_000;
    const MAX_SEARCH_UNITS_MICRO: u64 = 1_000_000_000_000_000;
    let mut unit = UnitQuantities::default();
    match operation {
        UpstreamOperation::ImagesGenerations | UpstreamOperation::ImagesEdits => {
            unit.images_returned = body
                .get("data")
                .and_then(serde_json::Value::as_array)
                .map(|data| u32::try_from(data.len()).unwrap_or(u32::MAX));
        }
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations => {
            match parse_unit_quantity(
                body.get("usage").and_then(|usage| usage.get("seconds")),
                1_000.0,
                MAX_TRANSCRIPTION_MILLIS,
            ) {
                Ok((millis, absurd)) => {
                    unit.transcription_millis = millis;
                    unit.absurd = absurd;
                }
                Err(()) => unit.unreadable = true,
            }
        }
        UpstreamOperation::Rerank => {
            // A `null` billed value states nothing (wave 61
            // audit): it must not shadow a stated
            // `usage.search_units` bill.
            let billed = body
                .get("meta")
                .and_then(|meta| meta.get("billed_units"))
                .and_then(|units| units.get("search_units"))
                .filter(|value| !value.is_null());
            let field = match billed {
                Some(_) => billed,
                None => body
                    .get("usage")
                    .and_then(|usage| usage.get("search_units")),
            };
            match parse_unit_quantity(field, 1_000_000.0, MAX_SEARCH_UNITS_MICRO) {
                Ok((micro, absurd)) => {
                    unit.search_units_micro = micro;
                    unit.absurd = absurd;
                }
                Err(()) => unit.unreadable = true,
            }
        }
        _ => {}
    }
    unit
}

// Stated-but-unreadable token fields (wave 55/56 audit)
// are core's `token_field_unreadable` /
// `read_canonical_usage` since wave 78, shared with the
// stream accumulator so both paths give the same bill the
// same verdict.

/// A stated token count above core's sanity bound
/// (`MAX_SANE_TOKEN_COUNT` = `u32::MAX`, wave 82 batch
/// C) cannot be booked as stated — saturating to
/// `u32::MAX` with `estimated: false` priced a
/// fabrication — so the bill is unreadable: capped
/// display kept, estimated + unreadable flagged, storage
/// books it unpriced like a partial bill.
fn token_count_absurd(value: u64) -> bool {
    value > vibe_router_core::MAX_SANE_TOKEN_COUNT
}

/// Flag a usage row whose stated magnitude was absurd:
/// capped counts stay for display, the row books
/// unpriced.
fn mark_absurd(usage: &mut Usage) {
    usage.estimated = true;
    usage.unreadable = true;
}

/// Whether a `meta.billed_units` value states a bill at
/// all: at least one of `input_tokens` / `output_tokens` /
/// `search_units` stated non-null. `null`, `{}`, and the
/// all-null object state nothing (wave 62 audit) and are
/// not authoritative over `meta.tokens` or a stated
/// explicit-zero `usage`.
fn rerank_billed_units_authoritative(units: &serde_json::Value) -> bool {
    ["input_tokens", "output_tokens", "search_units"]
        .iter()
        .any(|field| units.get(field).is_some_and(|value| !value.is_null()))
}

/// Cohere-shape rerank token usage: the answer carries no
/// `usage` object; token counts live under
/// `meta.billed_units` (`input_tokens` / `output_tokens`, the
/// billed spelling) or `meta.tokens` (same field names).
/// A `billed_units` that states a bill is authoritative
/// (wave 52 audit, narrowed wave 62): it states what was
/// charged, so `meta.tokens` raw counts beside a billed
/// search-unit bill never invent a token price;
/// `meta.tokens` prices when `billed_units` is absent or
/// states nothing (`null` / `{}` / all-null). Since wave
/// 58 batch B a stated `search_units` bill is a priced
/// component beside any billed tokens (summed in storage,
/// unpriced when no search-unit rate is stated) instead of
/// forcing the whole row unpriced. A stated-but-unreadable
/// token side keeps the readable side, flagged unreadable
/// so the row stays unpriced, unit component included
/// (wave 88 batch C).
fn extract_rerank_meta_usage(body: &serde_json::Value) -> Option<Usage> {
    let meta = body.get("meta")?;
    let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    if let Some(units) = meta
        .get("billed_units")
        .filter(|units| rerank_billed_units_authoritative(units))
    {
        let unreadable = token_field_unreadable(units.get("input_tokens"))
            || token_field_unreadable(units.get("output_tokens"));
        let p = units
            .get("input_tokens")
            .and_then(serde_json::Value::as_u64);
        let c = units
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64);
        if p.is_none() && c.is_none() && !unreadable {
            return None;
        }
        let mut usage = Usage::reported(sat(p.unwrap_or(0)), sat(c.unwrap_or(0)));
        if unreadable || p.is_some_and(token_count_absurd) || c.is_some_and(token_count_absurd) {
            mark_absurd(&mut usage);
        }
        return Some(usage);
    }
    let units = meta.get("tokens")?;
    let unreadable = token_field_unreadable(units.get("input_tokens"))
        || token_field_unreadable(units.get("output_tokens"));
    let p = units
        .get("input_tokens")
        .and_then(serde_json::Value::as_u64);
    let c = units
        .get("output_tokens")
        .and_then(serde_json::Value::as_u64);
    if p.is_none() && c.is_none() && !unreadable {
        return None;
    }
    let mut usage = Usage::reported(sat(p.unwrap_or(0)), sat(c.unwrap_or(0)));
    if unreadable || p.is_some_and(token_count_absurd) || c.is_some_and(token_count_absurd) {
        mark_absurd(&mut usage);
    }
    Some(usage)
}

fn extract_usage_for(operation: UpstreamOperation, body: &serde_json::Value) -> Option<Usage> {
    // count_tokens is not usage: its `input_tokens` is a count
    // of a request that never generated, never a billable row.
    if operation == UpstreamOperation::CountTokens {
        return None;
    }
    // Wave 58 batch B: the stated unit quantity (returned
    // images, transcription seconds, rerank search units)
    // rides beside any stated token bill and storage sums
    // the components. Wave 88 batch C: an unreadable unit
    // or token spelling no longer discards the readable
    // remainder — it is kept and flagged unreadable, so
    // the row books unpriced, never priced tokens-only
    // with the unit charge dropped, and never priced on
    // a partial token bill.
    let unit = extract_unit_quantities(operation, body);
    let token_usage = extract_token_usage_for(operation, body);
    match token_usage {
        Some(mut usage) => {
            unit.attach(&mut usage);
            Some(usage)
        }
        // No stated token bill, but a stated unit quantity:
        // usage is known in the unit the operation bills by.
        // Token counts stay estimated-zero (unreported, never
        // a reported zero); pricing prices the unit component
        // beside a stated unit rate and books unpriced
        // without one.
        None if unit.any() || unit.unreadable => {
            let mut usage = Usage::estimated(0, 0);
            unit.attach(&mut usage);
            Some(usage)
        }
        None => None,
    }
}

/// The stated token bill alone (see `extract_usage_for` for
/// the unit component). A stated-but-unreadable token field
/// keeps the readable side, flagged unreadable so the row
/// books unpriced (wave 88 batch C; wave 55/56 made it
/// unpriced by discarding the whole extraction).
fn extract_token_usage_for(
    operation: UpstreamOperation,
    body: &serde_json::Value,
) -> Option<Usage> {
    // Wave 55 audit R1, widened wave 56 to every operation: a
    // stated-but-unreadable token field in the top-level
    // `usage` object (float/string/negative/boolean spelling)
    // is the same mixed bill on every operation, chat
    // included — unpriced, never the readable side alone
    // priced with the stated side zeroed. Provably-zero
    // spellings (`0.0`, `"0"`) and `null` are not unreadable
    // (see `token_field_unreadable`). The canonical reader
    // below still reads the readable fields; the unreadable
    // verdict flags the result at the end.
    // Rerank upstreams in the Cohere shape state usage only
    // under `meta` (see `extract_rerank_meta_usage`); a stated
    // nonzero `usage` object (the Jina/OpenAI-compatible
    // spelling) still wins when present and usable below —
    // an explicit-zero one is a placeholder and must not
    // override the authoritative `meta.billed_units`
    // (wave 53 audit).
    let Some(u) = body.get("usage") else {
        return if operation == UpstreamOperation::Rerank {
            extract_rerank_meta_usage(body)
        } else {
            None
        };
    };
    // Partial usage is real usage: the old code required *both* token
    // fields and dropped the whole object when one was missing, and it
    // truncated u64 values into u32 with `as` (a >4B-token response
    // wrapped to a small number).
    // Side endpoints report usage in their own vocabulary:
    // transcriptions/images use `input_tokens`/`output_tokens`,
    // embeddings/moderations often only `prompt_tokens` +
    // `total_tokens`. Map stated fields only — a total with no
    // split counts as prompt-side input for side operations
    // (that is what an embeddings total is), while chat keeps
    // its established prompt/completion-only reading.
    // One canonical reader (wave 78 audit): Anthropic
    // top-level cache fields beside `input_tokens` add
    // back into the prompt total, cache a subset of it.
    let canonical = read_canonical_usage(u);
    let stated_p = canonical.prompt_tokens;
    let stated_c = canonical.completion_tokens;
    // Side operations (wave 52 audit): one stated side plus
    // `total_tokens` states the missing side by saturating
    // subtraction; a total alone is prompt-side (above). An
    // inconsistent total (below the stated side) derives 0,
    // never a wrap. Chat keeps its prompt/completion-only
    // reading — no derivation there.
    let total = (operation != UpstreamOperation::Chat)
        .then(|| u.get("total_tokens").and_then(serde_json::Value::as_u64))
        .flatten();
    // A side stated in an unreadable spelling is not
    // "missing": deriving it from the total would invent
    // the very count that could not be read (wave 88
    // batch C). Derivation fills only an unstated side.
    let (p, c) = match (stated_p, stated_c, total) {
        (Some(p), None, Some(total)) if !canonical.completion_stated => {
            (Some(p), Some(total.saturating_sub(p)))
        }
        (None, Some(c), Some(total)) if !canonical.prompt_stated => {
            (Some(total.saturating_sub(c)), Some(c))
        }
        (None, None, Some(total)) if !canonical.prompt_stated && !canonical.completion_stated => {
            (Some(total), None)
        }
        (p, c, _) => (p, c),
    };
    let creation = canonical.cache_creation_input_tokens;
    let read = canonical.cache_read_input_tokens;
    if p.is_none() && c.is_none() && creation == 0 && read == 0 {
        if canonical.unreadable {
            // A stated bill nothing could be read from:
            // flagged estimated-zero, unpriced — not absent
            // usage, and no meta fallback pricing around it.
            let mut usage = Usage::estimated(0, 0);
            usage.unreadable = true;
            return Some(usage);
        }
        return if operation == UpstreamOperation::Rerank {
            extract_rerank_meta_usage(body)
        } else {
            None
        };
    }
    // Explicit-zero rerank usage beside a stated meta bill:
    // the bill is authoritative (see above). Wave 54 audit:
    // `meta.tokens` stating token counts is the same
    // authoritative statement when `billed_units` states
    // nothing — the meta tokens price, not a priced $0.
    // Wave 62 audit: an empty `billed_units` (`null` /
    // `{}` / all-null) and all-null `meta.tokens` state
    // nothing either. Without a meta bill the stated zero
    // stands as reported.
    if operation == UpstreamOperation::Rerank
        && !canonical.unreadable
        && p.unwrap_or(0) == 0
        && c.unwrap_or(0) == 0
        && creation == 0
        && read == 0
        && body.get("meta").is_some_and(|meta| {
            meta.get("billed_units")
                .is_some_and(rerank_billed_units_authoritative)
                || meta.get("tokens").is_some_and(|tokens| {
                    ["input_tokens", "output_tokens"]
                        .iter()
                        .any(|field| tokens.get(field).is_some_and(|value| !value.is_null()))
                })
        })
    {
        return extract_rerank_meta_usage(body);
    }
    let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    let mut usage = Usage::reported_with_cache(
        sat(p.unwrap_or(0)),
        sat(c.unwrap_or(0)),
        sat(creation),
        sat(read),
    );
    // Partial chat bill (wave 79 audit): one stated side
    // booked the missing side as reported 0 and priced
    // the readable side alone (native Anthropic/Gemini/
    // Ollama converters synthesized the zero; an OpenAI
    // upstream stating one side did the same). Keep the
    // stated side for display, but flag estimated +
    // unreadable so storage books the row unpriced,
    // never a priced partial. Side operations keep
    // their one-sided vocabulary: an embeddings prompt
    // bill is whole, and their total derivation above
    // already states a missing side when a total does.
    if operation == UpstreamOperation::Chat && p.is_none() != c.is_none() {
        usage.estimated = true;
        usage.unreadable = true;
    }
    // Absurd magnitude (wave 82 batch C): any stated token
    // field above the sanity bound — either side, the
    // total, or a cache side in any spelling — or a
    // canonical side the cache add-back pushed above it,
    // is a bill that cannot be stated exactly in the u32
    // record. The capped counts above stay for display;
    // estimated + unreadable books the row unpriced
    // instead of pricing the saturation.
    if canonical.absurd
        || canonical.unreadable
        || p.is_some_and(token_count_absurd)
        || c.is_some_and(token_count_absurd)
        || token_count_absurd(creation)
        || token_count_absurd(read)
    {
        mark_absurd(&mut usage);
    }
    Some(usage)
}

/// A typed in-stream error payload's classification: the
/// derived status, any stated wait, and the classifier
/// detail text (message plus machine code) — everything the
/// operator classifier needs to judge it exactly like the
/// same error returned pre-stream.
#[derive(Clone)]
struct TypedStreamError {
    status: u16,
    retry_after: Option<Duration>,
    detail: String,
}

/// What a stream's pump reports when it terminates.
enum PumpOutcome {
    /// Upstream closed cleanly (EOF or a terminal `[DONE]` / `message_stop`).
    Done,
    /// Mid-stream failure: first-chunk timeout, stall, read error, or SSE
    /// overflow. `timeout` distinguishes a stall from other failures.
    /// `gated` marks a failure before any usable chunk on a
    /// commit-gated stream: the gate returns it as an ordinary
    /// attempt failure and the driver books the classifier
    /// verdict, so the pump books nothing (exactly one health
    /// record, with the error's real status/cooldown).
    /// `typed` is the in-stream error payload's own
    /// classification (wave 76 audit), booked by the pump
    /// when the failure lands after first content and
    /// failover is no longer possible.
    Failed {
        timeout: bool,
        gated: bool,
        typed: Option<TypedStreamError>,
    },
    /// The client went away mid-stream (a send failed),
    /// carrying the verdict snapshot already known
    /// (wave 86 batch A): a stated error books its
    /// failure, a complete terminal books success, and
    /// anything else releases neutrally — a disconnect
    /// must not erase a punishment already stated, nor
    /// invent one for content alone.
    Abandoned(AbandonedVerdict),
}

/// The health/key verdict a client disconnect books.
enum AbandonedVerdict {
    Success,
    Failure(Option<TypedStreamError>),
    Neutral,
}

/// Reports a stream's terminal outcome back into health and the key pool,
/// and owns the key's `in_flight` slot until the stream ends.
///
/// Streams used to be booked as successes the moment they *opened* — the
/// driver recorded `Success` and the pool cleared the key's cooldown before
/// a single byte arrived — so a provider that died mid-stream never cooled
/// down, never tripped the breaker, and looked healthy while storage
/// recorded a 502. The pump now owns the verdict instead: `Done` reports
/// success, `Failed` reports the operator classifier's verdict
/// for the failure (timeout, typed in-stream error, or a generic
/// 502), and `Abandoned` reports no verdict (it only releases a
/// half-open canary claim neutrally). The in-flight slot is owned by
/// an RAII guard inside the completion, so it is released on every
/// exit path — including pre-stream failures that never spawn the
/// pump — and LeastLoaded sees live streams.
/// What a mid-stream failure does to the serving key: the
/// same marks the rotation loop applies to the same status
/// pre-stream, and no others (wave 77 batch C: a 402/404/5xx
/// or a stall used to pace the key here while the same
/// failure pre-stream left it healthy).
enum KeyAction {
    /// Generic 401/403: retire for the long auth
    /// cooldown, floored by the stated wait (M3).
    Auth(Option<Duration>),
    /// 429: hinted cooldown, observed cap.
    Hinted(Option<Duration>),
    /// Quota/account 401/403 and clear-account
    /// non-rotating statuses: stated-wait cooldown up to
    /// the operator ceiling, no auth event (H2/M3).
    Stated(Option<Duration>, Duration),
    /// Everything else: the key is not at fault.
    None,
}

struct StreamCompletion {
    /// When the attempt started (key selection / execute entry).
    /// Outcome recording is stamped with it so a stream that ends
    /// late cannot clear health/key state a concurrent attempt
    /// recorded while it was running.
    started: Instant,
    /// Half-open canary claim token for this attempt, when it is
    /// the provider's single probe. The terminal verdict and the
    /// neutral release carry it so only the claim owner moves
    /// the breaker.
    probe_claim: Option<u64>,
    /// Health in-flight ownership from the reservation
    /// (wave 83 batch B): false for an ephemeral
    /// reservation, whose verdict/neutral release must not
    /// decrement a sibling's entry.
    in_flight_owned: bool,
    /// RAII in-flight slot owner. Dropping the completion — pump
    /// exit, pre-stream failure, cancellation — releases the slot
    /// exactly once. `None` for pool-less providers.
    guard: Option<InFlightGuard>,
    health: Option<Arc<HealthState>>,
    model: String,
    /// Provider id and event sink for the exhaustion
    /// transition a stream-failure pacing mark can cause.
    /// The pool-less completion has no guard and emits
    /// nothing (no mark was recorded).
    provider_id: String,
    provider_events: Option<Arc<dyn ProviderEventSink>>,
    /// The operator classifier for the mid-stream verdict
    /// (see `HttpUpstream::classifier`).
    classifier: Arc<dyn ErrorClassifier>,
    /// The commit gate cut this stream itself (envelope
    /// flood / gate deadline) and returns the failure to the
    /// driver, whose verdict record owns the in-flight/claim
    /// release: the pump's abandoned-neutral release must not
    /// also run and eat a sibling attempt's count.
    suppress_neutral: AtomicBool,
}

impl StreamCompletion {
    fn success(&self) {
        if let Some(health) = &self.health {
            health.record_since_claim_owned(
                &self.model,
                Outcome::Success,
                Some(self.started),
                self.probe_claim,
                self.in_flight_owned,
            );
        }
        if let Some(guard) = &self.guard {
            // Clears the failure cooldown only; a pacing window
            // applied at stream open (remaining == 0) survives in
            // its separate slot until the provider's reset.
            guard
                .pool()
                .mark_success_since(guard.idx(), Some(self.started));
        }
    }

    fn failure(&self, timeout: bool, typed: Option<TypedStreamError>) {
        // A typed in-stream error after first content books
        // the operator classifier's verdict (wave 77 batch
        // C), exactly as the driver books the same error
        // pre-stream: same status, same detail text for text
        // rules and invalid-model wording, same stated-wait
        // floor, same backoff escalation from the stored
        // level, custom `[[error_rules]]` included. An
        // untyped stream death is the generic 502 the commit
        // gate returns pre-content, judged the same way. A
        // stall with no typed error is `TimedOut`, like a
        // pre-stream timeout. Key marks mirror the rotation
        // loop: generic 401/403 retire, quota/clear-account
        // wording and 429 cool hinted (wave 91 batch A).
        let upstream_status = typed.as_ref().map(|t| t.status);
        // Wave 148 batch A: a mid-stream non-JSON 404/410
        // dead gateway keeps provider health scope even
        // pooled, pre-stream parity (the endpoint answered;
        // no key behind it can serve).
        let dead_gateway = typed
            .as_ref()
            .is_some_and(|t| is_non_json_gateway_detail(t.status, &t.detail));
        let prev_level = self
            .health
            .as_ref()
            .map_or(0, |health| health.backoff_level(&self.model));
        let (outcome, key_action) = if let Some(typed) = typed {
            let outcome = match self.classifier.classify_with_retry_after(
                typed.status,
                &typed.detail,
                prev_level,
                typed.retry_after,
            ) {
                // A classifier claiming Success for a contacted
                // failure is broken; the driver guards the same
                // way pre-stream.
                Outcome::Success => Outcome::fallback(typed.status),
                other => other,
            };
            // Pool-less generic auth (wave 92 batch A):
            // no guard means no key to retire, so a
            // generic 401/403 failover-without-cooldown
            // verdict cools the model instead of burning
            // an attempt on every request. Clear account
            // wording already classifies as a provider
            // fallback and stands; content-filter is
            // exempt. Mirrors the driver's pre-stream
            // conversion.
            let outcome = if self.guard.is_none() {
                vibe_router_core::pool_less_generic_auth_outcome(
                    outcome,
                    typed.status,
                    &typed.detail,
                    typed.retry_after,
                )
            } else {
                outcome
            };
            let key_action = match typed.status {
                // Wave 110 batch A: a candidate-scoped-only
                // verdict marks no key on any envelope,
                // pre-stream parity.
                _ if is_candidate_scoped_only_detail(&typed.detail) => KeyAction::None,
                // A content-only verdict retires no key
                // (wave 90 batch A, pre-stream parity;
                // wave 98 batch A: quota/auth wording
                // beside the content verdict keeps its
                // own mark below).
                401 | 403 if is_content_filter_only_wording(&typed.detail) => KeyAction::None,
                // A content-only verdict on a 429/402/5xx
                // envelope marks no key (wave 97 batch A,
                // pre-stream parity).
                402 | 429 | 500..=599 if is_content_filter_only_wording(&typed.detail) => {
                    KeyAction::None
                }
                401 | 403 if is_quota_account_wording(&typed.detail) => {
                    KeyAction::Stated(typed.retry_after, key_cooldown_floor(&typed.detail))
                }
                // Overload on an auth envelope (wave 101
                // batch A, pre-stream parity): the pacing
                // mark, not an auth retirement.
                401 | 403
                    if (is_overloaded_wording(&typed.detail)
                        || transient_upstream_status(&typed.detail).is_some())
                        && !is_auth_wording(&typed.detail)
                        && !is_permission_wording(&typed.detail) =>
                {
                    KeyAction::Hinted(typed.retry_after)
                }
                401 | 403 => KeyAction::Auth(typed.retry_after),
                // Wave 106 batch A: an auth/permission
                // verdict stated only in words on the
                // pacing envelope retires the serving
                // key, pre-stream parity.
                429 if is_auth_verdict_on_pacing_envelope(&typed.detail) => {
                    KeyAction::Auth(typed.retry_after)
                }
                // Quota/free-allowance wording honours the
                // long stated wait and the quota/account
                // floor (wave 92 batch A), mirroring the
                // pre-stream 429 mark; generic pacing
                // keeps the observed-hint cap.
                429 if is_quota_wording(&typed.detail)
                    || is_clear_account_wording(&typed.detail)
                    || is_account_billing_wording(&typed.detail) =>
                {
                    KeyAction::Stated(typed.retry_after, key_cooldown_floor(&typed.detail))
                }
                429 => KeyAction::Hinted(typed.retry_after),
                // Bare typed 402 marks the serving key at
                // the account floor (wave 93 batch A
                // finding 4, pre-stream parity); clear
                // account/billing wording on the other
                // non-rotating statuses marks as before.
                402 => KeyAction::Stated(
                    typed.retry_after,
                    key_cooldown_floor_for_status(402, &typed.detail),
                ),
                400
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
                    if is_clear_account_wording(&typed.detail)
                        || is_account_billing_wording(&typed.detail) =>
                {
                    KeyAction::Stated(typed.retry_after, key_cooldown_floor(&typed.detail))
                }
                // Wave 94 batch A: an auth/rate verdict
                // stated only in message wording on a
                // numeric 400/409/422 envelope marks the
                // serving key exactly as pre-stream
                // (`is_rate_limited` / `is_key_fault`,
                // wave 93 finding 1) — before, the pump
                // had no arm for it and the dead/limited
                // key kept winning selection. Clear
                // account/billing wording above keeps
                // precedence (the stated mark), a
                // content-filter verdict is exempt, rate
                // is judged before auth (the rotation
                // loop's order), and quota wording floors
                // either mark stated instead of hinted /
                // retired.
                // Wave 103 batch A: candidate-fault
                // envelopes join the 400/409/422 arms
                // below, pre-stream parity. Wave 107
                // batch A: the 408/5xx envelopes the
                // rotation loop joined in wave 102 join
                // too — a gateway wrapping the downstream
                // auth/rate verdict in a 503/408 stated it
                // mid-stream and the serving key was
                // neither retired nor paced.
                400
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
                    if !is_content_filter_only_wording(&typed.detail)
                        && is_rate_limit_wording(&typed.detail) =>
                {
                    if is_quota_wording(&typed.detail) {
                        KeyAction::Stated(typed.retry_after, key_cooldown_floor(&typed.detail))
                    } else {
                        KeyAction::Hinted(typed.retry_after)
                    }
                }
                400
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
                    if !is_content_filter_only_wording(&typed.detail)
                        && (is_auth_wording(&typed.detail)
                            || is_permission_wording(&typed.detail)) =>
                {
                    if is_quota_account_wording(&typed.detail) {
                        KeyAction::Stated(typed.retry_after, key_cooldown_floor(&typed.detail))
                    } else {
                        KeyAction::Auth(typed.retry_after)
                    }
                }
                _ => KeyAction::None,
            };
            (outcome, key_action)
        } else if timeout {
            (Outcome::TimedOut, KeyAction::None)
        } else {
            let outcome = match self
                .classifier
                .classify_with_retry_after(502, "", prev_level, None)
            {
                Outcome::Success => Outcome::fallback(502),
                other => other,
            };
            (outcome, KeyAction::None)
        };
        // Provider-scope quota cooling is single-account
        // only (wave 89 batch B; one-key pools joined wave
        // 90 batch A): no guard (pool-less) or a one-key
        // guard is the single-account signal — a multi-key
        // pooled stream's key verdict downgrades to model
        // scope so other keys/accounts are not cooled by
        // one key's dead allowance.
        let single_account = self
            .guard
            .as_ref()
            .is_none_or(|guard| guard.pool().total_keys() <= 1);
        let outcome = if single_account || dead_gateway {
            outcome
        } else {
            outcome.downgrade_to_model_scope()
        };
        if let Some(health) = &self.health {
            health.record_since_claim_owned(
                &self.model,
                outcome,
                Some(self.started),
                self.probe_claim,
                self.in_flight_owned,
            );
        }
        if let Some(guard) = &self.guard {
            let auth_failed = matches!(key_action, KeyAction::Auth(_));
            match key_action {
                KeyAction::Auth(hint) => {
                    // The key died mid-stream: retire it for
                    // the long auth cooldown exactly as a
                    // pre-stream 401/403 rotation does, or the
                    // dead key keeps winning selection.
                    guard.pool().mark_auth_fault_floored(
                        guard.idx(),
                        hint,
                        self.health.as_ref().map(|h| h.cooldown_bounds().1),
                    );
                }
                KeyAction::Hinted(hint) => {
                    // The 429 key path, stated wait honoured,
                    // exactly as a pre-stream 429 rotation.
                    guard.pool().mark_cooldown_hinted(
                        guard.idx(),
                        hint,
                        self.health.as_ref().map(|h| h.cooldown_bounds().1),
                    );
                }
                KeyAction::Stated(hint, floor) => {
                    guard.pool().mark_cooldown_stated(
                        guard.idx(),
                        hint,
                        floor,
                        self.health.as_ref().map(|h| h.cooldown_bounds().1),
                    );
                }
                KeyAction::None => {}
            }
            if !matches!(key_action, KeyAction::None) {
                // A mark like any other: auth retirement
                // reports its transition, and a mark leaving
                // the pool with no healthy keys is the
                // exhaustion transition.
                if let Some(sink) = &self.provider_events {
                    emit_pool_transition(
                        sink,
                        &self.provider_id,
                        guard.pool(),
                        upstream_status,
                        auth_failed,
                    );
                }
            }
        }
    }

    /// A gated-out stream: the gate returned the failure to
    /// the driver, which books the classifier verdict (real
    /// status, cooldown, backoff) exactly once. The pump
    /// books nothing here — no health record, no key pacing
    /// (a 429/401 gate failure paces/rotates through the
    /// execute loop like a pre-stream error); dropping the
    /// completion still releases the key's in-flight slot.
    fn gate_failure(&self) {}

    /// The commit gate is cutting this stream and returning
    /// the failure to the driver: suppress the abandoned
    /// neutral release (see `suppress_neutral`).
    fn suppress_neutral_release(&self) {
        self.suppress_neutral.store(true, Ordering::SeqCst);
    }

    /// Client disconnected with a known verdict snapshot
    /// (wave 86 batch A): exactly one record — success,
    /// the stated failure, or the neutral release. A
    /// gate cut that handed ownership to the driver
    /// (`suppress_neutral`) books nothing here.
    fn abandoned(&self, verdict: AbandonedVerdict) {
        if self.suppress_neutral.load(Ordering::SeqCst) {
            return;
        }
        match verdict {
            AbandonedVerdict::Success => self.success(),
            AbandonedVerdict::Failure(typed) => self.failure(false, typed),
            AbandonedVerdict::Neutral => self.neutral(),
        }
    }

    /// Client disconnected: no success/failure verdict, but release
    /// a half-open canary claim so the provider is not stranded in
    /// HalfOpen until the probe lease expires, and release the
    /// attempt's health in-flight count — no outcome record will
    /// decrement it, so without this it leaked prune protection
    /// forever.
    fn neutral(&self) {
        if self.suppress_neutral.load(Ordering::SeqCst) {
            return;
        }
        if let Some(health) = &self.health {
            health.release_probe_claim(&self.model, self.probe_claim);
            health.release_in_flight_owned(&self.model, self.in_flight_owned);
        }
    }
}

/// Why a capped body read failed.
enum ReadBodyError {
    /// The body crossed the byte cap; the rest was never materialised.
    OverCap,
    Io(reqwest::Error),
}

/// Read a response body as text with a byte cap, mirroring the catalog
/// fetch pattern: the counter is checked per chunk, so a huge body is cut
/// off early instead of being read whole and then discarded.
async fn read_capped_bytes(
    response: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, ReadBodyError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(ReadBodyError::Io)?;
        if buf.len() + chunk.len() > cap {
            return Err(ReadBodyError::OverCap);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_capped_text(
    response: reqwest::Response,
    cap: usize,
) -> Result<String, ReadBodyError> {
    Ok(String::from_utf8_lossy(&read_capped_bytes(response, cap).await?).into_owned())
}

/// The chat endpoint for an OpenAI/Anthropic provider
/// (wave 90 batch C): a bare `…/v1` base gains the
/// format's chat suffix (`/chat/completions` /
/// `/messages`), exactly as side/count/catalog derivation
/// already treated that spelling — chat used to post to
/// `/v1` itself. Only a final path segment of exactly
/// `v1` derives; a full endpoint (`…/v1/chat/completions`,
/// `…/v1/messages`) or a custom path (`…/v1beta`,
/// `…/custom/generate`) is the operator's stated endpoint
/// and stays verbatim. A query string is preserved; an
/// unparseable URL stays verbatim for the transport's own
/// error path.
pub(crate) fn chat_endpoint_url(base_url: &str, format: WireFormat) -> String {
    let suffix = match format {
        WireFormat::Anthropic => "messages",
        _ => "chat/completions",
    };
    let Ok(mut url) = url::Url::parse(base_url.trim()) else {
        return base_url.to_string();
    };
    // Wave 107 batch A: judge the percent-normalized
    // path, as identity does — `/%76%31` is the bare
    // `/v1` base and derives the same endpoint.
    let path = crate::normalize_percent_encoding(url.path().trim_end_matches('/'));
    if !path.ends_with("/v1") {
        return base_url.to_string();
    }
    url.set_path(&format!("{path}/{suffix}"));
    url.to_string()
}

/// Derive a side-endpoint URL from the provider's configured
/// chat endpoint: `…/v1/chat/completions` → `…/v1/embeddings`
/// (any prefix before `chat/completions` is preserved, so
/// `…/openai/v1/chat/completions` → `…/openai/v1/embeddings`),
/// and a bare `…/v1` base gains the suffix. Anything else — a
/// custom path the router cannot interpret — is `None`: the
/// attempt refuses locally and fails over rather than guessing
/// a URL the operator never stated. A query string on the
/// configured endpoint is preserved.
pub(crate) fn side_endpoint_url(base_url: &str, operation: UpstreamOperation) -> Option<String> {
    let suffix = operation.path_suffix()?;
    let mut url = url::Url::parse(base_url.trim()).ok()?;
    let path = crate::normalize_percent_encoding(url.path().trim_end_matches('/'));
    let prefix = if let Some(prefix) = path.strip_suffix("/chat/completions") {
        prefix.to_string()
    } else if path.ends_with("/v1") {
        path
    } else {
        return None;
    };
    url.set_path(&format!("{prefix}/{suffix}"));
    Some(url.to_string())
}

/// Derive the Anthropic count_tokens URL from the configured
/// messages endpoint: `…/v1/messages` gains `/count_tokens`,
/// a bare `…/v1` base gains `/messages/count_tokens`, and a
/// chat-completions-shaped base (the mock/relay spelling an
/// Anthropic provider may still carry) swaps its suffix for
/// `/messages/count_tokens`. Anything else is `None`: refuse
/// locally rather than guessing a URL never stated. A query
/// string on the configured endpoint is preserved.
pub(crate) fn count_tokens_url(base_url: &str) -> Option<String> {
    let mut url = url::Url::parse(base_url.trim()).ok()?;
    let path = crate::normalize_percent_encoding(url.path().trim_end_matches('/'));
    let prefix = if let Some(prefix) = path.strip_suffix("/messages") {
        prefix.to_string()
    } else if let Some(prefix) = path.strip_suffix("/chat/completions") {
        prefix.to_string()
    } else if path.ends_with("/v1") {
        path
    } else {
        return None;
    };
    url.set_path(&format!("{prefix}/messages/count_tokens"));
    Some(url.to_string())
}

/// An explicit `Content-Type` on a binary side answer
/// (wave 79 batch B): a `text/html` 200 is a gateway /
/// login / error page, not synthesized audio or a
/// transcription, and booking it as success handed the
/// client an HTML page where audio/text was promised.
/// Only explicit HTML is rejected: every other stated
/// type keeps the old tolerance (served under the
/// content-type allowlist + nosniff downstream), as do
/// a missing/empty type and `application/octet-stream`
/// (plenty of real upstreams label PCM/Opus bytes that
/// way, and an unlabelled body cannot be judged here).
fn side_binary_content_type_usable(
    operation: UpstreamOperation,
    content_type: Option<&str>,
) -> bool {
    let Some(content_type) = content_type else {
        return true;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if essence.is_empty() || essence == "application/octet-stream" {
        return true;
    }
    let is_html = essence == "text/html" || essence == "application/xhtml+xml";
    match operation {
        UpstreamOperation::AudioSpeech
        | UpstreamOperation::AudioTranscriptions
        | UpstreamOperation::AudioTranslations => !is_html,
        _ => true,
    }
}

/// How many inputs one side request stated, when the
/// shape determines it (wave 79 batch B): embeddings a
/// string / string array / one token-id sequence / an
/// array of token-id sequences, moderations a string /
/// string array / one multimodal part array, rerank its
/// `documents`. `None` for shapes the server validation
/// already rejects (or operations without cardinality):
/// no count is invented, the shape gate alone decides.
fn side_input_count(operation: UpstreamOperation, request: &serde_json::Value) -> Option<usize> {
    match operation {
        UpstreamOperation::Embeddings => match request.get("input")? {
            serde_json::Value::String(_) => Some(1),
            serde_json::Value::Array(items) if !items.is_empty() => {
                if items.iter().all(serde_json::Value::is_number) {
                    // One token-id sequence is one input.
                    Some(1)
                } else {
                    Some(items.len())
                }
            }
            _ => None,
        },
        UpstreamOperation::Moderations => match request.get("input")? {
            serde_json::Value::String(_) => Some(1),
            serde_json::Value::Array(items) if !items.is_empty() => {
                if items.iter().all(serde_json::Value::is_object) {
                    // A multimodal part array is one input.
                    Some(1)
                } else {
                    Some(items.len())
                }
            }
            _ => None,
        },
        UpstreamOperation::Rerank => request
            .get("documents")
            .and_then(serde_json::Value::as_array)
            .filter(|documents| !documents.is_empty())
            .map(|documents| documents.len()),
        _ => None,
    }
}

/// Entry `index` fields form a permutation of `0..n-1`.
/// Embeddings always state `index`, so it is required
/// there; moderations results state none in the OpenAI
/// shape, so an absent index everywhere is fine, but a
/// stated one must be complete and exact (a partial or
/// duplicated labelling cannot be correlated to inputs).
fn side_indexes_permutation(items: &[serde_json::Value], n: usize, required: bool) -> bool {
    if !required && items.iter().all(|item| item.get("index").is_none()) {
        return true;
    }
    let mut seen = vec![false; n];
    for item in items {
        let Some(index) = item
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
        else {
            return false;
        };
        match seen.get_mut(index) {
            Some(slot) if !*slot => *slot = true,
            _ => return false,
        }
    }
    seen.iter().all(|slot| *slot)
}

/// How many images one side request asked for: the
/// stated `n` (generations JSON field, edits multipart
/// form field), defaulting to 1 when absent/`null`.
/// `None` for a stated spelling the server validation
/// already rejects (non-integer, zero, a filename-bearing
/// or duplicated `n` part): no count is invented.
fn requested_images(
    request: &serde_json::Value,
    multipart: Option<&[MultipartPart]>,
) -> Option<usize> {
    if let Some(parts) = multipart {
        let mut stated = parts.iter().filter(|part| part.name == "n");
        let Some(part) = stated.next() else {
            return Some(1);
        };
        if stated.next().is_some() || part.filename.is_some() {
            return None;
        }
        let text = String::from_utf8_lossy(&part.data);
        return text.trim().parse::<usize>().ok().filter(|n| *n > 0);
    }
    match request.get("n") {
        None | Some(serde_json::Value::Null) => Some(1),
        Some(value) => value
            .as_u64()
            .filter(|n| *n > 0)
            .and_then(|n| usize::try_from(n).ok()),
    }
}

/// Decoded byte count of a base64 string, arithmetic
/// only (wave 89 batch A): strict alphabet and padding,
/// no allocation for a payload the gate only measures.
/// `None` for anything that is not well-formed base64.
fn base64_decoded_len(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let padding = bytes.iter().rev().take_while(|b| **b == b'=').count();
    if padding > 2 {
        return None;
    }
    if !bytes[..bytes.len() - padding]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    {
        return None;
    }
    Some((bytes.len() as u64 / 4) * 3 - padding as u64)
}

/// A 2xx side-endpoint answer carries usable payload for its
/// operation: embeddings `data` entries each with a
/// non-empty numeric `embedding` array or base64 string
/// matching the stated `encoding_format`/`dimensions`
/// at a uniform length (wave 89 batch A),
/// images (generations and edits) `data` entries each
/// carrying a non-empty `b64_json` or `url` (wave 58 audit:
/// `data:[{}]` and blank spellings passed as a fabricated
/// empty success), rerank `results`/`data` entries each
/// with a non-negative integer `index` and numeric score,
/// moderations `results` entries each with a boolean
/// `flagged` (wave 59 audit: junk entries `[{}]` / `[null]`
/// passed for all three; wave 60 audit: one real entry
/// among junk also passed, while image pricing counts
/// every `data[]` entry — so every entry must be usable,
/// and a rerank index must read `as_u64`), transcriptions
/// a `text` (possibly empty for silence) or a non-empty
/// `segments` array with a text-bearing segment (wave 58
/// audit: `segments: []` / `[{}]` passed with no text at
/// all). Cardinality (wave 79 batch B): embeddings and
/// moderations result counts must match the request's
/// input count with indexes a permutation of `0..n-1`
/// (a short answer silently misaligns every result after
/// the gap), and rerank indexes must lie inside the
/// document range without duplicates (`top_n` may return
/// fewer, never a document that was not sent, never one
/// twice), and rerank results must not exceed a stated
/// `top_n`. Images: short-`n` is deliberate documented
/// policy (wave 58 e2e: `n: 3` returning 2 prices the 2
/// returned; edits `n: 2` returning 1 likewise) and stays
/// usable, but over-`n` (wave 80 batch B) is unusable:
/// the client asked for `n` (default 1) and every extra
/// image was accepted and priced. Anything else is a
/// broken upstream (502, fail over), never a
/// fabricated empty success.
fn usable_side_json(
    operation: UpstreamOperation,
    request: &serde_json::Value,
    multipart: Option<&[MultipartPart]>,
    body: &serde_json::Value,
) -> bool {
    let non_blank_str = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    // Non-empty and every entry usable: a junk entry beside
    // a real one is a broken answer, not a partial success
    // the client (or the unit pricing) can sort out.
    let every_entry = |key: &str, usable: &dyn Fn(&serde_json::Value) -> bool| {
        body.get(key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| !items.is_empty() && items.iter().all(usable))
    };
    // Exact count + index permutation against the stated
    // input count; an undetermined count (shape the
    // server already rejects) leaves the shape gate alone.
    let cardinality = |key: &str, index_required: bool| {
        let Some(n) = side_input_count(operation, request) else {
            return true;
        };
        body.get(key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items.len() == n && side_indexes_permutation(items, n, index_required)
            })
    };
    match operation {
        UpstreamOperation::Chat => false,
        UpstreamOperation::Embeddings => {
            // Format/dimension gate (wave 89 batch A): a
            // stated `encoding_format` binds the answer's
            // shape — `float` a numeric array, `base64` a
            // string decoding to a whole number of f32s —
            // and a stated `dimensions` binds its length
            // (`len == dimensions`, decoded bytes
            // `== 4 * dimensions`), whichever shape
            // answered. Lengths are uniform across entries
            // (a short vector silently misaligns every
            // downstream distance). Unstated format keeps
            // accepting either shape, as before.
            let format = request
                .get("encoding_format")
                .and_then(serde_json::Value::as_str);
            let dimensions = request
                .get("dimensions")
                .and_then(serde_json::Value::as_u64)
                .filter(|d| *d > 0);
            // Effective byte length of one entry, or
            // `None` when the entry breaks the stated
            // format/dimension contract.
            let entry_bytes = |item: &serde_json::Value| -> Option<u64> {
                match item.get("embedding")? {
                    serde_json::Value::Array(values) => {
                        if format == Some("base64")
                            || values.is_empty()
                            || !values.iter().all(serde_json::Value::is_number)
                            || dimensions.is_some_and(|d| values.len() as u64 != d)
                        {
                            return None;
                        }
                        Some(values.len() as u64 * 4)
                    }
                    serde_json::Value::String(text) => {
                        if format == Some("float") || text.trim().is_empty() {
                            return None;
                        }
                        match base64_decoded_len(text) {
                            Some(decoded) => {
                                if format == Some("base64") && decoded % 4 != 0 {
                                    return None;
                                }
                                if dimensions.is_some_and(|d| d.checked_mul(4) != Some(decoded)) {
                                    return None;
                                }
                                Some(decoded)
                            }
                            // Unstated format, unstated
                            // dimensions: the old tolerance
                            // for a non-blank string stands;
                            // its length still joins the
                            // uniformity check. A stated
                            // format/dimension cannot be
                            // verified against junk: unusable.
                            None if format.is_none() && dimensions.is_none() => {
                                Some(text.len() as u64)
                            }
                            None => None,
                        }
                    }
                    _ => None,
                }
            };
            // An unknown stated format is the server's
            // 400; reaching here it judges nothing usable.
            let format_known = matches!(format, None | Some("float" | "base64"));
            let uniform = body
                .get("data")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| {
                    let mut lengths = items.iter().map(entry_bytes);
                    match lengths.next() {
                        Some(Some(first)) => lengths.all(|len| len == Some(first)),
                        _ => false,
                    }
                });
            format_known && cardinality("data", true) && uniform
        }
        UpstreamOperation::ImagesGenerations | UpstreamOperation::ImagesEdits => {
            // Over-`n` gates (wave 80 batch B); short-`n`
            // stays usable per the documented policy in
            // the fn doc. An unreadable stated `n` (shape
            // the server already rejects) leaves the
            // shape gate alone.
            let within_n = requested_images(request, multipart).is_none_or(|n| {
                body.get("data")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|items| items.len() <= n)
            });
            within_n
                && every_entry("data", &|item| {
                    non_blank_str(item, "b64_json") || non_blank_str(item, "url")
                })
        }
        UpstreamOperation::Rerank => {
            let usable = |item: &serde_json::Value| {
                item.get("index")
                    .is_some_and(|index| index.as_u64().is_some())
                    && ["relevance_score", "score"]
                        .iter()
                        .any(|key| item.get(key).is_some_and(serde_json::Value::is_number))
            };
            // Indexes inside the document range, no
            // duplicates (wave 79 batch B). Fewer results
            // than documents is `top_n`, not a mismatch.
            let indexes_ok = |key: &str| {
                let Some(items) = body.get(key).and_then(serde_json::Value::as_array) else {
                    return true;
                };
                // Over-return vs a stated `top_n` (wave 80
                // batch B): the client capped the answer
                // and the extra results passed clean. An
                // unreadable `top_n` is the server's 400,
                // not the upstream's fault, so it caps
                // nothing here.
                if let Some(top_n) = request
                    .get("top_n")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|top_n| *top_n > 0)
                {
                    if items.len() as u64 > top_n {
                        return false;
                    }
                }
                let documents = side_input_count(operation, request);
                let mut seen: Vec<u64> = Vec::new();
                items.iter().all(|item| {
                    let Some(index) = item.get("index").and_then(serde_json::Value::as_u64) else {
                        return false;
                    };
                    if documents.is_some_and(|n| index >= n as u64) || seen.contains(&index) {
                        return false;
                    }
                    seen.push(index);
                    true
                })
            };
            // Either spelling may carry the results; a
            // stated non-empty array in either must be
            // wholly usable (junk in one spelling beside a
            // clean other spelling is still a broken
            // answer — which one the client reads is the
            // upstream's ambiguity, not a partial success).
            let stated = |key: &str| {
                body.get(key)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|items| !items.is_empty())
            };
            (stated("results") || stated("data"))
                && (!stated("results")
                    || (every_entry("results", &usable) && indexes_ok("results")))
                && (!stated("data") || (every_entry("data", &usable) && indexes_ok("data")))
        }
        UpstreamOperation::Moderations => {
            cardinality("results", false)
                && every_entry("results", &|item| {
                    item.get("flagged")
                        .is_some_and(serde_json::Value::is_boolean)
                })
        }
        UpstreamOperation::AudioTranscriptions | UpstreamOperation::AudioTranslations => {
            // A stated non-empty `segments` array must be
            // wholly segment-shaped (every entry carries a
            // `text` string; an empty one is a silent
            // segment), beside the top-level text or as the
            // only evidence — and some evidence must state
            // actual text (top-level `text`, possibly empty
            // for silence, or a non-blank segment).
            let segments = body.get("segments").and_then(serde_json::Value::as_array);
            let segments_ok = segments.is_none_or(|segments| {
                segments.iter().all(|segment| {
                    segment
                        .get("text")
                        .is_some_and(serde_json::Value::is_string)
                })
            });
            segments_ok
                && (body.get("text").is_some_and(serde_json::Value::is_string)
                    || segments.is_some_and(|segments| {
                        segments
                            .iter()
                            .any(|segment| non_blank_str(segment, "text"))
                    }))
        }
        // Speech success is bytes; JSON here is unusable.
        UpstreamOperation::AudioSpeech => false,
        // The native count: a stated `input_tokens` number.
        UpstreamOperation::CountTokens => body
            .get("input_tokens")
            .is_some_and(serde_json::Value::is_number),
    }
}

/// The 502 for a 2xx side-endpoint answer without usable
/// payload (see `usable_side_json`).
fn unusable_side_response(operation: UpstreamOperation) -> UpstreamResponse {
    UpstreamResponse::Json {
        status: 502,
        body: serde_json::json!({"error": {
            "message": format!(
                "upstream returned a 2xx response without a usable {} result",
                operation.name()
            ),
            "type": "upstream_error",
        }}),
        usage: None,
        retry_after: None,
        dropped_fields: Vec::new(),
        served_format: None,
        served_allow_ollama_client_options: false,
        rotation_exhausted: false,
    }
}

/// Encode parsed multipart parts for one attempt, rewriting
/// the `model` part to this candidate's upstream id (inserting
/// it when the client omitted it — the server requires it, so
/// insertion is defense only). Part names/filenames are
/// quote-escaped; a part whose name carries CR/LF cannot be
/// represented and is dropped rather than smuggling headers —
/// the server's parser already rejects such names, so this is
/// the second lock. The boundary carries 128 unpredictable
/// bits (wall-clock nanos, pid, and a process counter, hashed):
/// the old `----vibe-router-{total}-{counter}` spelling was
/// guessable, so a crafted part could embed every upcoming
/// candidate and force a full rescan of all parts per guess —
/// quadratic work from one upload. An unpredictable candidate
/// cannot be pre-embedded, so one verification scan settles it
/// (a collision regenerates, at negligible probability).
fn multipart_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // splitmix64 finalizer over each 64-bit half of the seed
    // material; no new dependency for one boundary.
    let mix = |mut x: u64| {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    };
    let pid = u64::from(std::process::id());
    let lo = mix((nanos as u64) ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ pid);
    let hi = mix(((nanos >> 64) as u64)
        ^ counter.wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
        ^ pid.rotate_left(32)
        ^ lo);
    format!("----vibe-router-{hi:016x}{lo:016x}")
}

fn encode_multipart(parts: &[MultipartPart], model: &str) -> (String, Vec<u8>) {
    // The boundary must not occur inside any part: one
    // verification scan per unpredictable candidate.
    let boundary = loop {
        let candidate = multipart_boundary();
        let needle = candidate.as_bytes();
        let collides = parts.iter().any(|part| {
            part.data
                .windows(needle.len())
                .any(|window| window == needle)
        });
        if !collides {
            break candidate;
        }
    };
    let escape = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
    let mut out: Vec<u8> = Vec::new();
    let mut wrote_model = false;
    let mut wrote_file = false;
    for part in parts {
        if part.name.contains(['\r', '\n']) {
            continue;
        }
        // Router-internal `_vibe_*` parts never forward
        // (wave 57 audit): ingress rejects them loud on
        // every multipart surface; this is the second lock,
        // matching the JSON markers the transport strips.
        if part.name.starts_with("_vibe_") {
            continue;
        }
        // Only the one plain `model` field forwards (rewritten
        // below): a duplicate, or a `model` part carrying a
        // filename, is not a model field and must not ride
        // along unscanned/unrewritten (wave 34 audit M4; the
        // server rejects these, this is the second lock).
        if part.name == "model" && (part.filename.is_some() || wrote_model) {
            continue;
        }
        // Only the first `file` part forwards (wave 37 audit):
        // a duplicate file rode guardrails-exempt as audio
        // bytes while the upstream chose its copy. Ingress
        // rejects duplicates; this is the second lock.
        if part.name == "file" {
            if wrote_file {
                continue;
            }
            wrote_file = true;
        }
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let mut disposition = format!(
            "Content-Disposition: form-data; name=\"{}\"",
            escape(&part.name)
        );
        if let Some(filename) = &part.filename {
            if !filename.contains(['\r', '\n']) {
                disposition.push_str(&format!("; filename=\"{}\"", escape(filename)));
            }
        }
        out.extend_from_slice(disposition.as_bytes());
        out.extend_from_slice(b"\r\n");
        if let Some(content_type) = &part.content_type {
            if !content_type.contains(['\r', '\n']) {
                out.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
            }
        }
        out.extend_from_slice(b"\r\n");
        if part.name == "model" && part.filename.is_none() {
            out.extend_from_slice(model.as_bytes());
            wrote_model = true;
        } else {
            out.extend_from_slice(&part.data);
        }
        out.extend_from_slice(b"\r\n");
    }
    if !wrote_model {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
        out.extend_from_slice(model.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out)
}

/// Read an *error* body best-effort under the byte cap and the
/// remaining budget: truncation, a stall, or a read error all
/// return whatever arrived instead of failing. The caller already
/// has the status and headers — those carry the key-cooldown /
/// rotation verdict, and an oversized or slow error body must not
/// be able to erase them by turning the attempt into a transport
/// error. Dropping the response closes the connection, so the
/// unread remainder is never materialised.
async fn read_error_body(response: reqwest::Response, budget: Duration) -> String {
    let deadline = Instant::now() + budget;
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                let room = MAX_UPSTREAM_ERROR_BYTES.saturating_sub(buf.len());
                if chunk.len() >= room {
                    buf.extend_from_slice(&chunk[..room]);
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            // EOF, read error, or budget spent: keep what arrived.
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Scrub the exact presented secret(s) from a transport
/// error message (wave 91 batch C H1): a reqwest error
/// can embed the request URL, query credential included.
fn scrub_transport_error(
    mut error: TransportError,
    presented_secrets: &[String],
) -> TransportError {
    error.message =
        scrub_upstream_error_message(&scrub_exact_secrets(&error.message, presented_secrets));
    error
}

fn map_reqwest_error(e: &reqwest::Error) -> TransportError {
    // reqwest's Display embeds the full request URL, which used to leak the
    // upstream host, port, and path into client-facing errors. The client
    // gets the failure kind only; the full error is logged server-side by
    // the callers that have it.
    let message = if e.is_connect() {
        "failed to connect to upstream".to_string()
    } else if e.is_timeout() {
        "upstream timed out".to_string()
    } else if e.is_body() || e.is_decode() {
        "failed to read upstream response".to_string()
    } else if e.is_redirect() {
        "upstream redirected too many times".to_string()
    } else {
        let mut s = e.to_string();
        if let Some(url) = e.url() {
            s = s.replace(url.as_str(), "<upstream>");
        }
        s
    };
    transport(TransportErrorKind::Connect, message)
}

fn transport(kind: TransportErrorKind, message: impl Into<String>) -> TransportError {
    TransportError {
        kind,
        message: message.into(),
        retry_after: None,
    }
}

/// A no-contact refusal with a known reopen (all keys cooling):
/// the driver waits / advertises `Retry-After` from it instead
/// of surfacing a bare 503.
fn transport_after(
    kind: TransportErrorKind,
    message: impl Into<String>,
    retry_after: Option<Duration>,
) -> TransportError {
    TransportError {
        kind,
        message: message.into(),
        retry_after,
    }
}

/// Scrub before truncating (wave 98 batch A): a secret
/// straddling the truncation cap left a partial tail
/// too short for the exact/shape scrub to catch, the
/// same leak `error_detail` already guards against.
fn scrub_then_truncate(s: &str, presented_secrets: &[String]) -> String {
    truncate_text(&scrub_upstream_error_message(&scrub_exact_secrets(
        s,
        presented_secrets,
    )))
}

fn truncate_text(s: &str) -> String {
    const MAX: usize = 2000;
    if s.len() <= MAX {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(MAX).collect();
        out.push('…');
        out
    }
}

/// Shared client builder: one pool, no implicit timeouts (budgets are enforced
/// explicitly at every await).
///
/// Redirects are NOT followed. The SSRF check vets only the
/// configured base URL's host; reqwest's default policy would
/// follow a 307/308 to any host with the POST body, and while it
/// strips `Authorization` cross-host, custom header auth
/// (`x-api-key`, configured headers) is not in its sensitive list
/// and would be forwarded to the redirect target. A 3xx now
/// surfaces as an ordinary upstream response: the classifier treats
/// it as a transient fallback, so the driver fails over instead of
/// silently re-sending credentials somewhere unvetted. Providers
/// that legitimately redirect (http→https, trailing slash) must be
/// configured at their final URL.
pub fn default_client() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_max_idle_per_host(8)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client")
}

#[cfg(test)]
mod tests {
    #[test]
    fn ttft_stamps_only_on_first_content_bearing_chunk() {
        // Wave 63 batch B: role-only, usage-only, finish-only,
        // error, and [DONE] chunks never stamp; content,
        // reasoning, and tool deltas do. First stamp wins.
        let started = Instant::now();
        let ttft = TtftSignal::new();
        for chunk in [
            r#"{"choices":[{"delta":{"role":"assistant"}}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":0}}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"error":{"message":"boom"}}"#,
            "[DONE]",
            "not json",
        ] {
            stamp_ttft(&ttft, started, chunk);
            assert!(!ttft.is_stamped(), "must not stamp: {chunk}");
        }
        // Reasoning-only stream: first reasoning delta is TTFT.
        stamp_ttft(
            &ttft,
            started,
            r#"{"choices":[{"delta":{"reasoning_content":"thinking"}}]}"#,
        );
        assert!(ttft.is_stamped(), "reasoning delta stamps");
        let first = ttft.get_ms();
        stamp_ttft(
            &ttft,
            started,
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
        );
        assert_eq!(ttft.get_ms(), first, "first stamp wins");

        for chunk in [
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"delta":{"refusal":"no"}}]}"#,
        ] {
            let signal = TtftSignal::new();
            stamp_ttft(&signal, started, chunk);
            assert!(signal.is_stamped(), "must stamp: {chunk}");
        }
    }
    use super::*;

    #[test]
    fn typed_numeric_verdict_marks_key_and_choice_wait_survives_wave100() {
        // Wave 100 batch A: driver judged numeric
        // code 401/429 on a 400 envelope as the real
        // verdict, but transport predicates missed it,
        // so pooled keys neither rotated nor marked.
        let resp = |code: u64| UpstreamResponse::Json {
            status: 400,
            body: serde_json::json!({"error": {"code": code, "message": "request failed"}}),
            usage: None,
            retry_after: None,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
            rotation_exhausted: false,
        };
        assert!(is_key_fault(&resp(401)));
        assert!(is_rate_limited(&resp(429)));
        // A wait beside the typed choice error was lost
        // in reconstruction.
        let body = serde_json::json!({
            "retry_after": 3600,
            "choices": [{
                "finish_reason": "error",
                "error": {"code": "quota_exceeded", "message": "quota exceeded"}
            }]
        });
        let failure = error_finished_response(&body, &[], None).unwrap();
        match failure {
            UpstreamResponse::Json { retry_after, .. } => {
                assert_eq!(retry_after, Some(Duration::from_secs(3600)));
            }
            other => panic!("expected JSON failure, got {other:?}"),
        }
    }

    #[test]
    fn auth_wording_on_429_envelope_is_key_fault_wave106() {
        // Wave 106 batch A: an auth/permission verdict
        // stated only in words on a 429 envelope took
        // the pacing mark (short hinted cooldown, no
        // auth transition), so the dead key reopened
        // inside the auth cooldown and re-burned
        // rotation — the mirror of overload wording on
        // a 401 envelope taking the pacing mark (wave
        // 101). Rate/quota wording beside it keeps the
        // pacing verdict, exactly as typed numeric 401
        // on a 429 envelope already retires.
        let resp = |message: &str| UpstreamResponse::Json {
            status: 429,
            body: serde_json::json!({"error": {"message": message}}),
            usage: None,
            retry_after: None,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
            rotation_exhausted: false,
        };
        assert!(is_key_fault(&resp("invalid api key")));
        assert!(!is_rate_limited(&resp("invalid api key")));
        assert!(is_key_fault(&resp("permission denied for this key")));
        assert!(!is_rate_limited(&resp("permission denied for this key")));
        // Pacing/quota evidence beside the auth wording
        // keeps the pacing verdict.
        assert!(is_rate_limited(&resp(
            "rate limit exceeded: invalid api key quota"
        )));
        assert!(!is_key_fault(&resp(
            "rate limit exceeded: invalid api key quota"
        )));
        assert!(is_rate_limited(&resp("too many requests")));
        assert!(!is_key_fault(&resp("too many requests")));
    }

    #[test]
    fn content_beside_second_fault_rotates_and_marks_wave111() {
        // Wave 111 batch A: on a candidate-fault /
        // client-error envelope the rotation predicates
        // exempted any body stating a content verdict,
        // even with a rate/auth fault beside it — the
        // tried key neither paced nor retired and
        // siblings re-burned it, where the same detail
        // on a 401/429 envelope (waves 98/100/106)
        // books the second fault. Content alone still
        // rotates and marks nothing.
        let resp = |status: u16, message: &str| UpstreamResponse::Json {
            status,
            body: serde_json::json!({"error": {"type": "content_filter", "message": message}}),
            usage: None,
            retry_after: None,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
            rotation_exhausted: false,
        };
        assert!(is_rate_limited(&resp(503, "rate limit exceeded")));
        assert!(is_rate_limited(&resp(400, "rate limit exceeded")));
        assert!(is_key_fault(&resp(503, "invalid api key")));
        assert!(is_key_fault(&resp(400, "permission denied for this key")));
        assert!(!is_rate_limited(&resp(503, "blocked")));
        assert!(!is_key_fault(&resp(503, "blocked")));
        assert!(!is_rate_limited(&resp(400, "blocked")));
        assert!(!is_key_fault(&resp(400, "blocked")));
    }

    #[test]
    fn oversized_secret_file_is_refused() {
        // Wave 39 audit L3: a `file:` secret was read whole
        // unbounded on the request path. Over 64 KiB it is
        // no credential (the error never echoes content);
        // a normal secret file still resolves, trimmed.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-secret-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.txt");
        std::fs::write(&path, "x".repeat(64 * 1024 + 1)).unwrap();
        let err = resolve_secret(&SecretRef::File(path.to_string_lossy().into_owned()))
            .expect_err("over cap refused");
        assert!(
            err.message.contains("64 KiB"),
            "cap named in the error: {}",
            err.message
        );
        std::fs::write(&path, "  test-key-value\n").unwrap();
        assert_eq!(
            resolve_secret(&SecretRef::File(path.to_string_lossy().into_owned())).unwrap(),
            "test-key-value"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_env_secret_name_is_no_credential_not_panic_wave88() {
        // Wave 88 batch A: a stored/code-built `env:A=B`
        // reference reached `std::env::var` on the request
        // path with a rejected name instead of the local
        // no-credential fault a missing variable produces.
        let err = resolve_secret(&SecretRef::Env("A=B".into()))
            .expect_err("invalid name is no credential");
        assert_eq!(err.kind, TransportErrorKind::NoCredential);
        assert!(
            err.message
                .contains("not a valid environment variable name"),
            "{}",
            err.message
        );
        assert!(!err.message.contains("A=B"), "name echoed: {}", err.message);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_secret_file_is_refused_not_hung_on() {
        // Wave 80 batch C: a FIFO file: secret blocked the
        // request path forever on open.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-secret-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("key.fifo");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let err = resolve_secret(&SecretRef::File(fifo.to_string_lossy().into_owned()))
            .expect_err("FIFO secret refused");
        assert!(err.message.contains("regular file"), "{}", err.message);
        assert!(err.message.contains("key.fifo"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rerank_cohere_meta_usage_extraction() {
        // Billed token units are the priced spelling and win
        // over the raw token counts when both are stated.
        let billed = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {
                "billed_units": {"input_tokens": 40, "output_tokens": 2},
                "tokens": {"input_tokens": 99, "output_tokens": 99}
            }
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &billed).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
        assert!(!usage.estimated);
        // Wave 53 audit (mixed-bill honesty), wave 58 batch
        // B: search units beside nonzero billed tokens are a
        // mixed bill — both components extract and storage
        // sums them (unpriced when either side is unrated),
        // never tokens-only with the search charge dropped.
        let mixed = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {
                "billed_units": {"search_units": 1, "input_tokens": 40, "output_tokens": 2},
                "tokens": {"input_tokens": 40, "output_tokens": 2}
            }
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &mixed).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
        assert_eq!(usage.search_units_micro, Some(1_000_000));
        assert!(!usage.estimated);
        // `meta.tokens` alone prices too.
        let tokens = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {"tokens": {"input_tokens": 12, "output_tokens": 3}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &tokens).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (12, 3));
        // Search-units-only states no token count: the unit
        // quantity extracts with estimated-zero tokens, never
        // a fabricated token figure.
        let search_only = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {"billed_units": {"search_units": 1}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &search_only).unwrap();
        assert_eq!(usage.search_units_micro, Some(1_000_000));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
        assert!(usage.estimated, "token counts unreported");
        // Wave 52 audit: `billed_units` present is
        // authoritative — `meta.tokens` counts beside a
        // search-units-only bill must not invent a token
        // component (the bill says what was charged).
        let search_billed_tokens_stated = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {
                "billed_units": {"search_units": 1},
                "tokens": {"input_tokens": 40, "output_tokens": 2}
            }
        });
        let usage =
            extract_usage_for(UpstreamOperation::Rerank, &search_billed_tokens_stated).unwrap();
        assert_eq!(usage.search_units_micro, Some(1_000_000));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
        // Zero billed tokens beside a search unit is the
        // same search-unit bill spelled out: the unit
        // component prices, not a priced zero.
        let zero_plus_search = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {"billed_units": {
                "search_units": 1, "input_tokens": 0, "output_tokens": 0
            }}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &zero_plus_search).unwrap();
        assert_eq!(usage.search_units_micro, Some(1_000_000));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
        // The meta shape is rerank-only: a chat body carrying
        // it gains no usage from it.
        assert!(extract_usage_for(UpstreamOperation::Chat, &billed).is_none());
        // A stated nonzero `usage` object still wins over
        // `meta`.
        let both = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "usage": {"prompt_tokens": 5, "total_tokens": 5},
            "meta": {"billed_units": {"input_tokens": 40}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &both).unwrap();
        assert_eq!(usage.prompt_tokens, 5);
        // Wave 53 audit: an explicit-zero `usage` object is
        // a placeholder spelling, not a bill — it must not
        // override the authoritative `meta.billed_units`.
        let zero_usage = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
            "meta": {"billed_units": {"input_tokens": 40, "output_tokens": 2}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &zero_usage).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
        // Explicit zero beside a search-only bill: the bill
        // is authoritative and its unit component extracts.
        let zero_search = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "usage": {"prompt_tokens": 0, "total_tokens": 0},
            "meta": {"billed_units": {"search_units": 1}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &zero_search).unwrap();
        assert_eq!(usage.search_units_micro, Some(1_000_000));
        // Wave 54 audit: a nonzero top-level `usage` beside
        // a `meta.billed_units.search_units` bill is a mixed
        // bill — both components extract and sum, never
        // usage tokens alone. Cache-only usage (zero
        // prompt/completion but stated cache tokens) is the
        // same mixed bill.
        for usage in [
            serde_json::json!({"prompt_tokens": 40, "completion_tokens": 2}),
            serde_json::json!({
                "prompt_tokens": 0, "completion_tokens": 0,
                "cache_read_input_tokens": 40
            }),
            serde_json::json!({
                "prompt_tokens": 0, "completion_tokens": 0,
                "cache_creation_input_tokens": 40
            }),
        ] {
            let mixed_usage = serde_json::json!({
                "results": [{"index": 0, "relevance_score": 0.9}],
                "usage": usage,
                "meta": {"billed_units": {"search_units": 1}}
            });
            let usage = extract_usage_for(UpstreamOperation::Rerank, &mixed_usage)
                .unwrap_or_else(|| panic!("mixed usage+search bill extracts: {mixed_usage}"));
            assert_eq!(usage.search_units_micro, Some(1_000_000), "{mixed_usage}");
        }
        // Float and string spellings of `search_units` are
        // the same search bill, fractional included: `1.0` /
        // `0.5` / `"1"` / `" 2 "` beside billed tokens
        // extract at micro-unit scale. A stated zero in
        // either spelling is no search charge and prices the
        // tokens.
        for (search, micro) in [
            (serde_json::json!(1.0), 1_000_000),
            (serde_json::json!(0.5), 500_000),
            (serde_json::json!("1"), 1_000_000),
            (serde_json::json!(" 2 "), 2_000_000),
        ] {
            let spelled = serde_json::json!({
                "results": [{"index": 0, "relevance_score": 0.9}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 2},
                "meta": {"billed_units": {
                    "search_units": search,
                    "input_tokens": 40, "output_tokens": 2
                }}
            });
            let usage = extract_usage_for(UpstreamOperation::Rerank, &spelled)
                .unwrap_or_else(|| panic!("search_units spelling {search} extracts"));
            assert_eq!(usage.search_units_micro, Some(micro), "{search}");
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
        }
        for search in [serde_json::json!(0.0), serde_json::json!("0")] {
            let zero_search_spelled = serde_json::json!({
                "results": [{"index": 0, "relevance_score": 0.9}],
                "meta": {"billed_units": {
                    "search_units": search,
                    "input_tokens": 40, "output_tokens": 2
                }}
            });
            let usage = extract_usage_for(UpstreamOperation::Rerank, &zero_search_spelled).unwrap();
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
            assert_eq!(usage.search_units_micro, Some(0), "stated zero quantity");
        }
        // Wave 54 audit: explicit-zero `usage` beside
        // `meta.tokens` (no `billed_units`) is the same
        // placeholder spelling — the stated meta tokens
        // price, not a priced $0.
        let zero_usage_tokens = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
            "meta": {"tokens": {"input_tokens": 12, "output_tokens": 3}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &zero_usage_tokens).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (12, 3));
    }

    #[test]
    fn rerank_empty_billed_units_does_not_shadow_meta_tokens() {
        // Wave 62 audit: a `meta.billed_units` that states
        // nothing — `null`, `{}`, or every billable field
        // `null` — is not an authoritative bill, yet its mere
        // presence shadowed the stated `meta.tokens` counts
        // and the row priced as no usage at all. It is
        // authoritative only when it states at least one of
        // `input_tokens` / `output_tokens` / `search_units`
        // non-null; a stated search-unit bill still
        // suppresses the raw token counts beside it.
        for billed in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({
                "input_tokens": null,
                "output_tokens": null,
                "search_units": null
            }),
            serde_json::json!({"search_units": null}),
        ] {
            let body = serde_json::json!({
                "results": [{"index": 0, "relevance_score": 0.9}],
                "meta": {
                    "billed_units": billed,
                    "tokens": {"input_tokens": 40, "output_tokens": 2}
                }
            });
            let usage = extract_usage_for(UpstreamOperation::Rerank, &body)
                .unwrap_or_else(|| panic!("meta.tokens prices beside {billed}"));
            assert_eq!(
                (usage.prompt_tokens, usage.completion_tokens),
                (40, 2),
                "{billed}"
            );
            assert!(!usage.estimated, "{billed}");
            // The explicit-zero `usage` placeholder beside
            // the same shapes: the meta tokens price, not a
            // priced $0 (the zero-usage gate must not treat
            // an empty billed_units as the authoritative
            // statement either).
            let body = serde_json::json!({
                "results": [{"index": 0, "relevance_score": 0.9}],
                "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
                "meta": {
                    "billed_units": billed,
                    "tokens": {"input_tokens": 40, "output_tokens": 2}
                }
            });
            let usage = extract_usage_for(UpstreamOperation::Rerank, &body)
                .unwrap_or_else(|| panic!("meta.tokens prices beside zero usage + {billed}"));
            assert_eq!(
                (usage.prompt_tokens, usage.completion_tokens),
                (40, 2),
                "zero usage + {billed}"
            );
        }
        // Guard: a stated search-unit bill is authoritative
        // and still suppresses `meta.tokens`.
        let body = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "meta": {
                "billed_units": {"search_units": 1},
                "tokens": {"input_tokens": 40, "output_tokens": 2}
            }
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &body).unwrap();
        assert_eq!(usage.search_units_micro, Some(1_000_000));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
        assert!(usage.estimated, "token counts unreported");
        // Explicit zero with an empty billed_units and no
        // meta tokens: the stated zero stands as reported,
        // never swallowed into no-usage.
        let body = serde_json::json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
            "meta": {"billed_units": {}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &body).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
        assert!(!usage.estimated, "stated zero is reported");
    }

    #[test]
    fn unit_quantities_extract_from_side_answers() {
        // Wave 58 batch B: images price the returned data[]
        // length; transcription prices stated usage.seconds
        // (millis internally, string spelling included);
        // rerank also reads usage.search_units. Unreadable
        // stated quantities make the whole bill unpriced
        // (None), never a tokens-only figure.
        let images = serde_json::json!({
            "created": 1,
            "data": [{"b64_json": "aa"}, {"url": "https://x.test/i.png"}]
        });
        for op in [
            UpstreamOperation::ImagesGenerations,
            UpstreamOperation::ImagesEdits,
        ] {
            let usage = extract_usage_for(op, &images).unwrap();
            assert_eq!(usage.images_returned, Some(2), "{op:?}");
            assert!(usage.estimated, "no token usage stated");
        }
        // Token usage beside returned images: both extract.
        let mixed = serde_json::json!({
            "data": [{"b64_json": "aa"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let usage = extract_usage_for(UpstreamOperation::ImagesGenerations, &mixed).unwrap();
        assert_eq!(usage.images_returned, Some(1));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (10, 5));
        assert!(!usage.estimated);
        // No data array: quantity absent, not zero.
        let usage = extract_usage_for(
            UpstreamOperation::ImagesGenerations,
            &serde_json::json!({"usage": {"input_tokens": 10}}),
        )
        .unwrap();
        assert_eq!(usage.images_returned, None);

        for (seconds, millis) in [
            (serde_json::json!(12.5), 12_500),
            (serde_json::json!(7), 7_000),
            (serde_json::json!("2.25"), 2_250),
            (serde_json::json!(0), 0),
        ] {
            let body = serde_json::json!({
                "text": "hi",
                "usage": {"type": "duration", "seconds": seconds}
            });
            let usage = extract_usage_for(UpstreamOperation::AudioTranscriptions, &body).unwrap();
            assert_eq!(usage.transcription_millis, Some(millis), "{seconds}");
        }
        // Mixed duration + tokens extract together.
        let body = serde_json::json!({
            "text": "hi",
            "usage": {"seconds": 10, "input_tokens": 40, "output_tokens": 2}
        });
        let usage = extract_usage_for(UpstreamOperation::AudioTranslations, &body).unwrap();
        assert_eq!(usage.transcription_millis, Some(10_000));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
        // Unreadable stated seconds: readable tokens kept,
        // flagged unreadable so the row books unpriced
        // (wave 88 batch C).
        for seconds in [
            serde_json::json!(-3),
            serde_json::json!("soon"),
            serde_json::json!(true),
        ] {
            let body = serde_json::json!({
                "text": "hi",
                "usage": {"seconds": seconds, "input_tokens": 40}
            });
            let usage = extract_usage_for(UpstreamOperation::AudioTranscriptions, &body)
                .expect("readable tokens kept");
            assert_eq!(usage.prompt_tokens, 40, "seconds {seconds}");
            assert!(
                usage.estimated && usage.unreadable,
                "seconds {seconds} unpriced: {usage:?}"
            );
        }
        // usage.search_units spelling (no meta bill).
        let body = serde_json::json!({
            "results": [{"index": 0}],
            "usage": {"search_units": 0.25, "prompt_tokens": 40}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &body).unwrap();
        assert_eq!(usage.search_units_micro, Some(250_000));
        assert_eq!(usage.prompt_tokens, 40);
        // Wave 61 audit: a `null` billed search_units states
        // nothing (the parse rule everywhere else), so it
        // must not shadow a stated `usage.search_units`
        // bill — the quantity read absent and the unit
        // charge dropped from a token-priced row.
        let body = serde_json::json!({
            "results": [{"index": 0}],
            "usage": {"search_units": 2, "prompt_tokens": 40},
            "meta": {"billed_units": {"search_units": null, "input_tokens": 40}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &body).unwrap();
        assert_eq!(usage.search_units_micro, Some(2_000_000));
        // Unreadable search units beside readable tokens:
        // tokens kept, flagged unreadable/unpriced (wave 88
        // batch C; previously discarded whole).
        let body = serde_json::json!({
            "results": [{"index": 0}],
            "usage": {"prompt_tokens": 40},
            "meta": {"billed_units": {"search_units": "many", "input_tokens": 40}}
        });
        let usage =
            extract_usage_for(UpstreamOperation::Rerank, &body).expect("readable tokens kept");
        assert_eq!(usage.prompt_tokens, 40);
        assert!(usage.estimated && usage.unreadable, "{usage:?}");
        // Chat never gains a unit quantity from these shapes.
        assert!(extract_usage_for(UpstreamOperation::Chat, &images).is_none());
    }

    #[test]
    fn rerank_stated_token_float_or_string_spelling_is_unpriced() {
        // Wave 55 audit R1: a stated token field in a float
        // or string spelling (`40.0`, `"40"`) read as
        // unstated through `as_u64`, so the other side priced
        // alone and the stated side silently became zero.
        // Mirror the `search_units` rule: a stated bill that
        // cannot be read as a plain count is unpriced, never
        // zero; only a provably-zero spelling is zero.
        for spelled in [
            serde_json::json!(40.0),
            serde_json::json!(40.5),
            serde_json::json!("40"),
            serde_json::json!(-40),
            serde_json::json!(true),
        ] {
            for body in [
                serde_json::json!({
                    "results": [{"index": 0}],
                    "meta": {"billed_units": {
                        "input_tokens": spelled, "output_tokens": 2
                    }}
                }),
                serde_json::json!({
                    "results": [{"index": 0}],
                    "meta": {"tokens": {
                        "input_tokens": 40, "output_tokens": spelled
                    }}
                }),
                serde_json::json!({
                    "results": [{"index": 0}],
                    "usage": {"prompt_tokens": spelled, "completion_tokens": 2}
                }),
                serde_json::json!({
                    "results": [{"index": 0}],
                    "usage": {"prompt_tokens": 40, "total_tokens": spelled}
                }),
            ] {
                let usage = extract_usage_for(UpstreamOperation::Rerank, &body)
                    .expect("readable side kept, flagged");
                assert!(
                    usage.estimated && usage.unreadable,
                    "spelling {spelled} unpriced: {body} -> {usage:?}"
                );
            }
        }
        // Provably-zero spellings are zero, like search_units:
        // the readable side still prices.
        for zero in [serde_json::json!(0.0), serde_json::json!("0")] {
            let body = serde_json::json!({
                "results": [{"index": 0}],
                "meta": {"billed_units": {
                    "input_tokens": zero, "output_tokens": 2
                }}
            });
            let usage = extract_usage_for(UpstreamOperation::Rerank, &body).unwrap();
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 2));
        }
        // Null is unstated, not a bill.
        let body = serde_json::json!({
            "results": [{"index": 0}],
            "meta": {"billed_units": {"input_tokens": null, "output_tokens": 2}}
        });
        let usage = extract_usage_for(UpstreamOperation::Rerank, &body).unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 2));
    }

    #[test]
    fn side_usage_total_tokens_derives_missing_side() {
        // Wave 52 audit: a side operation stating one side
        // plus `total_tokens` states the other side by
        // subtraction (saturating); a total alone stays
        // prompt-side; chat keeps its prompt/completion-only
        // reading (no derivation).
        let case = |op, usage: serde_json::Value| {
            extract_usage_for(op, &serde_json::json!({"usage": usage}))
                .map(|u| (u.prompt_tokens, u.completion_tokens))
        };
        assert_eq!(
            case(
                UpstreamOperation::Embeddings,
                serde_json::json!({"prompt_tokens": 10, "total_tokens": 15})
            ),
            Some((10, 5))
        );
        assert_eq!(
            case(
                UpstreamOperation::Embeddings,
                serde_json::json!({"output_tokens": 5, "total_tokens": 15})
            ),
            Some((10, 5))
        );
        assert_eq!(
            case(
                UpstreamOperation::Embeddings,
                serde_json::json!({"total_tokens": 15})
            ),
            Some((15, 0))
        );
        assert_eq!(
            case(
                UpstreamOperation::Embeddings,
                serde_json::json!({"prompt_tokens": 20, "total_tokens": 15})
            ),
            Some((20, 0)),
            "inconsistent total saturates, never wraps"
        );
        assert_eq!(
            case(
                UpstreamOperation::Chat,
                serde_json::json!({"prompt_tokens": 10, "total_tokens": 15})
            ),
            Some((10, 0)),
            "chat does not derive"
        );
    }

    #[test]
    fn unreadable_stated_usage_tokens_unpriced_for_every_operation() {
        // Wave 56 audit: wave 55 fixed the stated-but-
        // unreadable token spelling for rerank only; every
        // other operation still read it through `as_u64` as
        // unstated and priced the readable side with the
        // stated side zeroed. The honesty rule is the
        // extractor's, not rerank's: chat and every side
        // operation alike.
        let ops = [
            UpstreamOperation::Chat,
            UpstreamOperation::Embeddings,
            UpstreamOperation::Moderations,
            UpstreamOperation::AudioSpeech,
            UpstreamOperation::AudioTranscriptions,
            UpstreamOperation::AudioTranslations,
            UpstreamOperation::ImagesGenerations,
            UpstreamOperation::ImagesEdits,
        ];
        for spelled in [
            serde_json::json!(40.0),
            serde_json::json!(40.5),
            serde_json::json!("40"),
            serde_json::json!(-40),
            serde_json::json!(true),
        ] {
            for usage in [
                serde_json::json!({"prompt_tokens": spelled, "completion_tokens": 2}),
                serde_json::json!({"input_tokens": 40, "output_tokens": spelled}),
                serde_json::json!({"prompt_tokens": 40, "total_tokens": spelled}),
                serde_json::json!({
                    "prompt_tokens": 40, "completion_tokens": 2,
                    "cache_read_input_tokens": spelled
                }),
                serde_json::json!({
                    "prompt_tokens": 40, "completion_tokens": 2,
                    "prompt_tokens_details": {"cached_tokens": spelled}
                }),
            ] {
                for op in ops {
                    let booked = extract_usage_for(op, &serde_json::json!({"usage": usage}))
                        .expect("readable side kept, flagged");
                    assert!(
                        booked.estimated && booked.unreadable,
                        "{op:?} spelling {spelled} unpriced: {usage} -> {booked:?}"
                    );
                }
            }
        }
        // Provably-zero spellings are zero on every operation:
        // the readable side still prices, the zero side is a
        // stated zero, not an invented one.
        for zero in [serde_json::json!(0.0), serde_json::json!("0")] {
            for op in ops {
                let body = serde_json::json!({"usage": {
                    "prompt_tokens": zero, "completion_tokens": 2
                }});
                let usage = extract_usage_for(op, &body)
                    .unwrap_or_else(|| panic!("{op:?} zero spelling prices"));
                assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 2));
            }
        }
        // Null states nothing, and a plain readable bill is
        // untouched on chat and side operations alike.
        for op in ops {
            let body = serde_json::json!({"usage": {
                "prompt_tokens": null, "completion_tokens": 2
            }});
            let usage = extract_usage_for(op, &body).unwrap();
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 2));
            let body = serde_json::json!({"usage": {
                "prompt_tokens": 40, "completion_tokens": 2, "total_tokens": 42
            }});
            let usage = extract_usage_for(op, &body).unwrap();
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 2));
        }
    }

    #[test]
    fn partial_chat_usage_books_unpriced_not_reported_zero() {
        // Wave 79 audit: a chat bill stating only one side
        // booked the missing side as reported 0 and priced
        // the readable side alone. The stated side is kept
        // for display, but the row is estimated/unreadable
        // so storage books it unpriced, never a priced
        // partial. Side operations keep their one-sided
        // vocabulary (an embeddings prompt bill is whole).
        for usage in [
            serde_json::json!({"prompt_tokens": 40}),
            serde_json::json!({"completion_tokens": 2}),
            serde_json::json!({"prompt_tokens": null, "completion_tokens": 2}),
            serde_json::json!({"input_tokens": 40}),
        ] {
            let booked = extract_usage_for(
                UpstreamOperation::Chat,
                &serde_json::json!({"usage": usage}),
            )
            .expect("stated side kept");
            assert!(booked.estimated, "{usage}: {booked:?}");
            assert!(booked.unreadable, "{usage}: {booked:?}");
        }
        let whole = extract_usage_for(
            UpstreamOperation::Chat,
            &serde_json::json!({"usage": {"prompt_tokens": 40, "completion_tokens": 0}}),
        )
        .unwrap();
        assert!(!whole.estimated && !whole.unreadable, "{whole:?}");
        let side = extract_usage_for(
            UpstreamOperation::Embeddings,
            &serde_json::json!({"usage": {"prompt_tokens": 40}}),
        )
        .unwrap();
        assert!(!side.estimated && !side.unreadable, "{side:?}");
    }

    #[test]
    fn absurd_usage_magnitude_books_unreadable_unpriced_wave82() {
        // Wave 82 batch C: a token field above the sanity
        // bound (u32::MAX: the largest count the u32 usage
        // record can state exactly) saturated to u32::MAX
        // with estimated=false and booked priced at that
        // fabrication. Keep the capped display, flag
        // estimated + unreadable like a partial bill, so
        // storage books the row unpriced. Cache sides and
        // unit quantities follow the same rule at their
        // caps; a large-but-sane bill still prices.
        let absurd = extract_usage_for(
            UpstreamOperation::Chat,
            &serde_json::json!({"usage": {
                "prompt_tokens": 1_000_000_000_000_000_000u64,
                "completion_tokens": 1_000_000_000_000_000_000u64
            }}),
        )
        .expect("capped display kept");
        assert_eq!(absurd.prompt_tokens, u32::MAX);
        assert_eq!(absurd.completion_tokens, u32::MAX);
        assert!(absurd.estimated && absurd.unreadable, "{absurd:?}");

        // Cache sides: either cache count above the bound
        // poisons the bill the same way.
        for usage in [
            serde_json::json!({
                "prompt_tokens": 40, "completion_tokens": 2,
                "cache_read_input_tokens": 1_000_000_000_000_000_000u64
            }),
            serde_json::json!({
                "input_tokens": 40, "output_tokens": 2,
                "cache_creation_input_tokens": 1_000_000_000_000_000_000u64
            }),
        ] {
            let booked = extract_usage_for(
                UpstreamOperation::Chat,
                &serde_json::json!({"usage": usage}),
            )
            .expect("capped display kept");
            assert!(booked.estimated && booked.unreadable, "{usage}: {booked:?}");
        }

        // Rerank meta tokens are a token bill too.
        let rerank = extract_usage_for(
            UpstreamOperation::Rerank,
            &serde_json::json!({"meta": {"billed_units": {
                "input_tokens": 1_000_000_000_000_000_000u64,
                "output_tokens": 2
            }}}),
        )
        .expect("capped display kept");
        assert_eq!(rerank.prompt_tokens, u32::MAX);
        assert!(rerank.estimated && rerank.unreadable, "{rerank:?}");

        // Unit quantities above their caps: capped display,
        // unreadable whole (never priced at the clamp).
        let seconds = extract_usage_for(
            UpstreamOperation::AudioTranscriptions,
            &serde_json::json!({"usage": {"seconds": 1e18}}),
        )
        .expect("capped display kept");
        assert!(seconds.transcription_millis.is_some(), "{seconds:?}");
        assert!(seconds.estimated && seconds.unreadable, "{seconds:?}");
        let search = extract_usage_for(
            UpstreamOperation::Rerank,
            &serde_json::json!({"meta": {"billed_units": {
                "search_units": 1e18
            }}}),
        )
        .expect("capped display kept");
        assert!(search.search_units_micro.is_some(), "{search:?}");
        assert!(search.estimated && search.unreadable, "{search:?}");

        // Large but sane: 2M tokens a side prices as reported.
        let sane = extract_usage_for(
            UpstreamOperation::Chat,
            &serde_json::json!({"usage": {
                "prompt_tokens": 2_000_000, "completion_tokens": 2_000_000
            }}),
        )
        .unwrap();
        assert_eq!(
            (sane.prompt_tokens, sane.completion_tokens),
            (2_000_000, 2_000_000)
        );
        assert!(!sane.estimated && !sane.unreadable, "{sane:?}");
    }

    #[test]
    fn unreadable_usage_keeps_readable_side_and_unit_quantity_wave88() {
        // Wave 88 batch C: a stated-but-unreadable token
        // side discarded the whole extraction, including
        // the readable side and the returned-image
        // quantity. Keep both, flag unreadable so the row
        // books unpriced, never priced on the partial.
        let images = extract_usage_for(
            UpstreamOperation::ImagesGenerations,
            &serde_json::json!({
                "data": [{"url": "https://example.invalid/a.png"},
                         {"url": "https://example.invalid/b.png"}],
                "usage": {"input_tokens": "40", "output_tokens": 5}
            }),
        )
        .expect("readable side + image quantity kept");
        assert_eq!(images.images_returned, Some(2), "{images:?}");
        assert_eq!(images.completion_tokens, 5, "{images:?}");
        assert!(images.estimated && images.unreadable, "{images:?}");

        let chat = extract_usage_for(
            UpstreamOperation::Chat,
            &serde_json::json!({"usage": {
                "prompt_tokens": 40, "completion_tokens": "5"
            }}),
        )
        .expect("readable prompt side kept");
        assert_eq!(chat.prompt_tokens, 40, "{chat:?}");
        assert!(chat.estimated && chat.unreadable, "{chat:?}");

        // Unreadable unit quantity beside a readable token
        // bill: tokens kept, row unreadable/unpriced.
        let rerank = extract_usage_for(
            UpstreamOperation::Rerank,
            &serde_json::json!({
                "results": [{"index": 0}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 2,
                          "search_units": "many"}
            }),
        )
        .expect("readable token bill kept");
        assert_eq!((rerank.prompt_tokens, rerank.completion_tokens), (40, 2));
        assert!(rerank.estimated && rerank.unreadable, "{rerank:?}");
    }

    #[test]
    fn usable_side_json_requires_real_image_and_translation_payload() {
        // Wave 58 audit: the side usable gate accepted
        // `data: [{}]` (no image at all) for generations /
        // edits and `segments: []` / `[{}]` (no text) for
        // translations, booking a fabricated empty success
        // instead of failing over.
        for operation in [
            UpstreamOperation::ImagesGenerations,
            UpstreamOperation::ImagesEdits,
        ] {
            for body in [
                serde_json::json!({"data": []}),
                serde_json::json!({"data": [{}]}),
                serde_json::json!({"data": [{"b64_json": ""}]}),
                serde_json::json!({"data": [{"b64_json": "  "}]}),
                serde_json::json!({"data": [{"url": ""}]}),
                serde_json::json!({"data": [{"url": null}, {"revised_prompt": "x"}]}),
                serde_json::json!({"data": [{"b64_json": 42}]}),
            ] {
                assert!(
                    !usable_side_json(operation, &serde_json::json!({}), None, &body),
                    "{operation:?} {body}"
                );
            }
            for body in [
                serde_json::json!({"data": [{"b64_json": "QUJD"}]}),
                serde_json::json!({"data": [{"url": "https://example.test/i.png"}]}),
                serde_json::json!({"data": [
                    {"url": "https://example.test/i.png"},
                    {"b64_json": "QUJD"}
                ]}),
            ] {
                // n=2: one image is short-n policy, two exact.
                assert!(
                    usable_side_json(operation, &serde_json::json!({"n": 2}), None, &body),
                    "{operation:?} {body}"
                );
            }
            // Wave 60 audit: every entry must be usable, not
            // just one — image pricing counts every `data[]`
            // entry, so a junk entry beside a real image was
            // billed as a returned image.
            for body in [
                serde_json::json!({"data": [{}, {"url": "https://example.test/i.png"}]}),
                serde_json::json!({"data": [{"url": "https://example.test/i.png"}, null]}),
            ] {
                assert!(
                    !usable_side_json(operation, &serde_json::json!({}), None, &body),
                    "{operation:?} {body}"
                );
            }
        }
        for operation in [
            UpstreamOperation::AudioTranslations,
            UpstreamOperation::AudioTranscriptions,
        ] {
            for body in [
                serde_json::json!({"segments": []}),
                serde_json::json!({"segments": [{}]}),
                serde_json::json!({"segments": [{"text": ""}]}),
                serde_json::json!({"segments": [{"text": "  "}, {"start": 0.0}]}),
                serde_json::json!({"language": "en", "duration": 1.0}),
                // Wave 60 audit: a junk segment beside real
                // text/segments fails the whole answer.
                serde_json::json!({"text": "hello", "segments": [{}]}),
                serde_json::json!({"segments": [{"text": "hello"}, null]}),
            ] {
                assert!(
                    !usable_side_json(operation, &serde_json::json!({}), None, &body),
                    "{operation:?} {body}"
                );
            }
            for body in [
                serde_json::json!({"text": "hello"}),
                // Empty text is silence, stated: still usable.
                serde_json::json!({"text": ""}),
                serde_json::json!({"segments": [{"text": "hello"}]}),
                serde_json::json!({"segments": [{"text": "hello"}, {"text": ""}]}),
                serde_json::json!({"text": "", "segments": []}),
            ] {
                assert!(
                    usable_side_json(operation, &serde_json::json!({}), None, &body),
                    "{operation:?} {body}"
                );
            }
        }
        // Wave 59 audit: embeddings/rerank/moderations junk
        // entries are not usable payload either.
        for body in [
            serde_json::json!({"data": []}),
            serde_json::json!({"data": [{}]}),
            serde_json::json!({"data": [{"embedding": []}]}),
            serde_json::json!({"data": [{"embedding": ["x"]}]}),
            serde_json::json!({"data": [{"embedding": ""}]}),
            serde_json::json!({"data": [null]}),
        ] {
            assert!(
                !usable_side_json(
                    UpstreamOperation::Embeddings,
                    &serde_json::json!({"input": "x"}),
                    None,
                    &body
                ),
                "{body}"
            );
        }
        for body in [
            serde_json::json!({"data": [{"index": 0, "embedding": [0.0]}]}),
            serde_json::json!({"data": [{"index": 0, "embedding": "QUJD"}]}),
        ] {
            assert!(
                usable_side_json(
                    UpstreamOperation::Embeddings,
                    &serde_json::json!({"input": "x"}),
                    None,
                    &body
                ),
                "{body}"
            );
        }
        // Wave 60 audit: a junk entry beside a real one
        // fails the whole answer (every entry usable).
        assert!(!usable_side_json(
            UpstreamOperation::Embeddings,
            &serde_json::json!({"input": ["x", "y"]}),
            None,
            &serde_json::json!({"data": [
                {"index": 0, "embedding": [0.0]}, {}
            ]})
        ));
        for body in [
            serde_json::json!({"results": []}),
            serde_json::json!({"results": [{}]}),
            serde_json::json!({"results": [{"index": 0}]}),
            serde_json::json!({"results": [{"relevance_score": 0.5}]}),
            serde_json::json!({"data": [null]}),
            // Wave 60 audit: every entry usable, and the
            // index is a non-negative integer (`as_u64`),
            // never a float/negative/string a client cannot
            // correlate to a document.
            serde_json::json!({"results": [
                {"index": 0, "relevance_score": 0.5}, {}
            ]}),
            serde_json::json!({"results": [{"index": 0.5, "relevance_score": 0.5}]}),
            serde_json::json!({"results": [{"index": -1, "relevance_score": 0.5}]}),
            serde_json::json!({"results": [{"index": "0", "relevance_score": 0.5}]}),
        ] {
            assert!(
                !usable_side_json(
                    UpstreamOperation::Rerank,
                    &serde_json::json!({"documents": ["a", "b"]}),
                    None,
                    &body
                ),
                "{body}"
            );
        }
        for body in [
            serde_json::json!({"results": [{"index": 0, "relevance_score": 0.5}]}),
            serde_json::json!({"data": [{"index": 1, "score": 0.25}]}),
        ] {
            assert!(
                usable_side_json(
                    UpstreamOperation::Rerank,
                    &serde_json::json!({"documents": ["a", "b"]}),
                    None,
                    &body
                ),
                "{body}"
            );
        }
        for body in [
            serde_json::json!({"results": []}),
            serde_json::json!({"results": [{}]}),
            serde_json::json!({"results": [null]}),
            serde_json::json!({"results": [{"flagged": "yes"}]}),
        ] {
            assert!(
                !usable_side_json(
                    UpstreamOperation::Moderations,
                    &serde_json::json!({"input": "x"}),
                    None,
                    &body
                ),
                "{body}"
            );
        }
        assert!(usable_side_json(
            UpstreamOperation::Moderations,
            &serde_json::json!({"input": "x"}),
            None,
            &serde_json::json!({"results": [{"flagged": false}]})
        ));
        // Wave 60 audit: junk beside a real moderation
        // result fails the whole answer.
        assert!(!usable_side_json(
            UpstreamOperation::Moderations,
            &serde_json::json!({"input": ["x", "y"]}),
            None,
            &serde_json::json!({"results": [{"flagged": false}, null]})
        ));
    }

    #[test]
    fn side_cardinality_and_binary_content_type_wave79() {
        // Wave 79 batch B: counts/indexes against the
        // request, and explicit HTML/non-audio binary
        // answers, were booked as success.
        let emb = |request: serde_json::Value, body: serde_json::Value| {
            usable_side_json(UpstreamOperation::Embeddings, &request, None, &body)
        };
        let two = serde_json::json!({"input": ["a", "b"]});
        assert!(emb(
            two.clone(),
            serde_json::json!({"data": [
                {"index": 1, "embedding": [0.2]},
                {"index": 0, "embedding": [0.1]}
            ]})
        ));
        for body in [
            // Short, long, duplicate index, out-of-range
            // index, missing index.
            serde_json::json!({"data": [{"index": 0, "embedding": [0.1]}]}),
            serde_json::json!({"data": [
                {"index": 0, "embedding": [0.1]},
                {"index": 1, "embedding": [0.2]},
                {"index": 2, "embedding": [0.3]}
            ]}),
            serde_json::json!({"data": [
                {"index": 0, "embedding": [0.1]},
                {"index": 0, "embedding": [0.2]}
            ]}),
            serde_json::json!({"data": [
                {"index": 0, "embedding": [0.1]},
                {"index": 2, "embedding": [0.2]}
            ]}),
            serde_json::json!({"data": [
                {"embedding": [0.1]},
                {"index": 1, "embedding": [0.2]}
            ]}),
        ] {
            assert!(!emb(two.clone(), body.clone()), "{body}");
        }
        // Token-id shapes: one sequence is one input, an
        // array of sequences is one per sequence.
        assert!(emb(
            serde_json::json!({"input": [1, 2, 3]}),
            serde_json::json!({"data": [{"index": 0, "embedding": [0.1]}]})
        ));
        assert!(!emb(
            serde_json::json!({"input": [[1, 2], [3]]}),
            serde_json::json!({"data": [{"index": 0, "embedding": [0.1]}]})
        ));

        let moderation = |request: serde_json::Value, body: serde_json::Value| {
            usable_side_json(UpstreamOperation::Moderations, &request, None, &body)
        };
        assert!(moderation(
            serde_json::json!({"input": ["a", "b"]}),
            serde_json::json!({"results": [{"flagged": false}, {"flagged": true}]})
        ));
        assert!(!moderation(
            serde_json::json!({"input": ["a", "b"]}),
            serde_json::json!({"results": [{"flagged": false}]})
        ));
        // A multimodal part array is one input.
        assert!(moderation(
            serde_json::json!({"input": [
                {"type": "text", "text": "hi"},
                {"type": "image_url", "image_url": {"url": "https://x.test/i.png"}}
            ]}),
            serde_json::json!({"results": [{"flagged": false}]})
        ));
        // Stated moderation indexes must permute exactly.
        assert!(!moderation(
            serde_json::json!({"input": ["a", "b"]}),
            serde_json::json!({"results": [
                {"index": 0, "flagged": false},
                {"index": 0, "flagged": true}
            ]})
        ));

        let rerank = |body: serde_json::Value| {
            usable_side_json(
                UpstreamOperation::Rerank,
                &serde_json::json!({"documents": ["a", "b", "c"]}),
                None,
                &body,
            )
        };
        // top_n fewer than documents is fine.
        assert!(rerank(
            serde_json::json!({"results": [{"index": 2, "relevance_score": 0.9}]})
        ));
        for body in [
            serde_json::json!({"results": [
                {"index": 0, "relevance_score": 0.9},
                {"index": 0, "relevance_score": 0.1}
            ]}),
            serde_json::json!({"results": [{"index": 3, "relevance_score": 0.9}]}),
            serde_json::json!({"data": [{"index": 9, "score": 0.9}]}),
        ] {
            assert!(!rerank(body.clone()), "{body}");
        }

        // Binary content types: explicit HTML is
        // unusable; missing, octet-stream, and every
        // other stated type keep the old tolerance.
        for content_type in [
            Some("text/html"),
            Some("text/html; charset=utf-8"),
            Some("TEXT/HTML"),
            Some("application/xhtml+xml"),
        ] {
            assert!(
                !side_binary_content_type_usable(UpstreamOperation::AudioSpeech, content_type),
                "{content_type:?}"
            );
        }
        for content_type in [
            None,
            Some(""),
            Some("application/octet-stream"),
            Some("audio/mpeg"),
            Some("audio/wav"),
            Some("audio/L16"),
            Some("video/webm"),
            Some("text/plain"),
            Some("image/svg+xml"),
        ] {
            assert!(
                side_binary_content_type_usable(UpstreamOperation::AudioSpeech, content_type),
                "{content_type:?}"
            );
        }
        assert!(!side_binary_content_type_usable(
            UpstreamOperation::AudioTranscriptions,
            Some("text/html; charset=utf-8")
        ));
        for content_type in [None, Some("text/plain"), Some("text/vtt")] {
            assert!(
                side_binary_content_type_usable(
                    UpstreamOperation::AudioTranscriptions,
                    content_type
                ),
                "{content_type:?}"
            );
        }
    }

    #[test]
    fn embeddings_format_dimension_gate_wave89() {
        // Wave 89 batch A: the answer was judged shape-only
        // — a stated `float` could answer base64 (and the
        // reverse), stated `dimensions` bound nothing, and
        // ragged vector lengths passed.
        let emb = |request: serde_json::Value, body: serde_json::Value| {
            usable_side_json(UpstreamOperation::Embeddings, &request, None, &body)
        };
        let data = |embedding: serde_json::Value| serde_json::json!({"data": [{"index": 0, "embedding": embedding}]});
        // Stated float: numeric array only, length bound.
        let float2 = serde_json::json!({"input": "x", "encoding_format": "float",
                                        "dimensions": 2});
        assert!(emb(float2.clone(), data(serde_json::json!([0.1, 0.2]))));
        for body in [
            data(serde_json::json!([0.1])),
            data(serde_json::json!([0.1, 0.2, 0.3])),
            data(serde_json::json!("QUJDRA==")),
            data(serde_json::json!(["x", 0.2])),
        ] {
            assert!(!emb(float2.clone(), body.clone()), "{body}");
        }
        // Stated base64: string decoding to a whole number
        // of f32s, byte length bound by dimensions.
        let b64_2 = serde_json::json!({"input": "x", "encoding_format": "base64",
                                       "dimensions": 2});
        // 8 decoded bytes == 4 * 2.
        assert!(emb(b64_2.clone(), data(serde_json::json!("QUJDREVGR0g="))));
        for body in [
            data(serde_json::json!([0.1, 0.2])),
            // 4 decoded bytes: whole f32s, wrong count.
            data(serde_json::json!("QUJDRA==")),
            // 3 decoded bytes: not a whole f32 count.
            data(serde_json::json!("QUJD")),
            // Not base64 at all.
            data(serde_json::json!("not!base64")),
            data(serde_json::json!("QUJDRA")),
        ] {
            assert!(!emb(b64_2.clone(), body.clone()), "{body}");
        }
        // Stated base64 without dimensions: any whole-f32
        // length, uniform across entries.
        let b64 = serde_json::json!({"input": ["a", "b"], "encoding_format": "base64"});
        assert!(emb(
            b64.clone(),
            serde_json::json!({"data": [
                {"index": 0, "embedding": "QUJDRA=="},
                {"index": 1, "embedding": "RUVGRw=="}
            ]})
        ));
        assert!(!emb(
            b64,
            serde_json::json!({"data": [
                {"index": 0, "embedding": "QUJDRA=="},
                {"index": 1, "embedding": "QUJDREVGR0g="}
            ]})
        ));
        // Ragged float lengths reject even unstated.
        assert!(!emb(
            serde_json::json!({"input": ["a", "b"]}),
            serde_json::json!({"data": [
                {"index": 0, "embedding": [0.1]},
                {"index": 1, "embedding": [0.1, 0.2]}
            ]})
        ));
        // Unstated format/dimensions keep accepting either
        // shape (the pinned tolerance).
        for body in [
            data(serde_json::json!([0.1])),
            data(serde_json::json!("QUJD")),
        ] {
            assert!(
                emb(serde_json::json!({"input": "x"}), body.clone()),
                "{body}"
            );
        }
        // Dimensions alone bind either shape.
        let dims = serde_json::json!({"input": "x", "dimensions": 1});
        assert!(emb(dims.clone(), data(serde_json::json!("QUJDRA=="))));
        assert!(!emb(dims, data(serde_json::json!("QUJD"))));
    }

    #[test]
    fn encode_multipart_keeps_every_image_part_verbatim() {
        // Wave 55 batch B: image edits carry one or more
        // `image` / `image[]` parts plus an optional `mask`.
        // The duplicate-part locks cover only `model` and
        // `file`; every image part must survive re-encoding
        // byte-for-byte, in order, with its filename and
        // content type, while the model part rewrites.
        let part = |name: &str, filename: Option<&str>, data: &[u8]| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: Some("image/png".to_string()),
            data: data.to_vec(),
        };
        let parts = vec![
            part("image[]", Some("a.png"), b"PNG-A"),
            part("image[]", Some("b.png"), b"PNG-B"),
            part("image", Some("c.png"), b"PNG-C"),
            part("mask", Some("mask.png"), b"PNG-MASK"),
            MultipartPart {
                name: "prompt".to_string(),
                filename: None,
                content_type: None,
                data: b"make it blue".to_vec(),
            },
            MultipartPart {
                name: "model".to_string(),
                filename: None,
                content_type: None,
                data: b"client/model".to_vec(),
            },
        ];
        let (_content_type, bytes) = encode_multipart(&parts, "upstream/model");
        let text = String::from_utf8_lossy(&bytes);
        for needle in [
            "name=\"image[]\"; filename=\"a.png\"",
            "name=\"image[]\"; filename=\"b.png\"",
            "name=\"image\"; filename=\"c.png\"",
            "name=\"mask\"; filename=\"mask.png\"",
            "PNG-A",
            "PNG-B",
            "PNG-C",
            "PNG-MASK",
            "make it blue",
            "\r\n\r\nupstream/model\r\n",
        ] {
            assert!(text.contains(needle), "missing {needle}: {text}");
        }
        assert!(!text.contains("client/model"), "{text}");
        // Order preserved: a before b before c before mask.
        let pos = |needle: &str| text.find(needle).expect(needle);
        assert!(pos("PNG-A") < pos("PNG-B"));
        assert!(pos("PNG-B") < pos("PNG-C"));
        assert!(pos("PNG-C") < pos("PNG-MASK"));
    }

    #[test]
    fn encode_multipart_drops_duplicate_and_filename_model_parts() {
        let part = |name: &str, filename: Option<&str>, data: &str| MultipartPart {
            name: name.to_string(),
            filename: filename.map(str::to_string),
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let parts = vec![
            part("model", None, "client/model"),
            part("model", Some("m.txt"), "smuggled"),
            part("model", None, "second"),
            part("prompt", Some("p.txt"), "hello"),
            part("file", Some("a.mp3"), "BYTES"),
            // Wave 37 audit: a duplicate file part must not
            // forward (it rode guardrails-exempt as audio).
            part("file", Some("b.mp3"), "SMUGGLED-BYTES"),
            // Wave 57 audit: a router-internal marker part
            // must not forward either.
            part("_vibe_retry", None, "3"),
        ];
        let (_content_type, bytes) = encode_multipart(&parts, "upstream/model");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("upstream/model"), "{text}");
        assert!(!text.contains("client/model"), "{text}");
        assert!(!text.contains("smuggled"), "{text}");
        assert!(!text.contains("second"), "{text}");
        assert_eq!(text.matches("name=\"model\"").count(), 1, "{text}");
        assert!(text.contains("hello"), "{text}");
        assert!(text.contains("BYTES"), "{text}");
        assert!(!text.contains("SMUGGLED-BYTES"), "{text}");
        assert_eq!(text.matches("name=\"file\"").count(), 1, "{text}");
        assert!(!text.contains("_vibe_retry"), "{text}");
    }

    #[test]
    fn multipart_boundary_is_unpredictable_and_crafted_parts_cannot_force_rescans() {
        // Regression (wave 38 audit): the boundary was
        // `----vibe-router-{total}-{counter}`, so a part
        // embedding every upcoming candidate forced a full
        // rescan per guess. Embed thousands of old-style
        // candidates (for every plausible total/counter) and
        // assert the chosen boundary is none of them, carries
        // 128 hex bits, differs per encode, and does not occur
        // inside the crafted part.
        let mut crafted = String::new();
        for total in 0..64 {
            for counter in 0..256 {
                crafted.push_str(&format!("----vibe-router-{total}-{counter}\r\n"));
            }
        }
        // Totals near the real payload length too.
        for counter in 0..4096 {
            crafted.push_str(&format!("----vibe-router-{}-{counter}\r\n", crafted.len()));
        }
        let parts = vec![MultipartPart {
            name: "file".to_string(),
            filename: Some("a.mp3".to_string()),
            content_type: None,
            data: crafted.clone().into_bytes(),
        }];
        let boundary_of = |content_type: &str| {
            content_type
                .strip_prefix("multipart/form-data; boundary=")
                .expect("boundary parameter")
                .to_string()
        };
        let (content_type, bytes) = encode_multipart(&parts, "upstream/model");
        let boundary = boundary_of(&content_type);
        let hex = boundary
            .strip_prefix("----vibe-router-")
            .expect("boundary prefix");
        assert_eq!(hex.len(), 32, "128-bit boundary: {boundary}");
        assert!(
            hex.chars().all(|c| c.is_ascii_hexdigit()),
            "hex boundary: {boundary}"
        );
        assert!(
            !crafted.contains(&boundary),
            "boundary must not be a crafted candidate"
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains(&format!("--{boundary}--\r\n")), "{boundary}");
        let (again, _) = encode_multipart(&parts, "upstream/model");
        assert_ne!(boundary_of(&again), boundary, "boundary differs per encode");
    }

    #[tokio::test]
    async fn forward_to_slow_client_is_bounded_by_total_deadline() {
        // Channel capacity 1, already full, receiver never reads:
        // the forward must give up at the deadline as a
        // TotalTimeout, not block the pump indefinitely.
        let (tx, _rx) = mpsc::channel::<StreamEvent>(1);
        tx.try_send(StreamEvent::Chunk("filler".into())).unwrap();
        let deadline = StreamDeadline::from_timeout(Some(Duration::from_millis(120)));
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            forward(&tx, "chunk".into(), deadline),
        )
        .await
        .expect("forward must not block past the deadline");
        assert!(matches!(result, Err(ForwardError::TotalTimeout)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn forward_after_deadline_does_not_deliver() {
        // Even with channel room, a chunk that becomes forwardable
        // only after the cap is cut, not delivered.
        let (tx, mut rx) = mpsc::channel::<StreamEvent>(4);
        let deadline = StreamDeadline::from_timeout(Some(Duration::from_millis(1)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let result = forward(&tx, "late".into(), deadline).await;
        assert!(matches!(result, Err(ForwardError::TotalTimeout)));
        assert!(rx.try_recv().is_err(), "late chunk must not be delivered");
    }

    #[tokio::test]
    async fn forward_without_deadline_keeps_unbounded_behaviour() {
        let (tx, mut rx) = mpsc::channel::<StreamEvent>(1);
        let deadline = StreamDeadline::from_timeout(None);
        assert!(forward(&tx, "chunk".into(), deadline).await.is_ok());
        assert!(matches!(rx.recv().await, Some(StreamEvent::Chunk(_))));
        // Receiver gone is Abandoned, never a timeout verdict.
        drop(rx);
        assert!(matches!(
            forward(&tx, "chunk".into(), deadline).await,
            Err(ForwardError::Abandoned)
        ));
    }

    #[test]
    fn proxy_client_cache_is_lru_bounded() {
        // Distinct proxy URLs (feed/operator-controlled) must not
        // retain a client pool each without bound.
        let upstream = HttpUpstream::new(Arc::new(Registry::from_config(
            &vibe_router_config::AppConfig::minimal(),
        )));
        for i in 0..(MAX_PROXY_CLIENTS + 10) {
            upstream.client_for_proxy(&format!("http://127.0.0.1:{}", 20000 + i));
        }
        {
            let cache = upstream.proxy_clients.lock();
            assert_eq!(cache.clients.len(), MAX_PROXY_CLIENTS);
            assert_eq!(cache.order.len(), MAX_PROXY_CLIENTS);
            assert!(
                !cache.clients.contains_key("http://127.0.0.1:20000"),
                "least recently used evicted"
            );
            assert!(
                cache.clients.contains_key(&format!(
                    "http://127.0.0.1:{}",
                    20000 + MAX_PROXY_CLIENTS + 9
                )),
                "most recent retained"
            );
        }
        // A hit refreshes recency: the oldest survivor survives the
        // next insert, the next-oldest goes instead.
        let oldest_survivor = format!("http://127.0.0.1:{}", 20000 + 10);
        let next_oldest = format!("http://127.0.0.1:{}", 20000 + 11);
        upstream.client_for_proxy(&oldest_survivor);
        upstream.client_for_proxy("http://127.0.0.1:29999");
        let cache = upstream.proxy_clients.lock();
        assert_eq!(cache.clients.len(), MAX_PROXY_CLIENTS);
        assert!(
            cache.clients.contains_key(&oldest_survivor),
            "hit refreshed"
        );
        assert!(!cache.clients.contains_key(&next_oldest), "LRU evicted");
    }

    fn verdict(format: WireFormat, frames: &[(Option<&str>, &str)]) -> StreamVerdict {
        // Mirror the pump: native terminal/error evidence,
        // usable judged on the converted chunks.
        let mut v = StreamVerdict::default();
        let mut converter = UpstreamStream::new(format, "m".to_string());
        for (event, data) in frames {
            v.observe(format, *event, data);
            for chunk in converter.push(data) {
                v.observe_converted(&chunk);
            }
        }
        v
    }

    #[test]
    fn terminal_only_stream_is_failure() {
        let mut v = StreamVerdict::default();
        v.observe(WireFormat::OpenAi, None, "[DONE]");
        assert!(v.is_failure(), "bare [DONE] delivered no completion");

        let mut v = StreamVerdict::default();
        v.observe(WireFormat::OpenAi, None, r#"{"type":"ping"}"#);
        v.observe(WireFormat::OpenAi, None, "[DONE]");
        assert!(v.is_failure(), "ping-only stream is not a success");

        let v = verdict(
            WireFormat::OpenAi,
            &[
                (None, r#"{"choices":[{"delta":{"content":"hi"}}]}"#),
                (None, "[DONE]"),
            ],
        );
        assert!(!v.is_failure());

        let mut v = StreamVerdict::default();
        v.observe(WireFormat::Anthropic, Some("message_stop"), "{}");
        assert!(v.is_failure(), "bare message_stop delivered no completion");
    }

    #[test]
    fn wave78_shapeless_error_divergence() {
        // Bare {"type":"error"} after content: fake success
        // before (and stream-cache eligible); the shared
        // predicate calls it the error it states.
        let v = verdict(
            WireFormat::OpenAi,
            &[
                (None, r#"{"choices":[{"delta":{"content":"hi"}}]}"#),
                (None, r#"{"type":"error"}"#),
                (None, "[DONE]"),
            ],
        );
        assert!(v.is_failure() && v.saw_error, "bare type:error must fail");
        assert_eq!(
            frame_terminal(WireFormat::OpenAi, None, r#"{"type":"error"}"#),
            FrameTerminal::Error
        );

        // Empty/false/blank error beside usable payload is
        // a success envelope (non-stream rule), not a
        // terminal stream failure.
        for chunk in [
            r#"{"error":false,"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            r#"{"error":{},"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            r#"{"error":"  ","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ] {
            let v = verdict(WireFormat::OpenAi, &[(None, chunk), (None, "[DONE]")]);
            assert!(!v.is_failure(), "shapeless error beside content: {chunk}");
            assert_eq!(
                frame_terminal(WireFormat::OpenAi, None, chunk),
                FrameTerminal::None,
                "{chunk}"
            );
        }

        // Ollama: error object fails, blank-string error
        // beside content succeeds.
        let v = verdict(
            WireFormat::Ollama,
            &[
                (None, r#"{"message":{"content":"hi"},"done":false}"#),
                (None, r#"{"error":{"message":"boom","code":503}}"#),
            ],
        );
        assert!(v.is_failure() && v.saw_error, "ollama error object");
        assert_eq!(
            frame_terminal(WireFormat::Ollama, None, r#"{"error":{"message":"boom"}}"#),
            FrameTerminal::Error
        );
        let v = verdict(
            WireFormat::Ollama,
            &[(
                None,
                r#"{"error":"  ","message":{"content":"hi"},"done":true,"done_reason":"stop"}"#,
            )],
        );
        assert!(!v.is_failure(), "ollama blank error beside content");

        // Gemini block beside a usable candidate fails on
        // both paths (non-stream usable predicate included).
        let body: serde_json::Value = serde_json::from_str(
            r#"{"promptFeedback":{"blockReason":"SAFETY"},"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}]}"#,
        )
        .unwrap();
        assert!(!usable_json_completion(WireFormat::Gemini, &body, "m"));
        let v = verdict(
            WireFormat::Gemini,
            &[(
                None,
                r#"{"promptFeedback":{"blockReason":"SAFETY"},"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}]}"#,
            )],
        );
        assert!(
            v.is_failure() && v.saw_error,
            "gemini block beside candidate"
        );
    }

    #[test]
    fn multi_choice_mixed_verdict_any_order_wave86() {
        // Wave 74 audit pinned any error finish as the
        // stream failure; wave 86 batch A aligns the
        // stream verdict with the non-streaming mixed
        // rule: a usable non-error choice succeeds in
        // any order, and only an all-error stream (or a
        // top-level error) fails. The error finish is
        // still recorded as stated.
        for finish in [
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"},{"index":1,"delta":{},"finish_reason":"error"}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"},{"index":1,"delta":{},"finish_reason":" error "}]}"#,
        ] {
            let v = verdict(
                WireFormat::OpenAi,
                &[
                    (
                        None,
                        r#"{"choices":[{"index":0,"delta":{"content":"a"}},{"index":1,"delta":{"content":"b"}}]}"#,
                    ),
                    (None, finish),
                    (None, "[DONE]"),
                ],
            );
            assert!(!v.is_failure(), "mixed good+error serves: {finish}");
            assert!(v.saw_error_finish, "{finish}");
            assert!(v.typed_error().is_none(), "{finish}");
        }
        // Error first, good sibling later: same verdict.
        let v = verdict(
            WireFormat::OpenAi,
            &[
                (
                    None,
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error"}}]}"#,
                ),
                (
                    None,
                    r#"{"choices":[{"index":1,"delta":{"content":"real"},"finish_reason":"stop"}]}"#,
                ),
                (None, "[DONE]"),
            ],
        );
        assert!(!v.is_failure() && v.typed_error().is_none());
        // All choices error: failure, typed as stated.
        let v = verdict(
            WireFormat::OpenAi,
            &[
                (
                    None,
                    r#"{"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","retry_after":120}}]}"#,
                ),
                (None, "[DONE]"),
            ],
        );
        assert!(v.is_failure() && v.saw_error_finish);
        assert_eq!(v.typed_error().map(|t| t.status), Some(429));
        // Top-level error beside good content still fails.
        let v = verdict(
            WireFormat::OpenAi,
            &[
                (
                    None,
                    r#"{"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"stop"}]}"#,
                ),
                (
                    None,
                    r#"{"error":{"message":"overloaded","type":"overloaded_error"}}"#,
                ),
                (None, "[DONE]"),
            ],
        );
        assert!(v.is_failure() && v.saw_error);
    }

    #[test]
    fn shapeless_openai_chunks_are_not_content() {
        // Envelope-only chunks used to count as content because the
        // choices array was non-empty: a shapeless stream booked a
        // health success, a 200 row, and a stream-cache entry.
        for chunk in [
            r#"{"choices":[{}]}"#,
            r#"{"choices":[{"delta":{}}]}"#,
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"delta":{"content":""},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":0}}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"type":"function","function":{"name":"","arguments":""}}]}}]}"#,
            "not-json{{",
        ] {
            let v = verdict(WireFormat::OpenAi, &[(None, chunk), (None, "[DONE]")]);
            assert!(v.is_failure(), "shapeless chunk must not complete: {chunk}");
            assert_eq!(v.usable_chunks, 0, "{chunk}");
        }
    }

    #[test]
    fn usable_openai_chunks_complete() {
        for chunk in [
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
            r#"{"choices":[{"delta":{"content":[{"type":"text","text":"hi"}]}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"hmm"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"hmm"}}]}"#,
            r#"{"choices":[{"delta":{"refusal":"no"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"f"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":1}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"redacted_thinking":"opaque"}}]}"#,
        ] {
            let v = verdict(WireFormat::OpenAi, &[(None, chunk), (None, "[DONE]")]);
            assert!(!v.is_failure(), "usable chunk must complete: {chunk}");
        }
        // Stray malformed chunks beside real content are tolerated.
        let v = verdict(
            WireFormat::OpenAi,
            &[
                (None, "not-json{{"),
                (None, r#"{"choices":[{}]}"#),
                (None, r#"{"choices":[{"delta":{"content":"hi"}}]}"#),
                (None, "[DONE]"),
            ],
        );
        assert!(!v.is_failure(), "garbage beside content stays tolerated");
        assert_eq!(v.malformed_chunks, 1);
    }

    #[test]
    fn shapeless_anthropic_frames_are_not_content() {
        let start = r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":3,"output_tokens":0}}}"#;
        let delta_end = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}"#;
        let stop = r#"{"type":"message_stop"}"#;
        // Clean empty message: start -> delta(end_turn/0) -> stop,
        // zero content blocks.
        let v = verdict(
            WireFormat::Anthropic,
            &[
                (Some("message_start"), start),
                (Some("message_delta"), delta_end),
                (Some("message_stop"), stop),
            ],
        );
        assert!(v.is_failure(), "empty Anthropic message is not a success");
        // Garbage content_block_delta payloads.
        for delta in [
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"garbage","x":1}}"#,
            // Orphan input_json delta: no tool block start
            // preceded it, the converter drops it, and the
            // converted verdict (wave 72) agrees it delivered
            // no completion.
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"x\""}}"#,
            r#"{"type":"content_block_delta","index":0}"#,
            "not-json{{",
        ] {
            let v = verdict(
                WireFormat::Anthropic,
                &[
                    (Some("message_start"), start),
                    (Some("content_block_delta"), delta),
                    (Some("message_stop"), stop),
                ],
            );
            assert!(v.is_failure(), "garbage delta must not complete: {delta}");
        }
        // Nameless tool_use / empty redacted thinking block starts.
        for block_start in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu1","name":"","input":{}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":""}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ] {
            let v = verdict(
                WireFormat::Anthropic,
                &[
                    (Some("message_start"), start),
                    (Some("content_block_start"), block_start),
                    (Some("message_stop"), stop),
                ],
            );
            assert!(v.is_failure(), "shapeless block start: {block_start}");
        }
    }

    #[test]
    fn usable_anthropic_frames_complete() {
        let start = r#"{"type":"message_start","message":{"id":"msg_1"}}"#;
        let stop = r#"{"type":"message_stop"}"#;
        for frame in [
            (
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            ),
            (
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
            ),
            (
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"type":"char_location"}}}"#,
            ),
            (
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu1","name":"f","input":{"x":1}}}"#,
            ),
            (
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
            ),
            (
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}"#,
            ),
        ] {
            let v = verdict(
                WireFormat::Anthropic,
                &[
                    (Some("message_start"), start),
                    frame,
                    (Some("message_stop"), stop),
                ],
            );
            assert!(!v.is_failure(), "usable frame must complete: {}", frame.1);
        }
        // An input_json delta after its tool block start.
        let v = verdict(
            WireFormat::Anthropic,
            &[
                (Some("message_start"), start),
                (
                    Some("content_block_start"),
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu1","name":"f","input":{}}}"#,
                ),
                (
                    Some("content_block_delta"),
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"x\":1}"}}"#,
                ),
                (Some("message_stop"), stop),
            ],
        );
        assert!(!v.is_failure(), "tool input delta must complete");
    }
    #[test]
    fn gemini_stream_verdict() {
        // Finish/usage envelope alone is not a completion.
        let v = verdict(
            WireFormat::Gemini,
            &[(
                None,
                r#"{"candidates":[{"content":{"parts":[]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3}}"#,
            )],
        );
        assert!(
            v.is_failure() && v.saw_terminal,
            "finish-only Gemini stream"
        );
        // Blocked prompt is an error verdict.
        let v = verdict(
            WireFormat::Gemini,
            &[(None, r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#)],
        );
        assert!(v.is_failure() && v.saw_error, "blocked Gemini stream");
        // Thought/tool-only payload completes (with the
        // terminal marker; without it the stream is truncated).
        for frame in [
            r#"{"candidates":[{"content":{"parts":[{"text":"hmm","thought":true}]},"finishReason":"STOP"}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]},"finishReason":"STOP"}]}"#,
        ] {
            let v = verdict(WireFormat::Gemini, &[(None, frame)]);
            assert!(!v.is_failure(), "usable Gemini frame: {frame}");
        }
        // Error after content still fails.
        let v = verdict(
            WireFormat::Gemini,
            &[
                (
                    None,
                    r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}"#,
                ),
                (
                    None,
                    r#"{"error":{"message":"boom","status":"UNAVAILABLE"}}"#,
                ),
            ],
        );
        assert!(v.is_failure() && v.saw_error);
    }

    #[test]
    fn truncated_gemini_and_ollama_streams_are_failures() {
        // Wave 31 M2: usable content then EOF without the native
        // terminal marker is truncation, not success.
        let v = verdict(
            WireFormat::Gemini,
            &[(
                None,
                r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}"#,
            )],
        );
        assert!(v.is_failure(), "Gemini EOF without finishReason");
        let v = verdict(
            WireFormat::Ollama,
            &[(None, r#"{"message":{"content":"hi"},"done":false}"#)],
        );
        assert!(v.is_failure(), "Ollama EOF without done:true");
        // With terminal markers both complete.
        let v = verdict(
            WireFormat::Gemini,
            &[(
                None,
                r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}]}"#,
            )],
        );
        assert!(!v.is_failure());
        let v = verdict(
            WireFormat::Ollama,
            &[(None, r#"{"message":{"content":"hi"},"done":true}"#)],
        );
        assert!(!v.is_failure());
    }

    #[test]
    fn ollama_stream_verdict() {
        // Done/usage envelope alone is not a completion.
        let v = verdict(
            WireFormat::Ollama,
            &[(
                None,
                r#"{"message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":3,"eval_count":0}"#,
            )],
        );
        assert!(v.is_failure() && v.saw_terminal, "done-only Ollama stream");
        let v = verdict(
            WireFormat::Ollama,
            &[(None, r#"{"error":"model not found"}"#)],
        );
        assert!(v.is_failure() && v.saw_error, "Ollama error line");
        for frame in [
            r#"{"message":{"content":"hi"},"done":true}"#,
            r#"{"message":{"content":"","thinking":"hmm"},"done":true}"#,
            r#"{"message":{"content":"","tool_calls":[{"function":{"name":"f","arguments":{}}}]},"done":true}"#,
        ] {
            let v = verdict(WireFormat::Ollama, &[(None, frame)]);
            assert!(!v.is_failure(), "usable Ollama frame: {frame}");
        }
    }

    #[test]
    fn wave80_images_over_n_and_rerank_over_top_n_unusable() {
        // Wave 80 batch B: over-`n` images passed clean and
        // priced every returned image; short-`n` is the
        // deliberate documented policy (e2e n=3 -> 2 priced
        // 2, edits n=2 -> 1) and stays usable. Rerank
        // over-return vs `top_n` passed likewise.
        let img = |url: &str| serde_json::json!({"url": url});
        for operation in [
            UpstreamOperation::ImagesGenerations,
            UpstreamOperation::ImagesEdits,
        ] {
            // Over-n, including the default n=1.
            assert!(
                !usable_side_json(
                    operation,
                    &serde_json::json!({"n": 1}),
                    None,
                    &serde_json::json!({"data": [img("https://x.test/a.png"),
                                             img("https://x.test/b.png")]}),
                ),
                "{operation:?} over-n"
            );
            assert!(
                !usable_side_json(
                    operation,
                    &serde_json::json!({}),
                    None,
                    &serde_json::json!({"data": [img("https://x.test/a.png"),
                                             img("https://x.test/b.png")]}),
                ),
                "{operation:?} over default n"
            );
            // Short-n and exact-n stay usable (policy).
            assert!(
                usable_side_json(
                    operation,
                    &serde_json::json!({"n": 4}),
                    None,
                    &serde_json::json!({"data": [img("https://x.test/a.png")]}),
                ),
                "{operation:?} short-n policy"
            );
            assert!(
                usable_side_json(
                    operation,
                    &serde_json::json!({"n": 2}),
                    None,
                    &serde_json::json!({"data": [img("https://x.test/a.png"),
                                             img("https://x.test/b.png")]}),
                ),
                "{operation:?} exact-n"
            );
        }
        // Edits reads `n` from the multipart form field.
        let part = |name: &str, data: &str| MultipartPart {
            name: name.to_string(),
            filename: None,
            content_type: None,
            data: data.as_bytes().to_vec(),
        };
        let two = serde_json::json!({"data": [img("https://x.test/a.png"),
                                              img("https://x.test/b.png")]});
        assert!(!usable_side_json(
            UpstreamOperation::ImagesEdits,
            &serde_json::json!({"model": "m"}),
            Some(&[part("n", "1")]),
            &two,
        ));
        assert!(usable_side_json(
            UpstreamOperation::ImagesEdits,
            &serde_json::json!({"model": "m"}),
            Some(&[part("n", "2")]),
            &two,
        ));
        // Rerank: more results than top_n is unusable, in
        // either spelling; at/under top_n stays usable.
        let rerank = |request: serde_json::Value, body: serde_json::Value| {
            usable_side_json(UpstreamOperation::Rerank, &request, None, &body)
        };
        let docs = serde_json::json!({"documents": ["a", "b", "c"], "top_n": 1});
        assert!(!rerank(
            docs.clone(),
            serde_json::json!({"results": [
                {"index": 0, "relevance_score": 0.9},
                {"index": 1, "relevance_score": 0.1}
            ]})
        ));
        assert!(!rerank(
            docs.clone(),
            serde_json::json!({"data": [
                {"index": 0, "score": 0.9}, {"index": 1, "score": 0.1}
            ]})
        ));
        assert!(rerank(
            docs,
            serde_json::json!({"results": [
                {"index": 2, "relevance_score": 0.9}
            ]})
        ));
    }
}
