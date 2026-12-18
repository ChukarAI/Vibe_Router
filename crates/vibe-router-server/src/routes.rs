//! HTTP routes: the OpenAI-compatible `/v1/*` surface, the `/api/*` admin
//! surface the dashboard consumes, and the embedded UI.
//!
//! Handlers stay thin: parse, call into the wired stack, shape the response.
//! Every policy decision — failover, cooldowns, rate limits — happens in the
//! layers below; nothing here re-implements any of it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{middleware, Json, Router};
use serde_json::{json, Value};
use vibe_router_core::{
    Candidate, ModelInfo, ModelRegistry, PriceMicros, RouterError, UpstreamResponse,
};

use crate::assignment::get_assignment;
use crate::guard::{self, bearer_token, is_forbidden_runtime_secret, validate_upstream_url, CSP};
use crate::sse;
use crate::state::AppState;

/// Extract the bearer token from an Authorization header value (case-insensitive).
fn bearer(auth: &str) -> Option<&str> {
    bearer_token(auth)
}

/// OpenAI-shaped error body.
fn openai_error(status: StatusCode, message: &str) -> Response {
    openai_error_code(status, message, "invalid_request")
}

fn openai_error_code(status: StatusCode, message: &str, code: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": "invalid_request_error", "code": code}})),
    )
        .into_response()
}

/// Admin (`/api/*`) error envelope: same `error.message` / `type` /
/// `code` shape everywhere on the admin surface, so dashboard and CLI
/// clients parse one shape.
fn admin_error(status: StatusCode, message: &str, err_type: &str, code: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": err_type, "code": code}})),
    )
        .into_response()
}

/// Anthropic-shaped error body: Claude Code parses `error.type` /
/// `error.message`, not the OpenAI envelope.
fn anthropic_error(status: StatusCode, err_type: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"type": "error", "error": {"type": err_type, "message": message}})),
    )
        .into_response()
}

/// Anthropic error `type` for a router error, coherent with its
/// status: the same RouterError the OpenAI surface maps to
/// 429/401/403/404 must not arrive here as a generic `api_error`
/// (clients branch on the type), and a known reopen must carry
/// `Retry-After` on both surfaces.
fn anthropic_error_for(err: &RouterError) -> Response {
    let err_type = match err.status() {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "api_error",
    };
    let mut resp = anthropic_error(
        StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        err_type,
        &err.message(),
    );
    if let Some(secs) = err.retry_after_secs() {
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    resp
}

/// Map an axum JSON rejection onto the client's envelope: a body that is
/// not JSON, has the wrong content type, or exceeds the 32 MiB limit gets a
/// proper status (400/415/413) in the envelope the client parses, instead
/// of axum's default plain-text 400.
fn json_rejection_response(rej: JsonRejection, anthropic: bool) -> Response {
    let (status, message) = match &rej {
        JsonRejection::MissingJsonContentType(_) => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "requests must carry Content-Type: application/json".to_string(),
        ),
        JsonRejection::BytesRejection(_) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds the 32 MiB limit".to_string(),
        ),
        _ => (StatusCode::BAD_REQUEST, format!("invalid JSON body: {rej}")),
    };
    if anthropic {
        anthropic_error(status, "invalid_request_error", &message)
    } else {
        openai_error(status, &message)
    }
}

/// JSON body extractor for `/v1/chat/completions` (OpenAI envelope on
/// parse failure).
pub struct OpenAiJson(pub Value);

#[async_trait]
impl<S> FromRequest<S> for OpenAiJson
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<Value>::from_request(req, state).await {
            Ok(Json(v)) => Ok(OpenAiJson(v)),
            Err(rej) => Err(json_rejection_response(rej, false)),
        }
    }
}

/// JSON body extractor for `/v1/messages` (Anthropic envelope on parse
/// failure).
pub struct AnthropicJson(pub Value);

#[async_trait]
impl<S> FromRequest<S> for AnthropicJson
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<Value>::from_request(req, state).await {
            Ok(Json(v)) => Ok(AnthropicJson(v)),
            Err(rej) => Err(json_rejection_response(rej, true)),
        }
    }
}

/// Unix seconds, for synthesizing the `created` field OpenAI clients expect
/// on chat completions, chunks, and model-list entries when the upstream
/// omitted it. Never overwrites an upstream-provided value.
/// JSON body extractor for `/api/*` admin handlers: rejections return
/// the admin JSON envelope, not axum's plain-text default.
pub struct AdminJson<T>(pub T);

#[async_trait]
impl<S, T> FromRequest<S> for AdminJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(AdminJson(v)),
            Err(rej) => {
                let (status, message) = match &rej {
                    JsonRejection::MissingJsonContentType(_) => (
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "requests must carry Content-Type: application/json".to_string(),
                    ),
                    JsonRejection::BytesRejection(_) => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "request body exceeds the 32 MiB limit".to_string(),
                    ),
                    // Preserve axum's status (400 syntax, 422 data).
                    _ => (rej.status(), format!("invalid JSON body: {rej}")),
                };
                Err(admin_error(
                    status,
                    &message,
                    "invalid_request_error",
                    "invalid_request",
                ))
            }
        }
    }
}

fn now_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fill in `created` on an OpenAI-shaped object that lacks it.
fn ensure_created(body: &mut Value) {
    if body.is_object() && body.get("created").is_none() {
        body["created"] = Value::from(now_unix_seconds());
    }
}

// ---------------------------------------------------------------- /v1

