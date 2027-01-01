//! vibe-router-providers integration tests: the HTTP transport against the hermetic
//! mock upstream, and the registry against config-shaped inputs.

use std::sync::Arc;
use std::time::Duration;

use crate::mock::MockUpstream;
use crate::{ConfigProvider, HttpUpstream, ProviderKeyPool, ProxyEntry, ProxyTag, Registry};
use vibe_router_config::schema::{AuthConfig, ModelConfig, ProviderConfig};
use vibe_router_config::AppConfig;
use vibe_router_core::{
    Auth, ContactSignal, KeyPool, SecretRef, StreamEvent, Transport, TransportErrorKind,
    TtftSignal, UpstreamClient, UpstreamRequest, UpstreamResponse, Usage, WireFormat,
};

fn provider(id: &str, base_url: &str, secret: &str) -> ProviderConfig {
    ProviderConfig {
        id: id.into(),
        display_name: None,
        base_url: base_url.into(),
        format: Default::default(),
        auth: AuthConfig {
            scheme: Default::default(),
            secret: secret.into(),
            ..Default::default()
        },
        api_keys: vec![],
        key_strategy: None,
        headers: vec![("x-test".into(), "1".into())],
        models: vec![ModelConfig {
            id: "m1".into(),
            name: None,
            context: None,
            max_output: None,
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free: None,
            price_micros: None,
            tier: None,
            quality_score: None,
            quality_source: None,
            capabilities: Vec::new(),
        }],
        passthrough: false,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
    }
}

/// A provider whose auth is a pool of literal keys (no env indirection), so
/// a test can assert on which key reached the wire.
fn pooled_provider(id: &str, base_url: &str, keys: Vec<&str>) -> ProviderConfig {
    ProviderConfig {
        id: id.into(),
        display_name: None,
        base_url: base_url.into(),
        format: Default::default(),
        auth: AuthConfig {
            scheme: Default::default(),
            secret: String::new(),
            secrets: keys.into_iter().map(|k| k.to_string()).collect(),
            ..Default::default()
        },
        api_keys: vec![],
        key_strategy: None,
        headers: vec![],
        models: vec![ModelConfig {
            id: "m1".into(),
            name: None,
            context: None,
            max_output: None,
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free: None,
            price_micros: None,
            tier: None,
            quality_score: None,
            quality_source: None,
            capabilities: Vec::new(),
        }],
        passthrough: false,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
    }
}

fn registry_for(p: ProviderConfig) -> Arc<Registry> {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![p];
    Arc::new(Registry::from_config(&cfg))
}

fn req(provider: &str, stream: bool, timeout: Duration) -> UpstreamRequest {
    UpstreamRequest {
        provider_id: provider.into(),
        model: "m1".into(),
        body: serde_json::json!({"model": "m1", "messages": [{"role":"user","content":"x"}]}),
        stream,
        operation: vibe_router_core::UpstreamOperation::Chat,
        multipart: None,
        connect_timeout: timeout,
        first_chunk_timeout: timeout,
        chunk_stall_timeout: timeout,
        deadline: None,
        stream_total_timeout: None,
        probe_claim: None,
        in_flight_owned: true,
        require_free: false,
        require_unmetered: false,
        require_tools: false,
        require_vision: false,
        data_policy_requirement: Default::default(),
        price_ceiling: Default::default(),
        anthropic_beta: None,
        anthropic_version: None,
        openai_beta: None,
        traceparent: None,
        tracestate: None,
        require_anthropic_format: false,
        anthropic_only_reason: None,
        prewarm: false,
        contact: ContactSignal::new(),
        ttft: TtftSignal::new(),
        send_budget: None,
        health_model: None,
    }
}

fn upstream_for(mock: &MockUpstream) -> HttpUpstream {
    HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
}

#[tokio::test]
async fn non_stream_success_carries_reported_usage() {
    let body = r#"{"id":"c1","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
    let mut mock = MockUpstream::json(200, "OK", body).await;
    std::env::set_var("VIBE_ROUTER_TEST_KEY_A", "sk-test");
    let p = provider("mock", &mock.url(), "env:VIBE_ROUTER_TEST_KEY_A");
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            body,
            usage,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(body["id"], "c1");
            // Reported, never estimated: the flag must be false here.
            assert_eq!(usage, Some(Usage::reported(7, 3)));
            assert!(!usage.unwrap().estimated);
        }
        other => panic!("expected Json, got {other:?}"),
    }
    let _ = mock.request_text(0).await;
}

/// Wave 75 batch A: a 2xx JSON body with a top-level error
/// beside a usable payload classifies by that error (here
/// rate-limit 429, key-cooling), never as a 200 success —
/// on the non-streaming path and the stream-request-
/// answered-with-JSON path alike.
#[tokio::test]
async fn error_plus_usable_json_classifies_by_the_error() {
    let body = r#"{"error":{"message":"slow down","type":"rate_limit_error"},"choices":[{"message":{"content":"partial"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
    for stream in [false, true] {
        let mock = MockUpstream::json(200, "OK", body).await;
        let resp = upstream_for(&mock)
            .execute(req("mock", stream, Duration::from_secs(5)))
            .await;
        match resp {
            UpstreamResponse::Json { status, body, .. } => {
                assert_eq!(status, 429, "stream={stream}: {body}");
                assert_eq!(body["error"]["type"], "rate_limit_error");
            }
            other => panic!("stream={stream}: expected Json, got {other:?}"),
        }
    }
}

/// Wave 83 batch B: a 2xx JSON body whose choices all
/// finished in error (padded spelling included) is
/// unusable/typed-error, never a success — non-streaming
/// and stream-request-answered-with-JSON alike. A typed
/// choice error classifies as itself; a mixed good+error
/// body still serves.
#[tokio::test]
async fn all_error_finished_json_is_not_success() {
    let cases: [(&str, u16); 3] = [
        (
            r#"{"choices":[{"message":{"content":"hi"},"finish_reason":" error "}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
            502,
        ),
        (
            r#"{"choices":[{"message":{"content":""},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error"}}]}"#,
            429,
        ),
        (
            r#"{"choices":[{"message":{"content":"hi"},"finish_reason":"error"},{"message":{"content":"real"},"finish_reason":"stop"}]}"#,
            200,
        ),
    ];
    for (body, want) in cases {
        for stream in [false, true] {
            let mock = MockUpstream::json(200, "OK", body).await;
            let resp = upstream_for(&mock)
                .execute(req("mock", stream, Duration::from_secs(5)))
                .await;
            match resp {
                UpstreamResponse::Json { status, body, .. } => {
                    assert_eq!(status, want, "stream={stream}: {body}");
                }
                other => panic!("stream={stream}: expected Json, got {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn bearer_and_custom_headers_reach_the_wire() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    std::env::set_var("VIBE_ROUTER_TEST_KEY_B", "sk-secret");
    let p = provider("mock", &mock.url(), "env:VIBE_ROUTER_TEST_KEY_B");
    let _ = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    let text = mock.request_text(0).await;
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("authorization: bearer sk-secret"), "{text}");
    assert!(lower.contains("x-test: 1"), "{text}");
    assert!(text.contains("\"model\":\"m1\""), "{text}");
}

#[tokio::test]
async fn missing_secret_fails_before_any_connection() {
    // base_url points at a closed port: if we reached the network the
    // error kind would be Connect, not NoCredential.
    std::env::remove_var("VIBE_ROUTER_TEST_UNSET");
    let p = provider(
        "mock",
        "http://127.0.0.1:9/v1/chat/completions",
        "env:VIBE_ROUTER_TEST_UNSET",
    );
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(2)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            assert!(
                e.message.contains("VIBE_ROUTER_TEST_UNSET"),
                "{}",
                e.message
            );
        }
        other => panic!("expected Transport, got {other:?}"),
    }
}

#[tokio::test]
async fn empty_secret_is_no_credential_before_any_connection() {
    // Env var set but empty: `Bearer ` on the wire would surface as
    // an upstream auth failure (or a connect error to a closed
    // port, as here) instead of the local config fault.
    std::env::set_var("VIBE_ROUTER_TEST_EMPTY", "");
    let p = provider(
        "mock",
        "http://127.0.0.1:9/v1/chat/completions",
        "env:VIBE_ROUTER_TEST_EMPTY",
    );
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(2)))
        .await;
    std::env::remove_var("VIBE_ROUTER_TEST_EMPTY");
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            assert!(e.message.contains("empty"), "{}", e.message);
        }
        other => panic!("expected Transport, got {other:?}"),
    }
}

#[tokio::test]
async fn bearer_scheme_with_empty_pool_is_no_credential_not_connect() {
    // A scheme that declares a credential with none configured must
    // fail locally as no-credential. It used to send unauthenticated,
    // so a closed port reported a connect error and masked the
    // missing key. (Anonymous upstreams are Auth::None.)
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    registry.set_runtime_provider(ConfigProvider {
        id: "mock".into(),
        display_name: "mock".into(),
        transport: Transport {
            base_url: "http://127.0.0.1:9/v1/chat/completions".into(),
            format: WireFormat::OpenAi,
            headers: vec![],
        },
        auth: Auth::Bearer {
            key_pool: KeyPool::new(vec![], Default::default()),
        },
        models: vec![],
        passthrough: true,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
        key_pool: Arc::new(ProviderKeyPool::empty()),
        discovery_claim_base: None,
    });
    let resp = HttpUpstream::new(registry)
        .with_allow_local_upstreams(true)
        .execute(req("mock", false, Duration::from_secs(2)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            assert!(e.message.contains("none is configured"), "{}", e.message);
        }
        other => panic!("expected Transport, got {other:?}"),
    }
}

#[tokio::test]
async fn allow_local_upstreams_shared_atomic_is_read_live() {
    // The transport and the server state share one atomic: a
    // reload flipping it must be observed by this already-built
    // transport, not only by the next router generation.
    use std::sync::atomic::{AtomicBool, Ordering};
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    registry.set_runtime_provider(ConfigProvider {
        id: "mock".into(),
        display_name: "mock".into(),
        transport: Transport {
            base_url: "http://127.0.0.1:9/v1/chat/completions".into(),
            format: WireFormat::OpenAi,
            headers: vec![],
        },
        auth: Auth::None,
        models: vec![],
        passthrough: true,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
        key_pool: Arc::new(ProviderKeyPool::empty()),
        discovery_claim_base: None,
    });
    let shared = Arc::new(AtomicBool::new(false));
    let upstream = HttpUpstream::new(registry).with_allow_local_upstreams_shared(shared.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(2)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NotContacted, "{}", e.message)
        }
        other => panic!("expected SSRF refusal, got {other:?}"),
    }
    shared.store(true, Ordering::Relaxed);
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(2)))
        .await;
    match resp {
        // Past the SSRF check now: the closed port is a connect
        // error, proving the flip was read live.
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::Connect, "{}", e.message)
        }
        other => panic!("expected connect error, got {other:?}"),
    }
}

#[tokio::test]
async fn loopback_upstream_bypasses_a_dead_proxy() {
    // The live regression: a loopback upstream (local key-relay)
    // routed through the discovered egress proxy failed with a
    // connect error. The proxy here is a closed port — if the
    // request went through it, this could not succeed.
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let registry = registry_for(provider("mock", &mock.url(), ""));
    registry.proxies().add(ProxyEntry::new(
        "dead-egress",
        "http://127.0.0.1:9",
        ProxyTag::Direct,
    ));
    // Stored local proxy: only usable under the allow-local
    // opt-in (use-time literal SSRF re-check).
    let resp = HttpUpstream::new(registry)
        .with_allow_local_upstreams(true)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "loopback must go direct, got {resp:?}"
    );
}

#[tokio::test]
async fn stored_local_proxy_blocked_at_use_discovered_exempt() {
    // A stored proxy naming a loopback literal (created while
    // allow_local_upstreams was on, or restored) must refuse
    // at use time when the flag is off — NotContacted, never
    // silent direct egress. The same entry discovered is
    // exempt (local by construction), and flipping the flag
    // on unblocks the stored one. The mock upstream is
    // loopback, so an unblocked proxy is bypassed for it and
    // the request succeeds direct.
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;

    let registry = registry_for(provider("mock", &mock.url(), ""));
    registry.proxies().add(ProxyEntry::new(
        "stored-local",
        "http://127.0.0.1:9",
        ProxyTag::Direct,
    ));
    let resp = HttpUpstream::new(registry.clone())
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NotContacted, "{}", e.message);
            assert!(e.message.contains("stored-local"), "{}", e.message);
        }
        other => panic!("expected blocked-proxy refusal, got {other:?}"),
    }
    // Opt-in on: the same stored proxy is usable again.
    let resp = HttpUpstream::new(registry)
        .with_allow_local_upstreams(true)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "allow-local on must unblock, got {resp:?}"
    );

    // Discovered twin: exempt with the flag off.
    let registry = registry_for(provider("mock", &mock.url(), ""));
    registry.proxies().add(
        ProxyEntry::new("env-HTTPS_PROXY", "http://127.0.0.1:9", ProxyTag::Direct).discovered(),
    );
    let resp = HttpUpstream::new(registry)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "discovered local proxy must be exempt, got {resp:?}"
    );

    // `localhost` names are literal-blocked too (key-pool site).
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-one", "sk-two"],
    ));
    registry.proxies().add(ProxyEntry::new(
        "stored-localhost",
        "http://localhost:9",
        ProxyTag::Direct,
    ));
    let resp = HttpUpstream::new(registry)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NotContacted, "{}", e.message)
        }
        other => panic!("expected blocked-proxy refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn stored_proxy_never_carries_env_file_ref_provider_traffic() {
    // Wave 79 batch C (HIGH): an admin-added (stored) relay
    // proxy carried traffic for providers whose secrets are
    // host env:/file: references, so the resolved secret
    // transited an admin-chosen relay. Stored proxies are
    // excluded for such providers (direct egress instead);
    // discovered (host-env) proxies and literal-key
    // providers are unchanged.
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    // A stored proxy at a closed loopback port: if selected
    // (and unblocked), the loopback upstream bypass would
    // still go direct, so use the blocked-proxy refusal as
    // the selection signal: allow_local off + stored local
    // proxy = NotContacted when selected, success when the
    // provider is excluded from the stored pool.
    std::env::set_var("VIBE_ROUTER_TEST_REF_KEY", "sk-from-env");
    let registry = registry_for(provider(
        "mock",
        &mock.url(),
        "env:VIBE_ROUTER_TEST_REF_KEY",
    ));
    registry.proxies().add(ProxyEntry::new(
        "admin-relay",
        "http://127.0.0.1:9",
        ProxyTag::CfWorker,
    ));
    let resp = HttpUpstream::new(registry)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "env-ref provider must bypass the stored proxy pool, got {resp:?}"
    );

    // Header env: reference with no key pool: same exclusion.
    let mut p = provider("mock", &mock.url(), "");
    p.headers = vec![("x-tenant".into(), "env:VIBE_ROUTER_TEST_REF_KEY".into())];
    let registry = registry_for(p);
    registry.proxies().add(ProxyEntry::new(
        "admin-relay",
        "http://127.0.0.1:9",
        ProxyTag::CfWorker,
    ));
    let resp = HttpUpstream::new(registry)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "header env-ref provider must bypass stored proxies, got {resp:?}"
    );

    // Literal-key provider: stored proxy still selected
    // (blocked-local refusal proves selection), unchanged.
    let registry = registry_for(provider("mock", &mock.url(), "sk-literal"));
    registry.proxies().add(ProxyEntry::new(
        "admin-relay",
        "http://127.0.0.1:9",
        ProxyTag::CfWorker,
    ));
    let resp = HttpUpstream::new(registry)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NotContacted, "{}", e.message);
            assert!(e.message.contains("admin-relay"), "{}", e.message);
        }
        other => panic!("literal provider must still select stored proxy, got {other:?}"),
    }
    std::env::remove_var("VIBE_ROUTER_TEST_REF_KEY");
}

#[tokio::test]
async fn file_secret_is_resolved() {
    let dir = std::env::temp_dir().join(format!("vibe-router-secret-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("key");
    std::fs::write(&path, "sk-from-file\n").unwrap();
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let p = provider("mock", &mock.url(), &format!("file:{}", path.display()));
    let _ = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    let text = mock.request_text(0).await;
    assert!(text.contains("Bearer sk-from-file"), "{text}"); // trimmed on read
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn auth_none_sends_no_authorization_header() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let p = provider("mock", &mock.url(), ""); // empty secret -> Auth::None
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let text = mock.request_text(0).await;
    assert!(
        !text.to_ascii_lowercase().contains("authorization"),
        "unexpected auth header in:\n{text}"
    );
}

#[tokio::test]
async fn upstream_error_status_passes_through_with_body() {
    let mock = MockUpstream::json(
        503,
        "Service Unavailable",
        r#"{"error":{"message":"overloaded"}}"#,
    )
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            assert_eq!(status, 503);
            assert_eq!(body["error"]["message"], "overloaded");
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn presented_secret_scrubbed_exactly_wave91() {
    // Wave 91 batch C H1: the shape scrubber cannot know a
    // short custom key or a short `gsk_` tail; the exact
    // presented secret must not ride the terminal error
    // body (driver detail, logs) or a committed stream
    // error frame. Fake fixtures only.
    for secret in ["k7x9q2", "gsk_abc123"] {
        let body = format!(
            r#"{{"error":{{"message":"invalid key {secret} quota","detail":"echo {secret}"}}}}"#
        );
        let mock = MockUpstream::json(401, "Unauthorized", &body).await;
        let p = provider("mock", &mock.url(), secret);
        let resp = HttpUpstream::new(registry_for(p))
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        match resp {
            UpstreamResponse::Json { status, body, .. } => {
                assert_eq!(status, 401);
                assert!(
                    !body.to_string().contains(secret),
                    "exact secret leaked in terminal body: {body}"
                );
                assert!(body.to_string().contains("[redacted]"), "{body}");
                assert!(body.to_string().contains("quota"), "{body}");
            }
            other => panic!("expected Json, got {other:?}"),
        }
        // Committed stream: usable content first (gate
        // releases), then an error frame echoing the key.
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            format!(
                "data: {{\"error\":{{\"message\":\"key {secret} revoked\",\"type\":\"authentication_error\"}}}}\n\n"
            ),
        ])
        .await;
        let p = provider("mock", &mock.url(), secret);
        let resp = HttpUpstream::new(registry_for(p))
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        let mut seen = Vec::new();
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(d)) => seen.push(d),
                Some(StreamEvent::Done) => break,
                Some(StreamEvent::Error(e)) => seen.push(e),
                Some(StreamEvent::Truncated(e)) => seen.push(e),
                None => break,
            }
        }
        assert!(
            seen.iter().all(|d| !d.contains(secret)),
            "exact secret leaked in committed stream frame: {seen:?}"
        );
        assert!(
            seen.iter().any(|d| d.contains("[redacted]")),
            "error frame scrubbed, not dropped: {seen:?}"
        );
    }
}

#[tokio::test]
async fn unparseable_body_is_kept_as_text_for_the_classifier() {
    // The provider lied about JSON; we must still hand the classifier its
    // wording so text rules ("rate limit", "overloaded") can match.
    let mock = MockUpstream::json(500, "Internal Server Error", "<html>overloaded</html>").await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            assert_eq!(status, 500);
            assert!(body.as_str().unwrap().contains("overloaded"), "{body}");
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn unresolvable_host_maps_to_connect_error() {
    // `.invalid` (RFC 2606) can never resolve: a deterministic connect-path
    // failure with no network involved. Use a generous timeout so slow Windows
    // LLMNR/DNS suffix search timeouts under parallel test load never trigger
    // the request connect_timeout before the OS reports failure.
    let p = provider(
        "mock",
        "http://vibe-router-tests.invalid/v1/chat/completions",
        "",
    );
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(20)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => assert_eq!(e.kind, TransportErrorKind::Connect),
        other => panic!("expected Transport, got {other:?}"),
    }
}

#[tokio::test]
async fn silent_upstream_hits_the_connect_timeout() {
    let mock = MockUpstream::blackhole().await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_millis(250)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => assert_eq!(e.kind, TransportErrorKind::Timeout),
        other => panic!("expected Transport, got {other:?}"),
    }
}

#[tokio::test]
async fn stream_forwards_decoded_chunks_then_done() {
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n".into(),
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n".into(),
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream {
        mut events, status, ..
    } = resp
    else {
        panic!("expected Stream, got {resp:?}");
    };
    assert_eq!(status, 200);
    let mut datas = Vec::new();
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(d)) => datas.push(d),
            Some(StreamEvent::Done) => break,
            Some(StreamEvent::Error(e)) => panic!("unexpected stream error: {e}"),
            Some(StreamEvent::Truncated(e)) => panic!("unexpected truncation: {e}"),
            None => panic!("stream ended without Done"),
        }
    }
    assert_eq!(datas.len(), 4, "3 JSON chunks + [DONE]");
    assert!(datas[0].contains("Hel"));
    assert_eq!(datas[3], "[DONE]");
}

/// Wave 83 batch B: content+finish, then ignored frames
/// forever, never [DONE], then silence. The pump pinned
/// (each junk frame reset the stall timeout); the bound
/// finishes from the terminal evidence, drops the junk,
/// and books health success. Trailing usage inside the
/// bound is preserved.
#[tokio::test]
async fn post_terminal_junk_forever_is_bounded_in_the_pump() {
    let mut chunks = vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n".to_string(),
    ];
    chunks.extend((0..300).map(|_| {
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"POST\"},\"finish_reason\":null}]}\n\n".to_string()
    }));
    let mock = MockUpstream::sse_then_silence(chunks, Duration::from_secs(30)).await;
    let health = Arc::new(vibe_router_health::HealthState::default());
    let upstream = upstream_for(&mock).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(StreamEvent::Chunk(d))) => datas.push(d),
            Ok(Some(StreamEvent::Done)) => break,
            other => panic!("bound must finish the pump cleanly, got {other:?}"),
        }
    }
    assert!(
        datas.iter().any(|d| d.contains("hi")),
        "content forwarded: {datas:?}"
    );
    assert!(
        datas.iter().any(|d| d.contains("prompt_tokens")),
        "trailing usage preserved: {datas:?}"
    );
    assert!(
        !datas.iter().any(|d| d.contains("POST")),
        "post-terminal junk dropped: {datas:?}"
    );
    // Health success, not a stall/truncation failure.
    let mut success = false;
    for _ in 0..100 {
        if let Some(h) = health.snapshot().into_iter().find(|h| h.model == "mock/m1") {
            if h.last_success_at.is_some() && h.last_error.is_none() {
                success = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(success, "bound finish books health success");
}

/// Wave 85 batch A: split terminal usage in the pump:
/// finish chunk prompt-only, trailing chunk
/// completion-only. The trailing side was dropped as
/// post-terminal junk before the relay ever saw it.
#[tokio::test]
async fn split_terminal_usage_trailing_side_forwarded_wave85() {
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10}}\n\n".into(),
        "data: {\"choices\":[],\"usage\":{\"completion_tokens\":5}}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(d)) => datas.push(d),
            Some(StreamEvent::Done) => break,
            other => panic!("expected clean stream end, got {other:?}"),
        }
    }
    assert!(
        datas.iter().any(|d| d.contains("completion_tokens")),
        "trailing completion side forwarded: {datas:?}"
    );
}

#[tokio::test]
async fn stream_stalled_before_first_chunk_is_a_gate_timeout() {
    // Headers arrive, no body bytes ever do within the budget.
    // Wave 69 batch B: the commit gate holds the attempt
    // uncommitted, so the stall returns as a transport timeout
    // the driver can fail over on — not a committed stream
    // whose first event is an error.
    let mock = MockUpstream::sse_then_silence(vec![], Duration::from_millis(400)).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_millis(150)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::Timeout, "{}", e.message);
        }
        other => panic!("expected Transport timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn stream_mid_flight_stall_yields_error_event() {
    let mock = MockUpstream::sse_then_silence(
        vec!["data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into()],
        Duration::from_millis(400),
    )
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_millis(150)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    // First chunk delivers...
    assert!(matches!(events.recv().await, Some(StreamEvent::Chunk(_))));
    // ...then the stall surfaces as an Error, not a silent hang.
    assert!(matches!(events.recv().await, Some(StreamEvent::Error(_))));
}

#[tokio::test]
async fn trickling_stream_is_cut_at_total_timeout_with_timeout_verdict() {
    // Chunks every 50ms: never stalls (stall budget 5s), never
    // finishes. Without a total cap this stream lives forever;
    // with a 220ms cap it is cut mid-flight — partial chunks, a
    // terminal Error (no [DONE], no Done), and a TimedOut health
    // verdict (504 last-error + cooldown; a generic failure
    // would record 502).
    let chunks: Vec<String> = (0..100)
        .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{i}\"}}}}]}}\n\n"))
        .collect();
    let mock = MockUpstream::sse_trickle(chunks, Duration::from_millis(50)).await;
    let health = Arc::new(vibe_router_health::HealthState::default());
    let upstream = upstream_for(&mock).with_health(health.clone());
    let mut r = req("mock", true, Duration::from_secs(5));
    r.stream_total_timeout = Some(Duration::from_millis(220));
    let started = std::time::Instant::now();
    let resp = upstream.execute(r).await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    let error = loop {
        match tokio::time::timeout(Duration::from_secs(15), events.recv()).await {
            Ok(Some(StreamEvent::Chunk(d))) => datas.push(d),
            Ok(Some(StreamEvent::Error(e))) => break e,
            Ok(Some(StreamEvent::Done)) => panic!("cut stream must not report Done"),
            Ok(Some(StreamEvent::Truncated(e))) => {
                panic!("cut stream must not report Truncated: {e}")
            }
            Ok(None) => panic!("channel closed without a terminal Error"),
            Err(_) => panic!("stream was not cut at the total timeout"),
        }
    };
    assert!(
        error.contains("total stream timeout"),
        "terminal error names the cap: {error}"
    );
    assert!(!datas.is_empty(), "partial content was forwarded");
    assert!(
        datas.iter().all(|d| d.trim() != "[DONE]"),
        "no [DONE] on a cut stream: {datas:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cut near the 220ms cap, not at the 5s stall budget: {:?}",
        started.elapsed()
    );
    // Health verdict lands with the pump's exit; poll briefly.
    let mut verdict = None;
    for _ in 0..100 {
        if let Some(h) = health.snapshot().into_iter().find(|h| h.model == "mock/m1") {
            if h.last_error.is_some() {
                verdict = Some(h);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let verdict = verdict.expect("health verdict recorded");
    assert_eq!(
        verdict.last_error.as_ref().map(|e| e.status),
        Some(504),
        "TimedOut verdict, not a generic 502 failure"
    );
    assert!(verdict.is_cooling(), "timeout verdict cools the model");
}

#[tokio::test]
async fn trickling_stream_without_total_timeout_is_not_cut() {
    // Disabled (the default): the same trickle keeps flowing past
    // where a cap would have cut it. We read several chunks over
    // ~400ms and then abandon by dropping the receiver.
    let chunks: Vec<String> = (0..100)
        .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{i}\"}}}}]}}\n\n"))
        .collect();
    let mock = MockUpstream::sse_trickle(chunks, Duration::from_millis(50)).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut received = 0;
    while received < 6 {
        match tokio::time::timeout(Duration::from_secs(15), events.recv()).await {
            Ok(Some(StreamEvent::Chunk(_))) => received += 1,
            other => panic!("trickle must keep flowing uncapped, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn fast_stream_under_total_timeout_completes_normally() {
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let mut r = req("mock", true, Duration::from_secs(5));
    r.stream_total_timeout = Some(Duration::from_secs(30));
    let resp = upstream_for(&mock).execute(r).await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(d)) => datas.push(d),
            Some(StreamEvent::Done) => break,
            other => panic!("fast stream must complete, got {other:?}"),
        }
    }
    assert_eq!(datas.last().map(String::as_str), Some("[DONE]"));
}

#[tokio::test]
async fn stream_error_status_becomes_json_for_failover() {
    // 429 before any body: the router must see a classifiable JSON, not
    // a stream, so failover can happen.
    let mock = MockUpstream::json(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"rate limit"}}"#,
    )
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            assert_eq!(status, 429);
            assert_eq!(body["error"]["message"], "rate limit");
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn error_response_carries_upstream_stated_wait_unclamped() {
    // Wave 46: a 429 stating Retry-After: 3600 reaches the
    // driver as a one-hour wait — the 600s health-cooldown
    // clamp must not shorten the client-facing hint. Both the
    // JSON and pre-stream error paths.
    for stream in [false, true] {
        let mock = MockUpstream::json_with_headers(
            429,
            r#"{"error":{"message":"rate limit"}}"#,
            vec![("retry-after".into(), "3600".into())],
        )
        .await;
        let resp = upstream_for(&mock)
            .execute(req("mock", stream, Duration::from_secs(5)))
            .await;
        match resp {
            UpstreamResponse::Json {
                status,
                retry_after,
                ..
            } => {
                assert_eq!(status, 429);
                assert_eq!(
                    retry_after,
                    Some(Duration::from_secs(3600)),
                    "stream={stream}"
                );
            }
            other => panic!("expected Json, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn retry_after_seconds_header_carries_unclamped_wait_wave105() {
    // Wave 105 batch A: the `retry-after-seconds`
    // spelling joined the observed-limit parser in
    // wave 104, but the terminal stated-wait reader
    // never learned it, so a one-hour wait stated that
    // way reached the client clamped to the 600s
    // health-cooldown ceiling the plain `Retry-After`
    // spelling already bypasses.
    for name in ["retry-after-seconds", "x-retry-after-seconds"] {
        let mock = MockUpstream::json_with_headers(
            429,
            r#"{"error":{"message":"rate limit"}}"#,
            vec![(name.into(), "3600".into())],
        )
        .await;
        let resp = upstream_for(&mock)
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        match resp {
            UpstreamResponse::Json {
                status,
                retry_after,
                ..
            } => {
                assert_eq!(status, 429);
                assert_eq!(
                    retry_after,
                    Some(Duration::from_secs(3600)),
                    "{name} states the wait unclamped"
                );
            }
            other => panic!("expected Json, got {other:?}"),
        }
    }
}

/// Wave 94 batch A: a short positive Retry-After must
/// not suppress the longer stated rate-limit reset on
/// the terminal-error wait; longest stated wait wins.
#[tokio::test]
async fn short_retry_after_does_not_suppress_longer_reset_wave94() {
    let mock = MockUpstream::json_with_headers(
        429,
        r#"{"error":{"message":"rate limit exceeded"}}"#,
        vec![
            ("retry-after".into(), "5".into()),
            ("x-ratelimit-reset-requests".into(), "90".into()),
        ],
    )
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            retry_after,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after, Some(Duration::from_secs(90)));
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn anthropic_conversion_reports_dropped_fields() {
    // Wave 46: fields Anthropic shape cannot express are named
    // on the response (names only); consumed fields are not.
    let mut mock = MockUpstream::json(
        200,
        "OK",
        r#"{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#,
    )
    .await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": "x"}],
        "user": "u-1",
        "store": true,
        "custom_ext": {"secret": "never-signalled"},
    });
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            dropped_fields,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(dropped_fields, ["custom_ext", "store"]);
        }
        other => panic!("expected Json, got {other:?}"),
    }
    // The dropped fields never reached the wire either.
    let sent = mock.request_text(0).await;
    assert!(!sent.contains("custom_ext"), "{sent}");
    assert!(!sent.contains("never-signalled"), "{sent}");
}

