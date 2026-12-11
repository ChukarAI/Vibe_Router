//! The generic upstream HTTP transport.
//!
//! One implementation of [`UpstreamClient`] serves every configured provider.
//! Providers are *data* (`ProviderConfig` records); this code path knows nothing
//! about which brand sits at a base URL. It honors the provider's configured
//! wire format (OpenAI or Anthropic), routes through a sticky tagged proxy when
//! one is registered, and rotates a multi-key pool on 429.
//!
//! Secrets are resolved at request time from their `SecretRef` — an env var is
//! re-read on every call, so a rotated key is picked up without a reload.
//!
//! Timeout semantics:
//!   * non-streaming: the whole response (headers + body) must arrive within
//!     `connect_timeout`;
//!   * streaming: `first_chunk_timeout` covers time to the first SSE byte,
//!     `chunk_stall_timeout` the gap between subsequent chunks.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use vibe_router_core::{
    Auth, Fallback, HeaderScheme, Outcome, SecretRef, StreamEvent, TransportError,
    TransportErrorKind, UpstreamClient, UpstreamRequest, UpstreamResponse, Usage, WireFormat,
};
use vibe_router_health::{HealthState, ObservedLimit, MAX_OBSERVED_COOLDOWN_MS};
use vibe_router_translate::SseDecoder;

use crate::pool::ProviderKeyPool;
use crate::proxy::{ProxyEntry, ProxyTag};
use crate::Registry;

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

pub struct HttpUpstream {
    client: reqwest::Client,
    registry: Arc<Registry>,
    /// Per-proxy-URL clients (reqwest binds a proxy at client build time).
    proxy_clients: Mutex<HashMap<String, reqwest::Client>>,
    /// Health tracker that receives provider-reported rate limits
    /// (`ObservedLimit`) and proactive pacing cooldowns. Optional so the
    /// transport stays usable standalone (tests, tooling).
    health: Option<Arc<HealthState>>,
    /// When true, runtime-authored providers may target loopback/link-local/
    /// private networks (operator opt-in for trusted local upstreams).
    allow_local_upstreams: bool,
}