/// `POST /v1/chat/completions` — the entire product, one endpoint.
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    OpenAiJson(body): OpenAiJson,
) -> Response {
    let started = Instant::now();
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    // Auth first: fail before doing any work. Supports Bearer and X-API-Key.
    if let Some(err) = check_auth(&state, &headers) {
        return err;
    }
    if requested_model.is_empty() {
        return error_response(&RouterError::BadRequest(
            "`model` is required and must be a string".into(),
        ));
    }

    let router = state.router();

    // Vibe-Link context headers
    let role = headers
        .get("x-vibe-role")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let is_retry = headers
        .get("x-vibe-retry")
        .and_then(|v| v.to_str().ok())
        .map(|s| s == "1" || s == "true")
        .unwrap_or(false)
        || headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("no-cache") || s.contains("no-store"))
            .unwrap_or(false);

    // Transparent virtual model alias resolution:
    // e.g. "gpt-4o" resolves to "openai/gpt-4o-mini" or a combo chain.
    let effective_model = state.registry.resolve_alias(&requested_model);
    let mut routed_body = body.clone();
    if effective_model != requested_model {
        routed_body["model"] = Value::String(effective_model.clone());
    }
    // `_vibe_retry` is a router-internal marker set only from
    // the retry headers. A client-supplied body field must not
    // rotate candidates: the rotated fallback's answer would
    // then be cached under the normal key (fell_back_past == 0
    // for the rotated-first candidate).
    if is_retry {
        routed_body["_vibe_retry"] = Value::Bool(true);
    } else if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_retry");
    }
    // `_vibe_anthropic_beta` is set only by the Anthropic route from
    // the client's header; an OpenAI-route body field must not
    // inject beta flags into an Anthropic upstream.
    if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_anthropic_beta");
    }

    // Cache lookup keyed by the full response-shaping surface of the request.
    // Bypassed if X-Vibe-Retry: 1 or Cache-Control: no-cache.
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    // Keyed on the effective model, not the requested name:
    // retargeting an alias must not replay the old target's answer.
    // Purge generation at request start: the completion put is
    // discarded if a purge lands while routing.
    let cache_generation = state.cache.generation();
    let cache_key = if !streaming && state.cache_enabled() && !is_retry {
        Some(vibe_router_cache::compute_request_cache_key(
            &effective_model,
            &body,
        ))
    } else {
        None
    };

    let stream_cache_key =
        if streaming && state.cache_enabled() && state.stream_cache_enabled() && !is_retry {
            Some(vibe_router_cache::compute_request_cache_key(
                &effective_model,
                &body,
            ))
        } else {
            None
        };

    if let Some(key) = &cache_key {
        if let Some(hit) = state.cache.get(key) {
            tracing::info!(model = %requested_model, "cache HIT");
            record_cache_hit(&state, &requested_model, false, hit.usage, role.clone());
            let mut resp = (StatusCode::OK, Json(hit.body)).into_response();
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            return resp;
        }
    }

    if let Some(key) = &stream_cache_key {
        if let Some(hit) = state.cache.get_stream(key) {
            tracing::info!(model = %requested_model, "stream cache HIT");
            record_cache_hit(&state, &requested_model, true, hit.usage, role.clone());
            let stream = futures_util::stream::iter(
                hit.frames
                    .into_iter()
                    .map(Ok::<_, std::convert::Infallible>),
            );
            let mut resp = Response::new(Body::from_stream(stream));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            return resp;
        }
    }

    // Refresh the cached daily-spend total (throttled) so the
    // budget gate answers from current recorded spend.
    state.refresh_budget().await;
    let routed = router.route(routed_body).await;

    match routed {
        Ok(routed) => {
            let candidate = routed.candidate;
            let provider = routed.provider;
            let mut resp_body = match &routed.response {
                UpstreamResponse::Json { body, .. } => body.clone(),
                UpstreamResponse::Stream { .. } => Value::Null, // handled below
                UpstreamResponse::Transport(e) => {
                    // The router never returns Ok with a transport failure;
                    // reaching here is an internal invariant break.
                    tracing::error!("router returned Ok(Transport): {e:?}");
                    return error_response(&RouterError::Internal(
                        "upstream transport failure escaped the router".into(),
                    ));
                }
            };
            if !resp_body.is_null() {
                // Non-streaming: echo the client's model string back and
                // record usage with the reported/estimated flag intact.
                if resp_body.is_object() {
                    resp_body["model"] = Value::String(requested_model.clone());
                }
                ensure_created(&mut resp_body);
                // No usage from the upstream is an *estimated* zero, not a
                // reported zero: the old default recorded it as reported
                // 0/0, understating cost and hiding the gap.
                let usage = routed
                    .usage
                    .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                // Store in cache before returning (post model-echo, so a hit
                // replays exactly what the first caller saw). A
                // fallback-served answer is never stored: replaying
                // it under the combo/primary name would keep serving
                // the fallback after the primary recovers.
                if routed.fell_back_past == 0 {
                    if let Some(key) = &cache_key {
                        state.cache.put_if_generation(
                            cache_generation,
                            key.clone(),
                            resp_body.clone(),
                            Some(usage),
                        );
                    }
                }
                let rec = record_for(
                    &requested_model,
                    &candidate,
                    &provider,
                    StatusCode::OK.as_u16(),
                    false,
                    &usage,
                    started,
                    routed.fell_back_past as u32,
                    role,
                );
                let cost = state.record_usage(rec).await;
                state
                    .health
                    .record_provider_latency(&provider, started.elapsed().as_millis() as u64);

                tracing::info!(
                    model = %requested_model,
                    served_by = %candidate.model,
                    fallbacks = routed.fell_back_past,
                    "non-streaming completion served"
                );
                let latency_ms = started.elapsed().as_millis() as u64;
                let mut resp = (StatusCode::OK, Json(resp_body)).into_response();
                attach_telemetry_headers(&mut resp, cost, latency_ms, false, &provider);
                return resp;
            }

            // Streaming: pump upstream chunks into the client connection.
            let combo = candidate.combo.clone();
            let served_model = candidate.model.clone();
            let (body, outcome_rx) = stream_body(
                routed.response,
                candidate,
                &requested_model,
                stream_cache_key.is_some(),
            );
            let provider_echo = provider.clone();
            let state2 = state.clone();
            let started2 = started;
            let failovers = routed.fell_back_past as u32;
            let request_model = requested_model.clone();
            // Fallback-served streams are not cached either (see the
            // non-streaming put): the primary must be retried next
            // time, not replayed past.
            let s_cache_key = if routed.fell_back_past == 0 {
                stream_cache_key.clone()
            } else {
                None
            };
            let role_clone = role.clone();
            tokio::spawn(async move {
                let outcome = outcome_rx.await.unwrap_or(sse::StreamOutcome {
                    usage: vibe_router_core::Usage::default(),
                    completed: false,
                    events_sent: 0,
                    recorded_frames: Vec::new(),
                    recording_truncated: false,
                });
                if let Some(key) = s_cache_key {
                    // Never cache a truncated recording: it would
                    // replay without its tail or [DONE].
                    if outcome.completed
                        && !outcome.recording_truncated
                        && !outcome.recorded_frames.is_empty()
                    {
                        state2.cache.put_stream_if_generation(
                            cache_generation,
                            key,
                            outcome.recorded_frames,
                            Some(outcome.usage),
                        );
                    }
                }
                let mut candidate_rec = Candidate::direct(&served_model);
                candidate_rec.combo = combo;
                let rec = record_for(
                    &request_model,
                    &candidate_rec,
                    &provider_echo,
                    if outcome.completed { 200 } else { 502 },
                    true,
                    &outcome.usage,
                    started2,
                    failovers,
                    role_clone,
                );
                let _ = state2.record_usage(rec).await;
                state2
                    .health
                    .record_provider_latency(&provider_echo, started2.elapsed().as_millis() as u64);
            });
            let latency_ms = started.elapsed().as_millis() as u64;
            let mut resp = Response::new(body);
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            attach_telemetry_headers(&mut resp, Some(0), latency_ms, false, &provider);
            resp
        }
        Err(err) => {
            let status = err.status();
            let mut rec = record_for(
                &requested_model,
                &Candidate::direct(&requested_model),
                "",
                status,
                false,
                &vibe_router_core::Usage::default(),
                started,
                0,
                role,
            );
            // Tag the row with the router error code so measured
            // aggregates can exclude non-upstream evidence
            // (daily-budget 429s) instead of demoting the model.
            rec.error_code = Some(err.code().to_string());
            // Deferred: the error response carries no priced cost
            // header, so it must not wait on storage.
            state.record_usage_deferred(rec);
            error_response(&err)
        }
    }
}