#[tokio::test]
async fn padded_env_secret_is_sent_trimmed() {
    // Wave 81 batch C: the env branch of `resolve_secret`
    // sent a padded value verbatim (file secrets trimmed),
    // so the upstream saw `Bearer   sk-…  ` and rejected a
    // key validate had accepted.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    std::env::set_var("VIBE_ROUTER_TEST_PADDED_KEY", "  sk-padded  ");
    let mut p = provider("mock", &mock.url(), "env:VIBE_ROUTER_TEST_PADDED_KEY");
    p.headers = vec![(
        "x-tenant".into(),
        "env:VIBE_ROUTER_TEST_PADDED_HEADER".into(),
    )];
    std::env::set_var("VIBE_ROUTER_TEST_PADDED_HEADER", "  tenant a  ");
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    std::env::remove_var("VIBE_ROUTER_TEST_PADDED_KEY");
    std::env::remove_var("VIBE_ROUTER_TEST_PADDED_HEADER");
    match resp {
        UpstreamResponse::Json { status, .. } => assert_eq!(status, 200),
        other => panic!("expected Json, got {other:?}"),
    }
    let text = mock.request_text(0).await;
    let lines: Vec<&str> = text.lines().collect();
    let auth = lines
        .iter()
        .find(|line| line.starts_with("authorization:"))
        .unwrap_or(&"");
    assert_eq!(
        auth.len(),
        concat!("authorization: Bearer ", "sk-padded").len(),
        "auth header sent untrimmed (len {})",
        auth.len()
    );
    assert!(lines.contains(&"x-tenant: tenant a"), "{text:?}");
}

#[tokio::test]
async fn anthropic_clamped_temperature_and_image_detail_signal_dropped() {
    // Wave 81 batch C: nested/altered losses signal like
    // top-level drops — a temperature clamped into
    // Anthropic's 0..=1 range and an `image_url.detail`
    // with no native spelling.
    let mock = MockUpstream::json(
        200,
        "OK",
        r#"{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#,
    )
    .await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "temperature": 1.7,
        "messages": [{"role": "user", "content": [
            {"type": "image_url",
             "image_url": {"url": "https://example.test/x.png", "detail": "high"}},
            {"type": "text", "text": "x"},
        ]}],
    });
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            dropped_fields,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(dropped_fields, ["image_url.detail", "temperature"]);
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn prompt_cache_key_and_safety_identifier_never_reach_upstream() {
    // Wave 79 batch C (live Codex blocker): Codex sends
    // `prompt_cache_key`; forwarding it made Groq answer 400
    // "property 'prompt_cache_key' is unsupported". The Router
    // owns caching/affinity, so both fields strip before every
    // upstream format and signal via dropped_fields. The
    // Responses response echo is unaffected (server-side).
    for anthropic in [false, true] {
        let mut mock = MockUpstream::json(
            200,
            "OK",
            if anthropic {
                r#"{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#
            } else {
                r#"{"choices":[{"message":{"content":"hi"}}]}"#
            },
        )
        .await;
        let mut r = req("mock", false, Duration::from_secs(5));
        r.body = serde_json::json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "x"}],
            "prompt_cache_key": "pck-secret-value",
            "safety_identifier": "sid-secret-value",
        });
        let registry = if anthropic {
            registry_for(anthropic_provider(&mock.url()))
        } else {
            registry_for(provider("mock", &mock.url(), ""))
        };
        let resp = HttpUpstream::new(registry).execute(r).await;
        match resp {
            UpstreamResponse::Json {
                status,
                dropped_fields,
                ..
            } => {
                assert_eq!(status, 200, "anthropic={anthropic}");
                assert_eq!(
                    dropped_fields,
                    ["prompt_cache_key", "safety_identifier"],
                    "anthropic={anthropic}"
                );
            }
            other => panic!("expected Json (anthropic={anthropic}), got {other:?}"),
        }
        let sent = mock.request_text(0).await;
        assert!(!sent.contains("prompt_cache_key"), "{sent}");
        assert!(!sent.contains("safety_identifier"), "{sent}");
        assert!(!sent.contains("pck-secret-value"), "{sent}");
        assert!(!sent.contains("sid-secret-value"), "{sent}");
    }
}

#[tokio::test]
async fn streaming_requests_get_include_usage_added() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    // Drain so the mock completes.
    if let UpstreamResponse::Stream { mut events, .. } = resp {
        while events.recv().await.is_some() {}
    }
    let text = mock.request_text(0).await;
    assert!(text.contains("\"include_usage\":true"), "{text}");
    assert!(text.contains("\"stream\":true"), "{text}");
}

#[tokio::test]
async fn registry_keeps_providers_openai_format_only() {
    let reg = registry_for(provider("mock", "http://x.invalid", ""));
    let prov = reg.provider("mock").unwrap();
    assert_eq!(prov.transport.format, WireFormat::OpenAi);
}

#[tokio::test]
async fn secret_ref_round_trips_through_registry() {
    std::env::set_var("VIBE_ROUTER_TEST_KEY_C", "x");
    let reg = registry_for(provider(
        "mock",
        "http://x.invalid",
        "env:VIBE_ROUTER_TEST_KEY_C",
    ));
    let prov = reg.provider("mock").unwrap();
    match &prov.auth {
        vibe_router_core::Auth::Bearer { key_pool } => {
            assert_eq!(
                key_pool.keys,
                vec![SecretRef::Env("VIBE_ROUTER_TEST_KEY_C".into())]
            )
        }
        other => panic!("expected Bearer, got {other:?}"),
    }
}

// ---------------------------------------------------------------- multi-key pool

#[tokio::test]
async fn pool_rotates_keys_round_robin_across_requests() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-one", "sk-two"]);
    let upstream = HttpUpstream::new(registry_for(p));

    // Three requests: key 1, key 2, key 1 (round-robin).
    for _ in 0..3 {
        let _ = upstream
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
    }
    mock.wait_for_requests(3).await;

    let first = mock.request_text(0).await;
    let second = mock.request_text(1).await;
    let third = mock.request_text(2).await;
    assert!(first.contains("Bearer sk-one"), "{first}");
    assert!(second.contains("Bearer sk-two"), "{second}");
    assert!(third.contains("Bearer sk-one"), "wraps around: {third}");
}

#[tokio::test]
async fn pool_cools_429_key_and_retries_with_next_key_transparently() {
    // First request 429s, second succeeds — the client sees only the success.
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-cooling", "sk-healthy"]);
    let upstream = HttpUpstream::new(registry_for(p));

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, .. } => {
            assert_eq!(status, 200, "429 must be absorbed, not surfaced")
        }
        other => panic!("expected Json, got {other:?}"),
    }
    mock.wait_for_requests(2).await;
    let first = mock.request_text(0).await;
    let second = mock.request_text(1).await;
    assert!(first.contains("Bearer sk-cooling"), "{first}");
    assert!(second.contains("Bearer sk-healthy"), "{second}");
}

#[tokio::test]
async fn pool_fails_closed_only_when_every_key_is_cooling() {
    // Every response is a 429: after trying both keys, the last 429 surfaces.
    let mock = MockUpstream::json(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"rate limit"}}"#,
    )
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-a", "sk-b"]);
    let upstream = HttpUpstream::new(registry_for(p));

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, .. } => {
            assert_eq!(status, 429, "all keys exhausted -> surface the 429")
        }
        other => panic!("expected Json 429, got {other:?}"),
    }
    // Both keys were attempted exactly once.
    assert_eq!(mock.wait_for_requests(2).await, 2);
}

#[tokio::test]
async fn cooling_key_is_skipped_on_subsequent_requests() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-first", "sk-second"]);
    let upstream = HttpUpstream::new(registry_for(p));

    // Request 1: sk-first 429s, sk-second succeeds (sk-first now cooling).
    let _ = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    // Requests 2 and 3: only sk-second should be used.
    for _ in 0..2 {
        let _ = upstream
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
    }
    mock.wait_for_requests(4).await;

    let r2 = mock.request_text(1).await;
    let r3 = mock.request_text(2).await;
    let r4 = mock.request_text(3).await;
    assert!(r2.contains("Bearer sk-second"), "{r2}");
    assert!(r3.contains("Bearer sk-second"), "{r3}");
    assert!(r4.contains("Bearer sk-second"), "{r4}");
}

#[tokio::test]
async fn key_pool_reports_health_and_count() {
    let p = pooled_provider("mock", "http://x.invalid", vec!["k1", "k2", "k3"]);
    let reg = registry_for(p);
    let prov = reg.provider("mock").unwrap();
    assert_eq!(prov.key_pool.total_keys(), 3);
    assert_eq!(prov.key_pool.healthy_keys(), 3);
    prov.key_pool.mark_cooldown(0, None);
    assert_eq!(prov.key_pool.healthy_keys(), 2);
    assert!(prov.key_pool.earliest_cooldown().is_some());
}

// ---------------------------------------------------------------- auth-fault rotation

const OK_JSON: &str = r#"{"id":"c1","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;

/// A 401 on the first pooled key rotates to the next healthy key (non-streaming),
/// and the bad key stays cooled on subsequent requests.
#[tokio::test]
async fn auth_fault_401_rotates_and_cools_key_non_streaming() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(401, r#"{"error":{"message":"invalid key"}}"#.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-bad", "sk-ok"]);
    let upstream = HttpUpstream::new(registry_for(p));

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    assert!(mock.request_text(0).await.contains("Bearer sk-bad"));
    assert!(mock.request_text(1).await.contains("Bearer sk-ok"));

    // Bad key is cooling: the next request goes straight to the healthy key.
    let resp2 = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp2, UpstreamResponse::Json { status: 200, .. }));
    assert!(mock.request_text(2).await.contains("Bearer sk-ok"));
}

/// Same rotation for a 403 key fault.
#[tokio::test]
async fn auth_fault_403_rotates_to_next_key() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(403, r#"{"error":{"message":"forbidden"}}"#.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-bad", "sk-ok"]);
    let upstream = HttpUpstream::new(registry_for(p));
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    assert!(mock.request_text(1).await.contains("Bearer sk-ok"));
}

/// A pre-SSE 401 on a streaming request rotates keys too (error arrives as Json).
#[tokio::test]
async fn auth_fault_rotates_on_streaming_path() {
    let chunks = vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ];
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(401, r#"{"error":{"message":"invalid key"}}"#.into()),
        crate::mock::Reply::Sse {
            chunks,
            silence: None,
        },
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-bad", "sk-ok"]);
    let upstream = HttpUpstream::new(registry_for(p));

    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Stream { mut events, .. } => {
            let mut done = false;
            while let Some(ev) = events.recv().await {
                if matches!(ev, StreamEvent::Done) {
                    done = true;
                    break;
                }
            }
            assert!(
                done,
                "stream should complete after rotating to the healthy key"
            );
        }
        other => panic!("expected Stream after rotation, got {other:?}"),
    }
    assert!(mock.request_text(0).await.contains("Bearer sk-bad"));
    assert!(mock.request_text(1).await.contains("Bearer sk-ok"));
}

/// When every key returns 401, the last 401 surfaces immediately (no 120s wait).
#[tokio::test]
async fn all_keys_auth_fault_surfaces_fast() {
    let mock = MockUpstream::json(
        401,
        "Unauthorized",
        r#"{"error":{"message":"invalid key"}}"#,
    )
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["bad1", "bad2"]);
    let upstream = HttpUpstream::new(registry_for(p));

    let start = std::time::Instant::now();
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    let elapsed = start.elapsed();
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 401, .. }),
        "{resp:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "must not wait out a cooldown: {elapsed:?}"
    );
}

/// Recording `ProviderEventSink` for the wave 56 batch B
/// transition tests.
#[derive(Default)]
struct RecordingSink {
    events: std::sync::Mutex<Vec<vibe_router_core::ProviderEvent>>,
}

impl RecordingSink {
    fn events(&self) -> Vec<vibe_router_core::ProviderEvent> {
        self.events.lock().expect("sink lock").clone()
    }
}

impl vibe_router_core::ProviderEventSink for RecordingSink {
    fn provider_event(&self, event: vibe_router_core::ProviderEvent) {
        self.events.lock().expect("sink lock").push(event);
    }
}

/// Wave 56 batch B: a 401 that retires one pooled key and
/// rotates to a success emits exactly one
/// `provider.auth_failed` — no exhaustion (a healthy key
/// remains), no per-request repeats on later successes, and
/// nothing in the event can name the key.
#[tokio::test]
async fn auth_fault_rotate_success_emits_one_auth_failed_event() {
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(401, r#"{"error":{"message":"invalid key"}}"#.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-bad-secret", "sk-ok-secret"]);
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    // A later success on the healthy key emits nothing.
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));

    let events = sink.events();
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(event.kind, vibe_router_core::ProviderEventKind::AuthFailed);
    assert_eq!(event.kind.name(), "provider.auth_failed");
    assert_eq!(event.provider_id, "mock");
    assert_eq!(event.upstream_status, Some(401));
    assert_eq!(event.healthy_keys, 1);
    assert_eq!(event.total_keys, 2);
    let reopen = event.reopen_after.expect("retired key reopens");
    assert!(
        reopen >= Duration::from_secs(1700) && reopen <= Duration::from_secs(1800),
        "auth reopen ~30m, got {reopen:?}"
    );
    let debug = format!("{event:?}");
    assert!(!debug.contains("sk-bad-secret"), "{debug}");
    assert!(!debug.contains("sk-ok-secret"), "{debug}");
}

/// Wave 56 batch B: when every key 401s, the transport
/// reports each retirement and the exhaustion transition
/// that empties the pool. Pacing those into one
/// `auth_failed` + one `exhausted` webhook is the alert
/// sink's cooldown job (tested there).
#[tokio::test]
async fn all_keys_auth_fault_emits_auth_failed_and_exhausted() {
    let mock = MockUpstream::json(
        401,
        "Unauthorized",
        r#"{"error":{"message":"invalid key"}}"#,
    )
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["bad1", "bad2"]);
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 401, .. }));

    let events = sink.events();
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![
            vibe_router_core::ProviderEventKind::AuthFailed,
            vibe_router_core::ProviderEventKind::AuthFailed,
            vibe_router_core::ProviderEventKind::Exhausted,
        ],
        "{events:?}"
    );
    let exhausted = events.last().expect("exhausted event");
    assert_eq!(exhausted.kind.name(), "provider.exhausted");
    assert_eq!(exhausted.upstream_status, Some(401));
    assert_eq!(exhausted.healthy_keys, 0);
    assert_eq!(exhausted.total_keys, 2);
    assert!(exhausted.reopen_after.is_some());
}

/// Wave 56 batch B: 429 cooldown marks exhaust too — the
/// mark that leaves zero healthy keys emits
/// `provider.exhausted` (status 429), the earlier mark
/// that leaves a healthy key emits nothing.
#[tokio::test]
async fn rate_limit_marks_emit_exhausted_when_pool_empties() {
    let mock = MockUpstream::json(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"rate limit"}}"#,
    )
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["k1", "k2"]);
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 429, .. }));

    let events = sink.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].kind,
        vibe_router_core::ProviderEventKind::Exhausted
    );
    assert_eq!(events[0].upstream_status, Some(429));
    assert_eq!(events[0].healthy_keys, 0);
    assert_eq!(events[0].total_keys, 2);
    assert!(events[0].reopen_after.is_some());
}

/// Wave 56 batch B: a pool-less (no-credential) provider
/// answering 401 retired no key and emits nothing. Wave 59:
/// a missing-secret key rotating to a healthy one emits
/// exactly one `provider.secret_unresolvable` (no upstream
/// status, healthy counts exclude the dead key) — the dead env reference is no
/// longer invisible while a 401-retired key alerts.
#[tokio::test]
async fn pool_less_emits_nothing_missing_secret_emits_secret_unresolvable() {
    // Pool-less: Auth::None, upstream 401.
    let mock = MockUpstream::json(
        401,
        "Unauthorized",
        r#"{"error":{"message":"invalid key"}}"#,
    )
    .await;
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_provider_event_sink(sink.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 401, .. }));
    assert!(sink.events().is_empty(), "{:?}", sink.events());

    // Missing secret: first key unresolvable, second serves.
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let p = pooled_provider(
        "mock",
        &mock.url(),
        vec!["env:VIBE_ROUTER_TEST_UNSET_PROVIDER_EVENT_KEY", "sk-ok"],
    );
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let events = sink.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].kind,
        vibe_router_core::ProviderEventKind::SecretUnresolvable
    );
    assert_eq!(events[0].kind.name(), "provider.secret_unresolvable");
    assert_eq!(events[0].upstream_status, None);
    assert_eq!(events[0].total_keys, 2);
    // Wave 75 batch A: the unresolvable key no longer
    // counts healthy in the snapshot (only the serving key
    // does); no fabricated exhaustion rides along.
    assert_eq!(events[0].healthy_keys, 1);

    // Every key unresolvable: one emit per attempt (the
    // sink paces repeats), terminal error still surfaces.
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let p = pooled_provider(
        "mock",
        &mock.url(),
        vec![
            "env:VIBE_ROUTER_TEST_UNSET_PROVIDER_EVENT_KEY",
            "env:VIBE_ROUTER_TEST_UNSET_PROVIDER_EVENT_KEY_2",
        ],
    );
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(_)),
        "terminal no-credential error: {resp:?}"
    );
    let events = sink.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events.iter().all(|e| {
        e.kind == vibe_router_core::ProviderEventKind::SecretUnresolvable
            && e.upstream_status.is_none()
            && e.total_keys == 2
    }));
}

/// Wave 60 audit: a pool-less provider whose configured
/// header secret cannot resolve emitted nothing — the
/// dead env reference was invisible exactly where no key
/// pool exists to rotate. It emits once per attempt
/// (counts 0/0, no status, no env name anywhere in the
/// event), while `count_tokens` stays silent.
#[tokio::test]
async fn pool_less_header_secret_emits_secret_unresolvable_once() {
    std::env::remove_var("VIBE_ROUTER_TEST_UNSET_HEADER_SECRET");
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let mut p = provider("mock", &mock.url(), "");
    p.headers = vec![(
        "x-api-key".into(),
        "env:VIBE_ROUTER_TEST_UNSET_HEADER_SECRET".into(),
    )];
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(_)),
        "terminal no-credential error: {resp:?}"
    );
    let events = sink.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].kind,
        vibe_router_core::ProviderEventKind::SecretUnresolvable
    );
    assert_eq!(events[0].upstream_status, None);
    assert_eq!(events[0].total_keys, 0);
    assert_eq!(events[0].healthy_keys, 0);
    assert!(
        !format!("{:?}", events[0]).contains("VIBE_ROUTER_TEST_UNSET_HEADER_SECRET"),
        "env name leaked: {events:?}"
    );

    // count_tokens records nothing: same dead header
    // secret on an Anthropic-format pool-less provider
    // emits nothing.
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let mut p = provider("mock", &mock.url(), "");
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    p.headers = vec![(
        "x-api-key".into(),
        "env:VIBE_ROUTER_TEST_UNSET_HEADER_SECRET".into(),
    )];
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry_for(p)).with_provider_event_sink(sink.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(_)),
        "count_tokens no-credential error: {resp:?}"
    );
    assert!(sink.events().is_empty(), "{:?}", sink.events());
}

/// Request-scoped errors (400/422) fail fast without rotating keys.
#[tokio::test]
async fn request_error_does_not_rotate_keys() {
    for status in [400u16, 422] {
        let mock = MockUpstream::json(
            status,
            "Bad Request",
            r#"{"error":{"message":"bad input"}}"#,
        )
        .await;
        let p = pooled_provider("mock", &mock.url(), vec!["k1", "k2"]);
        let upstream = HttpUpstream::new(registry_for(p));
        let resp = upstream
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
            "{resp:?}"
        );
        // Exactly one upstream call: no key rotation on a request fault.
        assert_eq!(mock.wait_for_requests(1).await, 1);
        assert_eq!(mock.request_count(), 1);
    }
}

/// An auth-failed key receives the long auth cooldown (default 30 minutes).
#[tokio::test]
async fn auth_fault_key_gets_long_cooldown() {
    let p = pooled_provider("mock", "http://x.invalid", vec!["k1", "k2"]);
    let reg = registry_for(p);
    let prov = reg.provider("mock").unwrap();
    prov.key_pool.mark_auth_fault(0);
    assert_eq!(prov.key_pool.healthy_keys(), 1);
    let cd = prov.key_pool.earliest_cooldown().unwrap();
    assert!(
        cd >= Duration::from_secs(1700),
        "auth cooldown should be ~30m, got {cd:?}"
    );
    // Successful use clears it.
    prov.key_pool.mark_success(0);
    assert_eq!(prov.key_pool.healthy_keys(), 2);
}

/// A provider whose single model declares the given effort capability.
fn provider_with_effort(
    id: &str,
    base_url: &str,
    effort_levels: Option<Vec<String>>,
) -> ProviderConfig {
    let mut p = provider(id, base_url, "");
    p.models[0].effort_levels = effort_levels;
    p
}

/// The JSON body the mock upstream actually received on its first request.
async fn sent_body(mock: &mut MockUpstream) -> serde_json::Value {
    let text = mock.request_text(0).await;
    let body = text.split("\r\n\r\n").nth(1).expect("request has a body");
    serde_json::from_str(body).expect("request body was JSON")
}

fn effort_req() -> UpstreamRequest {
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": "x"}],
        "reasoning_effort": "xhigh"
    });
    r
}

#[tokio::test]
async fn reasoning_effort_is_clamped_to_the_models_declared_levels() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let p = provider_with_effort(
        "mock",
        &mock.url(),
        Some(vec!["low".into(), "medium".into(), "high".into()]),
    );
    let resp = HttpUpstream::new(registry_for(p))
        .execute(effort_req())
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let sent = sent_body(&mut mock).await;
    assert_eq!(sent["reasoning_effort"], "high");
}

#[tokio::test]
async fn reasoning_effort_is_stripped_when_the_model_accepts_none() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let p = provider_with_effort("mock", &mock.url(), Some(vec![]));
    let resp = HttpUpstream::new(registry_for(p))
        .execute(effort_req())
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let sent = sent_body(&mut mock).await;
    assert!(sent.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn reasoning_effort_passes_through_when_capability_is_unknown() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let p = provider_with_effort("mock", &mock.url(), None);
    let resp = HttpUpstream::new(registry_for(p))
        .execute(effort_req())
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let sent = sent_body(&mut mock).await;
    assert_eq!(sent["reasoning_effort"], "xhigh");
}

#[tokio::test]
async fn unparseable_2xx_body_is_a_502_not_a_success() {
    // A 200 that is not JSON used to be delivered as a 200 (and, for
    // Anthropic providers, fabricated into an empty completion).
    let mock = MockUpstream::json(200, "OK", "this is not json at all").await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, .. } => assert_eq!(status, 502),
        other => panic!("expected Json 502, got {other:?}"),
    }
}

#[tokio::test]
async fn empty_choices_2xx_is_a_502() {
    let mock = MockUpstream::json(200, "OK", r#"{"id":"c1","choices":[]}"#).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, .. } => assert_eq!(status, 502),
        other => panic!("expected Json 502, got {other:?}"),
    }
}

#[tokio::test]
async fn partial_usage_is_kept_and_cache_tokens_pass_through() {
    let body = r#"{"id":"c1","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":7,"prompt_tokens_details":{"cached_tokens":5}}}"#;
    let mock = MockUpstream::json(200, "OK", body).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { usage, .. } => {
            // Counts and cache pass through; the missing
            // completion side books unpriced, never as a
            // reported 0 (wave 79 audit).
            let mut expected = Usage::reported_with_cache(7, 0, 0, 5);
            expected.estimated = true;
            expected.unreadable = true;
            assert_eq!(usage, Some(expected));
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn huge_usage_values_saturate_instead_of_wrapping() {
    // Display counts saturate instead of wrapping; since
    // wave 82 batch C a count above the u32::MAX sanity
    // bound is also estimated + unreadable, so the row
    // books unpriced rather than pricing the saturation.
    let body = r#"{"id":"c1","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":5000000000,"completion_tokens":3}}"#;
    let mock = MockUpstream::json(200, "OK", body).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { usage, .. } => {
            let usage = usage.expect("usage kept for display");
            assert_eq!(
                (usage.prompt_tokens, usage.completion_tokens),
                (u32::MAX, 3)
            );
            assert!(usage.estimated && usage.unreadable, "{usage:?}");
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

#[tokio::test]
async fn oversized_error_body_is_truncated_status_preserved() {
    // An oversized error body is capped, not rejected: rejecting
    // it erased the status verdict (a 429/401 never cooled or
    // rotated its key). The status and a truncated body surface.
    let big = "x".repeat(100 * 1024);
    let mock = MockUpstream::json(500, "Internal Server Error", &big).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            assert_eq!(status, 500);
            let text = body.as_str().expect("text body");
            assert!(
                text.chars().count() <= 2001,
                "body truncated: {}",
                text.chars().count()
            );
        }
        other => panic!("expected Json 500, got {other:?}"),
    }
}

#[tokio::test]
async fn oversized_success_body_is_rejected() {
    let big = format!("\"{}\"", "x".repeat(33 * 1024 * 1024));
    let mock = MockUpstream::json(200, "OK", &big).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::Connect);
            assert!(e.message.contains("size cap"), "{}", e.message);
        }
        other => panic!("expected Transport, got {other:?}"),
    }
}

#[tokio::test]
async fn mid_stream_stall_cools_health_not_the_key() {
    // One key, one chunk, then silence: the pump stalls and
    // books TimedOut into health. Wave 77 batch C parity: a
    // pre-stream timeout never paces the key, so a mid-stream
    // stall must not either (it used to cool the key for the
    // default window, and a single-key provider then refused
    // every request as NoCredential). The model cooldown is
    // health's, checked via the wired tracker.
    use vibe_router_health::HealthState;
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Sse {
            chunks: vec!["data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into()],
            silence: Some(Duration::from_secs(30)),
        },
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_millis(300)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Error(_)) => break,
            other => panic!("expected Error, got {other:?}"),
        }
    }
    // The pump reports the outcome on its own task after
    // sending the error; poll briefly for the verdict.
    let mut cooling = false;
    for _ in 0..200 {
        cooling = health
            .snapshot()
            .iter()
            .any(|m| m.model == "mock/m1" && m.is_cooling());
        if cooling {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cooling, "stall must book a health cooldown");
    assert_eq!(
        registry
            .provider("mock")
            .expect("provider")
            .key_pool
            .healthy_keys(),
        1,
        "a stall must not pace the key (pre-stream parity)"
    );
}

#[tokio::test]
async fn typed_mid_stream_error_classifies_health_and_key() {
    // Wave 76 audit: a typed error after first content used
    // to book a generic 502 Fallback and a 60s proactive key
    // pacing, whatever it stated. An auth death must retire
    // the key for the long auth cooldown without cooling the
    // model (its other keys are healthy); a rate limit must
    // cool the key on the 429 path (stated wait honoured)
    // and book 429, not 502.
    use vibe_router_health::HealthState;
    for (error_chunk, status, min_cooldown_secs, model_cools) in [
        (
            r#"data: {"error":{"message":"key revoked","type":"authentication_error"}}"#,
            401u16,
            600u64,
            false,
        ),
        (
            r#"data: {"error":{"message":"slow down","type":"rate_limit_error","retry_after":120}}"#,
            429,
            100,
            true,
        ),
    ] {
        // Operator max above the stated 120s wait: the
        // hint is honoured within it (wave 80 audit caps
        // hinted key cooldowns at the operator max).
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            format!("{error_chunk}\n\n"),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(_)) => {}
                Some(StreamEvent::Done) => break,
                other => panic!("expected Done after error chunk, got {other:?}"),
            }
        }
        // The pump books the verdict on its own task; poll.
        let mut snapshot = Vec::new();
        for _ in 0..200 {
            snapshot = health.snapshot();
            if snapshot
                .iter()
                .any(|m| m.model == "mock/m1" && m.last_error.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let entry = snapshot
            .iter()
            .find(|m| m.model == "mock/m1")
            .expect("health entry");
        assert_eq!(
            entry.last_error.as_ref().map(|e| e.status),
            Some(status),
            "typed {status} must book as itself, not generic 502"
        );
        assert_eq!(
            entry.is_cooling(),
            model_cools,
            "model cooldown for typed {status}"
        );
        let pool = &registry.provider("mock").expect("provider").key_pool;
        assert_eq!(pool.healthy_keys(), 1, "exactly the dead key cools");
        let cooldown = pool.earliest_cooldown().expect("key cooling");
        assert!(
            cooldown >= Duration::from_secs(min_cooldown_secs),
            "typed {status} key cooldown {cooldown:?} must reach {min_cooldown_secs}s"
        );
    }
}