impl HttpUpstream {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self::with_client(registry, default_client())
    }

    pub fn with_client(registry: Arc<Registry>, client: reqwest::Client) -> Self {
        Self {
            client,
            registry,
            proxy_clients: Mutex::new(HashMap::new()),
            health: None,
            allow_local_upstreams: false,
        }
    }

    /// Wire the shared health tracker: upstream rate-limit headers are
    /// recorded into it, and single-key providers are paced through it.
    pub fn with_health(mut self, health: Arc<HealthState>) -> Self {
        self.health = Some(health);
        self
    }

    /// Allow runtime-authored providers to target loopback/link-local/
    /// private networks (mirrors `server.allow_local_upstreams`).
    pub fn with_allow_local_upstreams(mut self, allow: bool) -> Self {
        self.allow_local_upstreams = allow;
        self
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
        if let Some(health) = &self.health {
            health.record_observed_limit(
                &format!("{}/{}", req.provider_id, req.model),
                observed.clone(),
            );
        }
        Some(observed)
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
    async fn runtime_target_is_blocked(&self, provider_id: &str, base_url: &str) -> bool {
        if self.allow_local_upstreams || self.registry.is_file_provider(provider_id) {
            return false;
        }
        let Ok(url) = url::Url::parse(base_url) else {
            return true;
        };
        let Some(host) = url.host_str() else {
            return true;
        };
        let port = url.port_or_known_default().unwrap_or(443);
        let lookup =
            tokio::time::timeout(DNS_CHECK_TIMEOUT, tokio::net::lookup_host((host, port))).await;
        match lookup {
            Ok(Ok(addrs)) => addrs.into_iter().any(|a| is_blocked_ip(&a.ip())),
            _ => true,
        }
    }

    /// A client bound to a forward proxy, cached per URL. Falls back to the
    /// direct client if the proxy URL is unusable.
    fn client_for_proxy(&self, url: &str) -> reqwest::Client {
        let mut cache = self.proxy_clients.lock();
        if let Some(c) = cache.get(url) {
            return c.clone();
        }
        let proxy = match reqwest::Proxy::all(url) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(proxy = url, "invalid proxy URL, using direct: {e}");
                return self.client.clone();
            }
        };
        match reqwest::Client::builder()
            .pool_max_idle_per_host(8)
            .proxy(proxy)
            .build()
        {
            Ok(c) => {
                cache.insert(url.to_string(), c.clone());
                c
            }
            Err(e) => {
                tracing::warn!(proxy = url, "cannot build proxy client, using direct: {e}");
                self.client.clone()
            }
        }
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

    fn build_request(
        &self,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
    ) -> Result<reqwest::RequestBuilder, TransportError> {
        let provider = self.registry.provider(&req.provider_id).ok_or_else(|| {
            transport(
                TransportErrorKind::Connect,
                format!("provider `{}` vanished from registry", req.provider_id),
            )
        })?;
        let t = &provider.transport;
        let mut builder = client.post(url).json(&req.body);
        for (name, value) in &t.headers {
            // Header values may carry a secret reference (`env:VAR` / `file:path`)
            // resolved at request time, so a credential is never stored literally
            // in the registry. A missing reference simply omits the header.
            if let Some(var) = value.strip_prefix("env:") {
                if let Ok(v) = std::env::var(var) {
                    builder = builder.header(name, v);
                }
            } else if let Some(path) = value.strip_prefix("file:") {
                if let Ok(v) = std::fs::read_to_string(path) {
                    builder = builder.header(name, v.trim());
                }
            } else {
                builder = builder.header(name, value);
            }
        }
        if let Some(target) = relay_target {
            builder = builder.header("X-Target-URL", target);
        }

        let (secret, scheme) = match (&provider.auth, key) {
            (Auth::None, _) => return Ok(builder),
            (Auth::Bearer { .. }, Some(k)) => (resolve_secret(k)?, HeaderScheme::Bearer),
            (Auth::Bearer { key_pool }, None) => {
                let Some(k) = key_pool.first() else {
                    return Ok(builder);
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
                    return Ok(builder);
                };
                (resolve_secret(k)?, *scheme)
            }
        };

        match (&provider.auth, scheme) {
            (Auth::Bearer { .. }, _) => {
                builder = builder.header("Authorization", format!("Bearer {secret}"));
            }
            (Auth::Header { name, .. }, HeaderScheme::Raw) => {
                builder = builder.header(name, secret);
            }
            (Auth::Header { name, .. }, HeaderScheme::Bearer) => {
                builder = builder.header(name, format!("Bearer {secret}"));
            }
            (Auth::None, _) => {}
        }
        Ok(builder)
    }

    async fn execute_json(
        &self,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
    ) -> (UpstreamResponse, Option<ObservedLimit>) {
        let builder = match self.build_request(client, req, key, url, relay_target) {
            Ok(b) => b,
            Err(e) => return (UpstreamResponse::Transport(e), None),
        };
        let sent = tokio::time::timeout(req.connect_timeout, builder.send()).await;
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
            Ok(Err(e)) => return (UpstreamResponse::Transport(map_reqwest_error(&e)), None),
            Ok(Ok(r)) => r,
        };
        let status = response.status().as_u16();
        // Rate-limit headers ride on 2xx and 429 alike; capture them before
        // the body is consumed.
        let observed = self.observe_headers(req, response.headers());
        let is_success = (200..300).contains(&status);
        let cap = if is_success {
            MAX_UPSTREAM_JSON_BYTES
        } else {
            MAX_UPSTREAM_ERROR_BYTES
        };
        let text = match tokio::time::timeout(req.connect_timeout, read_capped_text(response, cap))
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
                return (UpstreamResponse::Transport(map_reqwest_error(&e)), observed)
            }
            Ok(Ok(t)) => t,
        };
        let body: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => serde_json::Value::String(truncate_text(&text)),
        };

        if is_success {
            // A 2xx that is not a usable completion is a broken upstream,
            // not a success: the old code delivered an unparseable body as
            // a 200 (and, for Anthropic providers, fabricated an empty
            // completion out of garbage) — and the server even cached it.
            // Surfacing a 502 instead lets the driver fail over.
            let shape_ok = if format == WireFormat::Anthropic {
                body.is_object()
            } else {
                body.get("choices")
                    .and_then(|c| c.as_array())
                    .is_some_and(|a| !a.is_empty())
            };
            if !shape_ok {
                return (
                    UpstreamResponse::Json {
                        status: 502,
                        body: serde_json::json!({"error": {
                            "message": "upstream returned a 2xx response without a usable chat completion",
                            "type": "upstream_error",
                        }}),
                        usage: None,
                    },
                    observed,
                );
            }
        }

        // A successful Anthropic response is converted to OpenAI shape so the
        // router's usage extraction and classification stay format-agnostic.
        if is_success && format == WireFormat::Anthropic {
            let converted = vibe_router_translate::anthropic_to_openai_response(&body, &req.model);
            let usage = extract_usage(&converted);
            return (
                UpstreamResponse::Json {
                    status,
                    body: converted,
                    usage,
                },
                observed,
            );
        }

        let usage = extract_usage(&body);
        (
            UpstreamResponse::Json {
                status,
                body,
                usage,
            },
            observed,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_stream(
        &self,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
        completion: Option<Arc<StreamCompletion>>,
    ) -> (UpstreamResponse, Option<ObservedLimit>) {
        let builder = match self.build_request(client, req, key, url, relay_target) {
            Ok(b) => b,
            Err(e) => return (UpstreamResponse::Transport(e), None),
        };
        let response = match tokio::time::timeout(req.connect_timeout, builder.send()).await {
            Err(_) => {
                return (
                    UpstreamResponse::Transport(transport(
                        TransportErrorKind::Timeout,
                        "upstream did not return response headers in time",
                    )),
                    None,
                )
            }
            Ok(Err(e)) => return (UpstreamResponse::Transport(map_reqwest_error(&e)), None),
            Ok(Ok(r)) => r,
        };
        let status = response.status().as_u16();
        // Headers are complete at this point on both the streaming (2xx)
        // and pre-stream error paths; observe before the body moves.
        let observed = self.observe_headers(req, response.headers());
        if !(200..300).contains(&status) {
            // An error before the first byte: bound the body read, then classify.
            let text = match tokio::time::timeout(
                req.connect_timeout,
                read_capped_text(response, MAX_UPSTREAM_ERROR_BYTES),
            )
            .await
            {
                Ok(Ok(t)) => t,
                _ => String::new(),
            };
            let body: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => serde_json::Value::String(truncate_text(&text)),
            };
            return (
                UpstreamResponse::Json {
                    status,
                    body,
                    usage: None,
                },
                observed,
            );
        }

        let (tx, rx) = mpsc::channel(STREAM_BUFFER);
        tokio::spawn(pump_stream(
            response,
            tx,
            req.first_chunk_timeout,
            req.chunk_stall_timeout,
            format,
            req.model.clone(),
            completion,
        ));
        (UpstreamResponse::Stream { status, events: rx }, observed)
    }
}