/// `POST /v1/messages` — Anthropic Claude Code compatible messages endpoint.
pub async fn anthropic_messages(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    AnthropicJson(body): AnthropicJson,
) -> Response {
    let started = Instant::now();

    // Anthropic envelope on auth failure: the OpenAI envelope used to leak
    // here, and Claude Code could not parse it.
    if let Some(err) = check_auth_anthropic(&state, &headers) {
        return err;
    }

    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if requested_model.is_empty() {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing `model` field",
        );
    }

    let openai_body = match vibe_router_translate::anthropic_to_openai_request(&body) {
        Ok(v) => v,
        Err(e) => {
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &e);
        }
    };

    let router = state.router();
    let effective_model = state.registry.resolve_alias(&requested_model);
    let mut routed_body = openai_body.clone();
    if effective_model != requested_model {
        routed_body["model"] = Value::String(effective_model.clone());
    }

    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let is_retry = headers
        .get("x-vibe-retry")
        .and_then(|v| v.to_str().ok())
        .map(|s| s == "1" || s == "true")
        .unwrap_or(false)
        || headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("no-cache") || s.contains("no-store"))
            .unwrap_or(false);

    // `_vibe_retry` is a router-internal marker set only from
    // the retry headers. A client-supplied body field must not
    // rotate candidates: the rotated fallback's answer would
    // then be cached under the normal key (fell_back_past == 0
    // for the rotated-first candidate).
    if is_retry {
        routed_body["_vibe_retry"] = Value::Bool(true);
    } else if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_retry");
    }

    // Forward the client's `anthropic-beta` header to Anthropic
    // upstreams (beta features are opt-in per request through it).
    // It rides the canonical body as an internal marker — the
    // driver extracts it into the upstream request and strips it
    // from the body — and it is set only from the header, never
    // from a client-supplied body field. It stays in the cache key:
    // beta flags shape the response.
    if let Some(obj) = routed_body.as_object_mut() {
        obj.remove("_vibe_anthropic_beta");
    }
    if let Some(beta) = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| {
            !v.is_empty() && v.len() <= 1024 && v.bytes().all(|b| (0x20..=0x7e).contains(&b))
        })
    {
        routed_body["_vibe_anthropic_beta"] = Value::String(beta.to_string());
    }

    let role = headers
        .get("x-vibe-role")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let cache_generation = state.cache.generation();
    let cache_key = if !streaming && state.cache_enabled() && !is_retry {
        Some(vibe_router_cache::compute_request_cache_key(
            &effective_model,
            &routed_body,
        ))
    } else {
        None
    };

    if let Some(key) = &cache_key {
        if let Some(hit) = state.cache.get(key) {
            tracing::info!(model = %requested_model, "Anthropic cache HIT");
            record_cache_hit(&state, &requested_model, false, hit.usage, role.clone());
            let anthropic_resp =
                vibe_router_translate::openai_to_anthropic_response(&hit.body, &requested_model);
            let mut resp = (StatusCode::OK, Json(anthropic_resp)).into_response();
            attach_telemetry_headers(&mut resp, Some(0), 0, true, "cache");
            return resp;
        }
    }

    // Refresh the cached daily-spend total (throttled) so the
    // budget gate answers from current recorded spend.
    state.refresh_budget().await;
    let routed = router.route(routed_body).await;

    match routed {
        Ok(routed) => {
            let candidate = routed.candidate;
            let provider = routed.provider;

            match routed.response {
                UpstreamResponse::Json {
                    body: openai_resp_body,
                    ..
                } => {
                    let mut final_openai = openai_resp_body;
                    if final_openai.is_object() {
                        final_openai["model"] = Value::String(requested_model.clone());
                    }
                    let usage = routed
                        .usage
                        .unwrap_or_else(|| vibe_router_core::Usage::estimated(0, 0));
                    // Fallback-served answers are not cached (see
                    // the OpenAI path).
                    if routed.fell_back_past == 0 {
                        if let Some(key) = &cache_key {
                            state.cache.put_if_generation(
                                cache_generation,
                                key.clone(),
                                final_openai.clone(),
                                Some(usage),
                            );
                        }
                    }
                    let rec = record_for(
                        &requested_model,
                        &candidate,
                        &provider,
                        StatusCode::OK.as_u16(),
                        false,
                        &usage,
                        started,
                        routed.fell_back_past as u32,
                        role,
                    );
                    let cost = state.record_usage(rec).await;
                    state
                        .health
                        .record_provider_latency(&provider, started.elapsed().as_millis() as u64);

                    let anthropic_resp = vibe_router_translate::openai_to_anthropic_response(
                        &final_openai,
                        &requested_model,
                    );
                    let latency_ms = started.elapsed().as_millis() as u64;
                    let mut resp = (StatusCode::OK, Json(anthropic_resp)).into_response();
                    attach_telemetry_headers(&mut resp, cost, latency_ms, false, &provider);
                    resp
                }
                UpstreamResponse::Stream { mut events, .. } => {
                    let combo = candidate.combo.clone();
                    let served_model = candidate.model.clone();
                    let provider_echo = provider.clone();
                    let state2 = state.clone();
                    let started2 = started;
                    let failovers = routed.fell_back_past as u32;
                    let request_model = requested_model.clone();
                    let role_clone = role.clone();

                    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
                    let mut stream_state =
                        vibe_router_translate::AnthropicStreamState::new(&requested_model);

                    tokio::spawn(async move {
                        let mut acc = vibe_router_translate::UsageAccumulator::new();
                        // Mirrors the OpenAI streaming path: only a stream
                        // that terminates via [DONE] / StreamEvent::Done
                        // counts as completed (200). A mid-stream error, an
                        // incomplete termination, or a client disconnect
                        // records 502.
                        let mut completed = false;
                        'stream: while let Some(event) = events.recv().await {
                            match event {
                                vibe_router_core::StreamEvent::Chunk(chunk_data) => {
                                    acc.observe(&chunk_data);
                                    let anthropic_events =
                                        vibe_router_translate::openai_chunk_to_anthropic_events(
                                            &chunk_data,
                                            &mut stream_state,
                                        );
                                    for ev in anthropic_events {
                                        if tx.send(ev.into_bytes()).await.is_err() {
                                            // Client disconnected: stop at
                                            // once. Breaking the loop drops
                                            // `events`, tearing the upstream
                                            // connection down instead of
                                            // draining it to nowhere.
                                            break 'stream;
                                        }
                                    }
                                }
                                vibe_router_core::StreamEvent::Done => {
                                    let done_evs =
                                        vibe_router_translate::openai_chunk_to_anthropic_events(
                                            "[DONE]",
                                            &mut stream_state,
                                        );
                                    for ev in done_evs {
                                        if tx.send(ev.into_bytes()).await.is_err() {
                                            break 'stream;
                                        }
                                    }
                                    // An in-stream error payload already
                                    // terminated the message with an error
                                    // event: Done after it is not success.
                                    completed = !stream_state.errored;
                                    break;
                                }
                                vibe_router_core::StreamEvent::Error(err) => {
                                    tracing::warn!("anthropic stream error: {err}");
                                    // The client must learn the stream died:
                                    // an `error` event followed by
                                    // `message_stop`, instead of a silent
                                    // hang with no terminal event.
                                    for ev in vibe_router_translate::anthropic_stream_error_events(
                                        &mut stream_state,
                                        &err,
                                    ) {
                                        if tx.send(ev.into_bytes()).await.is_err() {
                                            break 'stream;
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        // A stream that ended without [DONE] (channel
                        // closed, no Done/Error event) still owes the
                        // client its terminal events: flush the
                        // deferred finish with the best-known usage.
                        // No-op when Done/Error already terminated the
                        // message; on client disconnect the send simply
                        // fails and is ignored. `completed` is
                        // untouched — an unterminated stream still
                        // records 502 below.
                        if !stream_state.finished {
                            for ev in vibe_router_translate::anthropic_stream_finish_events(
                                &mut stream_state,
                            ) {
                                if tx.send(ev.into_bytes()).await.is_err() {
                                    break;
                                }
                            }
                        }
                        let final_usage = acc.finish();
                        let mut cand_rec = Candidate::direct(&served_model);
                        cand_rec.combo = combo;
                        let rec = record_for(
                            &request_model,
                            &cand_rec,
                            &provider_echo,
                            if completed { 200 } else { 502 },
                            true,
                            &final_usage,
                            started2,
                            failovers,
                            role_clone,
                        );
                        let _ = state2.record_usage(rec).await;
                        state2.health.record_provider_latency(
                            &provider_echo,
                            started2.elapsed().as_millis() as u64,
                        );
                    });

                    let stream = tokio_stream_from_receiver(rx);
                    let latency_ms = started.elapsed().as_millis() as u64;
                    let mut resp = Response::new(Body::from_stream(stream));
                    resp.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream; charset=utf-8"),
                    );
                    resp.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                    attach_telemetry_headers(&mut resp, Some(0), latency_ms, false, &provider);
                    resp
                }
                UpstreamResponse::Transport(e) => anthropic_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                    &format!("upstream transport error: {}", e.message),
                ),
            }
        }
        Err(err) => {
            // Record identically to the OpenAI error path: a routed
            // failure is a usage row (status, requested model, zero
            // usage, role) on both surfaces, or dashboards and
            // aggregates silently undercount Anthropic traffic.
            let mut rec = record_for(
                &requested_model,
                &Candidate::direct(&requested_model),
                "",
                err.status(),
                false,
                &vibe_router_core::Usage::default(),
                started,
                0,
                role,
            );
            rec.error_code = Some(err.code().to_string());
            state.record_usage_deferred(rec);
            anthropic_error_for(&err)
        }
    }
}

/// The presented API key, from `Authorization: Bearer …` or `X-API-Key`.
fn presented_key(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer)
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        })
}

pub(crate) fn check_auth(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Option<Response> {
    let presented = presented_key(headers);
    if state.auth.lock().verify(presented) {
        None
    } else {
        Some(error_response(&RouterError::Unauthorized(
            "Missing or invalid API key".into(),
        )))
    }
}

/// Read-only GET surfaces (`/v1/models`, `/v1/assignment`, and the
/// same handler under `/api/assignment`) accept either an inference
/// key or a configured admin key: the dashboard holds only the admin
/// key, and listing models/assignments spends no inference quota.
/// Inference endpoints (`/v1/chat/completions`, `/v1/messages`) keep
/// requiring an inference key — an admin key alone cannot spend.
pub(crate) fn check_auth_readonly(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Option<Response> {
    let presented = presented_key(headers);
    if state.auth.lock().verify(presented) {
        return None;
    }
    if let Some(admin) = &*state.admin_auth.lock() {
        if admin.verify(presented) {
            return None;
        }
    }
    Some(error_response(&RouterError::Unauthorized(
        "Missing or invalid API key".into(),
    )))
}

/// Same check as [`check_auth`], but the failure is an Anthropic envelope
/// for `/v1/messages` clients.
pub(crate) fn check_auth_anthropic(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
) -> Option<Response> {
    let presented = presented_key(headers);
    if state.auth.lock().verify(presented) {
        None
    } else {
        Some(anthropic_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "Missing or invalid API key",
        ))
    }
}

/// Record a cache hit as a zero-cost usage row so dashboards and totals reflect
/// cached traffic. `cached = true` keeps it distinct from a reported upstream
/// response, and pricing forces cost to zero. Deferred (bounded
/// spawn): the response's cost header is hardcoded 0, so awaiting
/// storage would only put store latency on the cache-hit path —
/// the fastest path there is.
fn record_cache_hit(
    state: &Arc<AppState>,
    requested: &str,
    streamed: bool,
    usage: Option<vibe_router_core::Usage>,
    role: Option<String>,
) {
    let usage = usage.unwrap_or_default();
    let rec = vibe_router_storage::UsageRecord {
        requested_model: requested.to_string(),
        served_model: "cache".to_string(),
        provider: "cache".to_string(),
        status: 200,
        streamed,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        usage_estimated: usage.estimated,
        cached: true,
        role,
        ..vibe_router_storage::UsageRecord::default()
    };
    state.record_usage_deferred(rec);
}

#[allow(clippy::too_many_arguments)]
fn record_for(
    requested: &str,
    candidate: &Candidate,
    provider: &str,
    status: u16,
    streamed: bool,
    usage: &vibe_router_core::Usage,
    started: Instant,
    failovers: u32,
    role: Option<String>,
) -> vibe_router_storage::UsageRecord {
    // Cost is priced once by the storage owner against the persisted rate
    // table (see `AppState::record_usage`); the row starts unpriced here.
    vibe_router_storage::UsageRecord {
        requested_model: requested.to_string(),
        served_model: candidate.model.clone(),
        provider: provider.to_string(),
        combo: candidate.combo.clone(),
        status,
        streamed,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        usage_estimated: usage.estimated,
        latency: started.elapsed(),
        failovers,
        role,
        ..vibe_router_storage::UsageRecord::default()
    }
}

fn attach_telemetry_headers(
    resp: &mut Response,
    // `None` = cost unknown (usage record failed): omit the header
    // rather than claim $0.
    cost_micros: Option<u64>,
    latency_ms: u64,
    cache_hit: bool,
    provider: &str,
) {
    let h = resp.headers_mut();
    if let Some(cost_micros) = cost_micros {
        if let Ok(cv) = HeaderValue::from_str(&cost_micros.to_string()) {
            h.insert("x-vibe-router-cost-micros", cv.clone());
            h.insert("x-vr-cost-micros", cv);
        }
    }
    if let Ok(lv) = HeaderValue::from_str(&latency_ms.to_string()) {
        h.insert("x-vibe-router-latency-ms", lv.clone());
        h.insert("x-vr-latency-ms", lv);
    }
    let cache_val = if cache_hit {
        HeaderValue::from_static("HIT")
    } else {
        HeaderValue::from_static("MISS")
    };
    h.insert("x-vibe-router-cache", cache_val.clone());
    h.insert("x-vr-cache", cache_val);

    if !provider.is_empty() {
        if let Ok(pv) = HeaderValue::from_str(provider) {
            h.insert("x-vibe-router-provider", pv.clone());
            h.insert("x-vr-provider", pv);
        }
    }
}

fn error_response(err: &RouterError) -> Response {
    crate::error::into_response(err)
}

/// Bridge the channel-based SSE relay into an axum response body.
///
/// The relay task pushes encoded frames into a bounded channel;
/// `Body::from_stream` drains it into the client connection. When the client
/// disconnects, the body is dropped, the channel closes, and the relay's send
/// fails — stopping the relay, which drops the upstream receiver and tears
/// down the provider connection. The relay's outcome (usage, completed) comes
/// back on a oneshot so the usage record can be written after the last byte.
fn stream_body(
    response: UpstreamResponse,
    candidate: Candidate,
    requested_model: &str,
    record: bool,
) -> (Body, tokio::sync::oneshot::Receiver<sse::StreamOutcome>) {
    const CHANNEL_CAPACITY: usize = 64;
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
    let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
    let model = requested_model.to_string();
    tokio::spawn(async move {
        let outcome = sse::relay(&candidate, response, &model, tx, record).await;
        let _ = outcome_tx.send(outcome);
    });
    let stream = tokio_stream_from_receiver(rx);
    (Body::from_stream(stream), outcome_rx)
}

/// Adapt an mpsc receiver into the `Stream` axum wants: frames arrive as plain
/// bytes and are wrapped in `Ok` here — the relay never produces a body error,
/// it simply stops on failure and the stream ends.
fn tokio_stream_from_receiver(
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> impl futures_util::stream::Stream<Item = Result<Vec<u8>, std::convert::Infallible>> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx).map(|opt| opt.map(Ok)))
}