#[tokio::test]
async fn typed_mid_stream_error_uses_classifier_verdict_parity() {
    // Wave 77 batch C: the same typed error after first
    // content must book the classifier verdict it would
    // pre-stream: 503 cools the rule's 5s (not the transient
    // 30s) and does not pace the key; a 400 naming an invalid
    // model cools the candidate (not ClientError); a 429
    // raises the exponential backoff level; a stated wait
    // floors the rule cooldown instead of replacing it.
    use vibe_router_health::HealthState;
    for (error_chunk, status, min_secs, max_secs, backoff) in [
        (
            r#"data: {"error":{"message":"upstream went away","code":503}}"#,
            503u16,
            3u64,
            10u64,
            0u32,
        ),
        (
            // Wave 88 quota-failover: dead-catalog faults
            // cool long (10min), mid-stream parity included.
            r#"data: {"error":{"message":"Invalid model or alias: mock/m1","code":400}}"#,
            400,
            540,
            660,
            0,
        ),
        (
            r#"data: {"error":{"message":"slow down","type":"rate_limit_error"}}"#,
            429,
            1,
            10,
            1,
        ),
        (
            // Stated 1s must not under-cool below the 503 rule.
            r#"data: {"error":{"message":"upstream went away","code":503,"retry_after":1}}"#,
            503,
            3,
            10,
            0,
        ),
        (
            // Stated 120s floors above the 503 rule.
            r#"data: {"error":{"message":"upstream went away","code":503,"retry_after":120}}"#,
            503,
            100,
            140,
            0,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            format!("{error_chunk}\n\n"),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(_)) => {}
                Some(StreamEvent::Done) => break,
                other => panic!("expected Done after error chunk, got {other:?}"),
            }
        }
        let mut entry = None;
        for _ in 0..200 {
            entry = health
                .snapshot()
                .into_iter()
                .find(|m| m.model == "mock/m1" && m.last_error.is_some());
            if entry.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let entry = entry.expect("health entry");
        assert_eq!(
            entry.last_error.as_ref().map(|e| e.status),
            Some(status),
            "{error_chunk}"
        );
        let remaining = entry
            .cooling_until
            .map(|until| until.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        assert!(
            remaining >= Duration::from_secs(min_secs)
                && remaining <= Duration::from_secs(max_secs),
            "typed {status} cooldown {remaining:?} outside {min_secs}..={max_secs}s ({error_chunk})"
        );
        assert_eq!(entry.backoff_level, backoff, "typed {status} backoff");
        let pool = &registry.provider("mock").expect("provider").key_pool;
        if status == 429 {
            assert_eq!(pool.healthy_keys(), 1, "429 cools exactly the serving key");
        } else {
            assert_eq!(
                pool.healthy_keys(),
                2,
                "typed {status} must not pace the key (pre-stream parity)"
            );
        }
    }
}

#[tokio::test]
async fn custom_error_rule_applies_mid_stream() {
    // Wave 77 batch C: a custom [[error_rules]] entry (here
    // a text rule, impossible when the pump discarded the
    // message) governs a typed error after first content
    // exactly as pre-stream, instead of the hardcoded match
    // silently overriding the operator's stated policy.
    use vibe_router_config::{ConfigClassifier, RouterConfig};
    use vibe_router_health::HealthState;
    let cfg = RouterConfig::parse_str(
        "[[error_rules]]\nmatch = { Text = \"meltdown\" }\nfallback = true\ncooldown_ms = 123000\n",
    )
    .expect("config parses");
    let classifier = Arc::new(ConfigClassifier::new(
        &cfg.limits,
        &cfg.strategy,
        cfg.error_rules.clone(),
    ));
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
        "data: {\"error\":{\"message\":\"total meltdown upstream\",\"code\":503}}\n\n".into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1"]));
    let upstream = HttpUpstream::new(registry)
        .with_health(health.clone())
        .with_classifier(classifier);
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Done) => break,
            other => panic!("expected Done, got {other:?}"),
        }
    }
    let mut remaining = Duration::ZERO;
    for _ in 0..200 {
        if let Some(entry) = health
            .snapshot()
            .into_iter()
            .find(|m| m.model == "mock/m1" && m.last_error.is_some())
        {
            remaining = entry
                .cooling_until
                .map(|until| until.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or_default();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        remaining > Duration::from_secs(100) && remaining <= Duration::from_secs(123),
        "custom text rule cooldown must apply mid-stream, got {remaining:?}"
    );
}

#[tokio::test]
async fn completed_stream_records_health_success_at_done() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Done) => break,
            other => panic!("expected Done, got {other:?}"),
        }
    }
    // The pump records Success after sending Done; poll for the entry.
    let mut found = false;
    for _ in 0..200 {
        if health.snapshot().iter().any(|m| m.model == "mock/m1") {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        found,
        "health must record the stream success at Done, not at open"
    );
}

#[tokio::test]
async fn runtime_provider_targeting_loopback_is_blocked_at_request_time() {
    // A runtime-authored provider pointing at loopback must fail closed
    // before any connection is attempted — even when the literal guard was
    // bypassed at creation. The mock must see zero requests.
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    registry.set_runtime_provider(crate::build_provider(&provider("rt", &mock.url(), "")));
    let resp = HttpUpstream::new(registry)
        .execute(req("rt", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            // SSRF block: no upstream contacted, no health verdict.
            assert_eq!(e.kind, TransportErrorKind::NotContacted);
            assert!(
                e.message.contains("local-network safety check"),
                "{}",
                e.message
            );
        }
        other => panic!("expected Transport, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0);
}

#[tokio::test]
async fn runtime_provider_loopback_is_allowed_with_the_flag() {
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    registry.set_runtime_provider(crate::build_provider(&provider("rt", &mock.url(), "")));
    let resp = HttpUpstream::new(registry)
        .with_allow_local_upstreams(true)
        .execute(req("rt", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    assert_eq!(mock.request_count(), 1);
    let _ = mock.request_text(0).await;
}

#[tokio::test]
async fn anthropic_event_mentioning_message_stop_does_not_end_the_stream() {
    // The old pump substring-matched `"message_stop"` in the event data,
    // so a non-terminal event that merely *mentions* it ended the stream
    // early (a [DONE] mid-stream). The event type is what matters. (A text
    // delta cannot trigger this — its quotes are JSON-escaped — but a
    // tool_use block's `input` object carries unescaped string values, so
    // one naming "message_stop" does.)
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu1\",\"name\":\"f\",\"input\":{\"note\":\"message_stop\"}}}\n\n".into(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\": 1}\"}}\n\n".into(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}\n\n".into(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
    ])
    .await;
    let mut p = provider("mock", &mock.url(), "");
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(d)) => datas.push(d),
            Some(StreamEvent::Done) => break,
            Some(StreamEvent::Error(e)) => panic!("unexpected stream error: {e}"),
            Some(StreamEvent::Truncated(e)) => panic!("unexpected truncation: {e}"),
            None => panic!("stream ended without Done"),
        }
    }
    assert!(
        datas.iter().any(|d| d.contains("tool_calls")),
        "tool_use block was lost: {datas:?}"
    );
    assert!(
        datas
            .iter()
            .any(|d| d.contains("finish_reason\":\"tool_calls\"")),
        "stream ended early after the substring match: {datas:?}"
    );
    let done_pos = datas.iter().position(|d| d == "[DONE]").expect("[DONE]");
    assert_eq!(
        done_pos,
        datas.len() - 1,
        "[DONE] must be terminal: {datas:?}"
    );
}

// ---------------------------------------------------------- batch 3: robustness

fn pool_in_flight(registry: &Arc<Registry>, idx: usize) -> usize {
    registry.provider("mock").unwrap().key_pool.in_flight(idx)
}

async fn wait_until(mut check: impl FnMut() -> bool, what: &str) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn drain_stream(events: &mut tokio::sync::mpsc::Receiver<StreamEvent>) -> Vec<StreamEvent> {
    let mut out = Vec::new();
    while let Some(ev) = events.recv().await {
        let done = matches!(
            ev,
            StreamEvent::Done | StreamEvent::Error(_) | StreamEvent::Truncated(_)
        );
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

/// H1: a pre-stream 429 on a streaming request used to leak the
/// key's in_flight slot forever (the pump that owned the release
/// never spawned).
#[tokio::test]
async fn pre_stream_429_streaming_releases_in_flight() {
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Sse {
            chunks: vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
                "data: [DONE]\n\n".into(),
            ],
            silence: None,
        },
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream after rotation, got {resp:?}");
    };
    drain_stream(&mut events).await;
    wait_until(
        || pool_in_flight(&registry, 0) == 0 && pool_in_flight(&registry, 1) == 0,
        "both in_flight slots released",
    )
    .await;
}

/// H1, all keys failing pre-stream: every slot comes back.
#[tokio::test]
async fn all_keys_429_streaming_releases_every_slot() {
    let mock = MockUpstream::json(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"rate limit"}}"#,
    )
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 429, .. }));
    assert_eq!(pool_in_flight(&registry, 0), 0);
    assert_eq!(pool_in_flight(&registry, 1), 0);
}

/// H1: a live stream holds its slot until the pump ends.
#[tokio::test]
async fn open_stream_holds_in_flight_until_pump_ends() {
    let mock = MockUpstream::sse_then_silence(
        vec!["data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into()],
        Duration::from_secs(30),
    )
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1"]));
    let upstream = HttpUpstream::new(registry.clone());
    let mut r = req("mock", true, Duration::from_secs(5));
    r.chunk_stall_timeout = Duration::from_millis(300);
    let resp = upstream.execute(r).await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    assert!(matches!(events.recv().await, Some(StreamEvent::Chunk(_))));
    assert_eq!(
        pool_in_flight(&registry, 0),
        1,
        "live stream must hold its slot (LeastLoaded sees it)"
    );
    // Stall timeout ends the pump; the slot comes back.
    assert!(matches!(events.recv().await, Some(StreamEvent::Error(_))));
    wait_until(|| pool_in_flight(&registry, 0) == 0, "slot released").await;
}

/// H1: abandoning a stream (client disconnect) releases the slot.
#[tokio::test]
async fn abandoned_stream_releases_in_flight() {
    let chunks: Vec<String> = (0..100)
        .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{i}\"}}}}]}}\n\n"))
        .collect();
    let mock = MockUpstream::sse(chunks).await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1"]));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    // Let the pump fill the bounded channel and block on send, then
    // disconnect: the next forward fails and the pump exits.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(pool_in_flight(&registry, 0), 1);
    drop(events);
    wait_until(|| pool_in_flight(&registry, 0) == 0, "slot released").await;
}

/// H2 layer (a): an abandoned canary stream releases the probe
/// claim neutrally — the next request can probe, and the breaker
/// is neither closed (no success seen) nor re-opened.
#[tokio::test]
async fn abandoned_canary_stream_releases_probe_claim() {
    use vibe_router_core::Outcome;
    use vibe_router_health::{CircuitState, HealthState};
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    health.record("mock/m1", Outcome::fallback(500));
    health.record("mock/m1", Outcome::fallback(500));
    assert_eq!(health.circuit_state("mock"), CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(health.circuit_state("mock"), CircuitState::HalfOpen);
    // Claim the canary the way the driver does, carrying the
    // claim token into the execute request.
    let (usability, reservation) = health.reserve_claim("mock/m1");
    assert!(usability.is_ready());
    assert!(!health.reserve("mock/m1").is_ready(), "single canary");

    let chunks: Vec<String> = (0..100)
        .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{i}\"}}}}]}}\n\n"))
        .collect();
    let mock = MockUpstream::sse(chunks).await;
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_health(health.clone());
    let mut request = req("mock", true, Duration::from_secs(5));
    request.probe_claim = reservation.claim;
    let resp = upstream.execute(request).await;
    let UpstreamResponse::Stream { events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(events); // client disconnects mid-canary
    wait_until(
        || health.reserve("mock/m1").is_ready(),
        "probe claim released for the next canary",
    )
    .await;
    assert_eq!(
        health.circuit_state("mock"),
        CircuitState::HalfOpen,
        "neutral release: neither closed nor re-opened"
    );
}

/// H3: key rotation is bounded by the request deadline — three
/// keys each slow-dripping a 429 body cannot spend 3 × the drip.
#[tokio::test]
async fn deadline_bounds_multi_key_slow_errors() {
    let mock = MockUpstream::sequence(vec![crate::mock::Reply::DelayedJson {
        status: 429,
        body: r#"{"error":{"message":"rate limit"}}"#.into(),
        header_delay: Duration::ZERO,
        body_delay: Duration::from_millis(150),
    }])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
    let upstream = HttpUpstream::new(registry);
    let mut r = req("mock", false, Duration::from_secs(5));
    r.deadline = Some(std::time::Instant::now() + Duration::from_millis(320));
    let started = std::time::Instant::now();
    let _resp = upstream.execute(r).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(250),
        "rotation really happened: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(430),
        "must return near the 320ms budget, not 3x150ms of drips: {elapsed:?}"
    );
}

/// H3: headers and body share one connect budget.
#[tokio::test]
async fn headers_and_body_share_connect_budget() {
    let mock = MockUpstream::sequence(vec![crate::mock::Reply::DelayedJson {
        status: 200,
        body: r#"{"choices":[{"message":{"content":"hi"}}]}"#.into(),
        header_delay: Duration::from_millis(200),
        body_delay: Duration::from_millis(200),
    }])
    .await;
    let upstream = upstream_for(&mock);
    let started = std::time::Instant::now();
    let resp = upstream
        .execute(req("mock", false, Duration::from_millis(300)))
        .await;
    // 200ms headers + 200ms body > 300ms shared budget: timeout.
    // (The old code gave each phase 300ms and succeeded at ~400ms.)
    match resp {
        UpstreamResponse::Transport(e) => assert_eq!(e.kind, TransportErrorKind::Timeout),
        other => panic!("expected Transport Timeout, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_millis(450));
}

/// H3: the header wait is charged against the first-chunk budget.
#[tokio::test]
async fn header_wait_charged_against_first_chunk_budget() {
    let mock = MockUpstream::sequence(vec![crate::mock::Reply::DelayedSse {
        chunks: vec!["data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into()],
        header_delay: Duration::from_millis(300),
        body_delay: Duration::from_secs(5),
    }])
    .await;
    let upstream = upstream_for(&mock);
    let mut r = req("mock", true, Duration::from_secs(5));
    r.first_chunk_timeout = Duration::from_millis(350);
    let started = std::time::Instant::now();
    let resp = upstream.execute(r).await;
    // Gate: the stall lands before any content, so execute
    // itself returns the timeout (no stream is handed out).
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e) if e.kind == TransportErrorKind::Timeout
        ),
        "expected gate Timeout, got {resp:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(550),
        "first-chunk budget runs from request start, not from headers: {:?}",
        started.elapsed()
    );
}

/// Wave 87 batch B: SSE comments, envelope frames, and a
/// partial line trickling inside the stall window used to
/// reset the pump's per-read timeout forever, so a stream
/// that never produced usable content never hit the
/// first-chunk budget and the commit gate never failed
/// over. The deadline anchors to usable converted output:
/// transport bytes that convert to nothing usable do not
/// move it.
#[tokio::test]
async fn comment_envelope_partial_trickle_hits_first_chunk_timeout_wave87() {
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("comments", vec![": keep-alive\n\n".to_string(); 20]),
        (
            "envelope",
            vec![
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n"
                    .to_string();
                20
            ],
        ),
        // One SSE line that never completes: each piece is
        // a transport chunk, none is a frame.
        ("partial", vec!["data: {\"choices\":".to_string(); 20]),
    ];
    for (name, chunks) in cases {
        let mock = MockUpstream::sse_trickle(chunks, Duration::from_millis(50)).await;
        let upstream = upstream_for(&mock);
        let mut r = req("mock", true, Duration::from_secs(5));
        r.first_chunk_timeout = Duration::from_millis(400);
        r.chunk_stall_timeout = Duration::from_millis(400);
        let started = std::time::Instant::now();
        let resp = tokio::time::timeout(Duration::from_secs(5), upstream.execute(r))
            .await
            .unwrap_or_else(|_| panic!("{name}: gate never timed out"));
        // Gate failure is the ordinary transport timeout
        // the driver fails over on, at the first-chunk
        // budget, not after the whole trickle + a stall.
        assert!(
            matches!(
                resp,
                UpstreamResponse::Transport(ref e) if e.kind == TransportErrorKind::Timeout
            ),
            "{name}: expected gate Timeout, got {resp:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "{name}: {name} trickle reset the first-chunk deadline: {:?}",
            started.elapsed()
        );
    }
}

/// Wave 87 batch B: after usable content, comment trickle
/// must not reset the stall deadline either; usable
/// deltas arriving inside the stall window still survive
/// past one whole window (the anchor moves on content,
/// not on bytes).
#[tokio::test]
async fn comment_trickle_after_content_stalls_but_usable_deltas_survive_wave87() {
    // Usable content, then comments only: stall fires at
    // the stall budget after the content, not after the
    // last comment.
    let mut chunks = vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n"
            .to_string(),
    ];
    chunks.extend(vec![": keep-alive\n\n".to_string(); 30]);
    let mock = MockUpstream::sse_trickle(chunks, Duration::from_millis(50)).await;
    let upstream = upstream_for(&mock);
    let mut r = req("mock", true, Duration::from_secs(5));
    r.chunk_stall_timeout = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let resp = upstream.execute(r).await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let drained = tokio::time::timeout(Duration::from_secs(5), drain_stream(&mut events))
        .await
        .expect("stall ends the stream");
    assert!(
        drained
            .iter()
            .any(|e| matches!(e, StreamEvent::Chunk(c) if c.contains("hi"))),
        "{drained:?}"
    );
    assert!(
        matches!(drained.last(), Some(StreamEvent::Error(m)) if m.contains("stalled")),
        "{drained:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "comment trickle reset the stall deadline: {:?}",
        started.elapsed()
    );

    // Usable deltas every 120ms under a 400ms stall: the
    // stream lives well past one stall window and ends
    // clean.
    let mut chunks: Vec<String> = (0..6)
        .map(|i| {
            format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"c{i}\"}},\"finish_reason\":null}}]}}\n\n"
            )
        })
        .collect();
    chunks.push(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".into(),
    );
    chunks.push("data: [DONE]\n\n".into());
    let mock = MockUpstream::sse_trickle(chunks, Duration::from_millis(120)).await;
    let upstream = upstream_for(&mock);
    let mut r = req("mock", true, Duration::from_secs(5));
    r.chunk_stall_timeout = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let resp = upstream.execute(r).await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let drained = tokio::time::timeout(Duration::from_secs(5), drain_stream(&mut events))
        .await
        .expect("stream ends");
    assert!(
        started.elapsed() > Duration::from_millis(600),
        "deltas really spanned multiple stall windows: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(drained.last(), Some(StreamEvent::Done)),
        "{drained:?}"
    );
    for i in 0..6 {
        assert!(
            drained
                .iter()
                .any(|e| matches!(e, StreamEvent::Chunk(c) if c.contains(&format!("c{i}")))),
            "c{i} missing: {drained:?}"
        );
    }
}

/// H4: redirects are not followed — a 307 surfaces as a response
/// (failover-eligible), and the target never sees the request.
#[tokio::test]
async fn redirect_is_not_followed() {
    let target = MockUpstream::json(200, "OK", OK_JSON).await;
    let mock = MockUpstream::json_with_headers(
        307,
        r#"{"error":{"message":"moved"}}"#,
        vec![("location".into(), target.url())],
    )
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 307, .. }),
        "3xx must surface, got {resp:?}"
    );
    assert_eq!(mock.request_count(), 1);
    assert_eq!(
        target.request_count(),
        0,
        "redirect target must never receive body or credentials"
    );
}

/// M9: an invalid secret value (stray newline from env) is a
/// NoCredential transport error, never a panic.
#[tokio::test]
async fn invalid_env_secret_value_is_error_not_panic() {
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    std::env::set_var("VIBE_ROUTER_TEST_BAD_SECRET", "sk-bad\nkey");
    let p = provider("mock", &mock.url(), "env:VIBE_ROUTER_TEST_BAD_SECRET");
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            assert!(
                !e.message.contains("sk-bad"),
                "secret leaked: {}",
                e.message
            );
        }
        other => panic!("expected Transport, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0);
    std::env::remove_var("VIBE_ROUTER_TEST_BAD_SECRET");
}

/// M9: an invalid configured header name (constructed directly,
/// bypassing config-load validation) errors instead of panicking.
#[tokio::test]
async fn invalid_header_name_is_error_not_panic() {
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let mut p = provider("mock", &mock.url(), "");
    p.headers = vec![("bad header name".into(), "v".into())];
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        // Unbuildable header: local failure, upstream never contacted.
        UpstreamResponse::Transport(e) => assert_eq!(e.kind, TransportErrorKind::NotContacted),
        other => panic!("expected Transport, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0);
}

/// M1: a key whose secret is missing rotates to the next key.
#[tokio::test]
async fn missing_secret_key_rotates_to_good_key() {
    std::env::remove_var("VIBE_ROUTER_TEST_MISSING_KEY_XYZ");
    let mut mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let p = pooled_provider(
        "mock",
        &mock.url(),
        vec!["env:VIBE_ROUTER_TEST_MISSING_KEY_XYZ", "sk-good"],
    );
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "good key must serve: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    assert!(mock.request_text(0).await.contains("Bearer sk-good"));
}

/// M3 + wave 69 batch B: EOF with zero chunks is a gate
/// failure (502 JSON for the driver to classify/fail over),
/// not a committed stream and not a success. The pump books
/// no health verdict for it — the driver's classifier record
/// is the single booking, so health stays untouched here.
#[tokio::test]
async fn empty_stream_is_failure_not_success() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let mock = MockUpstream::sse(vec![]).await;
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 502, .. }),
        "empty stream must gate-fail as 502, got {resp:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        health
            .snapshot()
            .iter()
            .all(|m| m.model != "mock/m1" || m.last_error.is_none()),
        "pump must not book a gated-out stream: {:?}",
        health.snapshot()
    );
}

/// M3 + wave 69 batch B: an in-stream error before any
/// content is a gate failure carrying its derived status
/// (overloaded wording = 529), even when a [DONE] follows it;
/// the pump books no health verdict (the driver does, once).
#[tokio::test]
async fn in_stream_error_event_is_failure() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"error\":{\"message\":\"overloaded\",\"type\":\"server_error\"}}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            assert_eq!(status, 529, "{body}");
            assert_eq!(body["error"]["message"], "overloaded");
        }
        other => panic!("expected Json 529 gate failure, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        health
            .snapshot()
            .iter()
            .all(|m| m.model != "mock/m1" || m.last_error.is_none()),
        "pump must not book a gated-out stream: {:?}",
        health.snapshot()
    );
}

/// Wave 69 batch B: envelope chunks buffer behind the gate
/// and replay intact, in order, ahead of the first usable
/// chunk; a refusal delta is usable content and commits.
#[tokio::test]
async fn gate_buffers_envelope_then_replays_on_first_content() {
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n".into(),
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":0}}\n\n".into(),
        "data: {\"choices\":[{\"delta\":{\"refusal\":\"no\"}}]}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("refusal must commit the gate, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    let chunks: Vec<&str> = seen
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk(d) => Some(d.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(chunks.len(), 4, "{seen:?}");
    assert!(
        chunks[0].contains("assistant"),
        "role envelope first: {chunks:?}"
    );
    assert!(
        chunks[1].contains("prompt_tokens"),
        "usage envelope second: {chunks:?}"
    );
    assert!(chunks[2].contains("refusal"), "refusal third: {chunks:?}");
    assert_eq!(chunks[3], "[DONE]");
}

/// Wave 84 batch B: the pump's choice tracking caps at
/// 4096; repeats of the 4097th distinct choice always read
/// as unseen, reset the post-terminal bound, and forwarded
/// forever (stall timeout refreshed per frame). The
/// overflow identity is malformed: forward none of it and
/// finish from the evidence held.
#[tokio::test]
async fn choice_tracking_overflow_is_bounded_in_the_pump() {
    let mut chunks: Vec<String> = (0..4096u64)
        .map(|index| {
            format!(
                "data: {{\"choices\":[{{\"index\":{index},\"delta\":{{\"content\":\"hi\"}},\"finish_reason\":\"stop\"}}]}}\n\n"
            )
        })
        .collect();
    chunks.extend((0..200).map(|_| {
        "data: {\"choices\":[{\"index\":4096,\"delta\":{\"content\":\"OVERFLOW\"},\"finish_reason\":\"stop\"}]}\n\n"
            .to_string()
    }));
    let mock = MockUpstream::sse_then_silence(chunks, Duration::from_secs(30)).await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), events.recv()).await {
            Ok(Some(StreamEvent::Chunk(d))) => datas.push(d),
            Ok(Some(StreamEvent::Done)) => break,
            other => panic!("overflow verdict must finish the pump, got {other:?}"),
        }
    }
    assert!(
        !datas.iter().any(|d| d.contains("OVERFLOW")),
        "no overflow frame forwarded"
    );
}

/// Wave 84 batch B: a choice-level typed error before any
/// content is a gate failure carrying its classification
/// (429 + stated wait), rotating/cooling the key exactly
/// like the top-level spelling; it used to book a generic
/// 502 with no rotation.
#[tokio::test]
async fn gate_choice_error_rotates_and_cools_key() {
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Sse {
            chunks: vec![
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"retry_after\":120}}]}\n\n"
                    .into(),
                "data: [DONE]\n\n".into(),
            ],
            silence: None,
        },
        crate::mock::Reply::Sse {
            chunks: vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
                "data: [DONE]\n\n".into(),
            ],
            silence: None,
        },
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health);
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream after key rotation, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, StreamEvent::Chunk(d) if d.contains("hi"))),
        "{seen:?}"
    );
    assert_eq!(mock.request_count(), 2, "both keys were tried");
    let pool = &registry.provider("mock").expect("provider").key_pool;
    assert_eq!(pool.healthy_keys(), 1, "exactly the limited key cools");
    let cooldown = pool.earliest_cooldown().expect("key cooling");
    assert!(
        cooldown >= Duration::from_secs(100),
        "stated 120s wait honoured in key cooldown: {cooldown:?}"
    );
}

/// Wave 84 batch B: the same choice-level typed error
/// after first content books health/key as itself (429,
/// stated wait), not a generic 502 with the key healthy.
#[tokio::test]
async fn choice_error_after_content_classifies_health_and_key() {
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n"
            .into(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"retry_after\":120}}]}\n\n"
            .into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Done | StreamEvent::Error(_)) => break,
            other => panic!("expected terminal event, got {other:?}"),
        }
    }
    let mut entry = None;
    for _ in 0..200 {
        entry = health
            .snapshot()
            .into_iter()
            .find(|m| m.model == "mock/m1" && m.last_error.is_some());
        if entry.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let entry = entry.expect("health entry");
    assert_eq!(
        entry.last_error.as_ref().map(|e| e.status),
        Some(429),
        "choice-level 429 books as itself"
    );
    let pool = &registry.provider("mock").expect("provider").key_pool;
    assert_eq!(pool.healthy_keys(), 1, "exactly the limited key cools");
    let cooldown = pool.earliest_cooldown().expect("key cooling");
    assert!(
        cooldown >= Duration::from_secs(100),
        "stated 120s wait honoured: {cooldown:?}"
    );
}

/// Wave 86 batch A: mixed good+error in any order is
/// one upstream send on a multi-key pool, every key
/// stays healthy, health records success, and the
/// client stream carries the error choice, the good
/// content, [DONE] and a Done terminal.
#[tokio::test]
async fn mixed_orderings_one_send_keys_healthy_wave86() {
    let error = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\",\"retry_after\":120}}]}\n\n";
    let good = "data: {\"choices\":[{\"index\":1,\"delta\":{\"content\":\"real\"},\"finish_reason\":\"stop\"}]}\n\n";
    let same = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\"}},{\"index\":1,\"delta\":{\"content\":\"real\"},\"finish_reason\":\"stop\"}]}\n\n";
    for chunks in [vec![error, good], vec![good, error], vec![same]] {
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mut scripted: Vec<String> = chunks.into_iter().map(str::to_string).collect();
        scripted.push("data: [DONE]\n\n".into());
        let mock = MockUpstream::sse(scripted).await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        let seen = drain_stream(&mut events).await;
        let text: Vec<&str> = seen
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Chunk(d) => Some(d.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.iter().any(|d| d.contains("real")), "{seen:?}");
        assert!(text.iter().any(|d| d.contains("rate_limited")), "{seen:?}");
        assert_eq!(text.last(), Some(&"[DONE]"), "{seen:?}");
        assert!(matches!(seen.last(), Some(StreamEvent::Done)), "{seen:?}");
        assert_eq!(mock.request_count(), 1, "exactly one upstream send");
        let pool = &registry.provider("mock").expect("provider").key_pool;
        assert_eq!(pool.healthy_keys(), 3, "every key stays healthy");
        let mut entry = None;
        for _ in 0..200 {
            entry = health
                .snapshot()
                .into_iter()
                .find(|m| m.model == "mock/m1" && m.last_success_at.is_some());
            if entry.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let entry = entry.expect("health success recorded");
        assert!(entry.last_error.is_none(), "no health failure: {entry:?}");
    }
}

/// Wave 86 batch A: all choices error still rotates and
/// cools exactly the limited key; a split typed error
/// (either order) classifies the same at the gate.
#[tokio::test]
async fn all_error_and_split_typed_error_rotate_wave86() {
    let good_reply = || crate::mock::Reply::Sse {
        chunks: vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ],
        silence: None,
    };
    let scenarios: Vec<Vec<String>> = vec![
        // All choices error, same frame.
        vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\",\"retry_after\":120}},{\"index\":1,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\",\"retry_after\":120}}]}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ],
        // Stated error, then error finish.
        vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null,\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\",\"retry_after\":120}}]}\n\n".into(),
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\"}]}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ],
        // Error finish, then late error object.
        vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\"}]}\n\n".into(),
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null,\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\",\"retry_after\":120}}]}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ],
    ];
    for chunks in scenarios {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Sse {
                chunks,
                silence: None,
            },
            good_reply(),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream after rotation, got {resp:?}");
        };
        let seen = drain_stream(&mut events).await;
        assert!(
            seen.iter()
                .any(|e| matches!(e, StreamEvent::Chunk(d) if d.contains("hi"))),
            "{seen:?}"
        );
        assert_eq!(mock.request_count(), 2, "rotated to the second key");
        let pool = &registry.provider("mock").expect("provider").key_pool;
        assert_eq!(pool.healthy_keys(), 1, "exactly the limited key cools");
        let cooldown = pool.earliest_cooldown().expect("key cooling");
        assert!(
            cooldown >= Duration::from_secs(100),
            "stated 120s wait honoured: {cooldown:?}"
        );
    }
}

/// Wave 86 batch A: duplicate error terminal after clean
/// finishes and post-finish deltas beside a live sibling
/// are stripped in the pump; keys and health stay clean.
#[tokio::test]
async fn duplicate_terminal_stripped_in_pump_wave86() {
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"},\"finish_reason\":\"stop\"},{\"index\":1,\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"LATE\"},\"finish_reason\":null},{\"index\":1,\"delta\":{\"content\":\"c\"},\"finish_reason\":\"stop\"}]}\n\n".into(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\"}}],\"usage\":{\"prompt_tokens\":99,\"completion_tokens\":99}}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    let text: Vec<&str> = seen
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk(d) => Some(d.as_str()),
            _ => None,
        })
        .collect();
    assert!(!text.iter().any(|d| d.contains("LATE")), "{seen:?}");
    assert!(!text.iter().any(|d| d.contains("slow down")), "{seen:?}");
    assert!(!text.iter().any(|d| d.contains("99")), "{seen:?}");
    assert_eq!(text.last(), Some(&"[DONE]"), "{seen:?}");
    assert_eq!(mock.request_count(), 1);
    let pool = &registry.provider("mock").expect("provider").key_pool;
    assert_eq!(pool.healthy_keys(), 2, "duplicate terminal cools nothing");
}