/// HTTP 429 is the signal to cool a specific key (short backoff) and try the
/// next one. Pre-SSE streaming errors arrive as `Json`, so this covers both the
/// non-streaming and streaming paths.
fn is_rate_limited(resp: &UpstreamResponse) -> bool {
    matches!(resp, UpstreamResponse::Json { status: 429, .. })
}

/// A response that counts as the upstream serving the request: a 2xx JSON
/// body or an opened stream.
fn is_success(resp: &UpstreamResponse) -> bool {
    match resp {
        UpstreamResponse::Json { status, .. } => (200..300).contains(status),
        UpstreamResponse::Stream { .. } => true,
        UpstreamResponse::Transport(_) => false,
    }
}

/// The proactive cooldown implied by an observation: the window is
/// exhausted (`remaining_requests == 0`) and the provider named a positive
/// reset/retry delay. The delay is clamped to
/// `[100ms, MAX_OBSERVED_COOLDOWN_MS]` — long enough to matter, never long
/// enough to brick a key. Anything else (no headers, remaining > 0, no or
/// zero hint) yields `None`: zero behavioral impact.
fn proactive_cooldown(observed: Option<&ObservedLimit>) -> Option<Duration> {
    let observed = observed?;
    if observed.remaining_requests != Some(0) {
        return None;
    }
    let hint_ms = observed.cooldown_hint_ms()?;
    if hint_ms == 0 {
        return None;
    }
    Some(Duration::from_millis(
        hint_ms.clamp(100, MAX_OBSERVED_COOLDOWN_MS),
    ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// HTTP 401/403 is a *key* fault (a dead/invalid credential), not a request
/// fault: retire that key for the long auth cooldown and rotate to the next
/// healthy key. Like 429, pre-SSE streaming errors arrive as `Json`, so both
/// paths are covered. Request-scoped errors (400/404/422) are neither key
/// faults nor rate limits — they fail fast without rotating keys.
fn is_key_fault(resp: &UpstreamResponse) -> bool {
    matches!(
        resp,
        UpstreamResponse::Json {
            status: 401 | 403,
            ..
        }
    )
}

/// A stable identifier for sticky proxy affinity, derived from the credential.
fn secret_identifier(secret: &SecretRef) -> String {
    match secret {
        SecretRef::Env(name) => format!("env:{name}"),
        SecretRef::File(path) => format!("file:{path}"),
        SecretRef::Literal(value) => value.clone(),
        SecretRef::Empty => String::new(),
    }
}

#[async_trait]
impl UpstreamClient for HttpUpstream {
    async fn execute(&self, req: UpstreamRequest) -> UpstreamResponse {
        let provider = match self.registry.provider(&req.provider_id) {
            Some(p) => p,
            None => {
                return UpstreamResponse::Transport(transport(
                    TransportErrorKind::Connect,
                    format!("provider `{}` vanished from registry", req.provider_id),
                ))
            }
        };
        let format = provider.transport.format;

        // Request-time SSRF check (DNS rebinding): a runtime-authored
        // provider's hostname is re-resolved immediately before connect.
        // File providers are operator-trusted and exempt.
        if self
            .runtime_target_is_blocked(&provider.id, &provider.transport.base_url)
            .await
        {
            return UpstreamResponse::Transport(transport(
                TransportErrorKind::Connect,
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
        let mut request_body = req.body.clone();
        if let Some(levels) = provider
            .models
            .iter()
            .find(|m| m.id == req.model)
            .and_then(|m| m.effort_levels.as_ref())
        {
            vibe_router_translate::coerce_reasoning_effort(&mut request_body, levels);
        }

        // Shape the outgoing body for the provider's wire format.
        let mut body = if format == WireFormat::Anthropic {
            vibe_router_translate::openai_to_anthropic_request(&request_body)
        } else {
            vibe_router_translate::translate_request(
                WireFormat::OpenAi,
                WireFormat::OpenAi,
                request_body,
                req.stream,
            )
        };
        if req.stream {
            body["stream"] = serde_json::Value::Bool(true);
        }
        let req = UpstreamRequest { body, ..req };
        let base_url = provider.transport.base_url.clone();

        // No pool (no credential, or an empty one): single attempt, still
        // routed through a sticky proxy when one is registered.
        if provider.key_pool.is_empty() {
            let proxy = self.registry.proxies().select_sticky(&provider.id, None);
            let (client, url, relay) = self.route_for(proxy.as_ref(), &base_url);
            // No key slot to own, but the stream's terminal outcome still
            // belongs in health (it used to be booked as a success at open).
            let completion = if req.stream {
                Some(Arc::new(StreamCompletion {
                    pool: None,
                    health: self.health.clone(),
                    model: format!("{}/{}", req.provider_id, req.model),
                    failure_cooldown: Duration::from_secs(60),
                }))
            } else {
                None
            };
            let (resp, observed) = self
                .run_once(
                    &client,
                    &req,
                    None,
                    &url,
                    relay.as_deref(),
                    format,
                    completion,
                )
                .await;
            // Single-key pacing: there is no other key to rotate to, so an
            // exhausted window paces the *model* through health instead —
            // the router's wait-and-retry then honors the reset without
            // changing single-key retry semantics.
            if is_success(&resp) {
                if let Some(cooldown) = proactive_cooldown(observed.as_ref()) {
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

        loop {
            let Some((idx, secret_ref)) = provider.key_pool.select_healthy_except(&attempted)
            else {
                return last_key_error.unwrap_or_else(|| {
                    UpstreamResponse::Transport(transport(
                        TransportErrorKind::NoCredential,
                        "all API keys in the pool are cooling down or exhausted".to_string(),
                    ))
                });
            };
            attempted.push(idx);

            let proxy = self
                .registry
                .proxies()
                .select_sticky(&secret_identifier(&secret_ref), None);
            let (client, url, relay) = self.route_for(proxy.as_ref(), &base_url);
            // For streams the outcome is reported by the pump when the
            // stream ends, not at open — and the pump owns the in-flight
            // slot until then, so LeastLoaded sees live streams.
            let completion = if req.stream {
                Some(Arc::new(StreamCompletion {
                    pool: Some((Arc::clone(&provider.key_pool), idx)),
                    health: self.health.clone(),
                    model: format!("{}/{}", req.provider_id, req.model),
                    failure_cooldown: provider.key_pool.default_cooldown(),
                }))
            } else {
                None
            };
            let (resp, observed) = self
                .run_once(
                    &client,
                    &req,
                    Some(&secret_ref),
                    &url,
                    relay.as_deref(),
                    format,
                    completion,
                )
                .await;
            if !req.stream {
                provider.key_pool.release_in_flight(idx);
            }

            if is_rate_limited(&resp) {
                // Server-guided cooldown: when the 429 carries a valid
                // Retry-After / reset hint, wait at least that long
                // (capped) instead of under-waiting and hammering.
                let hint = observed
                    .as_ref()
                    .and_then(|o| o.cooldown_hint_ms())
                    .map(Duration::from_millis);
                provider.key_pool.mark_cooldown_hinted(idx, hint);
                tracing::warn!(
                    provider = %provider.id,
                    key_index = idx,
                    server_hint = ?hint,
                    "upstream 429: key cooled down, retrying with next key"
                );
                last_key_error = Some(resp);
                continue;
            }

            if is_key_fault(&resp) {
                // Key fault: retire this key (long cooldown) and rotate. Log
                // only the key index — never the key material.
                provider.key_pool.mark_auth_fault(idx);
                tracing::warn!(
                    provider = %provider.id,
                    key_index = idx,
                    "upstream auth fault (401/403): key retired, retrying with next key"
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
                if !req.stream {
                    provider.key_pool.mark_success(idx);
                }
                // Proactive exhaustion rotation: the response succeeded
                // but its headers say this key's window is now empty until
                // the reset. Cool *this key* so the next request rotates
                // immediately instead of colliding with a guaranteed 429.
                // With no healthy alternative key, pace the model through
                // health instead of stranding the only key.
                if let Some(cooldown) = proactive_cooldown(observed.as_ref()) {
                    if provider.key_pool.has_healthy_except(&[idx]) {
                        provider.key_pool.mark_proactive_cooldown(idx, cooldown);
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
        if let Some(health) = &self.health {
            health.apply_observed_cooldown(&format!("{}/{}", req.provider_id, req.model), cooldown);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_once(
        &self,
        client: &reqwest::Client,
        req: &UpstreamRequest,
        key: Option<&SecretRef>,
        url: &str,
        relay_target: Option<&str>,
        format: WireFormat,
        completion: Option<Arc<StreamCompletion>>,
    ) -> (UpstreamResponse, Option<ObservedLimit>) {
        if req.stream {
            self.execute_stream(client, req, key, url, relay_target, format, completion)
                .await
        } else {
            self.execute_json(client, req, key, url, relay_target, format)
                .await
        }
    }
}

/// Copy bytes off the upstream, decode SSE, forward payloads (converting
/// Anthropic events to OpenAI chunks when the upstream speaks Anthropic).
/// The wrapper reports the stream's terminal outcome (success, failure, or
/// client disconnect) through `completion` and releases the key's in-flight
/// slot on every exit path.
async fn pump_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    first_chunk_timeout: Duration,
    stall_timeout: Duration,
    format: WireFormat,
    model: String,
    completion: Option<Arc<StreamCompletion>>,
) {
    let outcome = pump_stream_inner(
        response,
        tx,
        first_chunk_timeout,
        stall_timeout,
        format,
        model,
    )
    .await;
    if let Some(c) = &completion {
        match outcome {
            PumpOutcome::Done => c.success(),
            PumpOutcome::Failed { timeout } => c.failure(timeout),
            PumpOutcome::Abandoned => {}
        }
        c.release();
    }
}

async fn pump_stream_inner(
    mut response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    first_chunk_timeout: Duration,
    stall_timeout: Duration,
    format: WireFormat,
    model: String,
) -> PumpOutcome {
    let mut decoder = SseDecoder::default();
    let mut anth_stream = vibe_router_translate::AnthropicToOpenAiStream::new(model);
    let mut first = true;
    loop {
        let budget = if first {
            first_chunk_timeout
        } else {
            stall_timeout
        };
        let next = tokio::time::timeout(budget, response.chunk()).await;
        let chunk = match next {
            Err(_) => {
                let _ = tx
                    .send(StreamEvent::Error(if first {
                        "upstream sent no data before the first-chunk timeout".to_string()
                    } else {
                        "upstream stream stalled past the chunk timeout".to_string()
                    }))
                    .await;
                return PumpOutcome::Failed { timeout: true };
            }
            Ok(Err(e)) => {
                let _ = tx
                    .send(StreamEvent::Error(format!("upstream read failed: {e}")))
                    .await;
                return PumpOutcome::Failed { timeout: false };
            }
            Ok(Ok(None)) => break,
            Ok(Ok(Some(bytes))) => bytes,
        };
        first = false;
        for ev in decoder.push(&chunk) {
            if format == WireFormat::Anthropic {
                // The event type is parsed from the SSE `event:` field,
                // not substring-matched: a `message_stop` inside a text
                // delta must not end the stream early.
                let is_stop = ev.event.as_deref() == Some("message_stop");
                for openai_chunk in anth_stream.push(&ev.data) {
                    if forward(&tx, openai_chunk).await.is_err() {
                        return PumpOutcome::Abandoned;
                    }
                }
                if is_stop {
                    // `message_stop` is terminal in Anthropic's protocol:
                    // the stream is complete now, even if the upstream
                    // keeps the connection open afterwards.
                    if forward(&tx, "[DONE]".to_string()).await.is_err() {
                        return PumpOutcome::Abandoned;
                    }
                    let _ = tx.send(StreamEvent::Done).await;
                    return PumpOutcome::Done;
                }
            } else if forward(&tx, ev.data).await.is_err() {
                return PumpOutcome::Abandoned;
            }
        }
        if decoder.overflowed() {
            let _ = tx
                .send(StreamEvent::Error(
                    "upstream SSE stream exceeded the buffer cap".to_string(),
                ))
                .await;
            return PumpOutcome::Failed { timeout: false };
        }
    }
    for ev in decoder.finish() {
        if format == WireFormat::Anthropic {
            for openai_chunk in anth_stream.push(&ev.data) {
                if forward(&tx, openai_chunk).await.is_err() {
                    return PumpOutcome::Abandoned;
                }
            }
        } else if forward(&tx, ev.data).await.is_err() {
            return PumpOutcome::Abandoned;
        }
    }
    if format == WireFormat::Anthropic {
        // The terminal usage chunk is normally emitted on `message_stop`;
        // when the upstream closes without one, emit it here so the usage
        // is not silently lost.
        for openai_chunk in anth_stream.finish() {
            if forward(&tx, openai_chunk).await.is_err() {
                return PumpOutcome::Abandoned;
            }
        }
    }
    let _ = tx.send(StreamEvent::Done).await;
    PumpOutcome::Done
}

async fn forward(tx: &mpsc::Sender<StreamEvent>, data: String) -> Result<(), ()> {
    tx.send(StreamEvent::Chunk(data)).await.map_err(|_| ())
}

fn resolve_secret(r: &SecretRef) -> Result<String, TransportError> {
    match r {
        SecretRef::Env(name) => std::env::var(name).map_err(|_| {
            transport(
                TransportErrorKind::NoCredential,
                format!("environment variable `{name}` is not set"),
            )
        }),
        SecretRef::File(path) => std::fs::read_to_string(path)
            .map(|s| s.trim().to_string())
            .map_err(|e| {
                transport(
                    TransportErrorKind::NoCredential,
                    format!("cannot read secret file `{path}`: {e}"),
                )
            }),
        SecretRef::Literal(value) => Ok(value.clone()),
        SecretRef::Empty => Err(transport(
            TransportErrorKind::NoCredential,
            "provider requires a secret but none is configured",
        )),
    }
}

fn extract_usage(body: &serde_json::Value) -> Option<Usage> {
    let u = body.get("usage")?;
    // Partial usage is real usage: the old code required *both* token
    // fields and dropped the whole object when one was missing, and it
    // truncated u64 values into u32 with `as` (a >4B-token response
    // wrapped to a small number).
    let p = u.get("prompt_tokens").and_then(serde_json::Value::as_u64);
    let c = u
        .get("completion_tokens")
        .and_then(serde_json::Value::as_u64);
    let creation = u
        .get("cache_creation_input_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let read_anthropic = u
        .get("cache_read_input_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let read_openai = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if p.is_none() && c.is_none() && creation == 0 && read_anthropic == 0 && read_openai == 0 {
        return None;
    }
    let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    Some(Usage::reported_with_cache(
        sat(p.unwrap_or(0)),
        sat(c.unwrap_or(0)),
        sat(creation),
        sat(read_anthropic.max(read_openai)),
    ))
}

/// The IP half of the SSRF guard, shared by the literal checks and the
/// request-time DNS check: loopback, link-local (cloud metadata), RFC1918
/// private, unspecified, broadcast, and the 0.0.0.0/8 "this network" range.
fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_private()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xfe00) == 0xfc00
                || v6
                    .to_ipv4_mapped()
                    .or_else(|| v6.to_ipv4())
                    .is_some_and(|v4| is_blocked_ip(&IpAddr::V4(v4)))
        }
    }
}

/// What a stream's pump reports when it terminates.
enum PumpOutcome {
    /// Upstream closed cleanly (EOF or a terminal `[DONE]` / `message_stop`).
    Done,
    /// Mid-stream failure: first-chunk timeout, stall, read error, or SSE
    /// overflow. `timeout` distinguishes a stall from other failures.
    Failed { timeout: bool },
    /// The client went away mid-stream (a send failed). Not the upstream's
    /// fault: no health verdict is recorded.
    Abandoned,
}

/// Reports a stream's terminal outcome back into health and the key pool,
/// and owns the key's `in_flight` slot until the stream ends.
///
/// Streams used to be booked as successes the moment they *opened* — the
/// driver recorded `Success` and the pool cleared the key's cooldown before
/// a single byte arrived — so a provider that died mid-stream never cooled
/// down, never tripped the breaker, and looked healthy while storage
/// recorded a 502. The pump now owns the verdict instead: `Done` reports
/// success, `Failed` reports a transient failure (timeout, or a 502
/// fallback), and `Abandoned` reports nothing. The slot is released on
/// every exit path, so LeastLoaded finally sees live streams.
struct StreamCompletion {
    pool: Option<(Arc<ProviderKeyPool>, usize)>,
    health: Option<Arc<HealthState>>,
    model: String,
    failure_cooldown: Duration,
}

impl StreamCompletion {
    fn success(&self) {
        if let Some(health) = &self.health {
            health.record(&self.model, Outcome::Success);
        }
        if let Some((pool, idx)) = &self.pool {
            pool.mark_success(*idx);
        }
    }

    fn failure(&self, timeout: bool) {
        if let Some(health) = &self.health {
            health.record(
                &self.model,
                if timeout {
                    Outcome::TimedOut
                } else {
                    Outcome::Fallback(Fallback::new(502))
                },
            );
        }
        if let Some((pool, idx)) = &self.pool {
            // Pace, don't punish: the key cools for the default window
            // without counting as a 429.
            pool.mark_proactive_cooldown(*idx, self.failure_cooldown);
        }
    }

    fn release(&self) {
        if let Some((pool, idx)) = &self.pool {
            pool.release_in_flight(*idx);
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
async fn read_capped_text(
    response: reqwest::Response,
    cap: usize,
) -> Result<String, ReadBodyError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(ReadBodyError::Io)?;
        if buf.len() + chunk.len() > cap {
            return Err(ReadBodyError::OverCap);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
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
    }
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
pub fn default_client() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_max_idle_per_host(8)
        .build()
        .expect("reqwest client")
}