pub(crate) use crate::state::MODEL_AGGREGATE_WINDOW;

/// `GET /v1/models` — every addressable id: concrete provider/model entries
/// plus combo names, exactly what resolution accepts.
///
/// Beyond the OpenAI shape, each entry carries additive model-intelligence
/// fields. Every one is present and `null` when unknown — never a guessed
/// value: `context_length`, `max_output`, `supports_tools`, `free`,
/// `price_micros {prompt, completion}` (per million tokens),
/// `tier` / `quality_score` / `quality_source` (stated quality only),
/// `latency_p50_ms` / `success_rate` / `samples` / `success_samples`
/// (measured over the trailing 24h of recorded usage; when the
/// router has no measured samples, catalog-stated latency figures
/// are advertised in `latency_p50_ms` / `success_rate` / `samples`
/// instead — measured always wins, whole-block, never merged
/// field-by-field; `success_samples` is measured-only and stays
/// null for stated figures), and
/// `rpm_used` / `rpm_limit` / `observed_limit` (live rate-limit state,
/// previously admin-only). `effort_levels` and combo `models` keep their
/// established present-when-known shape.
pub async fn models(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(err) = check_auth_readonly(&state, &headers) {
        return err;
    }
    let registry = router_registry(&state);
    let mut list = registry.list();

    // Explicitly persisted rates are the operator's current stated price
    // and win over a catalog/config declaration. Embedded default rates
    // are excluded by `get_rates`: they estimate cost, they do not state
    // what this provider charges.
    // A storage failure is a 500, not an empty rate table: serving
    // the list with persisted prices silently dropped would
    // misstate what every model costs.
    let rates = match state.backend.get_rates().await {
        Ok(rates) => rates,
        Err(e) => return persistence_error(&e.to_string()),
    };
    for info in list
        .iter_mut()
        .filter(|m| m.owned_by != "combo" && m.owned_by != "alias")
    {
        let upstream_id = info.id.split_once('/').map(|(_, m)| m);
        let rate = rates
            .get(&info.id)
            .or_else(|| upstream_id.and_then(|m| rates.get(m)));
        if let Some(rate) = rate {
            info.price_micros = Some(PriceMicros {
                prompt: rate.prompt_micros,
                completion: rate.completion_micros,
            });
            info.free = Some(rate.prompt_micros == 0 && rate.completion_micros == 0);
        }
    }

    // Re-aggregate combo price/free from the final member values, so a
    // persisted rate cannot leave a combo claiming a stale price.
    let by_id: HashMap<String, ModelInfo> =
        list.iter().map(|m| (m.id.clone(), m.clone())).collect();
    for info in list.iter_mut().filter(|m| m.owned_by == "combo") {
        let members: Vec<Option<&ModelInfo>> = info
            .models
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|m| by_id.get(m))
            .collect();
        info.free = combo_all_bool(members.iter().map(|m| m.and_then(|i| i.free)));
        let mut prices = members.iter().map(|m| m.and_then(|i| i.price_micros));
        info.price_micros = match prices.next() {
            Some(Some(first)) if prices.all(|p| p == Some(first)) => Some(first),
            _ => None,
        };
    }

    // Aliases advertise their resolved target's metadata: an alias is the
    // same addressable model under a shorter name.
    let by_id: HashMap<String, ModelInfo> =
        list.iter().map(|m| (m.id.clone(), m.clone())).collect();
    let mut alias_targets: HashMap<String, String> = HashMap::new();
    for info in list.iter_mut().filter(|m| m.owned_by == "alias") {
        let target = registry.resolve_alias(&info.id);
        if target != info.id {
            if let Some(t) = by_id.get(&target) {
                info.effort_levels = t.effort_levels.clone();
                info.models = t.models.clone();
                info.context_length = t.context_length;
                info.max_output = t.max_output;
                info.supports_tools = t.supports_tools;
                info.supports_vision = t.supports_vision;
                info.free = t.free;
                info.price_micros = t.price_micros;
                info.tier = t.tier;
                info.quality_score_milli = t.quality_score_milli;
                info.quality_source = t.quality_source.clone();
                info.stated_latency_p50_ms = t.stated_latency_p50_ms;
                info.stated_success_rate_milli = t.stated_success_rate_milli;
                info.stated_samples = t.stated_samples;
            }
            alias_targets.insert(info.id.clone(), target);
        }
    }

    let aggregates = match state
        .backend
        .get_model_usage_aggregates(MODEL_AGGREGATE_WINDOW)
        .await
    {
        Ok(aggregates) => aggregates,
        // Never feed an error-shaped empty map into the registry:
        // it would wipe the measured stats ordering relies on.
        Err(e) => return persistence_error(&e.to_string()),
    };
    // Offer the measured aggregates to the registry for auto-combo
    // member ordering and combo latency ordering (throttled
    // inside; ordering only, never a routing gate).
    state.feed_measured_stats(&aggregates);
    let health: HashMap<String, vibe_router_health::ModelHealth> = state
        .health
        .snapshot()
        .into_iter()
        .map(|h| (h.model.clone(), h))
        .collect();

    let created = now_unix_seconds();
    let data: Vec<Value> = list
        .into_iter()
        .map(|m| {
            let aggregate = aggregates
                .get(&m.id)
                .or_else(|| alias_targets.get(&m.id).and_then(|t| aggregates.get(t)))
                .filter(|a| a.samples >= 1);
            // Measured figures win whole-block; with no measured
            // samples the catalog-stated figures are advertised.
            // The two bases are never merged field-by-field — a
            // stated success rate beside a measured latency would
            // imply one sample set behind both.
            let (latency_p50_ms, success_rate, samples, success_samples) = match aggregate {
                Some(a) => (
                    a.latency_p50_ms,
                    Some(a.success_rate),
                    Some(a.samples),
                    Some(a.success_samples),
                ),
                None => (
                    m.stated_latency_p50_ms,
                    m.stated_success_rate_milli.map(|s| f64::from(s) / 1000.0),
                    m.stated_samples,
                    None,
                ),
            };
            // Rate-limit state is per concrete model. Combos advertise
            // null here — member quotas are separate and a summed figure
            // would promise capacity failover cannot guarantee; members
            // carry their own values. Aliases read their target's state.
            let health_key = if m.owned_by == "alias" {
                alias_targets.get(&m.id).map(String::as_str)
            } else if m.owned_by == "combo" {
                None
            } else {
                Some(m.id.as_str())
            };
            let model_health = health_key.and_then(|k| health.get(k));
            let mut entry = json!({
                "id": m.id,
                "object": "model",
                "created": created,
                "owned_by": m.owned_by,
                "context_length": m.context_length,
                "max_output": m.max_output,
                "supports_tools": m.supports_tools,
                "supports_vision": m.supports_vision,
                "free": m.free,
                "price_micros": m.price_micros.map(|p| json!({
                    "prompt": p.prompt,
                    "completion": p.completion,
                })),
                // Stated quality only (catalog/config declaration);
                // null when no source has stated one. Never derived
                // from the model id or parameter count.
                "tier": m.tier.map(|t| t.as_str()),
                "quality_score": m.quality_score_milli.map(|s| f64::from(s) / 1000.0),
                "quality_source": m.quality_source,
                "latency_p50_ms": latency_p50_ms,
                "success_rate": success_rate,
                "samples": samples,
                // Additive: successes behind latency_p50_ms, so a
                // client can apply the same evidence floor the
                // router does. Measured-only: deriving it from a
                // stated rate would fabricate a count.
                "success_samples": success_samples,
                "rpm_used": model_health.map(|h| h.rpm_used),
                // 0 in the tracker means "no configured limit": unknown
                // on the wire, not a limit of zero.
                "rpm_limit": model_health.map(|h| h.rpm_limit).filter(|l| *l > 0),
                "observed_limit": model_health
                    .and_then(|h| h.observed_limit.as_ref())
                    .and_then(|o| serde_json::to_value(o).ok()),
            });
            if let Some(levels) = &m.effort_levels {
                entry["effort_levels"] = json!(levels);
            }
            if let Some(members) = &m.models {
                entry["models"] = json!(members);
            }
            entry
        })
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