/// Wave 86 batch A: client disconnect after a known
/// verdict books it (typed error cools the key, complete
/// mixed terminal records success); content-only stays
/// neutral.
#[tokio::test]
async fn disconnect_verdict_snapshot_wave86() {
    async fn disconnect_after(
        chunks: Vec<String>,
    ) -> (
        Arc<Registry>,
        Arc<vibe_router_health::HealthState>,
        MockUpstream,
    ) {
        let health = Arc::new(vibe_router_health::HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mock = MockUpstream::sse_then_silence(chunks, Duration::from_secs(30)).await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(30)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        // Drain what the gate/pump already sent, then
        // disconnect during the upstream silence.
        tokio::time::sleep(Duration::from_millis(150)).await;
        while events.try_recv().is_ok() {}
        drop(events);
        (registry, health, mock)
    }
    async fn wait_health(
        health: &Arc<vibe_router_health::HealthState>,
        want_error: bool,
    ) -> vibe_router_health::ModelHealth {
        for _ in 0..300 {
            if let Some(entry) = health.snapshot().into_iter().find(|m| {
                m.model == "mock/m1"
                    && if want_error {
                        m.last_error.is_some()
                    } else {
                        m.last_success_at.is_some()
                    }
            }) {
                return entry;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("health verdict never recorded (want_error={want_error})");
    }

    // Typed error stated, no good choice: key cools,
    // health failure 429, exactly once.
    let (registry, health, _mock) = disconnect_after(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"code\":\"rate_limited\",\"retry_after\":120}}]}\n\n".into(),
    ])
    .await;
    let entry = wait_health(&health, true).await;
    assert_eq!(entry.last_error.as_ref().map(|e| e.status), Some(429));
    let pool = &registry.provider("mock").expect("provider").key_pool;
    assert_eq!(
        pool.healthy_keys(),
        1,
        "disconnect after error cools the key"
    );
    let cooldown = pool.earliest_cooldown().expect("key cooling");
    assert!(cooldown >= Duration::from_secs(100), "{cooldown:?}");

    // Complete mixed terminal before [DONE]: success.
    let (registry, health, _mock) = disconnect_after(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\"}},{\"index\":1,\"delta\":{\"content\":\"real\"},\"finish_reason\":\"stop\"}]}\n\n".into(),
    ])
    .await;
    let entry = wait_health(&health, false).await;
    assert!(entry.last_error.is_none(), "{entry:?}");
    let pool = &registry.provider("mock").expect("provider").key_pool;
    assert_eq!(pool.healthy_keys(), 2);

    // Content only: neutral, no verdict either way.
    let (registry, health, _mock) = disconnect_after(vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n".into(),
    ])
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let entry = health.snapshot().into_iter().find(|m| m.model == "mock/m1");
    if let Some(entry) = entry {
        assert!(entry.last_error.is_none(), "neutral: {entry:?}");
        assert!(entry.last_success_at.is_none(), "neutral: {entry:?}");
        assert_eq!(entry.in_flight, 0, "in-flight released: {entry:?}");
    }
    let pool = &registry.provider("mock").expect("provider").key_pool;
    assert_eq!(pool.healthy_keys(), 2);
}

/// Wave 69 batch B: an in-stream 429 rotates to the next key
/// inside the same execute, exactly like a pre-stream 429.
#[tokio::test]
async fn gate_429_rotates_key() {
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Sse {
            chunks: vec![
                "data: {\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\"}}\n\n"
                    .into(),
            ],
            silence: None,
        },
        crate::mock::Reply::Sse {
            chunks: vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
                "data: [DONE]\n\n".into(),
            ],
            silence: None,
        },
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry);
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream after key rotation, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, StreamEvent::Chunk(d) if d.contains("hi"))),
        "{seen:?}"
    );
    assert_eq!(mock.request_count(), 2, "both keys were tried");
}

/// Wave 70 audit: an in-stream error stating an absurd
/// `retry_after` (1e300 seconds, numeric or string) must not
/// panic `Duration::from_secs_f64` in the gate; the stated
/// wait clamps to the one-day advertised ceiling.
#[tokio::test]
async fn gate_huge_retry_after_does_not_panic() {
    for stated in ["1e300", "\"1e300\""] {
        let mock = MockUpstream::sse(vec![format!(
            "data: {{\"error\":{{\"message\":\"slow down\",\"type\":\"rate_limit_error\",\"retry_after\":{stated}}}}}\n\n"
        )])
        .await;
        let resp = upstream_for(&mock)
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Json {
            status,
            retry_after,
            ..
        } = resp
        else {
            panic!("expected Json gate failure, got {resp:?}");
        };
        assert_eq!(status, 429);
        assert_eq!(retry_after, Some(Duration::from_secs(86_400)));
    }
}

/// Wave 70 audit: an empty `finish_reason` is not terminal
/// evidence (the Anthropic/Gemini equivalents already require
/// non-empty): content then EOF after `finish_reason: ""` is
/// truncation, not a clean Done.
#[tokio::test]
async fn empty_finish_reason_then_eof_is_truncated() {
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"\"}]}\n\n".into(),
    ])
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        matches!(seen.last(), Some(StreamEvent::Truncated(_))),
        "empty finish_reason must not mask truncation: {seen:?}"
    );
}

/// Wave 71 audit: a whitespace-only `finish_reason` is the
/// wave-70 empty string with padding: it proves nothing, so
/// content then EOF after it is truncation at the pump too.
#[tokio::test]
async fn whitespace_finish_reason_then_eof_is_truncated() {
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\" \"}]}\n\n".into(),
    ])
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        matches!(seen.last(), Some(StreamEvent::Truncated(_))),
        "whitespace finish_reason must not mask truncation: {seen:?}"
    );
}

/// Wave 69 batch B: content chunks then EOF without [DONE] or
/// a finish_reason is truncation, not Done.
#[tokio::test]
async fn truncated_stream_with_chunks_is_truncated_failure() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
    ])
    .await;
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        matches!(seen.last(), Some(StreamEvent::Truncated(_))),
        "content then EOF with no terminal evidence is truncation: {seen:?}"
    );
    wait_until(
        || {
            health
                .snapshot()
                .iter()
                .any(|m| m.model == "mock/m1" && m.last_error.is_some() && m.is_cooling())
        },
        "truncation recorded as health failure",
    )
    .await;
}

#[tokio::test]
async fn finish_reason_without_done_token_is_success() {
    // Providers closing right after the finish chunk (no
    // [DONE]) stay successes: finish_reason is terminal
    // evidence.
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".into(),
    ])
    .await;
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(matches!(seen.last(), Some(StreamEvent::Done)), "{seen:?}");
}

#[tokio::test]
async fn anthropic_message_delta_stop_reason_then_eof_is_success() {
    // message_delta stop_reason is terminal evidence even when
    // message_stop never arrives.
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".into(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n".into(),
    ])
    .await;
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let datas = drain_chunks(resp).await;
    assert!(
        datas
            .iter()
            .any(|d| d.contains("\"finish_reason\":\"stop\"")),
        "{datas:?}"
    );
}

#[tokio::test]
async fn anthropic_content_then_eof_is_truncated_with_usage_only() {
    // Content then EOF, no stop evidence: Truncated terminal,
    // reported usage survives as a usage-only chunk, and no
    // finish_reason is fabricated.
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".into(),
    ])
    .await;
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    let datas: Vec<&String> = seen
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk(d) => Some(d),
            _ => None,
        })
        .collect();
    assert!(
        datas.iter().any(|d| d.contains("\"prompt_tokens\":5")),
        "partial reported usage survives: {datas:?}"
    );
    assert!(
        !datas
            .iter()
            .any(|d| d.contains("\"finish_reason\":\"stop\"")),
        "no fabricated finish: {datas:?}"
    );
    assert!(
        matches!(seen.last(), Some(StreamEvent::Truncated(_))),
        "{seen:?}"
    );
}

/// M3: an Anthropic 200 without message shape is a 502, not a
/// fabricated empty completion.
#[tokio::test]
async fn anthropic_unshaped_2xx_is_502() {
    for body in ["{}", r#"{"type":"error","error":{"message":"x"}}"#] {
        let mock = MockUpstream::json(200, "OK", body).await;
        let mut p = provider("mock", &mock.url(), "");
        p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
        let resp = HttpUpstream::new(registry_for(p))
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 502, .. }),
            "body {body} must 502, got {resp:?}"
        );
    }
    // A real message shape still converts and succeeds.
    let mock = MockUpstream::json(
        200,
        "OK",
        r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":"hi"}],"usage":{"input_tokens":3,"output_tokens":1}}"#,
    )
    .await;
    let mut p = provider("mock", &mock.url(), "");
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
}

/// Shapeless 2xx JSON is a 502 on both shape-gate copies
/// (non-streaming, and stream-request-answered-with-JSON) and in
/// both wire formats: envelope (`{"choices":[{}]}`,
/// `{"type":"message","content":[]}`) is not a completion.
#[tokio::test]
async fn shapeless_2xx_json_is_502() {
    for (anthropic, body) in [
        (false, r#"{"id":"c1","choices":[{}]}"#),
        (
            false,
            r#"{"id":"c1","choices":[{"message":{"role":"assistant","content":""},"finish_reason":"stop"}]}"#,
        ),
        (true, r#"{"type":"message","id":"msg_1","content":[]}"#),
        (
            true,
            r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":""}],"stop_reason":"end_turn"}"#,
        ),
    ] {
        for stream in [false, true] {
            let mock = MockUpstream::json(200, "OK", body).await;
            let mut p = provider("mock", &mock.url(), "");
            if anthropic {
                p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
            }
            let resp = HttpUpstream::new(registry_for(p))
                .execute(req("mock", stream, Duration::from_secs(5)))
                .await;
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 502, .. }),
                "anthropic={anthropic} stream={stream} body {body} must 502, got {resp:?}"
            );
        }
    }
}

/// M10: stream-open pacing (remaining=0) survives the pump's
/// success mark — the key stays paced after completion.
#[tokio::test]
async fn stream_remaining_zero_pacing_survives_completion() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::SseWithHeaders {
            chunks: vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
                "data: [DONE]\n\n".into(),
            ],
            headers: vec![
                ("x-ratelimit-remaining-requests".into(), "0".into()),
                ("x-ratelimit-reset-requests".into(), "300s".into()),
            ],
        },
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-one", "sk-two"],
    ));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    drain_stream(&mut events).await;
    wait_until(|| pool_in_flight(&registry, 0) == 0, "pump finished").await;
    // Give the pump's success mark a beat to land, then assert the
    // pacing was NOT erased by it.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        1,
        "exhausted key must stay paced after successful stream"
    );
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert!(
        mock.request_text(1).await.contains("Bearer sk-two"),
        "next request must rotate to the unpaced key"
    );
}

#[tokio::test]
async fn key_rotation_stops_at_send_budget() {
    // Wave 80 audit: one execute rotating through a
    // 5-key pool dispatched 5 contacted sends past a
    // driver attempt cap of 2, because the cap never
    // reached the transport.
    let mock = MockUpstream::json(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"limited"}}"#,
    )
    .await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-1", "sk-2", "sk-3", "sk-4", "sk-5"],
    ));
    let upstream = HttpUpstream::new(registry);
    let mut request = req("mock", false, Duration::from_secs(5));
    request.send_budget = Some(2);
    let contact = request.contact.clone();
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 429, .. }),
        "last contacted verdict stands: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    assert_eq!(mock.request_count(), 2, "rotation past the send budget");
    assert_eq!(contact.contacted_sends(), 2);
}

#[tokio::test]
async fn hinted_and_proactive_key_cooldowns_respect_operator_max() {
    // Wave 80 audit: 429 hints and proactive pacing
    // were clamped only to the fixed 10-minute ceiling,
    // exceeding a smaller `limits.cooldown.max_ms`
    // ("never longer") carried by the health bounds.
    let health = Arc::new(vibe_router_health::HealthState::new(
        Duration::from_secs(1),
        Duration::from_secs(2),
    ));
    // 429 with a 600s Retry-After hint, then the next
    // key serves.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::JsonWithHeaders(
            429,
            r#"{"error":{"message":"limited"}}"#.into(),
            vec![("retry-after".into(), "600".into())],
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-one", "sk-two"],
    ));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let remaining = registry
        .provider("mock")
        .unwrap()
        .key_pool
        .earliest_cooldown()
        .expect("hinted key cooled");
    assert!(
        remaining <= Duration::from_secs(2),
        "429 hint cooldown {remaining:?} exceeds operator max 2s"
    );

    // Proactive pacing: success with an exhausted
    // window resetting in 300s.
    let mock = MockUpstream::json_with_headers(
        200,
        OK_JSON,
        vec![
            ("x-ratelimit-remaining-requests".into(), "0".into()),
            ("x-ratelimit-reset-requests".into(), "300s".into()),
        ],
    )
    .await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-one", "sk-two"],
    ));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health);
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let remaining = registry
        .provider("mock")
        .unwrap()
        .key_pool
        .earliest_cooldown()
        .expect("exhausted key paced");
    assert!(
        remaining <= Duration::from_secs(2),
        "proactive cooldown {remaining:?} exceeds operator max 2s"
    );
}

/// A reload landing mid-rotation must not produce a Franken-request:
/// attempt 2 keeps attempt 1's generation (URL, headers, auth) even
/// though the registry now holds a different provider under the id.
#[tokio::test]
async fn reload_mid_rotation_keeps_one_provider_generation() {
    let mut mock_old = MockUpstream::sequence(vec![
        crate::mock::Reply::DelayedJson {
            status: 429,
            body: r#"{"error":{"message":"rate limit"}}"#.into(),
            header_delay: Duration::from_millis(800),
            body_delay: Duration::ZERO,
        },
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let mock_new =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"new"}}]}"#).await;

    let mut old = pooled_provider("mock", &mock_old.url(), vec!["sk-one", "sk-two"]);
    old.headers = vec![("x-generation".into(), "old".into())];
    let registry = registry_for(old);
    let upstream = Arc::new(HttpUpstream::new(registry.clone()));

    let task = {
        let upstream = upstream.clone();
        tokio::spawn(async move {
            upstream
                .execute(req("mock", false, Duration::from_secs(5)))
                .await
        })
    };
    // Attempt 1 is on the wire (its 429 headers are delayed 800ms;
    // the mock only captures a request once its reply completes, so
    // this is timed, with a wide margin): swap the registry
    // generation underneath the in-flight request.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut new = pooled_provider("mock", &mock_new.url(), vec!["sk-three", "sk-four"]);
    new.headers = vec![("x-generation".into(), "new".into())];
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![new];
    registry.reload(&cfg);

    let resp = task.await.unwrap();
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "rotation succeeds on the old generation: {resp:?}"
    );
    assert_eq!(mock_old.wait_for_requests(2).await, 2);
    assert_eq!(
        mock_new.request_count(),
        0,
        "attempt 2 must not go to the new generation's URL"
    );
    let second = mock_old.request_text(1).await;
    assert!(
        second.to_lowercase().contains("x-generation: old"),
        "attempt 2 headers must be the snapshot generation: {second}"
    );
    assert!(
        !second.to_lowercase().contains("x-generation: new"),
        "attempt 2 must not carry new-generation headers: {second}"
    );
}

#[tokio::test]
async fn execute_revalidates_free_and_capability_against_current_generation() {
    // Candidate resolved as known-free/tool-capable in an earlier
    // generation; the live provider no longer states either.
    // Execution must refuse locally without contacting upstream.
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let mut p = provider("mock", &mock.url(), "");
    p.models[0].free = Some(false);
    p.models[0].supports_tools = Some(false);
    let upstream = HttpUpstream::new(registry_for(p));

    let mut request = req("mock", false, Duration::from_secs(5));
    request.require_free = true;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e)
                if e.kind == TransportErrorKind::NotContacted
        ),
        "now-paid provider must refuse an over-budget execute: {resp:?}"
    );

    let mut request = req("mock", false, Duration::from_secs(5));
    request.require_tools = true;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e)
                if e.kind == TransportErrorKind::NotContacted
        ),
        "now-incapable provider must refuse a tool execute: {resp:?}"
    );
    assert_eq!(mock.request_count(), 0, "upstream never contacted");

    // Without the requirements, the same provider serves normally.
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn execute_revalidates_price_ceiling_against_current_generation() {
    // Wave 40 batch B: candidate resolved under the ceiling
    // in an earlier generation; the live provider now states
    // an over-ceiling price. Execution must refuse locally
    // without contacting upstream — failover must never
    // silently escalate cost. Unknown price refuses too;
    // subscription passes whatever the list price says.
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let mut p = provider("mock", &mock.url(), "");
    p.models[0].price_micros = Some(vibe_router_core::PriceMicros {
        prompt: 50_000_000,
        completion: 50_000_000,
    });
    let upstream = HttpUpstream::new(registry_for(p));
    let ceiling = vibe_router_core::PriceCeiling {
        prompt_micros: Some(1_500_000),
        completion_micros: Some(6_000_000),
    };
    let mut request = req("mock", false, Duration::from_secs(5));
    request.price_ceiling = ceiling;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e)
                if e.kind == TransportErrorKind::NotContacted
        ),
        "now-expensive provider must refuse a capped execute: {resp:?}"
    );
    assert_eq!(mock.request_count(), 0, "upstream never contacted");

    // Unknown price under a ceiling refuses the same way.
    let p = provider("mock", &mock.url(), "");
    let upstream = HttpUpstream::new(registry_for(p));
    let mut request = req("mock", false, Duration::from_secs(5));
    request.price_ceiling = ceiling;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e)
                if e.kind == TransportErrorKind::NotContacted
        ),
        "unknown-price provider must refuse a capped execute: {resp:?}"
    );
    assert_eq!(mock.request_count(), 0);

    // Subscription is unmetered: serves under any ceiling.
    let mut p = provider("mock", &mock.url(), "");
    p.billing = Some(crate::ProviderBilling::Subscription);
    p.models[0].price_micros = Some(vibe_router_core::PriceMicros {
        prompt: 99_000_000,
        completion: 99_000_000,
    });
    let upstream = HttpUpstream::new(registry_for(p));
    let mut request = req("mock", false, Duration::from_secs(5));
    request.price_ceiling = ceiling;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn vanished_provider_is_not_contacted() {
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    let upstream = HttpUpstream::new(registry);
    let resp = upstream
        .execute(req("ghost", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e)
                if e.kind == TransportErrorKind::NotContacted
        ),
        "vanished provider is a local failure: {resp:?}"
    );
}

// ------------------------------------------------- batch 2: translate/streaming

fn anthropic_provider(url: &str) -> ProviderConfig {
    let mut p = provider("mock", url, "");
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    p
}

async fn drain_chunks(resp: UpstreamResponse) -> Vec<String> {
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let mut datas = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(StreamEvent::Chunk(d))) => datas.push(d),
            Ok(Some(StreamEvent::Done)) => break,
            Ok(Some(StreamEvent::Error(e))) => panic!("unexpected stream error: {e}"),
            Ok(Some(StreamEvent::Truncated(e))) => panic!("unexpected truncation: {e}"),
            Ok(None) => panic!("stream ended without Done"),
            Err(_) => panic!("stream did not terminate"),
        }
    }
    datas
}

#[tokio::test]
async fn anthropic_data_only_message_stop_terminates() {
    // Item 8: providers that send data-only frames (no `event:`
    // field) never terminated the pump at message_stop.
    let mock = MockUpstream::sse(vec![
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".into(),
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n".into(),
        "data: {\"type\":\"message_stop\"}\n\n".into(),
    ])
    .await;
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let datas = drain_chunks(resp).await;
    assert!(
        datas.iter().any(|d| d.contains("\"content\":\"hi\"")),
        "{datas:?}"
    );
    assert_eq!(
        datas.last().map(String::as_str),
        Some("[DONE]"),
        "{datas:?}"
    );
}

#[tokio::test]
async fn anthropic_bare_start_stop_is_failure_verdict() {
    // Item 8: message_start + message_stop with no content booked
    // as health success before. The commit gate now fails the
    // attempt outright (502, failover-eligible) and the pump
    // books no verdict: the driver's classifier owns health
    // for a gated-out attempt.
    let health = Arc::new(vibe_router_health::HealthState::default());
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
    ])
    .await;
    let upstream = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 502, .. }),
        "bare start/stop is a gate failure: {resp:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        health
            .snapshot()
            .into_iter()
            .find(|h| h.model == "mock/m1")
            .is_none_or(|h| h.last_error.is_none()),
        "pump must not book a gated-out attempt"
    );
}

#[tokio::test]
async fn anthropic_citations_only_block_commits_gate_once() {
    // Wave 72 audit (gate/pump disagreement, direction a):
    // a citations-only text block start is native-usable,
    // but the converter dropped the citations and emitted
    // nothing, so the commit gate 502'd and failed over
    // while the pump booked a health success: two
    // contradictory verdicts for one attempt. The citations
    // now ride canonical form, the gate commits on them,
    // and exactly one (success) verdict books.
    let health = Arc::new(vibe_router_health::HealthState::default());
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\",\"citations\":[{\"type\":\"char_location\",\"cited_text\":\"Hel\",\"document_index\":0,\"start_char_index\":0,\"end_char_index\":3}]}}\n\n".into(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n".into(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
    ])
    .await;
    let upstream = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("citations-only block must commit the gate, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            StreamEvent::Chunk(d) if d.contains("_vibe_citation")
        )),
        "citations ride canonical form: {seen:?}"
    );
    assert!(matches!(seen.last(), Some(StreamEvent::Done)), "{seen:?}");
    wait_until(
        || {
            health
                .snapshot()
                .iter()
                .any(|h| h.model == "mock/m1" && h.last_success_at.is_some())
        },
        "pump success verdict",
    )
    .await;
    assert!(
        health
            .snapshot()
            .iter()
            .all(|h| h.model != "mock/m1" || h.last_error.is_none()),
        "no contradictory failure booking: {:?}",
        health.snapshot()
    );
}

#[tokio::test]
async fn gemini_unknown_part_eof_books_pump_failure() {
    // Wave 72 audit (gate/pump disagreement, direction b):
    // an unknown Gemini part converts to visible placeholder
    // text, which is converted-usable, so the gate commits;
    // but the native predicate counted zero usable chunks,
    // so the EOF failure was gate-suppressed and booked no
    // health at all. The pump verdict now judges the same
    // converted chunks the gate released on: placeholder
    // then EOF is truncation, booked once by the pump.
    let health = Arc::new(vibe_router_health::HealthState::default());
    let mock = MockUpstream::sse(vec![
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"executableCode\":{\"language\":\"PYTHON\",\"code\":\"print(1)\"}}]}}]}\n\n".into(),
    ])
    .await;
    let prefix = format!("{}/v1beta", mock_origin(&mock));
    let upstream =
        HttpUpstream::new(registry_for(gemini_provider(&prefix))).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("placeholder text must commit the gate, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            StreamEvent::Chunk(d) if d.contains("unsupported Gemini content part")
        )),
        "placeholder forwarded: {seen:?}"
    );
    assert!(
        matches!(seen.last(), Some(StreamEvent::Truncated(_))),
        "placeholder then EOF is truncation: {seen:?}"
    );
    wait_until(
        || {
            health
                .snapshot()
                .iter()
                .any(|h| h.model == "mock/m1" && h.last_error.is_some())
        },
        "pump failure verdict",
    )
    .await;
}

#[tokio::test]
async fn anthropic_converter_error_payload_books_pump_failure() {
    // Wave 72 audit, same alignment: a converter-minted
    // error payload (the per-stream tool-call cap) is a
    // failure the client already received; the pump must
    // not then book the terminal marker as health success.
    let health = Arc::new(vibe_router_health::HealthState::default());
    let mut chunks = vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".to_string(),
    ];
    for i in 0..257 {
        chunks.push(format!(
            "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"tu{i}\",\"name\":\"f\",\"input\":{{}}}}}}\n\n"
        ));
    }
    chunks.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string());
    let mock = MockUpstream::sse(chunks).await;
    let upstream = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("tool blocks must commit the gate, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            StreamEvent::Chunk(d) if d.contains("per-stream tool-call limit")
        )),
        "cap error payload forwarded: {} events",
        seen.len()
    );
    assert!(
        matches!(seen.last(), Some(StreamEvent::Error(_))),
        "terminal after converter error is failure, not Done: {:?}",
        seen.last()
    );
    wait_until(
        || {
            health
                .snapshot()
                .iter()
                .any(|h| h.model == "mock/m1" && h.last_error.is_some())
        },
        "pump failure verdict",
    )
    .await;
}

#[tokio::test]
async fn anthropic_no_delta_tool_call_eof_is_truncated() {
    // Item 8: a tool_use block with its input in the start and no
    // deltas, then EOF. Wave 69 batch B: tool content forwards,
    // but no message_stop/message_delta stop_reason means
    // truncation: no fabricated finish_reason.
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n".into(),
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu1\",\"name\":\"f\",\"input\":{\"x\":1}}}\n\n".into(),
    ])
    .await;
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    let seen = drain_stream(&mut events).await;
    let datas: Vec<&String> = seen
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk(d) => Some(d),
            _ => None,
        })
        .collect();
    assert!(
        datas
            .iter()
            .any(|d| d.contains("tool_calls") && d.contains("\\\"x\\\":1")),
        "{datas:?}"
    );
    assert!(
        !datas
            .iter()
            .any(|d| d.contains("\"finish_reason\":\"tool_calls\"")),
        "no fabricated finish on truncation: {datas:?}"
    );
    assert!(
        matches!(seen.last(), Some(StreamEvent::Truncated(_))),
        "{seen:?}"
    );
}

#[tokio::test]
async fn anthropic_deltas_after_error_are_not_forwarded() {
    // Item 8.
    let mock = MockUpstream::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n".into(),
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"boom\"}}\n\n".into(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"late\"}}\n\n".into(),
    ])
    .await;
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    // The error lands before any content: the gate returns it
    // as the attempt failure and the late delta never reaches
    // a client.
    let UpstreamResponse::Json { status, body, .. } = resp else {
        panic!("expected gate Json failure, got {resp:?}");
    };
    assert_eq!(status, 502);
    assert!(body.to_string().contains("boom"), "{body}");
    assert!(!body.to_string().contains("late"), "{body}");
}

#[tokio::test]
async fn anthropic_beta_header_forwarded_only_to_anthropic_upstreams() {
    // Item 3: the client's anthropic-beta header reaches Anthropic
    // upstreams and never OpenAI-shaped ones.
    let mut mock = MockUpstream::json(
        200,
        "OK",
        r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#,
    )
    .await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("interleaved-thinking-2025-05-14".into());
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        text.to_ascii_lowercase()
            .contains("anthropic-beta: interleaved-thinking-2025-05-14"),
        "{text}"
    );

    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("interleaved-thinking-2025-05-14".into());
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(r)
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        !text.to_ascii_lowercase().contains("anthropic-beta"),
        "beta header must not leak to OpenAI upstreams: {text}"
    );
}

#[tokio::test]
async fn anthropic_version_forwarded_config_pin_wins() {
    // Wave 83 batch A: the client's anthropic-version
    // reaches Anthropic upstreams (Claude Code states it
    // per request), never OpenAI-shaped ones, and a
    // provider-config pin wins over the client's value.
    let anthropic_ok = r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#;
    let mut mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_version = Some("2023-06-01".into());
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        text.to_ascii_lowercase()
            .contains("anthropic-version: 2023-06-01"),
        "{text}"
    );

    // Config pin wins: the operator's deliberate header
    // is the one sent, the client's value is not.
    let mut mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut pinned = anthropic_provider(&mock.url());
    pinned.headers = vec![("Anthropic-Version".into(), "2024-10-22".into())];
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_version = Some("2023-06-01".into());
    let resp = HttpUpstream::new(registry_for(pinned)).execute(r).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(text.contains("anthropic-version: 2024-10-22"), "{text}");
    assert!(
        !text.contains("2023-06-01"),
        "client version leaked: {text}"
    );

    // Never to OpenAI-shaped upstreams.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_version = Some("2023-06-01".into());
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(r)
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        !text.to_ascii_lowercase().contains("anthropic-version"),
        "version header must not leak to OpenAI upstreams: {text}"
    );
}

#[tokio::test]
async fn beta_drops_signal_and_version_defaults_wave87() {
    // Wave 87 batch A: a beta header the serving format
    // cannot carry (or a differing config pin overrides)
    // signals in dropped_fields instead of vanishing;
    // anthropic-version defaults to 2023-06-01 toward
    // Anthropic format (pin > client > default);
    // openai-beta forwards only to OpenAI format.
    let anthropic_ok = r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#;
    let openai_ok = r#"{"choices":[{"message":{"content":"hi"}}]}"#;
    let dropped_of = |resp: UpstreamResponse| match resp {
        UpstreamResponse::Json {
            status: 200,
            dropped_fields,
            ..
        } => dropped_fields,
        other => panic!("expected 200 Json, got {other:?}"),
    };

    // anthropic-beta toward OpenAI: not forwarded, signalled.
    let mut mock = MockUpstream::json(200, "OK", openai_ok).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("flag-a-2025-01-01".into());
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(r)
        .await;
    assert_eq!(dropped_of(resp), ["anthropic-beta"]);
    assert!(
        !mock
            .request_text(0)
            .await
            .to_ascii_lowercase()
            .contains("anthropic-beta"),
        "beta must not leak to OpenAI upstreams"
    );

    // Differing config pin toward Anthropic: pin sent,
    // client flags signalled dropped. Equal pin (order
    // aside): no signal.
    let mut mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut pinned = anthropic_provider(&mock.url());
    pinned.headers = vec![("anthropic-beta".into(), "flag-pin-2025-03-03".into())];
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("flag-a-2025-01-01".into());
    let resp = HttpUpstream::new(registry_for(pinned)).execute(r).await;
    assert_eq!(dropped_of(resp), ["anthropic-beta"]);
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains("anthropic-beta: flag-pin-2025-03-03"),
        "{text}"
    );
    // No client version stated: the default rides along.
    assert!(text.contains("anthropic-version: 2023-06-01"), "{text}");

    let mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut pinned = anthropic_provider(&mock.url());
    pinned.headers = vec![(
        "anthropic-beta".into(),
        "flag-b-2025-02-02, flag-a-2025-01-01".into(),
    )];
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("flag-a-2025-01-01,flag-b-2025-02-02".into());
    let resp = HttpUpstream::new(registry_for(pinned)).execute(r).await;
    assert!(dropped_of(resp).is_empty(), "equal pin is not a drop");

    // openai-beta toward OpenAI forwards; toward
    // Anthropic it drops and signals; a differing pin
    // toward OpenAI signals too.
    let mut mock = MockUpstream::json(200, "OK", openai_ok).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.openai_beta = Some("assistants=v2".into());
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(r)
        .await;
    assert!(dropped_of(resp).is_empty());
    assert!(
        mock.request_text(0)
            .await
            .to_ascii_lowercase()
            .contains("openai-beta: assistants=v2"),
        "openai-beta forwards to OpenAI format"
    );

    let mut mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.openai_beta = Some("assistants=v2".into());
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    assert_eq!(dropped_of(resp), ["openai-beta"]);
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(!text.contains("openai-beta"), "{text}");
    assert!(text.contains("anthropic-version: 2023-06-01"), "{text}");

    let mut mock = MockUpstream::json(200, "OK", openai_ok).await;
    let mut pinned = provider("mock", &mock.url(), "");
    pinned.headers = vec![("openai-beta".into(), "assistants=v1".into())];
    let mut r = req("mock", false, Duration::from_secs(5));
    r.openai_beta = Some("assistants=v2".into());
    let resp = HttpUpstream::new(registry_for(pinned)).execute(r).await;
    assert_eq!(dropped_of(resp), ["openai-beta"]);
    assert!(
        mock.request_text(0)
            .await
            .to_ascii_lowercase()
            .contains("openai-beta: assistants=v1"),
        "config pin wins on the wire"
    );
    // Wave 89 batch A: `anthropic-version` mirrors the
    // beta rule — toward OpenAI it drops and signals; a
    // differing config pin toward Anthropic signals (pin
    // sent); an exactly equal pin is no drop.
    let mut mock = MockUpstream::json(200, "OK", openai_ok).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_version = Some("2024-10-22".into());
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(r)
        .await;
    assert_eq!(dropped_of(resp), ["anthropic-version"]);
    assert!(
        !mock
            .request_text(0)
            .await
            .to_ascii_lowercase()
            .contains("anthropic-version"),
        "version must not leak to OpenAI upstreams"
    );

    let mut mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut pinned = anthropic_provider(&mock.url());
    pinned.headers = vec![("anthropic-version".into(), "2024-10-22".into())];
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_version = Some("2023-06-01".into());
    let resp = HttpUpstream::new(registry_for(pinned)).execute(r).await;
    assert_eq!(dropped_of(resp), ["anthropic-version"]);
    assert!(
        mock.request_text(0)
            .await
            .to_ascii_lowercase()
            .contains("anthropic-version: 2024-10-22"),
        "config pin wins on the wire"
    );

    let mock = MockUpstream::json(200, "OK", anthropic_ok).await;
    let mut pinned = anthropic_provider(&mock.url());
    pinned.headers = vec![("anthropic-version".into(), "2024-10-22".into())];
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_version = Some("2024-10-22".into());
    let resp = HttpUpstream::new(registry_for(pinned)).execute(r).await;
    assert!(dropped_of(resp).is_empty(), "equal pin is not a drop");
}

#[tokio::test]
async fn untranslatable_request_to_anthropic_is_format_mismatch() {
    // Item 4: content with no Anthropic shape fails over
    // (FormatMismatch, no health verdict) instead of being silently
    // dropped from the request sent upstream.
    let mock = MockUpstream::json(200, "OK", r#"{"type":"message","content":[]}"#).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": [
            {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}
        ]}]
    });
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::FormatMismatch);
            assert!(e.message.contains("input_audio"), "{}", e.message);
        }
        other => panic!("expected FormatMismatch transport, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0);
}

// ---------------------------------------------------------------- RPM per-send accounting

#[tokio::test]
async fn all_keys_cooling_surfaces_earliest_reopen() {
    // Both keys cooling before any send: NoCredential carrying
    // the earliest reopen, so the driver can wait / advertise
    // Retry-After instead of a bare 503.
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["sk-a", "sk-b"]));
    let pool = registry.provider("mock").unwrap().key_pool.clone();
    pool.mark_cooldown(0, Some(Duration::from_secs(120)));
    pool.mark_cooldown(1, Some(Duration::from_secs(30)));
    let upstream = HttpUpstream::new(registry);
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            let retry = e.retry_after.expect("earliest reopen surfaced");
            assert!(
                retry > Duration::from_secs(25) && retry <= Duration::from_secs(31),
                "earliest key reopens in ~30s, got {retry:?}"
            );
        }
        other => panic!("expected Transport, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0, "nothing was sent");
}

#[tokio::test]
async fn key_rotation_charges_rpm_per_send() {
    // Driver reserve books send 1; rotation to the second key is
    // send 2 and books another slot.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let health = Arc::new(vibe_router_health::HealthState::default());
    health.set_rpm("mock/m1", 2, 100);
    assert!(health.reserve("mock/m1").is_ready(), "driver books send 1");
    let upstream = HttpUpstream::new(registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-a", "sk-b"],
    )))
    .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let used = health
        .snapshot()
        .into_iter()
        .find(|s| s.model == "mock/m1")
        .unwrap()
        .rpm_used;
    assert_eq!(used, 2, "one charge per actual send");
}

#[tokio::test]
async fn key_rotation_stops_when_rpm_window_is_full() {
    // Limit 1 already booked by the reserve: rotating after the
    // 429 would be an uncharged second send, so rotation stops
    // and the contacted 429 surfaces.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let health = Arc::new(vibe_router_health::HealthState::default());
    health.set_rpm("mock/m1", 1, 100);
    assert!(health.reserve("mock/m1").is_ready());
    let upstream = HttpUpstream::new(registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-a", "sk-b"],
    )))
    .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 429, .. }),
        "contacted 429 surfaces: {resp:?}"
    );
    assert_eq!(mock.request_count(), 1, "no uncharged rotation send");
}

#[tokio::test]
async fn contact_signal_marks_at_dispatch_not_before() {
    // Wave 6: the RPM refund decision hangs on this signal.
    // A dispatched send (here: hanging upstream, cancelled
    // mid-flight like a client disconnect) must be marked; a
    // local no-contact refusal must not be.
    let mock = MockUpstream::blackhole().await;
    let upstream = upstream_for(&mock);
    let request = req("mock", false, Duration::from_secs(30));
    let contact = request.contact.clone();
    assert!(!contact.is_contacted(), "unmarked before dispatch");
    let task = tokio::spawn(async move { upstream.execute(request).await });
    // The upstream never answers, so the mark can only come
    // from dispatch — not from response classification.
    wait_until(|| contact.is_contacted(), "contact marked at dispatch").await;
    task.abort();
    let _ = task.await;
    assert!(contact.is_contacted(), "cancellation does not unmark");

    // Local refusal (vanished provider): never dispatched.
    let request = req("ghost", false, Duration::from_secs(5));
    let contact = request.contact.clone();
    let resp = upstream_for(&mock).execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(ref e) if e.kind == TransportErrorKind::NotContacted),
        "local refusal: {resp:?}"
    );
    assert!(
        !contact.is_contacted(),
        "no dispatch, refund stays possible"
    );
}

#[tokio::test]
async fn oversized_429_error_body_still_cools_key_and_rotates() {
    // Regression (audit): a 429 whose body exceeded the 64KiB
    // error cap surfaced as a transport error, so the key never
    // cooled and the second key was never tried.
    let big_error = format!(
        "{{\"error\":{{\"message\":\"{}\"}}}}",
        "x".repeat(100 * 1024)
    );
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, big_error),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-one", "sk-two"]);
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "oversized 429 must rotate to the second key: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await;
    assert!(second.contains("Bearer sk-two"), "{second}");
}

#[tokio::test]
async fn oversized_401_error_body_still_retires_key_and_rotates() {
    let big_error = "y".repeat(100 * 1024);
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(401, big_error),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-dead", "sk-live"]);
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "oversized 401 must rotate to the second key: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
}

#[tokio::test]
async fn slow_429_error_body_preserves_status_within_budget() {
    // Headers say 429 immediately; the body drips in long after
    // the budget. The verdict must surface as 429 (key cools,
    // rotation proceeds), not as a transport timeout, and must
    // not wait for the body.
    let slow = || crate::mock::Reply::DelayedJson {
        status: 429,
        body: r#"{"error":{"message":"rate limit"}}"#.into(),
        header_delay: Duration::ZERO,
        body_delay: Duration::from_secs(3),
    };
    let mock = MockUpstream::sequence(vec![slow(), slow()]).await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-one", "sk-two"]);
    let started = std::time::Instant::now();
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_millis(300)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 429, .. }),
        "slow 429 body must preserve the status: {resp:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "must not wait for the slow body: {:?}",
        started.elapsed()
    );
    assert_eq!(mock.wait_for_requests(2).await, 2, "both keys tried");
}

#[tokio::test]
async fn missing_header_secret_ref_is_no_credential_not_omitted() {
    // A header `env:`/`file:` reference that cannot resolve used to
    // silently omit the header, surfacing as a confusing upstream
    // 401 (or success without the credential). Like auth secrets,
    // it is a local NoCredential fault before any connection: the
    // base_url is a closed port, so reaching the network would
    // report Connect instead.
    std::env::remove_var("VIBE_ROUTER_TEST_HEADER_UNSET");
    for value in [
        "env:VIBE_ROUTER_TEST_HEADER_UNSET",
        "file:/nonexistent/vibe-router-header-secret",
    ] {
        let mut p = provider("mock", "http://127.0.0.1:9/v1/chat/completions", "");
        p.headers = vec![("x-api-key".into(), value.into())];
        let resp = HttpUpstream::new(registry_for(p))
            .execute(req("mock", false, Duration::from_secs(2)))
            .await;
        match resp {
            UpstreamResponse::Transport(e) => {
                assert_eq!(e.kind, TransportErrorKind::NoCredential, "{value}: {e:?}");
                assert!(e.message.contains("x-api-key"), "{value}: {}", e.message);
            }
            other => panic!("expected Transport for {value}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn padded_and_uppercase_header_refs_resolve_like_auth_secrets() {
    // Auth secrets parse trimmed + case-insensitive scheme; header
    // refs used exact-case/no-trim matching, so these spellings
    // were sent literally as the header value.
    std::env::set_var("VIBE_ROUTER_TEST_HEADER_KEY", "header-secret-value");
    for value in [
        "env:VIBE_ROUTER_TEST_HEADER_KEY",
        " env:VIBE_ROUTER_TEST_HEADER_KEY ",
        "ENV:VIBE_ROUTER_TEST_HEADER_KEY",
    ] {
        let mut mock =
            MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
        let mut p = provider("mock", &mock.url(), "");
        p.headers = vec![("x-api-key".into(), value.into())];
        let resp = HttpUpstream::new(registry_for(p))
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "{value}: {resp:?}"
        );
        let text = mock.request_text(0).await;
        assert!(
            text.to_ascii_lowercase()
                .contains("x-api-key: header-secret-value"),
            "{value} must resolve, wire was: {text}"
        );
    }
    std::env::remove_var("VIBE_ROUTER_TEST_HEADER_KEY");
}

// -- wave 26 batch A: routing/health audit regressions ----------------------

/// Audit MED-LOW: a client disconnect mid-stream took the
/// neutral path, which released the canary claim but never
/// decremented health `in_flight` — the attempt leaked prune
/// protection forever. Neutral release must decrement without
/// booking a verdict.
#[tokio::test]
async fn abandoned_stream_releases_health_in_flight_without_verdict() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(60),
    ));
    // The driver's reserve books the attempt.
    assert!(health.reserve("mock/m1").is_ready());
    let chunks: Vec<String> = (0..100)
        .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{i}\"}}}}]}}\n\n"))
        .collect();
    let mock = MockUpstream::sse(chunks).await;
    let upstream = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(events); // client disconnects mid-stream
    wait_until(
        || {
            health
                .snapshot()
                .iter()
                .find(|m| m.model == "mock/m1")
                .is_some_and(|m| m.in_flight == 0)
        },
        "neutral release decrements health in_flight",
    )
    .await;
    let snap = health.snapshot();
    let entry = snap.iter().find(|m| m.model == "mock/m1").unwrap();
    assert!(entry.last_error.is_none(), "no failure verdict booked");
    assert!(entry.last_success_at.is_none(), "no success verdict booked");
}

/// Audit LOW: one key's secret is unusable and the only other
/// key is cooling — the terminal local error was the bare
/// missing-secret fault with no reopen, masking the cooling
/// key's known reopen from the driver's wait/Retry-After path.
#[tokio::test]
async fn unusable_secret_terminal_error_carries_cooling_reopen() {
    std::env::remove_var("VIBE_ROUTER_TEST_MISSING_KEY_W26");
    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["env:VIBE_ROUTER_TEST_MISSING_KEY_W26", "sk-cooling"],
    ));
    let pool = registry.provider("mock").unwrap().key_pool.clone();
    pool.mark_cooldown(1, Some(Duration::from_secs(30)));
    let upstream = HttpUpstream::new(registry);
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            let retry = e
                .retry_after
                .expect("cooling key's reopen must ride the terminal error");
            assert!(
                retry > Duration::from_secs(25) && retry <= Duration::from_secs(31),
                "earliest cooling key reopens in ~30s, got {retry:?}"
            );
        }
        other => panic!("expected Transport, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0, "nothing was sent");
}

/// Audit MED: key rotation had no health re-check, so a
/// rotation send bypassed the half-open canary gate (another
/// request's probe in flight) and an open breaker. Rotation
/// must stop with the last contacted verdict instead.
#[tokio::test]
async fn key_rotation_stops_when_canary_gate_is_held_by_another() {
    use vibe_router_core::Outcome;
    use vibe_router_health::{CircuitState, HealthState};
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    health.record("mock/m1", Outcome::fallback(500));
    health.record("mock/m1", Outcome::fallback(500));
    assert_eq!(health.circuit_state("mock"), CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(health.circuit_state("mock"), CircuitState::HalfOpen);
    // Another request holds the single canary claim.
    let (usability, _canary) = health.reserve_claim("mock/m1");
    assert!(usability.is_ready());

    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let upstream = HttpUpstream::new(registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-a", "sk-b"],
    )))
    .with_health(health.clone());
    // This attempt was admitted before the breaker half-opened
    // (no claim of its own); its first key 429s.
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 429, .. }),
        "rotation stops, last contacted verdict stands: {resp:?}"
    );
    assert_eq!(
        mock.request_count(),
        1,
        "no rotation send past the canary gate"
    );
}

/// Audit MED (claiming side): HalfOpen with no probe claimed —
/// rotation re-admission claims the canary atomically for the
/// rotation send instead of sending unclaimed, and releases it
/// neutrally on return (the driver's verdict is tokenless, so
/// the breaker stays HalfOpen for the next probe).
#[tokio::test]
async fn key_rotation_claims_free_half_open_canary() {
    use vibe_router_core::Outcome;
    use vibe_router_health::{CircuitState, HealthState};
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    health.record("mock/m1", Outcome::fallback(500));
    health.record("mock/m1", Outcome::fallback(500));
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(health.circuit_state("mock"), CircuitState::HalfOpen);

    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::DelayedJson {
            status: 200,
            body: OK_JSON.into(),
            header_delay: Duration::from_millis(400),
            body_delay: Duration::ZERO,
        },
    ])
    .await;
    let upstream = Arc::new(
        HttpUpstream::new(registry_for(pooled_provider(
            "mock",
            &mock.url(),
            vec!["sk-a", "sk-b"],
        )))
        .with_health(health.clone()),
    );
    let task = {
        let upstream = upstream.clone();
        tokio::spawn(async move {
            upstream
                .execute(req("mock", false, Duration::from_secs(5)))
                .await
        })
    };
    // The first key 429s immediately; the rotation send's
    // headers are delayed 400ms, so at 150ms it is in flight
    // holding the claim (the mock only captures a request once
    // its response completes, so poll the clock, not the mock).
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !health.reserve("mock/other").is_ready(),
        "rotation send holds the single canary claim"
    );
    let resp = task.await.unwrap();
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    assert_eq!(
        health.circuit_state("mock"),
        CircuitState::HalfOpen,
        "claim released neutrally; verdict belongs to the driver"
    );
    assert!(
        health.reserve("mock/m1").is_ready(),
        "next request can probe"
    );
}

/// Audit MED (no-contact rotation): rotating past an unusable
/// secret is still an extra send past the gate — the first key
/// never contacted, so no RPM charge is due, but the canary
/// gate must still refuse while another request probes.
#[tokio::test]
async fn rotation_past_unusable_secret_still_honours_canary_gate() {
    use vibe_router_core::Outcome;
    use vibe_router_health::{CircuitState, HealthState};
    std::env::remove_var("VIBE_ROUTER_TEST_MISSING_KEY_W26B");
    let health = Arc::new(HealthState::with_circuit_breaker(
        Duration::from_millis(20),
        Duration::from_secs(60),
        2,
        Duration::from_millis(40),
    ));
    health.record("mock/m1", Outcome::fallback(500));
    health.record("mock/m1", Outcome::fallback(500));
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(health.circuit_state("mock"), CircuitState::HalfOpen);
    let (usability, _canary) = health.reserve_claim("mock/m1");
    assert!(usability.is_ready());

    let mock = MockUpstream::json(200, "OK", OK_JSON).await;
    let upstream = HttpUpstream::new(registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["env:VIBE_ROUTER_TEST_MISSING_KEY_W26B", "sk-good"],
    )))
    .with_health(health.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(
            resp,
            UpstreamResponse::Transport(ref e)
                if e.kind == TransportErrorKind::NoCredential
        ),
        "gate refusal surfaces the local fault, no send: {resp:?}"
    );
    assert_eq!(mock.request_count(), 0, "no rotation send past the gate");
}

// ------------------------------------------- wave 29 batch 3: Gemini/Ollama

fn gemini_provider(prefix: &str) -> ProviderConfig {
    let mut p = provider("mock", prefix, "gemini-test-key");
    p.format = vibe_router_config::schema::WireFormatSerde("gemini".into());
    p.auth.scheme = vibe_router_config::schema::AuthScheme::Custom {
        header_name: "x-goog-api-key".into(),
    };
    p
}

fn ollama_provider(url: &str) -> ProviderConfig {
    let mut p = provider("mock", url, "");
    p.format = vibe_router_config::schema::WireFormatSerde("ollama".into());
    p
}

fn mock_origin(mock: &MockUpstream) -> String {
    mock.url()
        .strip_suffix("/v1/chat/completions")
        .unwrap()
        .to_string()
}

fn captured_body(text: &str) -> serde_json::Value {
    let body = text.split("\r\n\r\n").nth(1).expect("captured body");
    serde_json::from_str(body).expect("captured JSON body")
}

const GEMINI_OK: &str = r#"{"responseId":"r1","candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1,"thoughtsTokenCount":2}}"#;
const OLLAMA_OK: &str = r#"{"model":"m1","message":{"role":"assistant","content":"hi"},"done":true,"done_reason":"stop","prompt_eval_count":3,"eval_count":1}"#;

#[tokio::test]
async fn gemini_non_stream_url_header_and_body() {
    let mut mock = MockUpstream::json(200, "OK", GEMINI_OK).await;
    let prefix = format!("{}/v1beta", mock_origin(&mock));
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("interleaved-thinking-2025-05-14".into());
    let resp = HttpUpstream::new(registry_for(gemini_provider(&prefix)))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            body,
            usage,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(body["choices"][0]["message"]["content"], "hi");
            assert_eq!(body["choices"][0]["finish_reason"], "stop");
            // Completion includes thought tokens.
            assert_eq!(usage, Some(Usage::reported(3, 3)));
        }
        other => panic!("expected Json, got {other:?}"),
    }
    let text = mock.request_text(0).await;
    assert!(
        text.starts_with("POST /v1beta/models/m1:generateContent "),
        "{text}"
    );
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("x-goog-api-key: gemini-test-key"), "{text}");
    assert!(!lower.contains("authorization:"), "{text}");
    assert!(
        !lower.contains("anthropic-beta"),
        "beta must not leak: {text}"
    );
    let body = captured_body(&text);
    assert!(body.get("model").is_none(), "no model field: {body}");
    assert!(body.get("stream").is_none(), "no stream field: {body}");
    assert_eq!(body["contents"][0]["parts"][0]["text"], "x");
}

#[tokio::test]
async fn dropped_fields_merge_keeps_overflow_sentinel_wave85() {
    // Wave 85 batch A: the transport merged the
    // router-owned strip with the converter list by
    // sort+truncate, so a list already at the cap
    // lost entries with no `+more` sentinel: the
    // header looked complete. The merge caps through
    // `cap_dropped_fields` semantics.
    let mock = MockUpstream::json(200, "OK", GEMINI_OK).await;
    let prefix = format!("{}/v1beta", mock_origin(&mock));
    let mut r = req("mock", false, Duration::from_secs(5));
    let mut body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": "x"}],
        "prompt_cache_key": "k"
    });
    for i in 1..=16 {
        body[format!("a{i:02}")] = serde_json::json!(1);
    }
    r.body = body;
    let resp = HttpUpstream::new(registry_for(gemini_provider(&prefix)))
        .execute(r)
        .await;
    let UpstreamResponse::Json { dropped_fields, .. } = resp else {
        panic!("expected Json, got {resp:?}");
    };
    assert_eq!(dropped_fields.len(), 16, "{dropped_fields:?}");
    assert_eq!(
        dropped_fields.last().map(String::as_str),
        Some("+more"),
        "{dropped_fields:?}"
    );
}

#[tokio::test]
async fn gemini_stream_sse_converts_and_terminates() {
    let mut mock = MockUpstream::sse(vec![
        // Split one SSE frame across transport chunks.
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hel\"}]}}]}\n".into(),
        "\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"f\",\"args\":{\"x\":1}},\"thoughtSignature\":\"sig\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n\n".into(),
    ])
    .await;
    let prefix = format!("{}/v1beta/", mock_origin(&mock));
    let resp = HttpUpstream::new(registry_for(gemini_provider(&prefix)))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let datas = drain_chunks(resp).await;
    assert!(
        datas.iter().any(|d| d.contains("\"content\":\"Hel\"")),
        "{datas:?}"
    );
    assert!(datas.iter().any(|d| d.contains("tool_calls")), "{datas:?}");
    assert!(
        datas
            .iter()
            .any(|d| d.contains("\"finish_reason\":\"tool_calls\"")),
        "{datas:?}"
    );
    assert!(
        datas.iter().any(|d| d.contains("\"prompt_tokens\":5")),
        "{datas:?}"
    );
    assert_eq!(
        datas.last().map(String::as_str),
        Some("[DONE]"),
        "{datas:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        text.starts_with("POST /v1beta/models/m1:streamGenerateContent?alt=sse "),
        "{text}"
    );
    let body = captured_body(&text);
    assert!(
        body.get("model").is_none() && body.get("stream").is_none(),
        "{body}"
    );
}

#[tokio::test]
async fn gemini_relay_target_url_is_effective() {
    // Keyless and pool paths alike: the cf-worker relay's
    // X-Target-URL carries the effective model URL, not the
    // bare prefix.
    let mut mock = MockUpstream::json(200, "OK", GEMINI_OK).await;
    for pooled in [false, true] {
        let mut p = if pooled {
            let mut p = pooled_provider(
                "mock",
                "https://generativelanguage.googleapis.com/v1beta",
                vec!["k1", "k2"],
            );
            p.format = vibe_router_config::schema::WireFormatSerde("gemini".into());
            p
        } else {
            gemini_provider("https://generativelanguage.googleapis.com/v1beta")
        };
        p.models[0].id = "m1".into();
        let registry = registry_for(p);
        registry
            .proxies()
            .add(ProxyEntry::new("relay", mock.url(), ProxyTag::CfWorker));
        let resp = HttpUpstream::new(registry)
            .with_allow_local_upstreams(true)
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "pooled={pooled}: {resp:?}"
        );
        let text = mock
            .request_text(if pooled { 1 } else { 0 })
            .await
            .to_ascii_lowercase();
        assert!(
            text.contains(
                "x-target-url: https://generativelanguage.googleapis.com/v1beta/models/m1:generatecontent"
            ),
            "pooled={pooled}: {text}"
        );
    }
}

#[tokio::test]
async fn ollama_non_stream_explicit_stream_false() {
    let mut mock = MockUpstream::json(200, "OK", OLLAMA_OK).await;
    let url = format!("{}/api/chat", mock_origin(&mock));
    let mut r = req("mock", false, Duration::from_secs(5));
    r.anthropic_beta = Some("interleaved-thinking-2025-05-14".into());
    let resp = HttpUpstream::new(registry_for(ollama_provider(&url)))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            body,
            usage,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(body["choices"][0]["message"]["content"], "hi");
            assert_eq!(usage, Some(Usage::reported(3, 1)));
        }
        other => panic!("expected Json, got {other:?}"),
    }
    let text = mock.request_text(0).await;
    assert!(text.starts_with("POST /api/chat "), "{text}");
    assert!(
        !text.to_ascii_lowercase().contains("anthropic-beta"),
        "beta must not leak: {text}"
    );
    let body = captured_body(&text);
    assert_eq!(body["model"], "m1");
    assert_eq!(body["stream"], false, "explicit both ways: {body}");
    assert_eq!(body["messages"][0]["content"], "x");
}

#[tokio::test]
async fn ollama_stream_ndjson_split_lines() {
    let mut mock = MockUpstream::ndjson(vec![
        // One JSON line split across transport chunks, then two
        // lines in a single chunk.
        "{\"message\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"done\":fal".into(),
        "se}\n{\"message\":{\"role\":\"assistant\",\"content\":\"lo\"},\"done\":false}\n".into(),
        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":4,\"eval_count\":2}\n".into(),
    ])
    .await;
    let url = format!("{}/api/chat", mock_origin(&mock));
    let resp = HttpUpstream::new(registry_for(ollama_provider(&url)))
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let datas = drain_chunks(resp).await;
    assert!(
        datas.iter().any(|d| d.contains("\"content\":\"Hel\"")),
        "{datas:?}"
    );
    assert!(
        datas.iter().any(|d| d.contains("\"content\":\"lo\"")),
        "{datas:?}"
    );
    assert!(
        datas
            .iter()
            .any(|d| d.contains("\"finish_reason\":\"stop\"")),
        "{datas:?}"
    );
    assert!(
        datas.iter().any(|d| d.contains("\"prompt_tokens\":4")),
        "{datas:?}"
    );
    assert_eq!(
        datas.last().map(String::as_str),
        Some("[DONE]"),
        "{datas:?}"
    );
    let body = captured_body(&mock.request_text(0).await);
    assert_eq!(body["stream"], true, "explicit both ways: {body}");
}

#[tokio::test]
async fn gemini_and_ollama_shapeless_2xx_is_502() {
    // Both shape-gate copies (non-streaming, and a stream
    // request answered with JSON), both formats. A Gemini
    // blocked prompt keeps its reason in the 502 message.
    for (format, body, needle, want_status) in [
        ("gemini", "{}", "without a usable", 502u16),
        (
            "gemini",
            r#"{"promptFeedback":{"blockReason":"SAFETY","blockReasonMessage":"nope"}}"#,
            "SAFETY",
            502,
        ),
        (
            "gemini",
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"STOP"}]}"#,
            "without a usable",
            502,
        ),
        ("ollama", "{}", "without a usable", 502),
        (
            "ollama",
            r#"{"error":"model not found"}"#,
            "model not found",
            // Wave 103 batch A: a gone model stated only
            // in the message is the invalid-model 400
            // verdict the typed vocabulary already
            // mapped (dead-candidate cooling), not a
            // generic 502.
            400,
        ),
        (
            "ollama",
            r#"{"message":{"role":"assistant","content":""},"done":true}"#,
            "without a usable",
            502,
        ),
    ] {
        for stream in [false, true] {
            let mock = MockUpstream::json(200, "OK", body).await;
            let p = if format == "gemini" {
                gemini_provider(&format!("{}/v1beta", mock_origin(&mock)))
            } else {
                ollama_provider(&format!("{}/api/chat", mock_origin(&mock)))
            };
            let resp = HttpUpstream::new(registry_for(p))
                .execute(req("mock", stream, Duration::from_secs(5)))
                .await;
            match resp {
                UpstreamResponse::Json { status, body, .. } => {
                    assert_eq!(status, want_status, "{format} stream={stream}");
                    let message = body["error"]["message"].as_str().unwrap_or_default();
                    assert!(
                        message.contains(needle),
                        "{format} stream={stream}: {message}"
                    );
                }
                other => panic!("{format} stream={stream} must 502, got {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn require_anthropic_refuses_gemini_and_ollama_uncontacted() {
    for format in ["gemini", "ollama"] {
        let mock = MockUpstream::json(200, "OK", "{}").await;
        let p = if format == "gemini" {
            gemini_provider(&format!("{}/v1beta", mock_origin(&mock)))
        } else {
            ollama_provider(&format!("{}/api/chat", mock_origin(&mock)))
        };
        let mut r = req("mock", false, Duration::from_secs(5));
        r.require_anthropic_format = true;
        let resp = HttpUpstream::new(registry_for(p)).execute(r).await;
        match resp {
            UpstreamResponse::Transport(e) => {
                assert_eq!(e.kind, TransportErrorKind::FormatMismatch, "{format}");
            }
            other => panic!("{format} must refuse, got {other:?}"),
        }
        assert_eq!(mock.request_count(), 0, "{format} never contacted");
    }
}

#[tokio::test]
async fn require_anthropic_refusal_names_actual_offending_field() {
    // Wave 79 audit: the refusal listed every
    // Anthropic-only family, misnaming the cause. It
    // names the actual field the translator recorded.
    let mock = MockUpstream::json(200, "OK", "{}").await;
    let p = gemini_provider(&format!("{}/v1beta", mock_origin(&mock)));
    let mut r = req("mock", false, Duration::from_secs(5));
    r.require_anthropic_format = true;
    r.anthropic_only_reason = Some("`service_tier`".to_string());
    let resp = HttpUpstream::new(registry_for(p)).execute(r).await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::FormatMismatch);
            assert!(e.message.contains("`service_tier`"), "{}", e.message);
            assert!(!e.message.contains("mcp_servers"), "{}", e.message);
            assert!(!e.message.contains("server-tool"), "{}", e.message);
        }
        other => panic!("must refuse, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0, "never contacted");
}

#[tokio::test]
async fn prewarm_empty_max_tokens_answer_is_success_with_usage() {
    // The expected pre-warm answer — empty content stopped by
    // `max_tokens` — is success, not a shapeless 2xx: usage
    // (cache creation included) is preserved, the wire body
    // carries `max_tokens: 0` and no internal marker.
    let body = r#"{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[],"stop_reason":"max_tokens","stop_sequence":null,"usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":2,"output_tokens":0}}"#;
    let mut mock = MockUpstream::json(200, "OK", body).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.prewarm = true;
    r.require_anthropic_format = true;
    r.body = serde_json::json!({
        "model": "m1", "max_tokens": 0, "_vibe_prewarm": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            body,
            usage,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(body["choices"][0]["finish_reason"], "length", "{body}");
            assert_eq!(body["choices"][0]["message"]["content"], "", "{body}");
            // Prompt total includes cache tokens (3 + 10 + 2).
            assert_eq!(
                usage,
                Some(Usage::reported_with_cache(15, 0, 10, 2)),
                "usage preserved, not zeroed"
            );
        }
        other => panic!("pre-warm empty answer must succeed, got {other:?}"),
    }
    let sent = sent_body(&mut mock).await;
    assert_eq!(sent["max_tokens"], 0, "{sent}");
    assert!(sent.get("_vibe_prewarm").is_none(), "marker leaked: {sent}");
}

#[tokio::test]
async fn prewarm_absent_usage_is_unknown_not_zero() {
    let body = r#"{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[],"stop_reason":"max_tokens"}"#;
    let mock = MockUpstream::json(200, "OK", body).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.prewarm = true;
    r.require_anthropic_format = true;
    r.body = serde_json::json!({
        "model": "m1", "max_tokens": 0, "_vibe_prewarm": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            body,
            usage,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(usage, None, "absent usage is unknown, not reported zero");
            assert!(body.get("usage").is_none(), "{body}");
        }
        other => panic!("pre-warm empty answer must succeed, got {other:?}"),
    }
}

#[tokio::test]
async fn prewarm_empty_gate_is_narrow_and_non_anthropic_skipped() {
    // Empty + end_turn answering a pre-warm, and empty +
    // max_tokens answering an ordinary request, both stay
    // unusable 502s the driver can fail over from.
    for (prewarm, stop) in [(true, "end_turn"), (false, "max_tokens")] {
        let body = format!(
            r#"{{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[],"stop_reason":"{stop}","usage":{{"input_tokens":3,"output_tokens":0}}}}"#
        );
        let mock = MockUpstream::json(200, "OK", &body).await;
        let mut r = req("mock", false, Duration::from_secs(5));
        r.prewarm = prewarm;
        r.require_anthropic_format = prewarm;
        r.body = if prewarm {
            serde_json::json!({
                "model": "m1", "max_tokens": 0, "_vibe_prewarm": true,
                "messages": [{"role": "user", "content": "hi"}]
            })
        } else {
            serde_json::json!({
                "model": "m1", "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]
            })
        };
        let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
            .execute(r)
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 502, .. }),
            "prewarm={prewarm} stop={stop} must stay unusable, got {resp:?}"
        );
    }
    // A pre-warm toward a non-Anthropic candidate refuses
    // pre-contact even without the require flag.
    let mock = MockUpstream::json(200, "OK", "{}").await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.prewarm = true;
    r.body = serde_json::json!({
        "model": "m1", "max_tokens": 0, "_vibe_prewarm": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let resp = upstream_for(&mock).execute(r).await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::FormatMismatch);
            assert!(e.message.contains("pre-warm"), "{}", e.message);
        }
        other => panic!("non-Anthropic pre-warm must refuse, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0, "never contacted");
}