/// Tri-state combo aggregation: true only when all members are
/// known-true, false when any is known-false, otherwise unknown.
fn combo_all_bool(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut all_known_true = true;
    let mut any = false;
    for value in values {
        any = true;
        match value {
            Some(true) => {}
            Some(false) => return Some(false),
            None => all_known_true = false,
        }
    }
    (any && all_known_true).then_some(true)
}

fn router_registry(state: &Arc<AppState>) -> Arc<vibe_router_providers::Registry> {
    state.registry.clone()
}

// ---------------------------------------------------------------- /api (dashboard)

/// `GET /api/status` — return full payload of active providers, combos, and health metrics.
pub async fn api_status(State(state): State<Arc<AppState>>) -> Response {
    let health = state.health.snapshot();
    // `auth_required` describes this admin surface: with distinct
    // admin keys configured it is true even when inference is open.
    // The explicit additive fields say which surface is which.
    let inference_auth_required = state.auth.lock().enabled();
    let admin_keys_configured = state.admin_auth.lock().is_some();
    let admin_auth_required = admin_keys_configured || inference_auth_required;
    let registry = state.registry.clone();
    state.sqlite.flush().await;
    let totals = match state.store.totals() {
        Ok(totals) => totals,
        Err(e) => return persistence_error(&e.to_string()),
    };

    let mut providers = Vec::new();
    for id in registry.provider_ids() {
        if let Some(p) = registry.provider(&id) {
            providers.push(json!({
                "id": p.id,
                "display_name": p.display_name,
                "base_url": p.transport.base_url,
                "models": p.models.iter().map(|m| &m.id).collect::<Vec<_>>(),
                "passthrough": p.passthrough,
                "from_file": registry.is_file_provider(&p.id),
            }));
        }
    }

    let auto_combos: std::collections::HashSet<String> =
        registry.auto_combo_names().into_iter().collect();
    let mut combos = Vec::new();
    for info in registry.list() {
        if info.owned_by == "combo" {
            if let Some(c) = registry.combo(&info.id) {
                combos.push(combo_json(&registry, &c, &auto_combos));
            }
        }
    }

    let now = std::time::Instant::now();
    let health_metrics: Vec<Value> = health
        .iter()
        .map(|h| {
            json!({
                "model": h.model,
                "cooling": h.is_cooling(),
                "cooling_until_ms": h.cooling_until.map(|t| {
                    t.checked_duration_since(now).map(|d| d.as_millis()).unwrap_or(0)
                }),
                "backoff_level": h.backoff_level,
                "rpm_used": h.rpm_used,
                // 0 means "no configured limit": null on the wire,
                // consistent with GET /v1/models.
                "rpm_limit": (h.rpm_limit > 0).then_some(h.rpm_limit),
                "last_error_status": h.last_error.as_ref().map(|e| e.status),
            })
        })
        .collect();

    Json(json!({
        "endpoint": format!("http://{}/v1", state.bind_addr),
        "auth_required": admin_auth_required,
        "admin_auth_required": admin_auth_required,
        "inference_auth_required": inference_auth_required,
        "admin_keys_configured": admin_keys_configured,
        "models_tracked": health.len(),
        "providers": providers,
        "combos": combos,
        "health": health_metrics,
        "totals": {
            "requests": totals.requests,
            "succeeded": totals.succeeded,
            "failed": totals.failed,
            "prompt_tokens": totals.prompt_tokens,
            "completion_tokens": totals.completion_tokens,
            "estimated_usage_rows": totals.estimated_usage_rows,
        },
        "cache": state.cache.stats(),
    }))
    .into_response()
}

/// `GET /api/cache/stats` — cache metrics for dashboards and agents.
pub async fn api_cache_stats(State(state): State<Arc<AppState>>) -> Response {
    Json(state.cache.stats()).into_response()
}

/// `POST /api/cache/purge` — drop every cached prompt/response.
pub async fn api_cache_purge(State(state): State<Arc<AppState>>) -> Response {
    state.cache.purge();
    tracing::info!("prompt cache purged via API");
    Json(json!({"status": "purged"})).into_response()
}