#[tokio::test]
async fn untranslatable_request_to_gemini_and_ollama_is_format_mismatch() {
    // Gemini: an http image URL has no inline-data spelling.
    let mock = MockUpstream::json(200, "OK", GEMINI_OK).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": [
            {"type": "image_url",
             "image_url": {"url": "https://example.test/x.png"}}
        ]}]
    });
    let resp = HttpUpstream::new(registry_for(gemini_provider(&format!(
        "{}/v1beta",
        mock_origin(&mock)
    ))))
    .execute(r)
    .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::FormatMismatch);
            assert!(e.message.contains("gemini"), "{}", e.message);
        }
        other => panic!("expected FormatMismatch, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0);

    // Ollama: a required tool_choice has no spelling.
    let mock = MockUpstream::json(200, "OK", OLLAMA_OK).await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function",
                   "function": {"name": "f", "parameters": {"type": "object"}}}],
        "tool_choice": "required"
    });
    let resp = HttpUpstream::new(registry_for(ollama_provider(&format!(
        "{}/api/chat",
        mock_origin(&mock)
    ))))
    .execute(r)
    .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::FormatMismatch);
            assert!(e.message.contains("ollama"), "{}", e.message);
        }
        other => panic!("expected FormatMismatch, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0);
}

#[test]
fn side_endpoint_url_derivation_is_stated_shape_only() {
    use crate::http::side_endpoint_url;
    use vibe_router_core::UpstreamOperation;
    assert_eq!(
        side_endpoint_url(
            "https://api.openai.com/v1/chat/completions",
            UpstreamOperation::Embeddings
        )
        .as_deref(),
        Some("https://api.openai.com/v1/embeddings")
    );
    assert_eq!(
        side_endpoint_url(
            "https://api.groq.com/openai/v1/chat/completions",
            UpstreamOperation::AudioTranscriptions
        )
        .as_deref(),
        Some("https://api.groq.com/openai/v1/audio/transcriptions")
    );
    assert_eq!(
        side_endpoint_url("https://x.test/v1", UpstreamOperation::Rerank).as_deref(),
        Some("https://x.test/v1/rerank")
    );
    // A custom path states no derivable side URL: refuse, never guess.
    assert_eq!(
        side_endpoint_url(
            "https://x.test/custom/generate",
            UpstreamOperation::Embeddings
        ),
        None
    );
    assert_eq!(
        side_endpoint_url("not a url", UpstreamOperation::Embeddings),
        None
    );
}

#[test]
fn count_tokens_url_derivation_is_stated_shape_only() {
    use crate::http::count_tokens_url;
    assert_eq!(
        count_tokens_url("https://api.anthropic.com/v1/messages").as_deref(),
        Some("https://api.anthropic.com/v1/messages/count_tokens")
    );
    assert_eq!(
        count_tokens_url("https://api.anthropic.com/v1/messages/").as_deref(),
        Some("https://api.anthropic.com/v1/messages/count_tokens")
    );
    assert_eq!(
        count_tokens_url("https://x.test/v1").as_deref(),
        Some("https://x.test/v1/messages/count_tokens")
    );
    assert_eq!(
        count_tokens_url("https://x.test/v1/chat/completions").as_deref(),
        Some("https://x.test/v1/messages/count_tokens")
    );
    assert_eq!(count_tokens_url("https://x.test/custom/generate"), None);
    assert_eq!(count_tokens_url("not a url"), None);
}

#[test]
fn percent_encoded_endpoint_derivation_wave107() {
    // Wave 107 batch A: identity converged the
    // percent-encoded twin in wave 106, but chat/side/
    // count derivation judged the raw path, so
    // `/%76%31` posted to the bare encoded base instead
    // of deriving `/v1/chat/completions`, and side/count
    // refused locally for the same endpoint the plain
    // spelling serves.
    use crate::http::{
        chat_endpoint_url, count_tokens_url, credential_named_header, side_endpoint_url,
    };
    use vibe_router_core::{UpstreamOperation, WireFormat};
    assert_eq!(
        chat_endpoint_url("https://x.test/%76%31", WireFormat::OpenAi),
        "https://x.test/v1/chat/completions"
    );
    assert_eq!(
        chat_endpoint_url("https://x.test/%76%31", WireFormat::Anthropic),
        "https://x.test/v1/messages"
    );
    assert_eq!(
        side_endpoint_url(
            "https://x.test/v1/%63hat/completions",
            UpstreamOperation::Embeddings
        )
        .as_deref(),
        Some("https://x.test/v1/embeddings")
    );
    assert_eq!(
        count_tokens_url("https://x.test/v1/%6Dessages").as_deref(),
        Some("https://x.test/v1/messages/count_tokens")
    );
    // An encoded slash is not a separator: no derivation.
    assert_eq!(
        chat_endpoint_url("https://x.test/v1%2Fchat", WireFormat::OpenAi),
        "https://x.test/v1%2Fchat"
    );
    // Wave 106's Azure/camelCase credential header
    // names state a presented credential exactly as
    // `x-api-key` does; their literal values were not
    // exact-scrubbed on an upstream echo.
    for name in [
        "accountKey",
        "masterKey",
        "connectionString",
        "subscriptionKey",
        "apiToken",
        "oauthToken",
    ] {
        assert!(credential_named_header(name), "{name}");
    }
    assert!(!credential_named_header("anthropic-version"));
}

// ------------------------------------- wave 71 batch B: trace context

const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-0123456789abcdef-01";
const TRACESTATE: &str = "rojo=00f067aa0ba902b7,congo=t61rcWkgMzE";

fn traced_req() -> UpstreamRequest {
    let mut r = req("mock", false, Duration::from_secs(5));
    r.traceparent = Some(TRACEPARENT.into());
    r.tracestate = Some(TRACESTATE.into());
    r
}

#[tokio::test]
async fn trace_context_forwarded_on_every_wire_format() {
    // OpenAI shape.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(traced_req())
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains(&format!("traceparent: {TRACEPARENT}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
        "{text}"
    );
    // Never in the body.
    let body = text.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(
        !body.contains("traceparent"),
        "body carries no trace: {body}"
    );

    // Anthropic shape.
    let mut mock = MockUpstream::json(
        200,
        "OK",
        r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#,
    )
    .await;
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(traced_req())
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains(&format!("traceparent: {TRACEPARENT}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
        "{text}"
    );

    // Gemini shape.
    let mut mock = MockUpstream::json(200, "OK", GEMINI_OK).await;
    let prefix = format!("{}/v1beta", mock_origin(&mock));
    let resp = HttpUpstream::new(registry_for(gemini_provider(&prefix)))
        .execute(traced_req())
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains(&format!("traceparent: {TRACEPARENT}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
        "{text}"
    );

    // Ollama shape.
    let mut mock = MockUpstream::json(200, "OK", OLLAMA_OK).await;
    let url = format!("{}/api/chat", mock_origin(&mock));
    let resp = HttpUpstream::new(registry_for(ollama_provider(&url)))
        .execute(traced_req())
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains(&format!("traceparent: {TRACEPARENT}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
        "{text}"
    );
}

#[tokio::test]
async fn trace_context_absent_sends_nothing_and_pin_wins() {
    // Absent: no header is invented.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let resp = HttpUpstream::new(registry_for(provider("mock", &mock.url(), "")))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(!text.contains("traceparent"), "{text}");
    assert!(!text.contains("tracestate"), "{text}");

    // Provider-configured static headers win over
    // propagation (anthropic-beta precedent), each
    // independently: pin traceparent only, tracestate
    // still propagates.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let mut p = provider("mock", &mock.url(), "");
    p.headers = vec![(
        "Traceparent".into(),
        "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-00".into(),
    )];
    let resp = HttpUpstream::new(registry_for(p))
        .execute(traced_req())
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains("traceparent: 00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-00"),
        "pinned value wins: {text}"
    );
    assert!(
        !text.contains(TRACEPARENT),
        "propagated value suppressed: {text}"
    );
    assert!(
        text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
        "{text}"
    );
}

#[tokio::test]
async fn trace_context_same_parent_across_key_rotation() {
    // First key 429s, rotation retries with the second:
    // both sends carry the identical traceparent (one
    // gateway span per client request).
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"rate limit"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"choices":[{"message":{"content":"hi"}}]}"#.into()),
    ])
    .await;
    let p = pooled_provider("mock", &mock.url(), vec!["sk-cooling", "sk-healthy"]);
    let resp = HttpUpstream::new(registry_for(p))
        .execute(traced_req())
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    mock.wait_for_requests(2).await;
    for i in 0..2 {
        let text = mock.request_text(i).await.to_ascii_lowercase();
        assert!(
            text.contains(&format!("traceparent: {TRACEPARENT}")),
            "send {i}: {text}"
        );
        assert!(
            text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
            "send {i}: {text}"
        );
    }
}

#[tokio::test]
async fn trace_context_forwarded_on_multipart() {
    let mut mock = MockUpstream::json(200, "OK", r#"{"text":"hello"}"#).await;
    let mut p = provider("mock", &mock.url(), "");
    p.models[0].capabilities = vec!["audio_transcriptions".into()];
    let mut r = traced_req();
    r.operation = vibe_router_core::UpstreamOperation::AudioTranscriptions;
    r.body = serde_json::json!({"model": "m1"});
    r.multipart = Some(vec![
        vibe_router_core::MultipartPart {
            name: "model".into(),
            filename: None,
            content_type: None,
            data: b"m1".to_vec(),
        },
        vibe_router_core::MultipartPart {
            name: "file".into(),
            filename: Some("a.wav".into()),
            content_type: Some("audio/wav".into()),
            data: b"RIFF".to_vec(),
        },
    ]);
    let resp = HttpUpstream::new(registry_for(p)).execute(r).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await.to_ascii_lowercase();
    assert!(
        text.contains(&format!("traceparent: {TRACEPARENT}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("tracestate: {}", TRACESTATE.to_ascii_lowercase())),
        "{text}"
    );
}

#[tokio::test]
async fn anthropic_converter_refusal_is_format_mismatch_uncontacted() {
    // Wave 81 batch A: a native converter refusal
    // (`response_format: json_object` has no Anthropic
    // spelling) used to surface as NotContacted, so an
    // Anthropic-only chain terminally read 503 instead of
    // the 400 the request deserves. It is a format
    // mismatch, like the side-endpoint refusals.
    let mock = MockUpstream::json(200, "OK", "{}").await;
    let mut r = req("mock", false, Duration::from_secs(5));
    r.body = serde_json::json!({
        "model": "m1",
        "messages": [{"role": "user", "content": "hi"}],
        "response_format": {"type": "json_object"}
    });
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())))
        .execute(r)
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::FormatMismatch, "{}", e.message);
            assert!(e.message.contains("json_object"), "{}", e.message);
        }
        other => panic!("expected FormatMismatch, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 0, "never contacted");
}

/// Wave 90 batch A (F1): a content-filter 401/403 is a
/// request/content fault, not a key fault. It must return
/// immediately for driver failover: exactly one send, no
/// key retired, however many healthy keys sit behind it.
/// A generic invalid-key 403 still rotates and retires.
#[tokio::test]
async fn content_filter_auth_status_does_not_rotate_or_retire_keys_wave90() {
    for (status, body, stream) in [
        (
            403u16,
            r#"{"error":{"message":"blocked","code":"content_policy_violation"}}"#,
            false,
        ),
        (
            401,
            r#"{"error":{"message":"your prompt was flagged by the content policy","type":"content_filter"}}"#,
            false,
        ),
        (
            403,
            r#"{"error":{"message":"content_filter: flagged","code":"content_filter"}}"#,
            true,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
        let upstream = HttpUpstream::new(registry.clone());
        let resp = upstream
            .execute(req("mock", stream, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
            "content-filter {status} surfaces for failover: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(1).await, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            mock.request_count(),
            1,
            "content-filter {status} must not rotate keys"
        );
        assert_eq!(
            registry.provider("mock").unwrap().key_pool.healthy_keys(),
            3,
            "content-filter {status} must not retire any key"
        );
    }
    // Counter-test: a generic invalid-key 403 is a key fault.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            403,
            r#"{"error":{"message":"invalid api key","code":"invalid_api_key"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let resp = HttpUpstream::new(registry.clone())
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(mock.wait_for_requests(2).await, 2, "generic 403 rotates");
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        1,
        "generic 403 retires exactly the dead key"
    );
}

/// Wave 97 batch A: a content-filter verdict riding a
/// 429/402 envelope rotated through and cooled every
/// pooled key (429) or marked the tried key at the
/// account floor (402), where the same verdict on
/// 401/403/400-envelope touches no key (wave 90/93).
/// Exactly one send, every key healthy; a 429 stating
/// quota beside the content wording keeps rotating.
#[tokio::test]
async fn content_filter_429_402_does_not_rotate_or_cool_keys_wave97() {
    for status in [429u16, 402] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(
                status,
                r#"{"error":{"message":"blocked by the content policy","code":"content_policy_violation"}}"#
                    .into(),
            ),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
            "content-filter {status} surfaces for failover: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(1).await, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            mock.request_count(),
            1,
            "content-filter {status} must not rotate"
        );
        assert_eq!(
            registry.provider("mock").unwrap().key_pool.healthy_keys(),
            3,
            "content-filter {status} must not cool any key"
        );
    }
}

/// Wave 110 batch A: a dead-model / context-overflow
/// verdict riding a 401/403/429/402 envelope rotated
/// through and retired/paced every pooled key (or marked
/// the tried key at the account floor on 402) for a
/// candidate fault every key states identically, where
/// the content-filter sibling touches no key. Exactly
/// one send, every key healthy; auth wording beside the
/// dead model still rotates.
#[tokio::test]
async fn candidate_scoped_401_403_429_402_does_not_rotate_or_mark_keys_wave110() {
    for (status, body) in [
        (
            401u16,
            r#"{"error":{"message":"model not found: llama-x","code":"model_not_found"}}"#,
        ),
        (
            403,
            r#"{"error":{"message":"prompt is too long: 9000 tokens > 8000 maximum"}}"#,
        ),
        (
            429,
            r#"{"error":{"message":"unknown model: llama-x","code":"unknown_model"}}"#,
        ),
        (
            402,
            r#"{"error":{"message":"model not found: llama-x","code":"model_not_found"}}"#,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
            "candidate-scoped {status} surfaces for failover: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(1).await, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            mock.request_count(),
            1,
            "candidate-scoped {status} must not rotate"
        );
        assert_eq!(
            registry.provider("mock").unwrap().key_pool.healthy_keys(),
            3,
            "candidate-scoped {status} must not mark any key"
        );
    }
    // Counter-test: auth wording beside the dead model
    // is the key fault too and still rotates.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            401,
            r#"{"error":{"message":"model not found; invalid api key"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let resp = HttpUpstream::new(registry.clone())
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(mock.wait_for_requests(2).await, 2, "auth+dead rotates");
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        1,
        "auth+dead retires exactly the tried key"
    );
}

/// Wave 98 batch A: content wording beside a quota or
/// auth verdict on a 401/403 envelope is not a
/// content-only verdict — the upstream stated the
/// account/key fault too, and the classifier books it
/// as such. Judging any content wording as exempt left
/// the tried key unmarked and unrotated, so every later
/// request re-burned an attempt on it (and pooled
/// siblings each burned one). A clear-account 408 is
/// the same non-rotating account verdict the 402/400/
/// 5xx arms already mark: it marked no key at all.
#[tokio::test]
async fn content_plus_quota_or_auth_401_403_rotates_and_408_marks_wave98() {
    for (status, body) in [
        (
            403u16,
            r#"{"error":{"message":"blocked by the content policy; insufficient_quota: no quota left","code":"content_policy_violation"}}"#,
        ),
        (
            401,
            r#"{"error":{"message":"content filter blocked this request; invalid api key","code":"content_filter"}}"#,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "content+quota/auth {status} rotates to a healthy key: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(2).await, 2, "{status} rotates");
        assert_eq!(
            registry.provider("mock").unwrap().key_pool.healthy_keys(),
            2,
            "content+quota/auth {status} marks exactly the tried key"
        );
    }
    // Clear-account 408: mark the tried key, do not
    // rotate (the non-rotating account verdict).
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            408,
            r#"{"error":{"message":"insufficient_quota: no quota left"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
    let resp = HttpUpstream::new(registry.clone())
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 408, .. }),
        "clear-account 408 surfaces for failover: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mock.request_count(), 1, "clear-account 408 must not rotate");
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        2,
        "clear-account 408 marks exactly the tried key"
    );
}

/// Wave 101 batch A: overload wording on a 401/403
/// envelope is the pacing verdict a 529 states, not a
/// dead credential. It rotated like a key fault but
/// retired every tried key for the 30-minute auth
/// cooldown (and fired the auth-failure transition),
/// where the same wording on 429 cools hinted for the
/// default window. Content wording beside it (wave 100:
/// no longer content-only) takes the same pacing mark;
/// auth wording beside it still retires.
#[tokio::test]
async fn overload_on_auth_status_cools_hinted_not_auth_retired_wave101() {
    for body in [
        r#"{"error":{"message":"server overloaded, try again later","type":"overloaded_error"}}"#,
        r#"{"error":{"message":"blocked by the content policy; server overloaded, try again","code":"content_policy_violation"}}"#,
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(403, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "overload 403 rotates to a healthy key: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(2).await, 2, "overload 403 rotates");
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(pool.healthy_keys(), 2, "exactly the tried key cools");
        let reopen = pool.earliest_cooldown().expect("tried key cooling");
        assert!(
            reopen <= Duration::from_secs(61),
            "pacing cooldown, not the 1800s auth retirement: {reopen:?}"
        );
    }
    // Mid-stream parity: a typed numeric 403 stating
    // overload after first content books the same
    // pacing mark, not an auth retirement.
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
        "data: {\"error\":{\"message\":\"server overloaded, try again later\",\"code\":403}}\n\n"
            .into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Done) => break,
            other => panic!("expected Done after error chunk, got {other:?}"),
        }
    }
    for _ in 0..200 {
        if health
            .snapshot()
            .iter()
            .any(|m| m.model == "mock/m1" && m.last_error.is_some())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(pool.healthy_keys(), 1, "mid-stream overload cools one key");
    let reopen = pool.earliest_cooldown().expect("serving key cooling");
    assert!(
        reopen <= Duration::from_secs(61),
        "mid-stream pacing cooldown, not auth retirement: {reopen:?}"
    );
}

/// Wave 90 batch A (F2): a typed in-stream content_filter
/// before first content gates as the same 403 failover
/// verdict a pre-stream content-filter 403 carries, with
/// keys untouched.
#[tokio::test]
async fn gate_typed_content_filter_is_403_failover_keys_untouched_wave90() {
    let mock = MockUpstream::sse(vec![
        "data: {\"error\":{\"message\":\"blocked\",\"type\":\"content_filter\"}}\n\n".into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]));
    let resp = HttpUpstream::new(registry.clone())
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 403, .. }),
        "typed content_filter gates as 403: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mock.request_count(), 1);
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        3
    );
}

/// Wave 90 batch A (F1/F2): a typed content_filter after
/// first content books FailoverNoCooldown (403, no model
/// cooldown) and retires no key.
#[tokio::test]
async fn mid_stream_content_filter_no_model_or_key_cooldown_wave90() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
        "data: {\"error\":{\"message\":\"blocked by the content policy\",\"type\":\"content_filter\"}}\n\n"
            .into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
    let resp = upstream
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Done) => break,
            other => panic!("expected Done after error chunk, got {other:?}"),
        }
    }
    let mut entry = None;
    for _ in 0..200 {
        entry = health
            .snapshot()
            .into_iter()
            .find(|m| m.model == "mock/m1" && m.last_error.is_some());
        if entry.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let entry = entry.expect("health entry");
    assert_eq!(
        entry.last_error.as_ref().map(|e| e.status),
        Some(403),
        "typed content_filter books as 403"
    );
    assert!(!entry.is_cooling(), "content_filter cools no model");
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        2,
        "content_filter retires no key"
    );
}

/// Wave 90 batch A (F3): a single-key pool is a single
/// account, so a mid-stream provider-scope quota verdict
/// cools the provider (siblings blocked) exactly like a
/// pool-less provider; a multi-key pool still downgrades
/// to model scope.
#[tokio::test]
async fn mid_stream_quota_provider_scope_single_key_only_wave90() {
    use vibe_router_health::HealthState;
    for (keys, sibling_ready) in [(vec!["k1"], false), (vec!["k1", "k2"], true)] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            "data: {\"error\":{\"message\":\"daily free allowance exhausted\",\"type\":\"rate_limit_error\"}}\n\n"
                .into(),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), keys.clone()));
        let upstream = HttpUpstream::new(registry).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(_)) => {}
                Some(StreamEvent::Done) => break,
                other => panic!("expected Done after error chunk, got {other:?}"),
            }
        }
        for _ in 0..200 {
            if health
                .snapshot()
                .iter()
                .any(|m| m.model == "mock/m1" && m.last_error.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            health.peek("mock/other").is_ready(),
            sibling_ready,
            "{}-key pool sibling readiness",
            keys.len()
        );
    }
}

/// Wave 90 batch A (F4): a wait stated only in the error
/// body (no Retry-After header) rides the response on
/// both the JSON and pre-stream error paths.
#[tokio::test]
async fn body_stated_wait_rides_error_response_wave90() {
    for (body, want_secs) in [
        (
            r#"{"error":{"message":"slow down","type":"rate_limit_error","retry_after":3600}}"#,
            3600u64,
        ),
        (
            r#"{"error":{"message":"slow down","retryAfter":"120"}}"#,
            120,
        ),
        (r#"{"retry_after":90,"error":{"message":"slow down"}}"#, 90),
        (
            r#"{"error":{"message":"slow down","retry_after_ms":45000}}"#,
            45,
        ),
        (
            r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"57s"}]}}"#,
            57,
        ),
    ] {
        for stream in [false, true] {
            let mock = MockUpstream::json(429, "Too Many Requests", body).await;
            let resp = upstream_for(&mock)
                .execute(req("mock", stream, Duration::from_secs(5)))
                .await;
            match resp {
                UpstreamResponse::Json {
                    status,
                    retry_after,
                    ..
                } => {
                    assert_eq!(status, 429);
                    assert_eq!(
                        retry_after,
                        Some(Duration::from_secs(want_secs)),
                        "stream={stream} body={body}"
                    );
                }
                other => panic!("expected Json, got {other:?}"),
            }
        }
    }
}

/// Wave 90 batch A (F4): the 429 key hint honours a
/// body-only stated wait, so the limited key does not
/// reopen inside it (hint capped at the observed ceiling).
#[tokio::test]
async fn body_stated_wait_cools_429_key_wave90() {
    use vibe_router_health::HealthState;
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            429,
            r#"{"error":{"message":"slow down","retry_after":3600}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health);
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(pool.healthy_keys(), 1);
    let cooldown = pool.earliest_cooldown().expect("key cooling");
    assert!(
        cooldown > Duration::from_secs(300),
        "body-stated 3600s hint cools the key (capped), got {cooldown:?}"
    );
}

/// Wave 91 batch A (H2): clear account wording on a
/// pooled 402/400/5xx marks the tried key with the
/// stated wait and returns without rotating (rotate-on-
/// 402 is not decided); the healthy second key stays
/// for a later request. Ambiguous wording marks no key.
#[tokio::test]
async fn clear_account_wording_marks_tried_key_no_rotation_wave91() {
    use vibe_router_health::HealthState;
    for (status, body) in [
        (
            402u16,
            r#"{"error":{"message":"insufficient_quota","retry_after":900}}"#,
        ),
        (
            400,
            r#"{"error":{"message":"request failed","type":"insufficient_quota","retry_after":900}}"#,
        ),
        (
            503,
            r#"{"error":{"message":"free allowance exhausted, retry in 900 seconds"}}"#,
        ),
        (
            422,
            r#"{"error":{"message":"billing_error: payment required","retry_after":900}}"#,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(30 * 60),
        ));
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health);
        let resp = upstream
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
            "{status} surfaces without rotation: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(1).await, 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(mock.request_count(), 1, "{status} must not rotate");
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(pool.healthy_keys(), 1, "{status} tried key marked");
        let cooldown = pool.earliest_cooldown().expect("tried key cooling");
        assert!(
            cooldown > Duration::from_secs(600) && cooldown <= Duration::from_secs(900),
            "{status} stated wait honoured: {cooldown:?}"
        );
    }
    // Pooled 402 insufficient credits (wave 92 batch A
    // supersedes the wave 91 no-mark expectation): the
    // classifier scopes this account/billing wording to
    // the provider, so the tried key is marked, floored
    // at the account cooldown. Rotation and sibling
    // contact stay undecided: still one request.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            402,
            r#"{"error":{"message":"insufficient credits"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let resp = HttpUpstream::new(registry.clone())
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 402, .. }));
    assert_eq!(mock.request_count(), 1);
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(pool.healthy_keys(), 1, "account wording marks tried key");
    let cooldown = pool.earliest_cooldown().expect("tried key cooling");
    assert!(
        cooldown > Duration::from_secs(1500) && cooldown <= Duration::from_secs(1800),
        "account floor applied: {cooldown:?}"
    );
}

/// Wave 147 batch A (pooled-402 decision, measured
/// current shape): an ambiguous pooled 402 sends
/// exactly once and marks the tried key, so the next
/// execute (a sibling candidate, or the next request)
/// serves on the other key and never re-contacts the
/// marked one inside its cooldown; once every key has
/// stated 402, executes refuse locally with the
/// earliest reopen and send nothing. Whether the
/// first execute itself should rotate to the sibling
/// key stays the owner's policy decision; this pins
/// the spend shape that decision is about.
#[tokio::test]
async fn pooled_402_next_execute_uses_other_key_wave147() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            402,
            r#"{"error":{"message":"insufficient credits"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
        crate::mock::Reply::Json(
            402,
            r#"{"error":{"message":"insufficient credits"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone());
    let pool = &registry.provider("mock").unwrap().key_pool;

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 402, .. }));
    assert_eq!(mock.request_count(), 1, "402 does not rotate in-execute");
    assert_eq!(pool.healthy_keys(), 1, "tried key marked");

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(mock.request_count(), 2);
    let auth = |text: String| {
        text.lines()
            .find(|line| line.starts_with("authorization:"))
            .unwrap_or_default()
            .to_string()
    };
    assert_ne!(
        auth(mock.request_text(0).await),
        auth(mock.request_text(1).await),
        "sibling execute uses the other key, never the 402-marked one"
    );
    assert_eq!(pool.healthy_keys(), 1, "marked key stays cooling");

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 402, .. }));
    assert_eq!(mock.request_count(), 3);
    assert_eq!(pool.healthy_keys(), 0, "every key has stated 402");

    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            let reopen = e.retry_after.expect("earliest reopen stated");
            assert!(
                reopen > Duration::from_secs(1500) && reopen <= Duration::from_secs(1800),
                "reopen is the account floor: {reopen:?}"
            );
        }
        other => panic!("expected local refusal, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 3, "all-cooling pool sends nothing");
}

/// Wave 148 batch A (upstream instability): the dead
/// second OpenRouter key shape. OpenRouter states a
/// deleted/invalid key as 401 `User not found.` with a
/// numeric code, no invalid-key wording. Arm 1: the dead
/// key rotates to its healthy sibling inside the same
/// execute, stays retired, and the pool still reads
/// credential-servable (assignment may recommend the
/// model; one dead key must not strand it). Arm 2: the
/// first key is quota-dead (free allowance reached,
/// hours-long stated wait) and the second is the dead
/// key: the walk ends fast at the 401 with both keys
/// cooling, the pool reads Cooling (assignment must not
/// recommend it), and the next execute refuses locally
/// sending nothing.
#[tokio::test]
async fn dead_second_key_user_not_found_wave148() {
    // Arm 1: dead key first, healthy sibling serves.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            401,
            r#"{"error":{"message":"User not found.","code":401}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "sibling key serves: {resp:?}"
    );
    assert_eq!(mock.request_count(), 2, "one dead-key send, one serve");
    let provider = registry.provider("mock").unwrap();
    assert_eq!(provider.key_pool.healthy_keys(), 1, "dead key retired");
    assert_eq!(
        provider.credential_servability(),
        crate::CredentialServability::Servable,
        "one healthy key keeps the model recommendable"
    );
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(mock.request_count(), 3, "dead key never re-contacted");

    // Arm 2: quota-dead first key, dead second key.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            429,
            r#"{"error":{"message":"free allowance has been reached, retry in 9 hours","code":"quota_exceeded"}}"#
                .into(),
        ),
        crate::mock::Reply::Json(
            401,
            r#"{"error":{"message":"User not found.","code":401}}"#.into(),
        ),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone());
    let start = std::time::Instant::now();
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "fast bounded terminal: {:?}",
        start.elapsed()
    );
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 401, .. }),
        "dead second key surfaces: {resp:?}"
    );
    assert_eq!(mock.request_count(), 2, "each key tried exactly once");
    let provider = registry.provider("mock").unwrap();
    assert_eq!(provider.key_pool.healthy_keys(), 0, "both keys cooling");
    match provider.credential_servability() {
        crate::CredentialServability::Cooling(reopen) => {
            assert!(
                reopen > Duration::ZERO && reopen <= Duration::from_secs(1800),
                "bounded reopen: {reopen:?}"
            );
        }
        other => panic!("credential-dead pool must read Cooling, got {other:?}"),
    }
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Transport(e) => {
            assert_eq!(e.kind, TransportErrorKind::NoCredential);
            assert!(e.retry_after.is_some(), "earliest reopen stated");
        }
        other => panic!("expected local refusal, got {other:?}"),
    }
    assert_eq!(mock.request_count(), 2, "all-cooling pool sends nothing");
}

/// Wave 148 batch A: a pooled HTML 404 (kilo auth-wall
/// shape, BOM-prefixed twin included) is a gateway fault,
/// not a key fault: exactly one send, no key rotation, no
/// key mark, and the body reaches the driver as the
/// router-generated non-JSON detail the sibling skip and
/// provider health scope judge. Retiring keys for it
/// would bench healthy credentials behind a dead endpoint.
#[tokio::test]
async fn pooled_html_404_marks_no_key_wave148() {
    for body in [
        "<!DOCTYPE html><html><head><title>Sign in</title></head></html>",
        "\u{feff}<!DOCTYPE html><html><head><title>Sign in</title></head></html>",
    ] {
        let mock = MockUpstream::sequence(vec![crate::mock::Reply::Json(404, body.into())]).await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone());
        let resp = upstream
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        match &resp {
            UpstreamResponse::Json { status, body, .. } => {
                assert_eq!(*status, 404);
                assert_eq!(
                    vibe_router_core::error_detail(body, 404),
                    "upstream returned a non-JSON error response (HTTP 404)",
                    "detail is the gateway sentence, never raw markup"
                );
            }
            other => panic!("expected Json 404, got {other:?}"),
        }
        assert_eq!(mock.request_count(), 1, "no key rotation on a gateway 404");
        let provider = registry.provider("mock").unwrap();
        assert_eq!(
            provider.key_pool.healthy_keys(),
            2,
            "no key marked for a gateway fault"
        );
        assert_eq!(
            provider.credential_servability(),
            crate::CredentialServability::Servable,
            "credentials stay servable; health carries the gateway verdict"
        );
    }
}

/// Wave 91 batch A (M3): a quota/account 401/403 cools
/// the tried key by the hinted path (stated wait, no
/// AuthFailed event) and rotates; a generic invalid-key
/// 403 with a stated wait floors the auth retirement at
/// that wait, capped at the operator max.
#[tokio::test]
async fn quota_auth_status_hinted_cooldown_not_auth_failed_wave91() {
    use vibe_router_health::HealthState;
    // Quota 403, stated 900s: hinted cooldown ~900s
    // (auth retirement would also be 1800s capped at the
    // 1800s operator max, so the shorter stated wait and
    // the missing AuthFailed event are the evidence).
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(30 * 60),
    ));
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            403,
            r#"{"error":{"message":"insufficient_quota","retry_after":900}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry.clone())
        .with_health(health)
        .with_provider_event_sink(sink.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(mock.wait_for_requests(2).await, 2, "quota 403 rotates");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(pool.healthy_keys(), 1);
    let cooldown = pool.earliest_cooldown().expect("key cooling");
    assert!(
        cooldown > Duration::from_secs(600) && cooldown <= Duration::from_secs(900),
        "hinted stated wait, not auth retirement: {cooldown:?}"
    );
    assert!(
        sink.events()
            .iter()
            .all(|e| e.kind != vibe_router_core::ProviderEventKind::AuthFailed),
        "quota wording is not AuthFailed: {:?}",
        sink.events()
    );

    // Generic invalid key, stated wait beyond the auth
    // cooldown but inside a larger operator max: the
    // retirement floors at the stated wait.
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(4 * 3600),
    ));
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            403,
            r#"{"error":{"message":"invalid api key","retry_after":7200}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let sink = Arc::new(RecordingSink::default());
    let upstream = HttpUpstream::new(registry.clone())
        .with_health(health)
        .with_provider_event_sink(sink.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let pool = &registry.provider("mock").unwrap().key_pool;
    let cooldown = pool.earliest_cooldown().expect("key retired");
    assert!(
        cooldown > Duration::from_secs(3600) && cooldown <= Duration::from_secs(7200),
        "stated wait floors retirement: {cooldown:?}"
    );
    assert!(
        sink.events()
            .iter()
            .any(|e| e.kind == vibe_router_core::ProviderEventKind::AuthFailed),
        "generic invalid key is AuthFailed"
    );

    // Operator max caps the floor.
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(600),
    ));
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            401,
            r#"{"error":{"message":"invalid api key","retry_after":7200}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let upstream = HttpUpstream::new(registry.clone()).with_health(health);
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let cooldown = registry
        .provider("mock")
        .unwrap()
        .key_pool
        .earliest_cooldown()
        .expect("key retired");
    assert!(
        cooldown <= Duration::from_secs(600),
        "operator max caps: {cooldown:?}"
    );
}

/// Wave 91 batch A (M3 stream twin): a mid-stream quota
/// 403 books the hinted key cooldown (stated wait, no
/// AuthFailed); a mid-stream generic 403 with a stated
/// wait floors the retirement.
#[tokio::test]
async fn mid_stream_quota_auth_hinted_and_generic_floored_wave91() {
    use vibe_router_health::HealthState;
    for (error, want_auth_failed, max_secs) in [
        (
            r#"{"code":403,"message":"insufficient_quota","retry_after":900}"#,
            false,
            900u64,
        ),
        (
            r#"{"code":403,"message":"invalid api key","retry_after":7200}"#,
            true,
            7200,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(4 * 3600),
        ));
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            format!("data: {{\"error\":{error}}}\n\n"),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let sink = Arc::new(RecordingSink::default());
        let upstream = HttpUpstream::new(registry.clone())
            .with_health(health.clone())
            .with_provider_event_sink(sink.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(_)) => {}
                Some(StreamEvent::Done) => break,
                other => panic!("expected Done, got {other:?}"),
            }
        }
        let pool = &registry.provider("mock").unwrap().key_pool;
        let mut cooldown = None;
        for _ in 0..200 {
            cooldown = pool.earliest_cooldown();
            if cooldown.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let cooldown = cooldown.expect("key marked mid-stream");
        assert!(
            cooldown > Duration::from_secs(600) && cooldown <= Duration::from_secs(max_secs),
            "error={error} cooldown {cooldown:?}"
        );
        assert_eq!(
            sink.events()
                .iter()
                .any(|e| e.kind == vibe_router_core::ProviderEventKind::AuthFailed),
            want_auth_failed,
            "error={error} events {:?}",
            sink.events()
        );
    }
}

/// Wave 91 batch A (M1 transport evidence): rotation
/// stopped by the send budget (member cap 1) is not
/// exhaustion; rotating through every healthy key is.
#[tokio::test]
async fn rotation_exhausted_evidence_wave91() {
    // Budget 1: one 429, second key untested.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            429,
            r#"{"error":{"message":"daily free allowance exhausted"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let mut request = req("mock", false, Duration::from_secs(5));
    request.send_budget = Some(1);
    let resp = HttpUpstream::new(registry).execute(request).await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 429, .. }));
    assert_eq!(mock.request_count(), 1);
    assert!(
        !resp.rotation_exhausted(),
        "budget-stopped rotation is not exhaustion"
    );

    // Both keys 429: exhausted.
    let mock = MockUpstream::json(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"daily free allowance exhausted"}}"#,
    )
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let resp = HttpUpstream::new(registry)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 429, .. }));
    assert_eq!(mock.request_count(), 2);
    assert!(resp.rotation_exhausted(), "every key tried");
}

#[tokio::test]
async fn bare_v1_base_url_derives_chat_endpoint_wave90c() {
    // Wave 90 batch C: a bare `.../v1` base_url posted
    // chat to `/v1` itself, while side/count/catalog
    // derivation already appended their suffix. OpenAI
    // gains `/chat/completions`, Anthropic `/messages`,
    // query preserved; a full or custom endpoint stays
    // verbatim.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let origin = mock_origin(&mock);
    let resp = HttpUpstream::new(registry_for(provider(
        "mock",
        &format!("{origin}/v1?api-version=2024-01-01"),
        "",
    )))
    .execute(req("mock", false, Duration::from_secs(5)))
    .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        text.starts_with("POST /v1/chat/completions?api-version=2024-01-01 "),
        "{text}"
    );

    // Trailing slash on the bare base derives the same.
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let origin = mock_origin(&mock);
    let resp = HttpUpstream::new(registry_for(provider(
        "mock",
        &format!("{origin}/openai/v1/"),
        "",
    )))
    .execute(req("mock", false, Duration::from_secs(5)))
    .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        text.starts_with("POST /openai/v1/chat/completions "),
        "{text}"
    );

    // Anthropic gains `/messages`.
    let mut mock = MockUpstream::json(
        200,
        "OK",
        r#"{"type":"message","id":"msg_1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#,
    )
    .await;
    let origin = mock_origin(&mock);
    let resp = HttpUpstream::new(registry_for(anthropic_provider(&format!(
        "{origin}/v1?beta=true"
    ))))
    .execute(req("mock", false, Duration::from_secs(5)))
    .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "{resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(text.starts_with("POST /v1/messages?beta=true "), "{text}");

    // Full and custom endpoints stay verbatim: no suffix
    // is appended to a path that is not exactly bare /v1.
    for path in ["/v1/chat/completions", "/custom/generate", "/v1beta"] {
        let mut mock =
            MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
        let origin = mock_origin(&mock);
        let resp = HttpUpstream::new(registry_for(provider(
            "mock",
            &format!("{origin}{path}"),
            "",
        )))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "{path}: {resp:?}"
        );
        let text = mock.request_text(0).await;
        assert!(text.starts_with(&format!("POST {path} ")), "{path}: {text}");
    }
}

/// Wave 92 batch A: an advisory count_tokens contacts at
/// most one pooled key; rotating through the pool would
/// burn every key's quota uncharged, so the first
/// contacted verdict returns and the driver estimates
/// locally. Selection counters do not move either.
/// Wave 99 batch A: the tried key books its 429 mark,
/// so the next generating request picks the next
/// healthy key instead of the known-dead head.
#[tokio::test]
async fn count_tokens_contacts_one_pooled_key_wave92() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(429, r#"{"error":{"message":"slow down"}}"#.into()),
        crate::mock::Reply::Json(
            200,
            r#"{"id":"msg_1","type":"message","role":"assistant","model":"m1","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#
                .into(),
        ),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 429, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key only");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "count marks the tried key (wave 99)"
    );
    // The count peeked k1 without moving selection, and
    // marked it cooling: the generating request picks
    // the next healthy key, k2 (and serves).
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "generating request serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let first = mock.request_text(0).await.to_ascii_lowercase();
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(first.contains("bearer k1"), "count peeked first key");
    assert!(
        second.contains("bearer k2"),
        "generating request skips the count-marked key"
    );
}

/// Wave 99 batch A: a native count that met a pooled
/// key verdict (generic 401, 429, bare 402 account
/// fault) returned without marking the tried key, and
/// advisory selection never advances, so every later
/// count re-contacted the same known-dead key and the
/// pool read fully healthy. The count still contacts
/// at most one key and rotates nothing, but the tried
/// key books the same mark a generating attempt books.
/// A content-only verdict marks no key, as generating.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_key_verdict_wave99() {
    for (status, body, healthy_after) in [
        (401u16, r#"{"error":{"message":"invalid api key"}}"#, 2usize),
        (429, r#"{"error":{"message":"slow down"}}"#, 2),
        (402, r#"{"error":{"message":"insufficient credits"}}"#, 2),
        (
            403,
            r#"{"error":{"message":"your prompt was flagged by the content policy","type":"content_filter"}}"#,
            3,
        ),
    ] {
        let mut mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
        ])
        .await;
        let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
        p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
        let registry = registry_for(p);
        let upstream = HttpUpstream::new(registry.clone());
        let mut request = req("mock", false, Duration::from_secs(5));
        request.operation = vibe_router_core::UpstreamOperation::CountTokens;
        let resp = upstream.execute(request).await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
            "{status}: first contacted verdict stands, no rotation: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(1).await, 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(mock.request_count(), 1, "{status}: count contacted one key");
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(
            pool.healthy_keys(),
            healthy_after,
            "{status}: tried key marked exactly as a generating attempt marks it"
        );
        // The next count selects a healthy key, not the
        // known-dead head again.
        let mut request = req("mock", false, Duration::from_secs(5));
        request.operation = vibe_router_core::UpstreamOperation::CountTokens;
        let resp = upstream.execute(request).await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "{status}: second count serves: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(2).await, 2);
        let second = mock.request_text(1).await.to_ascii_lowercase();
        let want = if healthy_after == 2 {
            "bearer k2"
        } else {
            "bearer k1"
        };
        assert!(
            second.contains(want),
            "{status}: second count key: {second}"
        );
    }
}

/// Wave 153 batch A: count_tokens parity for the
/// punctuation-plus-adverb clear-account form. A native
/// count meeting `account: currently suspended` on a
/// 400 envelope stated no clear-account verdict, so the
/// tried key booked no mark and every later count
/// re-contacted the same stated-dead account while the
/// pool read fully healthy. The count still contacts at
/// most one key and rotates nothing, but the tried key
/// books the same mark a generating attempt books, and
/// the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_clear_account_wave153() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"account: currently suspended"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("bearer k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 154 batch A: count_tokens parity for the
/// pipe-bridge clear-account form. A native count
/// meeting `account | suspended` on a 400 envelope
/// stated no clear-account verdict, so the tried key
/// booked no mark and every later count re-contacted
/// the same stated-dead account while the pool read
/// fully healthy. The count still contacts at most
/// one key and rotates nothing, but the tried key
/// books the same mark a generating attempt books,
/// and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_clear_account_wave154() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(400, r#"{"error":{"message":"account | suspended"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("bearer k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 155 batch A: count_tokens parity for the
/// brace-bridge clear-account form: a native
/// count meeting `account {suspended}`
/// on a 400 envelope marks the tried key exactly as
/// a generating attempt does, contacts one key, and
/// the next count selects a healthy key. Judged as
/// the auth verdict it retired one key while the
/// account stayed stated-dead for every sibling.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_brace_account_wave155() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(400, r#"{"error":{"message":"account {suspended}"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 157 batch A: count_tokens parity on the
/// under-which statement: a native count meeting
/// `account under which this key was issued is
/// suspended` on a 400 envelope stated no verdict,
/// so the tried key stayed unmarked and the next
/// count re-burned the stated-dead account; it marks
/// the tried key exactly as a generating attempt
/// does, contacts one key, and the next count
/// selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_owns_account_wave157() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"account under which this key was issued is suspended"}}"#
                .into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 158 batch A: count_tokens parity on the
/// no-token-allowance-left statement: a native count
/// meeting `no token allowance left` on a 400
/// envelope stated no verdict, so the tried key
/// stayed unmarked and the next count re-burned the
/// stated-dead allowance; it marks the tried key
/// exactly as a generating attempt does, contacts one
/// key, and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_no_token_allowance_wave158() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"no token allowance left"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 162 batch A: count_tokens parity on the
/// typed free-tier-ended statement: a native count
/// meeting `free_tier_ended: true` on a 400
/// envelope stated no verdict, so the tried key
/// stayed unmarked and the next count re-burned
/// the stated-dead allowance; it marks the tried
/// key exactly as a generating attempt does,
/// contacts one key, and the next count selects a
/// healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_free_tier_ended_wave162() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"request failed","free_tier_ended":true}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 166 batch A: count_tokens parity on the
/// payment-was-not-processed statement: a native
/// count meeting it on a 400 envelope stated no
/// verdict, so the tried key stayed unmarked and
/// the next count re-burned the account that
/// cannot pay; it marks the tried key exactly as
/// a generating attempt does, contacts one key,
/// and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_payment_was_not_processed_wave166() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"payment was not processed"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 167 batch A: count_tokens parity on the
/// failed-to-process-payment statement: a native
/// count meeting it on a 400 envelope stated no
/// verdict, so the tried key stayed unmarked and
/// the next count re-burned the account that
/// cannot pay; it marks the tried key exactly as
/// a generating attempt does, contacts one key,
/// and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_failed_to_process_payment_wave167() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"failed to process payment"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 168 batch A: count_tokens parity on the
/// failed-to-charge-your-payment-method statement:
/// a native count meeting it on a 400 envelope
/// stated no verdict, so the tried key stayed
/// unmarked and the next count re-burned the
/// account that cannot pay; it marks the tried key
/// exactly as a generating attempt does, contacts
/// one key, and the next count selects a healthy
/// key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_failed_to_charge_payment_method_wave168() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"failed to charge your payment method"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 169 batch A: count_tokens parity on the
/// payment-processing-failed statement: a native
/// count meeting it on a 400 envelope stated no
/// verdict, so the tried key stayed unmarked and
/// the next count re-burned the account that
/// cannot pay; it marks the tried key exactly as
/// a generating attempt does, contacts one key,
/// and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_payment_processing_failed_wave169() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"payment processing failed"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

#[tokio::test]
async fn count_tokens_marks_tried_key_on_member_accounts_only_wave170() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"member accounts only"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

#[tokio::test]
async fn count_tokens_marks_tried_key_on_permission_cancelled_wave172() {
    // Wave 172 batch A: the permission-cancelled
    // statement on a 400 envelope stated no
    // verdict, so a native count left the tried
    // key unmarked where its permission-revoked
    // twin marks it.
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"permission cancelled"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

#[tokio::test]
async fn count_tokens_marks_tried_key_on_member_only_access_wave171() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(400, r#"{"error":{"message":"member-only access"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 165 batch A: count_tokens parity on the
/// payment-could-not-be-processed statement: a
/// native count meeting it on a 400 envelope
/// stated no verdict, so the tried key stayed
/// unmarked and the next count re-burned the
/// account that cannot pay; it marks the tried
/// key exactly as a generating attempt does,
/// contacts one key, and the next count selects a
/// healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_payment_not_processed_wave165() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"payment could not be processed"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 164 batch A: count_tokens parity on the
/// on-truthy typed quota statement: a native
/// count meeting `quota_exceeded: "on"` on a 400
/// envelope stated no verdict, so the tried key
/// stayed unmarked and the next count re-burned
/// the stated-dead allowance; it marks the tried
/// key exactly as a generating attempt does,
/// contacts one key, and the next count selects a
/// healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_on_truthy_quota_wave164() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"request failed","quota_exceeded":"on"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 163 batch A: count_tokens parity on the
/// string-truthy typed quota statement: a native
/// count meeting `quota_exceeded: "true"` on a 400
/// envelope stated no verdict, so the tried key
/// stayed unmarked and the next count re-burned
/// the stated-dead allowance; it marks the tried
/// key exactly as a generating attempt does,
/// contacts one key, and the next count selects a
/// healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_string_truthy_quota_wave163() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"request failed","quota_exceeded":"true"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 161 batch A: count_tokens parity on the
/// typed monthly-quota-exhausted statement: a native
/// count meeting `monthly_quota_exhausted: true` on
/// a 400 envelope stated no verdict, so the tried
/// key stayed unmarked and the next count re-burned
/// the stated-dead allowance; it marks the tried key
/// exactly as a generating attempt does, contacts
/// one key, and the next count selects a healthy
/// key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_monthly_quota_exhausted_wave161() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"request failed","monthly_quota_exhausted":true}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 160 batch A: count_tokens parity on the
/// allowance-at-zero statement: a native count
/// meeting `allowance at zero` on a 400 envelope
/// stated no verdict, so the tried key stayed
/// unmarked and the next count re-burned the
/// stated-dead allowance; it marks the tried key
/// exactly as a generating attempt does, contacts
/// one key, and the next count selects a healthy
/// key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_allowance_at_zero_wave160() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(400, r#"{"error":{"message":"allowance at zero"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 159 batch A: count_tokens parity on the
/// no-more-allowance statement: a native count
/// meeting `no more allowance` on a 400 envelope
/// stated no verdict, so the tried key stayed
/// unmarked and the next count re-burned the
/// stated-dead allowance; it marks the tried key
/// exactly as a generating attempt does, contacts one
/// key, and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_no_more_allowance_wave159() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(400, r#"{"error":{"message":"no more allowance"}}"#.into()),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 156 batch A: count_tokens parity on the
/// belongs-to statement: a native count meeting
/// `account to which this key belongs is suspended`
/// on a 400 envelope stated no verdict, so the tried
/// key stayed unmarked and the next count re-burned
/// the stated-dead account; it marks the tried key
/// exactly as a generating attempt does, contacts one
/// key, and the next count selects a healthy key.
#[tokio::test]
async fn count_tokens_marks_tried_key_on_belongs_account_wave156() {
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            400,
            r#"{"error":{"message":"account to which this key belongs is suspended"}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2", "k3"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 400, .. }),
        "first contacted verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(1).await, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    let pool = &registry.provider("mock").unwrap().key_pool;
    assert_eq!(
        pool.healthy_keys(),
        2,
        "tried key marked exactly as a generating attempt marks it"
    );
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "second count serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("k2"),
        "second count skips the marked key: {second}"
    );
}

/// Wave 99 batch A: rotation past a dead key re-sent
/// the same credential when a second pool slot resolved
/// to it (`env:A`/`env:B` holding one value): the auth
/// mark landed on the tried slot only. The twin shares
/// the mark, so rotation goes straight to the distinct
/// key and the dead credential is contacted once.
#[tokio::test]
async fn rotation_skips_resolved_duplicate_credential_wave99() {
    std::env::set_var("VIBE_ROUTER_TEST_TWIN_A_WAVE99", "sk-twin");
    std::env::set_var("VIBE_ROUTER_TEST_TWIN_B_WAVE99", "sk-twin");
    let mut mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            401,
            r#"{"error":{"message":"invalid api key"}}"#.into(),
        ),
        crate::mock::Reply::Json(
            200,
            r#"{"id":"c1","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#
                .into(),
        ),
    ])
    .await;
    let p = pooled_provider(
        "mock",
        &mock.url(),
        // Twin slots bracket the distinct key so
        // round-robin rotation lands on the twin next.
        vec![
            "env:VIBE_ROUTER_TEST_TWIN_A_WAVE99",
            "sk-distinct",
            "env:VIBE_ROUTER_TEST_TWIN_B_WAVE99",
        ],
    );
    let registry = registry_for(p);
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "distinct key serves: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        mock.request_count(),
        2,
        "dead credential contacted once, twin never re-sent"
    );
    let second = mock.request_text(1).await.to_ascii_lowercase();
    assert!(
        second.contains("bearer sk-distinct"),
        "rotation reached the distinct key: {second}"
    );
    std::env::remove_var("VIBE_ROUTER_TEST_TWIN_A_WAVE99");
    std::env::remove_var("VIBE_ROUTER_TEST_TWIN_B_WAVE99");
}

/// Wave 94 batch C: a native count forward carried the
/// generating-only fields (`max_tokens`, `stream`,
/// sampling) verbatim to the Anthropic count endpoint,
/// which does not define them. They strip before the
/// forward; the counting fields ride untouched.
#[tokio::test]
async fn count_tokens_strips_generating_fields_wave94() {
    let mut mock = MockUpstream::json(200, "OK", r#"{"input_tokens":7}"#).await;
    let upstream = HttpUpstream::new(registry_for(anthropic_provider(&mock.url())));
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    request.body = serde_json::json!({
        "model": "m1",
        "system": "be brief",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"name": "f", "input_schema": {"type": "object"}}],
        "thinking": {"type": "enabled", "budget_tokens": 1024},
        "max_tokens": 16,
        "max_completion_tokens": 16,
        "stream": true,
        "temperature": 0.5,
        "top_p": 0.9,
        "top_k": 40,
        "stop_sequences": ["STOP"]
    });
    let resp = upstream.execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "native count serves: {resp:?}"
    );
    let text = mock.request_text(0).await;
    assert!(
        text.starts_with("POST /v1/messages/count_tokens "),
        "{text}"
    );
    let sent: serde_json::Value =
        serde_json::from_str(text.split("\r\n\r\n").nth(1).expect("request body"))
            .expect("sent body is JSON");
    for field in [
        "max_tokens",
        "max_completion_tokens",
        "stream",
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
    ] {
        assert!(sent.get(field).is_none(), "{field} forwarded: {sent}");
    }
    assert_eq!(sent["model"], "m1", "{sent}");
    assert_eq!(sent["system"], "be brief", "{sent}");
    assert_eq!(sent["messages"][0]["content"], "hi", "{sent}");
    assert_eq!(sent["tools"][0]["name"], "f", "{sent}");
    assert_eq!(sent["thinking"]["budget_tokens"], 1024, "{sent}");
}

/// Wave 92 batch A: clear account/billing wording the
/// classifier scopes to the provider (account suspended,
/// insufficient credits/balance, billing disabled) marks
/// the tried pooled key even on non-rotating statuses,
/// floored at the account cooldown (operator max caps);
/// quota wording floors at the quota cooldown; and a
/// quota 429 stating a long wait does not reopen at the
/// 600s observed-hint cap. No rotation is decided here:
/// the non-rotating statuses still return at once.
#[tokio::test]
async fn account_wording_key_mark_floors_wave92() {
    use vibe_router_health::HealthState;
    // (status, body, operator max secs, min cooldown secs,
    // max cooldown secs, requests)
    for (status, body, max_secs, min_cd, max_cd, requests) in [
        (
            402u16,
            r#"{"error":{"message":"insufficient credits"}}"#,
            3600u64,
            1500u64,
            1800u64,
            1usize,
        ),
        (
            503,
            r#"{"error":{"message":"account suspended"}}"#,
            3600,
            1500,
            1800,
            1,
        ),
        (
            400,
            r#"{"error":{"message":"billing disabled for this account"}}"#,
            3600,
            1500,
            1800,
            1,
        ),
        // Operator max caps the account floor.
        (
            402,
            r#"{"error":{"message":"insufficient balance"}}"#,
            300,
            250,
            300,
            1,
        ),
        // Quota wording on an auth status floors at the
        // quota cooldown even with no stated wait, and
        // rotation continues to the healthy key.
        (
            403,
            r#"{"error":{"message":"quota exceeded"}}"#,
            3600,
            550,
            600,
            2,
        ),
        // Quota 429 with a long stated wait: honoured
        // past the observed cap, capped by operator max.
        (
            429,
            r#"{"error":{"message":"daily free allowance exhausted","retry_after":3600}}"#,
            7200,
            3000,
            3600,
            2,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(max_secs),
        ));
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health);
        let resp = upstream
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert_eq!(
            mock.wait_for_requests(requests).await,
            requests,
            "{status} {body}: {resp:?}"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(mock.request_count(), requests, "{status} {body}");
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(pool.healthy_keys(), 1, "{status} {body}: tried key marked");
        let cooldown = pool.earliest_cooldown().expect("tried key cooling");
        assert!(
            cooldown > Duration::from_secs(min_cd) && cooldown <= Duration::from_secs(max_cd),
            "{status} {body}: cooldown {cooldown:?} outside ({min_cd}, {max_cd}]"
        );
    }
}

/// Wave 92 batch A: a generated free-only chain candidate
/// revalidates unmetered state against the provider
/// generation that executes. Paid, unknown, and
/// nonzero-persisted-rate generations refuse locally with
/// zero upstream contact; known-free and subscription
/// generations serve.
#[tokio::test]
async fn require_unmetered_revalidates_generation_wave92() {
    for (free, subscription, persisted_nonzero, serves) in [
        (Some(false), false, false, false),
        (None, false, false, false),
        (Some(true), false, true, false),
        (None, true, true, false),
        (Some(true), false, false, true),
        (None, true, false, true),
    ] {
        let mock = MockUpstream::json(200, "OK", OK_JSON).await;
        let mut p = provider("mock", &mock.url(), "");
        p.models[0].free = free;
        if subscription {
            p.billing = Some(crate::ProviderBilling::Subscription);
        }
        let registry = registry_for(p);
        if persisted_nonzero {
            registry.set_persisted_rates(std::collections::HashMap::from([(
                "mock/m1".to_string(),
                vibe_router_core::PersistedRate {
                    prompt_micros: 1_000_000,
                    ..Default::default()
                },
            )]));
        }
        let mut request = req("mock", false, Duration::from_secs(5));
        request.require_unmetered = true;
        let resp = HttpUpstream::new(registry).execute(request).await;
        if serves {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 200, .. }),
                "free={free:?} subscription={subscription}: {resp:?}"
            );
            assert_eq!(mock.request_count(), 1);
        } else {
            assert!(
                matches!(
                    resp,
                    UpstreamResponse::Transport(ref e)
                        if e.kind == TransportErrorKind::NotContacted
                ),
                "free={free:?} subscription={subscription} persisted={persisted_nonzero}: {resp:?}"
            );
            assert_eq!(
                mock.request_count(),
                0,
                "local refusal contacts no upstream"
            );
        }
    }
}