/// `GET /api/providers` — providers with per-model health.
pub async fn api_providers(State(state): State<Arc<AppState>>) -> Response {
    let registry = state.registry.clone();
    let health = state.health.snapshot();
    // Stored runtime providers carry the operator's enabled flag;
    // disabled ones are not in the registry at all (they must not
    // route or be advertised), so the list merges both sources or
    // a disabled provider would be invisible and un-re-enableable.
    let stored = match state.store.list_providers() {
        Ok(stored) => stored,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let stored_enabled: HashMap<&str, Option<bool>> = stored
        .iter()
        .map(|rp| (rp.id.as_str(), rp.enabled))
        .collect();
    let mut out = Vec::new();
    for id in registry.provider_ids() {
        let Some(p) = registry.provider(&id) else {
            continue;
        };
        // A file provider always serves (config has no enabled
        // flag); a runtime registration serves unless explicitly
        // disabled in storage.
        let enabled = registry.is_file_provider(&p.id)
            || stored_enabled
                .get(p.id.as_str())
                .copied()
                .flatten()
                .unwrap_or(true);
        let models: Vec<Value> = p
            .models
            .iter()
            .map(|m| {
                let qualified = format!("{}/{}", p.id, m.id);
                let h = health.iter().find(|x| x.model == qualified);
                let health_word = match h {
                    Some(x) if x.is_cooling() => "cooling",
                    Some(_) => "healthy",
                    None => "unknown",
                };
                json!({"id": m.id, "health": health_word})
            })
            .collect();
        out.push(json!({
            "id": p.id,
            "display_name": p.display_name,
            "base_url": p.transport.base_url,
            "from_file": registry.is_file_provider(&p.id),
            "passthrough": p.passthrough,
            "enabled": enabled,
            "key_count": p.key_pool.total_keys(),
            "healthy_keys": p.key_pool.healthy_keys(),
            "models": models,
        }));
    }
    // Disabled runtime providers: stored but deliberately absent
    // from the registry. List them (enabled: false) so the
    // operator can see and re-enable them; models report health
    // "unknown" because nothing is serving them.
    for rp in &stored {
        if rp.enabled != Some(false)
            || registry.is_file_provider(&rp.id)
            || registry.provider(&rp.id).is_some()
        {
            continue;
        }
        let built = vibe_router_providers::build_provider(&crate::state::provider_from_runtime(rp));
        let models: Vec<Value> = rp
            .models
            .iter()
            .map(|m| json!({"id": m.id, "health": "unknown"}))
            .collect();
        out.push(json!({
            "id": rp.id,
            "display_name": built.display_name,
            "base_url": rp.base_url,
            "from_file": false,
            "passthrough": rp.passthrough,
            "enabled": false,
            "key_count": built.key_pool.total_keys(),
            "healthy_keys": 0,
            "models": models,
        }));
    }
    Json(Value::Array(out)).into_response()
}

#[derive(serde::Deserialize)]
pub struct ProviderInput {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub auth_scheme: Option<String>,
    #[serde(default)]
    pub auth_secret: Option<String>,
    /// Multiple API keys for pool rotation.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// "round-robin" (default) or "least-loaded".
    #[serde(default)]
    pub key_strategy: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub models: Vec<RuntimeModelInput>,
    #[serde(default)]
    pub passthrough: bool,
    /// Explicit enable/disable. Absent preserves the stored value on
    /// update (new providers default to enabled).
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(serde::Deserialize)]
pub struct RuntimeModelInput {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub free: Option<bool>,
    #[serde(default)]
    pub price_micros: Option<vibe_router_storage::PriceMicros>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quality_score: Option<f64>,
    #[serde(default)]
    pub quality_source: Option<String>,
}

/// `POST /api/providers` — add or update a runtime provider.
pub async fn api_provider_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<ProviderInput>,
) -> Response {
    let id = input.id.trim().to_string();
    if id.is_empty() {
        return bad_request("provider id is required");
    }
    if id.contains('/') {
        return bad_request("provider id cannot contain `/`");
    }
    let base_url = input.base_url.trim().to_string();
    if base_url.is_empty()
        || (!base_url.starts_with("http://") && !base_url.starts_with("https://"))
    {
        return bad_request("base_url must start with http:// or https://");
    }

    // A runtime provider must not shadow a trusted config-file provider by id.
    // The registry enforces the same precedence (file wins over a
    // runtime registration of the same id), so this rejects even when
    // a shadowed runtime registration already exists: editing that
    // registration through the API would silently not take effect
    // while the file provider serves. Remove the file provider (or
    // edit the file) to manage this id at runtime.
    if state.registry.is_file_provider(&id) {
        return file_managed_error(format!(
            "provider `{id}` is declared in the config file and cannot be overridden at runtime"
        ));
    }
    // A format typo must not silently become OpenAI (config parity).
    if let Some(format) = input.format.as_deref() {
        if !format.trim().is_empty() && format.parse::<vibe_router_core::WireFormat>().is_err() {
            return bad_request(&format!(
                "unknown format `{format}` (expected `openai` or `anthropic`)"
            ));
        }
    }

    // Runtime secrets must be literals: `env:`/`file:` references would let an
    // attacker exfiltrate host secrets to a chosen base_url.
    if let Some(secret) = &input.auth_secret {
        if is_forbidden_runtime_secret(secret) {
            return bad_request("runtime providers cannot use `env:` or `file:` secret references");
        }
    }
    if input
        .api_keys
        .iter()
        .any(|k| is_forbidden_runtime_secret(k))
    {
        return bad_request("runtime api_keys cannot use `env:` or `file:` secret references");
    }
    // Header values are resolved at request time too (`env:`/`file:`), so they
    // are the same exfiltration vector as the auth secret: a runtime provider
    // must not smuggle host secrets to a chosen base_url via a custom header.
    if input
        .headers
        .iter()
        .any(|(_, v)| is_forbidden_runtime_secret(v))
    {
        return bad_request(
            "runtime provider headers cannot use `env:` or `file:` secret references",
        );
    }

    // SSRF guard on the upstream target.
    if let Err(e) = validate_upstream_url(&base_url, state.allow_local_upstreams()).await {
        return bad_request(&e);
    }

    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    // Re-check under the mutation lock: the enabled-preservation
    // read, persist, and publish below are one atomic unit
    // against other admin mutations.
    if state.registry.is_file_provider(&id) {
        return file_managed_error(format!(
            "provider `{id}` is declared in the config file and cannot be overridden at runtime"
        ));
    }
    let rp = vibe_router_storage::RuntimeProvider {
        id: id.clone(),
        display_name: input.display_name.clone(),
        base_url,
        format: input.format.clone(),
        auth_scheme: input.auth_scheme.clone(),
        auth_secret: input.auth_secret.clone(),
        api_keys: input.api_keys.clone(),
        key_strategy: input.key_strategy.clone(),
        headers: input.headers.clone(),
        models: input
            .models
            .into_iter()
            .map(|m| vibe_router_storage::RuntimeModel {
                id: m.id,
                name: m.name,
                context: m.context,
                max_output: m.max_output,
                effort_levels: m.effort_levels,
                supports_tools: m.supports_tools,
                supports_vision: m.supports_vision,
                free: m.free,
                price_micros: m.price_micros,
                tier: m.tier,
                quality_score: m.quality_score,
                quality_source: m.quality_source,
            })
            .collect(),
        passthrough: input.passthrough,
        enabled: input.enabled,
        last_health_check: None,
    };

    // Effective enabled: explicit input wins, an absent field
    // preserves the stored value (the store's upsert does the
    // same), and a brand-new provider defaults to enabled.
    // On storage error, refuse rather than guess `enabled`: the
    // guess could silently re-enable a provider the operator
    // disabled.
    let stored = match state.store.list_providers() {
        Ok(stored) => stored,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let stored_enabled = stored.iter().find(|p| p.id == id).and_then(|p| p.enabled);
    let enabled = input.enabled.or(stored_enabled).unwrap_or(true);

    // Persist first; only publish to the live registry once durable, so a
    // storage failure surfaces as a real error instead of a phantom 201.
    if let Err(e) = state.store.upsert_provider(&rp) {
        return persistence_error(&e.to_string());
    }
    // A disabled provider is stored but never registered: it must
    // not route or be advertised until re-enabled. Disabling a
    // live provider deregisters it immediately.
    if enabled {
        // Clear any remembered disable first, or the registry
        // guard would hide the registration being restored.
        state.registry.set_provider_disabled(&id, false);
        let p_cfg = crate::state::provider_from_runtime(&rp);
        let config_provider = vibe_router_providers::build_provider(&p_cfg);
        state.registry.set_runtime_provider(config_provider);
    } else {
        // Remember the disable, not just the deregistration: a
        // later catalog sync / discovery pass must not re-register
        // this id anonymously.
        state.registry.set_provider_disabled(&id, true);
        state.registry.remove_runtime_provider(&id);
    }
    // Runtime declarations may state prices; pricing must see them.
    state.refresh_declared_rates();
    state.cache.purge();
    tracing::info!(provider = %id, enabled, "runtime provider saved");
    (
        StatusCode::CREATED,
        Json(json!({"id": id, "status": "saved"})),
    )
        .into_response()
}

fn persistence_error(msg: &str) -> Response {
    admin_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("persistence failed: {msg}"),
        "server_error",
        "persistence_failed",
    )
}

/// `DELETE /api/providers/:id` — remove a runtime provider. A runtime
/// registration shadowed by a file provider of the same id can still
/// be deleted (the file provider keeps serving); a file-only id is
/// rejected, it is managed in the config file.
pub async fn api_provider_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    if state.registry.is_file_provider(&id) && !state.registry.runtime_provider_ids().contains(&id)
    {
        return file_managed_error(format!(
            "`{id}` is declared in the config file; remove it from vibe-router.toml"
        ));
    }
    // Delete durably first: a storage failure must surface, not be
    // swallowed behind a 204 while the row resurrects on restart.
    if let Err(e) = state.store.delete_provider(&id) {
        return persistence_error(&e.to_string());
    }
    state.registry.remove_runtime_provider(&id);
    // The stored provider is gone, so its disable is forgotten too:
    // the id is free for catalog/discovery registration again.
    state.registry.set_provider_disabled(&id, false);
    // A removed provider's declared prices stop pricing with it.
    state.refresh_declared_rates();
    // Routing changed: a cached answer for a now-removed model must not
    // survive.
    state.cache.purge();
    StatusCode::NO_CONTENT.into_response()
}

/// One combo in an admin payload. `auto` / `origin` distinguish
/// generated same-model auto-combos from file/runtime combos so the
/// UI does not offer delete on a combo that would regenerate.
fn combo_json(
    registry: &vibe_router_providers::Registry,
    combo: &vibe_router_core::Combo,
    auto_combos: &std::collections::HashSet<String>,
) -> Value {
    let auto = auto_combos.contains(&combo.name)
        && !registry.is_file_combo(&combo.name)
        && !registry.runtime_combo_names().contains(&combo.name);
    json!({
        "name": combo.name,
        "description": combo.description,
        "models": combo.models,
        "from_file": registry.is_file_combo(&combo.name),
        "auto": auto,
        "origin": if auto {
            "auto"
        } else if registry.is_file_combo(&combo.name) {
            "file"
        } else {
            "runtime"
        },
    })
}

/// `GET /api/combos` — file and runtime combos with provenance.
pub async fn api_combos(State(state): State<Arc<AppState>>) -> Response {
    let registry = state.registry.clone();
    let auto_combos: std::collections::HashSet<String> =
        registry.auto_combo_names().into_iter().collect();
    let mut out = Vec::new();
    // Merged view (what resolution sees), tagged with origin.
    for info in registry.list() {
        if info.owned_by != "combo" {
            continue;
        }
        let Some(combo) = registry.combo(&info.id) else {
            continue;
        };
        out.push(combo_json(&registry, &combo, &auto_combos));
    }
    Json(Value::Array(out)).into_response()
}

#[derive(serde::Deserialize)]
pub struct ComboInput {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub models: Vec<String>,
}

/// `POST /api/combos` — create or replace a runtime combo. Model ids are
/// validated against the registry so a typo fails here, not at request time.
///
/// Shadow policy (deliberate asymmetry): a runtime combo *may* shadow a
/// file combo of the same name (runtime precedence is the documented
/// override path for routing preference, and deleting the runtime
/// combo restores the file one), while a runtime provider may not
/// shadow a file provider (it would redirect credentials to a new
/// base_url). Deleting a file-only provider/combo is 403 either way.
pub async fn api_combo_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<ComboInput>,
) -> Response {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return bad_request("combo name is required");
    }
    if name.contains('/') {
        return bad_request("combo names cannot contain `/` (reserved for provider/model ids)");
    }
    if input.models.is_empty() {
        return bad_request("a combo needs at least one model");
    }
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    let registry = state.registry.clone();
    // Members must be concrete provider/model ids: a combo,
    // alias, or self reference used to pass via resolve() and
    // then fail at request time masked as 503.
    if let Err(e) = registry.validate_combo_members(&name, &input.models) {
        return bad_request(&e);
    }
    // Persist the trimmed name first; only publish once durable.
    if let Err(e) = state
        .store
        .upsert_combo(&vibe_router_storage::RuntimeCombo {
            name: name.clone(),
            description: input.description.clone(),
            models: input.models.clone(),
            // Server-managed: None preserves the stored created_at.
            created_at: None,
            updated_at: None,
        })
    {
        return persistence_error(&e.to_string());
    }
    registry.set_runtime_combo(vibe_router_core::Combo {
        name: name.clone(),
        description: input.description.clone(),
        models: input.models.clone(),
        strategy: Default::default(),
    });
    state.cache.purge();
    tracing::info!(combo = %name, "runtime combo saved");
    (StatusCode::CREATED, Json(json!({"name": name}))).into_response()
}

/// `DELETE /api/combos/:name` — remove a runtime combo. A file-only
/// combo is not deletable here (403, like providers): it lives in the
/// TOML, and deleting from disk-config via an API would fight the
/// file watcher. A runtime shadow of a file combo deletes normally,
/// restoring the file combo.
pub async fn api_combo_delete(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    if state.registry.is_file_combo(&name) && !state.registry.runtime_combo_names().contains(&name)
    {
        return file_managed_error(format!(
            "`{name}` is declared in the config file; remove it from vibe-router.toml"
        ));
    }
    // Durable delete first, like providers: on storage failure the
    // combo stays live and the error surfaces.
    match state.store.delete_combo(&name) {
        Ok(_) => {
            state.registry.remove_runtime_combo(&name);
            // Routing changed: drop cached answers so a deleted combo
            // stops serving.
            state.cache.purge();
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => persistence_error(&e.to_string()),
    }
}

fn bad_request(msg: &str) -> Response {
    admin_error(
        StatusCode::BAD_REQUEST,
        msg,
        "invalid_request_error",
        "invalid_request",
    )
}

/// A file-declared entity the admin API may not override or delete:
/// one status (403) and envelope for shadow-create and file-delete.
fn file_managed_error(message: String) -> Response {
    admin_error(
        StatusCode::FORBIDDEN,
        &message,
        "permission_error",
        "file_managed",
    )
}

/// `GET /api/usage/recent?limit=N`
pub async fn api_usage_recent(
    State(state): State<Arc<AppState>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(50)
        .min(500);
    state.sqlite.flush().await;
    match state.store.recent(limit) {
        Ok(rows) => {
            let data: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.id,
                        "ts_ms": r.ts_ms,
                        "requested_model": r.record.requested_model,
                        "served_model": r.record.served_model,
                        "provider": r.record.provider,
                        "combo": r.record.combo,
                        "status": r.record.status,
                        "streamed": r.record.streamed,
                        "prompt_tokens": r.record.prompt_tokens,
                        "completion_tokens": r.record.completion_tokens,
                        // The flag travels with the numbers: the UI renders
                        // estimates with a ~, and this field is why it can.
                        "usage_estimated": r.record.usage_estimated,
                        "latency_ms": r.record.latency.as_millis() as u64,
                        "failovers": r.record.failovers,
                    })
                })
                .collect();
            Json(Value::Array(data)).into_response()
        }
        Err(e) => persistence_error(&e.to_string()),
    }
}

/// `GET /api/usage/totals`
pub async fn api_usage_totals(State(state): State<Arc<AppState>>) -> Response {
    state.sqlite.flush().await;
    match state.store.totals() {
        Ok(t) => Json(json!({
            "requests": t.requests,
            "succeeded": t.succeeded,
            "failed": t.failed,
            "prompt_tokens": t.prompt_tokens,
            "completion_tokens": t.completion_tokens,
            "estimated_usage_rows": t.estimated_usage_rows,
        }))
        .into_response(),
        Err(e) => persistence_error(&e.to_string()),
    }
}

/// `GET /api/costs` — cost breakdown and usage metrics (including p50/p95/p99 latency).
pub async fn api_costs(State(state): State<Arc<AppState>>) -> Response {
    let breakdown = match state.backend.get_cost_breakdown().await {
        Ok(breakdown) => breakdown,
        Err(e) => return persistence_error(&e.to_string()),
    };
    let metrics = match state.backend.get_usage_metrics().await {
        Ok(metrics) => metrics,
        Err(e) => return persistence_error(&e.to_string()),
    };
    Json(json!({
        "breakdown": breakdown,
        "metrics": metrics,
    }))
    .into_response()
}

/// `GET /api/health` — provider health, latencies, and circuit breaker states.
pub async fn api_health(State(state): State<Arc<AppState>>) -> Response {
    let circuits = state.health.circuit_snapshots();
    let models = state.health.snapshot();
    let models_json: Vec<Value> = models
        .into_iter()
        .map(|m| {
            let mut entry = json!({
                "model": m.model,
                "cooling": m.is_cooling(),
                "backoff_level": m.backoff_level,
                "rpm_used": m.rpm_used,
                "rpm_limit": (m.rpm_limit > 0).then_some(m.rpm_limit),
                "last_error": m.last_error.map(|e| json!({"status": e.status})),
            });
            // Backwards-compatible addition: `observed_limit` appears only
            // once the upstream has actually sent rate-limit headers for
            // this model; consumers written before it see the old shape.
            if let Some(observed) = &m.observed_limit {
                if let Ok(v) = serde_json::to_value(observed) {
                    entry["observed_limit"] = v;
                }
            }
            entry
        })
        .collect();
    Json(json!({
        "circuits": circuits,
        "models": models_json,
    }))
    .into_response()
}

/// `GET /api/aliases` — list all model aliases.
pub async fn api_aliases_list(State(state): State<Arc<AppState>>) -> Response {
    let aliases = state.registry.aliases();
    Json(json!({ "aliases": aliases })).into_response()
}

#[derive(serde::Deserialize)]
pub struct AliasInput {
    pub alias: String,
    pub target: String,
}

/// `POST /api/aliases` — register or update a virtual model alias.
pub async fn api_alias_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<AliasInput>,
) -> Response {
    let alias = input.alias.trim().to_string();
    let target = input.target.trim().to_string();
    if alias.is_empty() || target.is_empty() {
        return bad_request("alias and target cannot be empty");
    }
    if alias.contains('/') {
        return bad_request("alias names cannot contain `/`");
    }
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    // No shadowing a combo name, no cycles (constructible by
    // update before this check existed, or by two racing
    // creates without the mutation lock).
    if let Err(e) = state.registry.validate_alias(&alias, &target) {
        return bad_request(&e);
    }
    // The target must resolve to a real model, combo, or alias chain.
    if state.registry.resolve(&target).is_err() {
        return bad_request(&format!(
            "alias target `{target}` does not resolve to a known model or combo"
        ));
    }
    if let Err(e) = state.backend.save_alias(&alias, &target).await {
        return persistence_error(&e.to_string());
    }
    state.registry.set_alias(alias.clone(), target.clone());
    state.cache.purge();
    tracing::info!(alias = %alias, target = %target, "alias registered");
    (
        StatusCode::CREATED,
        Json(json!({"alias": alias, "target": target})),
    )
        .into_response()
}

/// `DELETE /api/aliases/:alias` — remove a virtual model alias.
pub async fn api_alias_delete(
    State(state): State<Arc<AppState>>,
    Path(alias): Path<String>,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    if let Err(e) = state.backend.delete_alias(&alias).await {
        return persistence_error(&e.to_string());
    }
    state.registry.remove_alias(&alias);
    state.cache.purge();
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/proxies` — list all registered tagged proxies.
pub async fn api_proxies_list(State(state): State<Arc<AppState>>) -> Response {
    // Proxy URLs routinely embed credentials (auto-discovered env proxies
    // included); the admin API must never echo them back.
    let list: Vec<_> = state
        .registry
        .proxies()
        .list()
        .into_iter()
        .map(|mut p| {
            p.url = vibe_router_providers::redact_proxy_url(&p.url);
            p
        })
        .collect();
    Json(json!({ "proxies": list })).into_response()
}

#[derive(serde::Deserialize)]
pub struct ProxyInput {
    pub id: String,
    pub url: String,
    pub tag: String,
    #[serde(default = "default_proxy_enabled")]
    pub enabled: bool,
    #[serde(default = "default_proxy_weight")]
    pub weight: u32,
}

fn default_proxy_enabled() -> bool {
    true
}

fn default_proxy_weight() -> u32 {
    1
}

/// `POST /api/proxies` — register a tagged proxy.
pub async fn api_proxy_create(
    State(state): State<Arc<AppState>>,
    AdminJson(input): AdminJson<ProxyInput>,
) -> Response {
    let tag: vibe_router_providers::ProxyTag = match input.tag.parse() {
        Ok(t) => t,
        Err(e) => return bad_request(&e),
    };
    let id = input.id.trim().to_string();
    let url = input.url.trim().to_string();
    if id.is_empty() {
        return bad_request("proxy id is required");
    }
    if let Err(e) = validate_upstream_url(&url, state.allow_local_upstreams()).await {
        return bad_request(&e);
    }
    let proxy = vibe_router_providers::ProxyEntry {
        id: id.clone(),
        url,
        tag,
        enabled: input.enabled,
        weight: input.weight.max(1),
    };
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    let record = crate::state::proxy_record_from_entry(&proxy);
    if let Err(e) = state.backend.save_proxy(&record).await {
        return persistence_error(&e.to_string());
    }
    state.registry.proxies().add(proxy.clone());
    let mut shown = proxy;
    shown.url = vibe_router_providers::redact_proxy_url(&shown.url);
    (StatusCode::CREATED, Json(json!({"proxy": shown}))).into_response()
}

/// `DELETE /api/proxies/:id` — remove a tagged proxy.
pub async fn api_proxy_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    // Serialize admin mutations across validate+persist+publish
    // (see AppState::admin_mutations).
    let _mutation = state.admin_mutations.lock().await;
    if let Err(e) = state.backend.delete_proxy(&id).await {
        return persistence_error(&e.to_string());
    }
    state.registry.proxies().remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/relay/worker.js` — Cloudflare Worker reverse-proxy script.
pub async fn api_relay_worker_script() -> Response {
    let mut resp = Response::new(Body::from(vibe_router_providers::CLOUDFLARE_WORKER_SCRIPT));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/javascript; charset=utf-8"),
    );
    resp
}