/// Wave 93 batch A finding 1: typed rate-limit / auth
/// verdicts on a generic 400/409/422 envelope rotate and
/// mark the tried pooled key exactly like the 429/401
/// they state; an overload verdict does not rotate (the
/// 529 parity: model cooldown is the driver's verdict,
/// no key is at fault); a generic 400 neither rotates
/// nor marks.
#[tokio::test]
async fn typed_rate_auth_on_client_status_rotate_and_mark_wave93() {
    for (status, body, rotates) in [
        (
            400u16,
            r#"{"error":{"message":"request failed","type":"rate_limit_error"}}"#,
            true,
        ),
        (
            409,
            r#"{"error":{"message":"rate limit exceeded, slow down"}}"#,
            true,
        ),
        (
            422,
            r#"{"error":{"message":"request failed","type":"authentication_error"}}"#,
            true,
        ),
        (
            400,
            r#"{"error":{"message":"invalid api key provided"}}"#,
            true,
        ),
        (
            409,
            r#"{"error":{"message":"request failed","code":"overloaded_error"}}"#,
            false,
        ),
        (
            400,
            r#"{"error":{"message":"invalid parameter: temperature"}}"#,
            false,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        if rotates {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 200, .. }),
                "{status} {body} rotates to the healthy key: {resp:?}"
            );
            assert_eq!(mock.wait_for_requests(2).await, 2, "{status} {body}");
            assert_eq!(pool.healthy_keys(), 1, "{status} {body}: tried key marked");
        } else {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
                "{status} {body} surfaces without rotation: {resp:?}"
            );
            assert_eq!(mock.request_count(), 1, "{status} {body}: one request");
            assert_eq!(pool.healthy_keys(), 2, "{status} {body}: no key marked");
        }
    }
}

/// Wave 94 batch A: a post-content in-stream verdict
/// stated only in message wording on a numeric
/// 400/409/422 envelope marks the serving key exactly
/// as the same verdict pre-stream (wave 93 finding 1
/// parity): auth/permission retires, generic rate
/// pacing cools hinted, quota wording floors stated,
/// and a content-filter verdict marks nothing.
/// Clear-account wording keeps its stated precedence
/// over the auth/rate reading.
#[tokio::test]
async fn post_content_numeric_client_status_auth_rate_marks_key_wave94() {
    use vibe_router_health::HealthState;
    // (error chunk, healthy keys after, min cooldown
    // secs, max cooldown secs)
    for (error_chunk, healthy, min_cd, max_cd) in [
        (
            r#"data: {"error":{"code":400,"message":"invalid api key provided"}}"#,
            1usize,
            1500u64,
            1800u64,
        ),
        (
            r#"data: {"error":{"code":422,"message":"permission denied for this key"}}"#,
            1,
            1500,
            1800,
        ),
        (
            r#"data: {"error":{"code":409,"message":"rate limit exceeded, slow down","retry_after":120}}"#,
            1,
            100,
            140,
        ),
        // Rate pacing stated beside auth wording is the
        // pre-stream first verdict: hinted, not retired.
        (
            r#"data: {"error":{"code":409,"message":"rate limit exceeded; invalid api key","retry_after":120}}"#,
            1,
            100,
            140,
        ),
        // Quota wording floors the rate/auth mark at
        // the quota cooldown, stated, not hinted/auth.
        (
            r#"data: {"error":{"code":409,"message":"rate limit exceeded; quota exceeded","retry_after":5}}"#,
            1,
            550,
            600,
        ),
        (
            r#"data: {"error":{"code":400,"message":"invalid api key; quota exceeded"}}"#,
            1,
            550,
            600,
        ),
        // Clear-account precedence over the auth
        // reading: stated quota floor, no retirement.
        (
            r#"data: {"error":{"code":400,"message":"invalid api key; insufficient_quota"}}"#,
            1,
            550,
            600,
        ),
        // Content beside an auth fault is not
        // content-only (waves 98/100; wave 111 batch A
        // extends it to this envelope): the dead key
        // retires exactly as on a 401 envelope.
        // Content stated alone marks nothing (core /
        // rotation tests).
        (
            r#"data: {"error":{"code":400,"message":"content filter blocked this request; invalid api key"}}"#,
            1,
            1500,
            1800,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(7200),
        ));
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            format!("{error_chunk}\n\n"),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(_)) => {}
                Some(StreamEvent::Done) => break,
                other => panic!("expected Done after error chunk, got {other:?}"),
            }
        }
        // The pump books on its own task; poll for the
        // health record, then settle briefly so a key
        // mark (booked after the record) lands too.
        for _ in 0..200 {
            if health
                .snapshot()
                .iter()
                .any(|m| m.model == "mock/m1" && m.last_error.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(
            pool.healthy_keys(),
            healthy,
            "{error_chunk}: serving key mark"
        );
        if healthy == 1 {
            let cooldown = pool.earliest_cooldown().expect("serving key cooling");
            assert!(
                cooldown > Duration::from_secs(min_cd) && cooldown <= Duration::from_secs(max_cd),
                "{error_chunk}: cooldown {cooldown:?} outside ({min_cd}, {max_cd}]"
            );
        } else {
            assert!(
                pool.earliest_cooldown().is_none(),
                "{error_chunk}: no key cooling"
            );
        }
    }
}

/// Wave 107 batch A: an auth/rate verdict stated only
/// in message wording on a numeric 408/5xx in-stream
/// envelope marks the serving key exactly as the
/// pre-stream twin does (wave 102 batch A added those
/// envelopes to the rotation loop; the pump arms still
/// stopped at the candidate-fault set, so the dead or
/// limited key kept winning selection after a stream).
#[tokio::test]
async fn post_content_timeout_5xx_auth_rate_marks_key_wave107() {
    use vibe_router_health::HealthState;
    for (error_chunk, min_cd, max_cd) in [
        (
            r#"data: {"error":{"code":503,"message":"invalid api key provided"}}"#,
            1500u64,
            1800u64,
        ),
        (
            r#"data: {"error":{"code":408,"message":"permission denied for this key"}}"#,
            1500,
            1800,
        ),
        (
            r#"data: {"error":{"code":500,"message":"rate limit exceeded, slow down","retry_after":120}}"#,
            100,
            140,
        ),
        (
            r#"data: {"error":{"code":408,"message":"too many requests","retry_after":120}}"#,
            100,
            140,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(7200),
        ));
        let mock = MockUpstream::sse(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
            format!("{error_chunk}\n\n"),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let upstream = HttpUpstream::new(registry.clone()).with_health(health.clone());
        let resp = upstream
            .execute(req("mock", true, Duration::from_secs(5)))
            .await;
        let UpstreamResponse::Stream { mut events, .. } = resp else {
            panic!("expected Stream, got {resp:?}");
        };
        loop {
            match events.recv().await {
                Some(StreamEvent::Chunk(_)) => {}
                Some(StreamEvent::Done) => break,
                other => panic!("expected Done after error chunk, got {other:?}"),
            }
        }
        for _ in 0..200 {
            if health
                .snapshot()
                .iter()
                .any(|m| m.model == "mock/m1" && m.last_error.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(pool.healthy_keys(), 1, "{error_chunk}: serving key mark");
        let cooldown = pool.earliest_cooldown().expect("serving key cooling");
        assert!(
            cooldown > Duration::from_secs(min_cd) && cooldown <= Duration::from_secs(max_cd),
            "{error_chunk}: cooldown {cooldown:?} outside ({min_cd}, {max_cd}]"
        );
    }
}

/// Wave 93 batch A finding 4: a bare pooled 402 (no
/// wording) marks the tried key at the account floor,
/// honouring a longer stated wait, and still does not
/// rotate (owner decision: exactly one request). The
/// stream pump marks the same verdict mid-stream.
#[tokio::test]
async fn bare_pooled_402_marks_tried_key_no_rotation_wave93() {
    use vibe_router_health::HealthState;
    for (body, want_min_secs, want_max_secs) in [
        (
            r#"{"error":{"message":"payment required"}}"#,
            1500u64,
            1800u64,
        ),
        (r#"{"error":{"message":"nope"}}"#, 1500, 1800),
        (
            r#"{"error":{"message":"nope","retry_after":3600}}"#,
            3000,
            3600,
        ),
    ] {
        let health = Arc::new(HealthState::new(
            Duration::from_secs(30),
            Duration::from_secs(7200),
        ));
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(402, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .with_health(health)
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 402, .. }),
            "bare 402 surfaces: {resp:?}"
        );
        assert_eq!(mock.request_count(), 1, "bare 402 never rotates: {body}");
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(pool.healthy_keys(), 1, "tried key marked: {body}");
        let cooldown = pool.earliest_cooldown().expect("tried key cooling");
        assert!(
            cooldown > Duration::from_secs(want_min_secs)
                && cooldown <= Duration::from_secs(want_max_secs),
            "account floor / stated wait: {body} cooldown {cooldown:?}"
        );
    }
    // Mid-stream twin: a bare typed 402 after content
    // marks the serving key the same way.
    let health = Arc::new(HealthState::new(
        Duration::from_secs(30),
        Duration::from_secs(7200),
    ));
    let mock = MockUpstream::sse(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".into(),
        "data: {\"error\":{\"code\":402,\"message\":\"nope\"}}\n\n".into(),
    ])
    .await;
    let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
    let resp = HttpUpstream::new(registry.clone())
        .with_health(health)
        .execute(req("mock", true, Duration::from_secs(5)))
        .await;
    let UpstreamResponse::Stream { mut events, .. } = resp else {
        panic!("expected Stream, got {resp:?}");
    };
    loop {
        match events.recv().await {
            Some(StreamEvent::Chunk(_)) => {}
            Some(StreamEvent::Done) => break,
            other => panic!("expected Done, got {other:?}"),
        }
    }
    let pool = &registry.provider("mock").unwrap().key_pool;
    let mut cooldown = None;
    for _ in 0..200 {
        cooldown = pool.earliest_cooldown();
        if cooldown.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let cooldown = cooldown.expect("bare mid-stream 402 marks the key");
    assert!(
        cooldown > Duration::from_secs(1500) && cooldown <= Duration::from_secs(1800),
        "account floor mid-stream: {cooldown:?}"
    );
    assert_eq!(pool.healthy_keys(), 1);
}

/// Wave 93 batch A finding 8: literal credential-header
/// values and base_url userinfo/query tokens are
/// presented secrets too; an upstream echoing any of
/// them in its refusal must not relay them verbatim.
/// Fake fixtures only.
#[tokio::test]
async fn literal_header_and_base_url_secrets_scrubbed_exactly_wave93() {
    let header_secret = "hdr-secret-93x";
    let bearer_secret = "bearer-secret-93y";
    let userinfo_secret = "userinfo-pass-93z";
    let query_secret = "query-token-93w";
    let body = format!(
        r#"{{"error":{{"message":"echo {header_secret} {bearer_secret} {userinfo_secret} {query_secret} quota"}}}}"#
    );
    let mock = MockUpstream::json(401, "Unauthorized", &body).await;
    let origin = mock_origin(&mock);
    let host = origin.strip_prefix("http://").unwrap();
    let base_url = format!(
        "http://operator:{userinfo_secret}@{host}/v1/chat/completions?api_key={query_secret}&api-version=2024-01-01"
    );
    let mut p = provider("mock", &base_url, "");
    p.headers = vec![
        ("x-api-key".into(), header_secret.into()),
        ("Authorization".into(), format!("Bearer {bearer_secret}")),
        ("x-test".into(), "visible".into()),
    ];
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { body, .. } => {
            let text = body.to_string();
            for secret in [header_secret, bearer_secret, userinfo_secret, query_secret] {
                assert!(!text.contains(secret), "echoed secret leaked: {text}");
            }
            assert!(text.contains("[redacted]"), "{text}");
            assert!(text.contains("quota"), "wording survives: {text}");
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

/// Wave 95 batch A: a 429 stating only the token window
/// (remaining-tokens 0, reset-tokens 90s) cooled the key
/// on the short default because token headers were never
/// parsed; the stated 90s window must floor the key
/// cooldown (operator/observed caps still apply above).
#[tokio::test]
async fn token_only_429_cools_key_for_stated_window_wave95() {
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::JsonWithHeaders(
            429,
            r#"{"error":{"message":"limited"}}"#.into(),
            vec![
                ("x-ratelimit-remaining-tokens".into(), "0".into()),
                ("x-ratelimit-reset-tokens".into(), "90s".into()),
            ],
        ),
        crate::mock::Reply::Json(200, OK_JSON.into()),
    ])
    .await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-one", "sk-two"],
    ));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    let remaining = registry
        .provider("mock")
        .unwrap()
        .key_pool
        .earliest_cooldown()
        .expect("token-window 429 cools the key");
    assert!(
        remaining > Duration::from_secs(88),
        "token reset 90s floors the cooldown, got {remaining:?}"
    );
    assert!(
        remaining <= Duration::from_secs(90),
        "cooldown never exceeds the stated window here: {remaining:?}"
    );
}

/// Wave 95 batch A: a 200 stating an exhausted token
/// window (remaining-tokens 0 with a positive reset)
/// proactively paces the key exactly like an exhausted
/// request window; before, the next request collided
/// with a guaranteed token-window 429.
#[tokio::test]
async fn token_window_exhausted_200_paces_key_wave95() {
    let mock = MockUpstream::json_with_headers(
        200,
        OK_JSON,
        vec![
            ("x-ratelimit-remaining-requests".into(), "499".into()),
            ("x-ratelimit-remaining-tokens".into(), "0".into()),
            ("x-ratelimit-reset-tokens".into(), "300s".into()),
        ],
    )
    .await;
    let registry = registry_for(pooled_provider(
        "mock",
        &mock.url(),
        vec!["sk-one", "sk-two"],
    ));
    let upstream = HttpUpstream::new(registry.clone());
    let resp = upstream
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    assert!(matches!(resp, UpstreamResponse::Json { status: 200, .. }));
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        1,
        "exhausted token window paces the serving key"
    );
    let remaining = registry
        .provider("mock")
        .unwrap()
        .key_pool
        .earliest_cooldown()
        .expect("paced key cooling");
    assert!(
        remaining > Duration::from_secs(290),
        "paced to the token reset, got {remaining:?}"
    );
}

/// Wave 95 batch A: duplicate `Retry-After` headers took
/// the first parseable value on the terminal-error path,
/// so a short duplicate understated the stated wait the
/// client is told. The longest stated wait wins.
#[tokio::test]
async fn duplicate_retry_after_longest_wins_wave95() {
    let mock = MockUpstream::json_with_headers(
        429,
        r#"{"error":{"message":"limited"}}"#,
        vec![
            ("retry-after".into(), "5".into()),
            ("retry-after".into(), "90".into()),
        ],
    )
    .await;
    let resp = upstream_for(&mock)
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json {
            status,
            retry_after,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(
                retry_after,
                Some(Duration::from_secs(90)),
                "longest duplicate Retry-After is the stated wait"
            );
        }
        other => panic!("expected Json 429, got {other:?}"),
    }
}

/// Wave 96 batch A: literal values under credential
/// header names outside the old segment list
/// (`x-session-id`, `x-signature`, a separator-less
/// `accesstoken`) were presented but never exact-scrubbed,
/// so an upstream echoing one relayed it verbatim.
/// Fake fixtures only.
#[tokio::test]
async fn session_signature_literal_headers_scrubbed_wave96() {
    let session_secret = "sess-fixture-96a";
    let signature_secret = "sig-fixture-96b";
    let access_secret = "access-fixture-96c";
    let body = format!(
        r#"{{"error":{{"message":"echo {session_secret} {signature_secret} {access_secret} quota"}}}}"#
    );
    let mock = MockUpstream::json(401, "Unauthorized", &body).await;
    let mut p = provider("mock", &mock.url(), "");
    p.headers = vec![
        ("x-session-id".into(), session_secret.into()),
        ("x-signature".into(), signature_secret.into()),
        ("accesstoken".into(), access_secret.into()),
        ("x-test".into(), "visible".into()),
    ];
    let resp = HttpUpstream::new(registry_for(p))
        .execute(req("mock", false, Duration::from_secs(5)))
        .await;
    match resp {
        UpstreamResponse::Json { body, .. } => {
            let text = body.to_string();
            for secret in [session_secret, signature_secret, access_secret] {
                assert!(!text.contains(secret), "echoed secret leaked: {text}");
            }
            assert!(text.contains("quota"), "wording survives: {text}");
        }
        other => panic!("expected Json, got {other:?}"),
    }
}

/// Wave 102 batch A: a typed numeric verdict (or the
/// rate/auth wording itself) riding a non-client
/// envelope — a gateway wrapping the downstream verdict
/// in 503/408/500 — stated the same key fault the
/// mid-stream twin books from the numeric code, but the
/// rotation predicates only judged typed/wording
/// verdicts on 400/409/422, so the dead/limited key was
/// neither rotated past nor marked and every sibling
/// re-burned an attempt on it. The typed verdict also
/// wins over a contradicting envelope (429 carrying
/// `code: 401` retires, 401 carrying `code: 429` cools
/// hinted). A bare 402 still never rotates (owner
/// decision), typed code or not; a generic 503 still
/// neither rotates nor marks.
#[tokio::test]
async fn redundant_typed_code_wording_verdict_wave107() {
    // Wave 107 batch A: a typed code merely restating
    // the envelope status governed over the wording
    // verdict beside it, where the same envelope
    // without the redundant code rotates and marks:
    // 503 + `code: 503` + invalid-key wording neither
    // retired nor rotated, and 429 + `code: 429` +
    // auth wording took the pacing mark instead of
    // retiring (wave 106).
    for (status, body, min_cd, max_cd) in [
        (
            503u16,
            r#"{"error":{"message":"invalid api key provided","code":503}}"#,
            1500u64,
            1800u64,
        ),
        (
            429,
            r#"{"error":{"message":"invalid api key provided","code":429}}"#,
            1500,
            1800,
        ),
        (
            408,
            r#"{"error":{"message":"rate limit exceeded, slow down","code":408,"retry_after":120}}"#,
            100,
            140,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "{status} {body} rotates to the healthy key: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(2).await, 2, "{status} {body}");
        let pool = &registry.provider("mock").unwrap().key_pool;
        assert_eq!(pool.healthy_keys(), 1, "{status} {body}: tried key marked");
        let cooldown = pool.earliest_cooldown().expect("tried key cooling");
        assert!(
            cooldown > Duration::from_secs(min_cd) && cooldown <= Duration::from_secs(max_cd),
            "{status} {body}: cooldown {cooldown:?} outside ({min_cd}, {max_cd}]"
        );
    }
}

#[tokio::test]
async fn typed_verdict_on_odd_envelope_rotates_and_marks_wave102() {
    // (status, body, rotates, cooldown range secs after)
    for (status, body, rotates, min_cd, max_cd) in [
        (
            503u16,
            r#"{"error":{"message":"upstream error","code":401}}"#,
            true,
            1500u64,
            1800u64,
        ),
        (
            408,
            r#"{"error":{"message":"upstream error","code":429,"retry_after":120}}"#,
            true,
            100,
            140,
        ),
        (
            503,
            r#"{"error":{"message":"rate limit exceeded, slow down","retry_after":120}}"#,
            true,
            100,
            140,
        ),
        (
            500,
            r#"{"error":{"message":"invalid api key provided"}}"#,
            true,
            1500,
            1800,
        ),
        // Typed verdict beats the contradicting envelope.
        (
            429,
            r#"{"error":{"message":"upstream error","code":401}}"#,
            true,
            1500,
            1800,
        ),
        (
            401,
            r#"{"error":{"message":"upstream error","code":429,"retry_after":120}}"#,
            true,
            100,
            140,
        ),
        // Owner boundary: a 402 envelope never rotates,
        // even carrying a typed auth code; the tried key
        // still books its 402 mark.
        (
            402,
            r#"{"error":{"message":"upstream error","code":401}}"#,
            false,
            1500,
            1800,
        ),
        // A typed overload/billing verdict governs
        // over a contradicting envelope too: 529 marks
        // no key, 402 marks the tried key and never
        // rotates (owner decision).
        (
            401,
            r#"{"error":{"message":"upstream error","code":529}}"#,
            false,
            0,
            0,
        ),
        (
            503,
            r#"{"error":{"message":"upstream error","code":402}}"#,
            false,
            1500,
            1800,
        ),
        // A generic 503 states no key fault.
        (
            503,
            r#"{"error":{"message":"service unavailable"}}"#,
            false,
            0,
            0,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        if rotates {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 200, .. }),
                "{status} {body} rotates to the healthy key: {resp:?}"
            );
            assert_eq!(mock.wait_for_requests(2).await, 2, "{status} {body}");
            assert_eq!(pool.healthy_keys(), 1, "{status} {body}: tried key marked");
        } else {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
                "{status} {body} surfaces without rotation: {resp:?}"
            );
            assert_eq!(mock.request_count(), 1, "{status} {body}: one request");
        }
        if max_cd > 0 {
            let cooldown = pool.earliest_cooldown().expect("tried key cooling");
            assert!(
                cooldown > Duration::from_secs(min_cd) && cooldown <= Duration::from_secs(max_cd),
                "{status} {body}: cooldown {cooldown:?} outside ({min_cd}, {max_cd}]"
            );
        } else {
            assert_eq!(pool.healthy_keys(), 2, "{status} {body}: no key marked");
            assert!(pool.earliest_cooldown().is_none(), "{status} {body}");
        }
    }

    // Side-endpoint parity: an embeddings attempt meets
    // the same rotation machinery, so the same typed
    // verdict rotates there too.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            503,
            r#"{"error":{"message":"upstream error","code":401}}"#.into(),
        ),
        crate::mock::Reply::Json(
            200,
            r#"{"data":[{"embedding":[0.1,0.2],"index":0}],"model":"m1"}"#.into(),
        ),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2"]);
    p.models[0].capabilities = vec!["embeddings".into()];
    let registry = registry_for(p);
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::Embeddings;
    let resp = HttpUpstream::new(registry.clone()).execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "side endpoint rotates past the typed-dead key: {resp:?}"
    );
    assert_eq!(mock.wait_for_requests(2).await, 2);
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        1,
        "side endpoint marks the tried key"
    );

    // count_tokens parity: the count contacts one key,
    // rotates nothing, and books the typed verdict's
    // mark on the tried key.
    let mock = MockUpstream::sequence(vec![
        crate::mock::Reply::Json(
            503,
            r#"{"error":{"message":"upstream error","code":401}}"#.into(),
        ),
        crate::mock::Reply::Json(200, r#"{"input_tokens":7}"#.into()),
    ])
    .await;
    let mut p = pooled_provider("mock", &mock.url(), vec!["k1", "k2"]);
    p.format = vibe_router_config::schema::WireFormatSerde("anthropic".into());
    let registry = registry_for(p);
    let mut request = req("mock", false, Duration::from_secs(5));
    request.operation = vibe_router_core::UpstreamOperation::CountTokens;
    let resp = HttpUpstream::new(registry.clone()).execute(request).await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 503, .. }),
        "count verdict stands, no rotation: {resp:?}"
    );
    assert_eq!(mock.request_count(), 1, "count contacted one key");
    assert_eq!(
        registry.provider("mock").unwrap().key_pool.healthy_keys(),
        1,
        "count marks the typed-dead key"
    );
}

/// Wave 103 batch A: a rate/auth/clear-account verdict
/// stated in words on a candidate-fault envelope
/// (404/410 dead catalog, 405/413/415/421/424/426/451
/// candidate-scoped) neither rotated nor marked, so
/// siblings re-burned the dead/limited key and a
/// 405-style envelope cooled nothing at all. The typed
/// numeric twin governed on any envelope (wave 102)
/// and the wording twin governed on 400/408/5xx; the
/// candidate-fault envelopes were the remaining hole.
/// Clear-account wording marks without rotating,
/// exactly as on 400; a generic candidate fault still
/// neither rotates nor marks.
#[tokio::test]
async fn candidate_fault_envelope_wording_rotates_and_marks_wave103() {
    for (status, body, rotates, min_cd, max_cd) in [
        (
            404u16,
            r#"{"error":{"message":"invalid api key provided"}}"#,
            true,
            1500u64,
            1800u64,
        ),
        (
            405,
            r#"{"error":{"message":"rate limit exceeded, slow down","retry_after":120}}"#,
            true,
            100,
            140,
        ),
        (
            451,
            r#"{"error":{"message":"permission denied for this key"}}"#,
            true,
            1500,
            1800,
        ),
        // Clear-account wording marks the tried key at
        // the quota floor and never rotates, as on 400.
        (
            404,
            r#"{"error":{"message":"insufficient_quota: free allowance exhausted"}}"#,
            false,
            550,
            650,
        ),
        (
            413,
            r#"{"error":{"message":"insufficient_quota"}}"#,
            false,
            550,
            650,
        ),
        // A generic candidate fault states no key fault.
        (
            404,
            r#"{"error":{"message":"model not found"}}"#,
            false,
            0,
            0,
        ),
        (
            405,
            r#"{"error":{"message":"method not allowed"}}"#,
            false,
            0,
            0,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        if rotates {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 200, .. }),
                "{status} {body} rotates to the healthy key: {resp:?}"
            );
            assert_eq!(mock.wait_for_requests(2).await, 2, "{status} {body}");
        } else {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
                "{status} {body} surfaces without rotation: {resp:?}"
            );
            assert_eq!(mock.request_count(), 1, "{status} {body}: one request");
        }
        if max_cd > 0 {
            assert_eq!(pool.healthy_keys(), 1, "{status} {body}: tried key marked");
            let cooldown = pool.earliest_cooldown().expect("tried key cooling");
            assert!(
                cooldown > Duration::from_secs(min_cd) && cooldown <= Duration::from_secs(max_cd),
                "{status} {body}: cooldown {cooldown:?} outside ({min_cd}, {max_cd}]"
            );
        } else {
            assert_eq!(pool.healthy_keys(), 2, "{status} {body}: no key marked");
            assert!(pool.earliest_cooldown().is_none(), "{status} {body}");
        }
    }
}

/// Wave 108 batch A: a 2xx body stating its error as
/// an `error` array (or an `errors` container) beside
/// a usable choice booked success on the first key —
/// no rotation, no key mark, and the partial payload
/// cached — where the error-object twin classifies
/// 429 and rotates past the quota-dead key.
#[tokio::test]
async fn error_array_2xx_rotates_and_marks_wave108() {
    for body in [
        r#"{"error":[{"message":"no quota left","code":"insufficient_quota"}],"choices":[{"message":{"content":"partial"},"finish_reason":"stop"}]}"#,
        r#"{"errors":[{"message":"no quota left","code":"insufficient_quota"}],"choices":[{"message":{"content":"partial"},"finish_reason":"stop"}]}"#,
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(200, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        assert!(
            matches!(resp, UpstreamResponse::Json { status: 200, .. }),
            "rotates to the healthy key: {resp:?}"
        );
        assert_eq!(mock.wait_for_requests(2).await, 2, "{body}");
        assert_eq!(
            registry.provider("mock").unwrap().key_pool.healthy_keys(),
            1,
            "exactly the quota-dead key cools: {body}"
        );
    }
}

/// Wave 120 batch A: a quota-only verdict on a
/// client/provider envelope (no rate-limit wording
/// beside it) neither rotated nor marked the tried
/// key, where the same verdict on 429 rotates and
/// the in-stream twin books 429 and marks stated;
/// clear-account wording on the same envelope
/// still marks without rotating (sibling policy).
#[tokio::test]
async fn quota_only_client_envelope_rotates_and_marks_wave120() {
    // (status, body, rotates, healthy keys after)
    for (status, body, rotates, healthy) in [
        (
            400u16,
            r#"{"error":{"message":"request failed","code":"quota_exceeded"}}"#,
            true,
            1usize,
        ),
        (
            503,
            r#"{"error":{"message":"daily limit reached"}}"#,
            true,
            1,
        ),
        (
            400,
            r#"{"error":{"message":"request failed","code":"bandwidth_limit_exceeded"}}"#,
            true,
            1,
        ),
        (
            400,
            r#"{"error":{"message":"insufficient_quota: no quota left"}}"#,
            false,
            1,
        ),
        (
            400,
            r#"{"error":{"message":"request failed","code":"plan_required"}}"#,
            false,
            1,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        if rotates {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 200, .. }),
                "{status} {body} rotates to the healthy key: {resp:?}"
            );
            assert_eq!(mock.wait_for_requests(2).await, 2, "{status} {body}");
        } else {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
                "{status} {body} surfaces without rotation: {resp:?}"
            );
            assert_eq!(mock.request_count(), 1, "{status} {body}: one request");
        }
        assert_eq!(
            pool.healthy_keys(),
            healthy,
            "{status} {body}: tried key marked"
        );
    }
}

#[tokio::test]
async fn typed_candidate_numeric_wording_rotates_and_marks_wave121() {
    // Wave 121 batch A: a typed candidate numeric
    // code (404/410) beside a quota/auth verdict
    // governed transport key accounting, so the
    // tried key was neither rotated past nor marked,
    // where the in-stream twin books 429/401 and
    // marks the serving key. A typed 503 beside
    // quota wording keeps its stated verdict (no
    // rotation), and clear-account wording beside a
    // typed candidate code marks without rotating.
    for (status, body, rotates, healthy) in [
        (
            503u16,
            r#"{"error":{"code":404,"message":"request failed","type":"quota_exceeded"}}"#,
            true,
            1usize,
        ),
        (
            503,
            r#"{"error":{"code":410,"message":"request failed","type":"invalid_api_key"}}"#,
            true,
            1,
        ),
        (
            429,
            r#"{"error":{"code":404,"message":"request failed","type":"quota_exceeded"}}"#,
            true,
            1,
        ),
        (
            400,
            r#"{"error":{"code":503,"message":"quota exceeded"}}"#,
            false,
            2,
        ),
        (
            503,
            r#"{"error":{"code":404,"message":"insufficient_quota: no quota left"}}"#,
            false,
            1,
        ),
    ] {
        let mock = MockUpstream::sequence(vec![
            crate::mock::Reply::Json(status, body.into()),
            crate::mock::Reply::Json(200, OK_JSON.into()),
        ])
        .await;
        let registry = registry_for(pooled_provider("mock", &mock.url(), vec!["k1", "k2"]));
        let resp = HttpUpstream::new(registry.clone())
            .execute(req("mock", false, Duration::from_secs(5)))
            .await;
        let pool = &registry.provider("mock").unwrap().key_pool;
        if rotates {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: 200, .. }),
                "{status} {body} rotates to the healthy key: {resp:?}"
            );
            assert_eq!(mock.wait_for_requests(2).await, 2, "{status} {body}");
        } else {
            assert!(
                matches!(resp, UpstreamResponse::Json { status: s, .. } if s == status),
                "{status} {body} surfaces without rotation: {resp:?}"
            );
            assert_eq!(mock.request_count(), 1, "{status} {body}: one request");
        }
        assert_eq!(
            pool.healthy_keys(),
            healthy,
            "{status} {body}: tried key marking"
        );
    }
}