// ---------------------------------------------------------------- UI

/// `GET /` — the embedded dashboard.
pub async fn dashboard() -> Response {
    match vibe_router_ui::index() {
        Some(asset) => serve_asset(asset.data, asset.mime),
        None => (StatusCode::NOT_FOUND, "dashboard missing").into_response(),
    }
}

/// `GET /*path` — embedded static assets. Unknown `/api/*` and
/// `/v1/*` GETs land here (the wildcard wins over the fallback), so
/// they answer with the JSON 404 envelope of their surface instead of
/// the asset plain-text 404.
pub async fn asset(Path(path): Path<String>) -> Response {
    if let Some(rest) = path.strip_prefix("api/") {
        return admin_error(
            StatusCode::NOT_FOUND,
            &format!("no such endpoint: /api/{rest}"),
            "not_found_error",
            "not_found",
        );
    }
    if let Some(rest) = path.strip_prefix("v1/") {
        return openai_error_code(
            StatusCode::NOT_FOUND,
            &format!("no such endpoint: /v1/{rest}"),
            "not_found",
        );
    }
    match vibe_router_ui::get(&path) {
        Some(asset) => serve_asset(asset.data, asset.mime),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

fn serve_asset(data: impl AsRef<[u8]>, mime: &'static str) -> Response {
    let bytes = data.as_ref().to_vec();
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

// ---------------------------------------------------------------- router

pub fn router(state: Arc<AppState>) -> Router {
    // Every /api/* route sits behind authentication + CSRF middleware. The
    // dashboard supplies the session key as a Bearer token.
    let api = Router::new()
        .route("/assignment", get(get_assignment))
        .route("/status", get(api_status))
        .route("/providers", get(api_providers).post(api_provider_create))
        .route("/providers/:id", delete(api_provider_delete))
        .route("/combos", get(api_combos).post(api_combo_create))
        .route("/combos/:name", delete(api_combo_delete))
        .route("/aliases", get(api_aliases_list).post(api_alias_create))
        .route("/aliases/:alias", delete(api_alias_delete))
        .route("/proxies", get(api_proxies_list).post(api_proxy_create))
        .route("/proxies/:id", delete(api_proxy_delete))
        .route("/relay/worker.js", get(api_relay_worker_script))
        .route("/costs", get(api_costs))
        .route("/health", get(api_health))
        .route("/usage/recent", get(api_usage_recent))
        .route("/usage/totals", get(api_usage_totals))
        .route("/cache/stats", get(api_cache_stats))
        .route("/cache/purge", post(api_cache_purge))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            guard::admin_auth,
        ));

    Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/models", get(models))
        .route("/v1/assignment", get(get_assignment))
        // A GET on a POST-only inference endpoint used to answer with
        // axum's empty 405; clients that probe the endpoint get a JSON
        // error in their own envelope instead.
        .route(
            "/v1/chat/completions",
            get(|| async {
                openai_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method not allowed: use POST /v1/chat/completions",
                )
            }),
        )
        .route(
            "/v1/messages",
            get(|| async {
                anthropic_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "invalid_request_error",
                    "method not allowed: use POST /v1/messages",
                )
            }),
        )
        .nest("/api", api)
        .route("/", get(dashboard))
        .route("/*path", get(asset))
        .fallback(v1_fallback)
        // Vision payloads (base64 images) need headroom above axum's 2MB default.
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(state)
}

/// Unknown paths: an OpenAI 404 envelope under `/v1/*` (the old code
/// answered axum's empty 404/405, which API clients cannot parse), a plain
/// JSON 404 everywhere else.
async fn v1_fallback(uri: Uri) -> Response {
    let path = uri.path();
    if path.starts_with("/v1/") {
        openai_error_code(
            StatusCode::NOT_FOUND,
            &format!("no such endpoint: {path}"),
            "not_found",
        )
    } else {
        admin_error(
            StatusCode::NOT_FOUND,
            &format!("no such endpoint: {path}"),
            "not_found_error",
            "not_found",
        )
    }
}

#[cfg(test)]
mod storage_error_tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;
    use vibe_router_storage::{
        BackendError, BackendResult, Combo, ComboStore, CostBreakdown, ModelUsageAggregate,
        Provider, ProviderStore, ProxyRecord, Rates, RuntimeCombo, RuntimeProvider, StorageError,
        StorageResult, StoredUsage, Totals, UsageMetricsSummary, UsageRecord, UsageStore,
    };

    fn backend_err<T>() -> BackendResult<T> {
        Err(BackendError::Unavailable("stub storage down".into()))
    }
    fn store_err<T>() -> StorageResult<T> {
        Err(StorageError::Backend("stub storage down".into()))
    }

    struct FailingBackend;
    #[async_trait]
    impl vibe_router_storage::StorageBackend for FailingBackend {
        async fn get_providers(&self) -> BackendResult<Vec<Provider>> {
            backend_err()
        }
        async fn save_provider(&self, _p: &Provider) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_provider(&self, _id: &str) -> BackendResult<()> {
            backend_err()
        }
        async fn get_combos(&self) -> BackendResult<Vec<Combo>> {
            backend_err()
        }
        async fn save_combo(&self, _c: &Combo) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_combo(&self, _id: &str) -> BackendResult<()> {
            backend_err()
        }
        async fn get_aliases(&self) -> BackendResult<HashMap<String, String>> {
            backend_err()
        }
        async fn save_alias(&self, _a: &str, _t: &str) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_alias(&self, _a: &str) -> BackendResult<bool> {
            backend_err()
        }
        async fn get_proxies(&self) -> BackendResult<Vec<ProxyRecord>> {
            backend_err()
        }
        async fn save_proxy(&self, _p: &ProxyRecord) -> BackendResult<()> {
            backend_err()
        }
        async fn delete_proxy(&self, _id: &str) -> BackendResult<bool> {
            backend_err()
        }
        async fn record_usage(&self, _s: &UsageRecord) -> BackendResult<u64> {
            backend_err()
        }
        async fn get_usage_metrics(&self) -> BackendResult<UsageMetricsSummary> {
            backend_err()
        }
        async fn get_model_usage_aggregates(
            &self,
            _w: Duration,
        ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
            backend_err()
        }
        async fn get_spend_micros_since(&self, _s: i64) -> BackendResult<u64> {
            backend_err()
        }
        async fn get_cost_breakdown(&self) -> BackendResult<CostBreakdown> {
            backend_err()
        }
        async fn set_rate(&self, _m: &str, _r: Rates) -> BackendResult<()> {
            backend_err()
        }
        async fn get_rates(&self) -> BackendResult<HashMap<String, Rates>> {
            backend_err()
        }
    }

    struct FailingStore;
    impl UsageStore for FailingStore {
        fn append(&self, _r: UsageRecord) {}
        fn recent(&self, _l: u32) -> StorageResult<Vec<StoredUsage>> {
            store_err()
        }
        fn totals(&self) -> StorageResult<Totals> {
            store_err()
        }
    }
    impl ProviderStore for FailingStore {
        fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>> {
            store_err()
        }
        fn upsert_provider(&self, _p: &RuntimeProvider) -> StorageResult<()> {
            store_err()
        }
        fn delete_provider(&self, _id: &str) -> StorageResult<bool> {
            store_err()
        }
    }
    impl ComboStore for FailingStore {
        fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>> {
            store_err()
        }
        fn upsert_combo(&self, _c: &RuntimeCombo) -> StorageResult<()> {
            store_err()
        }
        fn delete_combo(&self, _n: &str) -> StorageResult<bool> {
            store_err()
        }
    }

    async fn failing_state() -> Arc<AppState> {
        let mut cfg = vibe_router_config::AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        let mut state = AppState::build(&cfg, None).await.unwrap();
        state.backend = Arc::new(FailingBackend);
        state.store = Arc::new(FailingStore);
        Arc::new(state)
    }

    /// Storage errors must surface as 500s, never as fabricated zeros.
    #[tokio::test]
    async fn storage_errors_are_500_not_fabricated_zeros() {
        let state = failing_state().await;
        let resp = api_costs(State(state.clone())).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/costs"
        );
        let resp = api_status(State(state.clone())).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/status"
        );
        let resp = models(State(state.clone()), axum::http::HeaderMap::new()).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/v1/models"
        );
        let resp = api_providers(State(state)).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "/api/providers"
        );
    }

    /// A failed usage record has no known cost: `None`, never $0.
    #[tokio::test]
    async fn record_usage_failure_is_unknown_cost_not_zero() {
        let state = failing_state().await;
        assert_eq!(state.record_usage(UsageRecord::default()).await, None);
    }
}
