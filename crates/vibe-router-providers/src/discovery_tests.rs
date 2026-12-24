//! Hermetic tests for Vibe Local node discovery: an ephemeral loopback UDP
//! responder plus the mock HTTP upstream stand in for real PC/LAN nodes. No
//! broadcast address is touched and no fixed port is bound.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::Duration;

use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use vibe_router_config::AppConfig;
use vibe_router_core::{
    Auth, KeyPool, KeySelectionStrategy, ModelSpec, SecretRef, Transport, WireFormat,
};

use crate::discovery::{discover, reconcile, DiscoveredNode, DiscoveryConfig};
use crate::mock::MockUpstream;
use crate::pool::ProviderKeyPool;
use crate::{ConfigProvider, Registry};

const MODELS_JSON: &str = r#"{"data":[{"id":"local-llama"},{"id":"local-embed"}]}"#;

fn base_of(mock: &MockUpstream) -> String {
    mock.url()
        .trim_end_matches("/v1/chat/completions")
        .to_string()
}

/// A one-shot UDP responder: answers the first probe with `reply` (the node's
/// base URL), exactly as a Vibe Local node would.
async fn udp_responder(reply: String) -> (SocketAddr, JoinHandle<()>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind udp");
    let addr = sock.local_addr().expect("udp addr");
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        if let Ok((_n, peer)) = sock.recv_from(&mut buf).await {
            let _ = sock.send_to(reply.as_bytes(), peer).await;
        }
    });
    (addr, handle)
}

fn cfg_with(udp_targets: Vec<SocketAddr>, http_fallbacks: Vec<String>) -> DiscoveryConfig {
    DiscoveryConfig {
        udp_targets,
        http_fallbacks,
        recv_window: Duration::from_millis(500),
        http_timeout: Duration::from_secs(2),
        // An unset, test-specific name so no real credential is read.
        token_env: "VIBE_LOCAL_TOKEN_UNSET_TEST".to_string(),
    }
}

#[tokio::test]
async fn udp_probe_discovers_node_and_ingests_models() {
    let mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let base = base_of(&mock);
    let (addr, responder) = udp_responder(base.clone()).await;

    let cfg = cfg_with(vec![addr], vec![]);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    responder.abort();

    assert_eq!(nodes.len(), 1, "exactly one node should answer the probe");
    let node = &nodes[0];
    assert_eq!(node.base_url, base);
    // Non-default (ephemeral) port is part of the id.
    let port = base.rsplit(':').next().unwrap();
    assert_eq!(node.provider_id, format!("vibe-local-127-0-0-1-{port}"));
    let ids: Vec<&str> = node.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["local-llama", "local-embed"]);
}

#[tokio::test]
async fn http_fallback_discovers_when_udp_is_silent() {
    let mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let base = base_of(&mock);

    // No UDP targets at all: the HTTP fallback alone must find the node, the
    // path taken when a host firewall drops UDP broadcasts.
    let cfg = cfg_with(vec![], vec![base.clone()]);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;

    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].base_url, base);
    assert_eq!(nodes[0].models.len(), 2);
}

#[tokio::test]
async fn same_node_two_base_spellings_registers_once() {
    // Wave 66 audit: `127.1` and `127.0.0.1` are the same
    // node; string dedupe fetched both spellings and the
    // raw-string provider id differed, so one node
    // registered twice with its models duplicated.
    let mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let base = base_of(&mock);
    let port = base.rsplit(':').next().unwrap();
    let shorthand = format!("http://127.1:{port}");
    let cfg = cfg_with(vec![], vec![base.clone(), shorthand]);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    assert_eq!(nodes.len(), 1, "one node, one registration: {nodes:?}");
    assert_eq!(nodes[0].base_url, base);
    assert_eq!(nodes[0].provider_id, format!("vibe-local-127-0-0-1-{port}"));
}

#[tokio::test]
async fn offline_fallback_is_skipped() {
    // Nothing is listening on this ephemeral port: bind then drop to reserve a
    // dead address, so the HTTP probe must fail and yield no node.
    let probe = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let dead = probe.local_addr().expect("addr");
    drop(probe);
    let base = format!("http://{dead}");

    let cfg = cfg_with(vec![], vec![base]);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    assert!(
        nodes.is_empty(),
        "a non-responding endpoint is not registered"
    );
}

#[tokio::test]
async fn token_headers_attach_to_probe_and_registry() {
    // A unique env var isolates this test's credential from the real
    // VIBE_LOCAL_TOKEN and from every other test running in parallel.
    let token_env = "VIBE_LOCAL_TOKEN_DISC_HEADERS_TEST";
    std::env::set_var(token_env, "node-secret-abc");

    let mut mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let base = base_of(&mock);
    let mut cfg = cfg_with(vec![], vec![base.clone()]);
    cfg.token_env = token_env.to_string();

    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    assert_eq!(nodes.len(), 1);

    let wire = mock.request_text(0).await.to_lowercase();
    assert!(
        wire.contains("authorization: bearer node-secret-abc"),
        "probe must carry the bearer token: {wire}"
    );
    assert!(
        wire.contains("x-vibe-local-token: node-secret-abc"),
        "probe must carry the local-token header: {wire}"
    );

    // Reconcile must reference the env var, never the literal secret.
    let registry = Registry::from_config(&AppConfig::minimal());
    let mut tracked = HashSet::new();
    reconcile(&registry, &nodes, &mut tracked, token_env);
    let provider = registry
        .provider(&nodes[0].provider_id)
        .expect("registered");
    match &provider.auth {
        Auth::Bearer { key_pool } => {
            assert_eq!(key_pool.keys, vec![SecretRef::Env(token_env.to_string())]);
        }
        other => panic!("expected bearer env auth, got {other:?}"),
    }
    assert!(provider
        .transport
        .headers
        .contains(&("X-Vibe-Local-Token".to_string(), format!("env:{token_env}"))));
    assert!(
        !format!("{:?}", provider.transport.headers).contains("node-secret-abc"),
        "no literal credential may be stored in the registry"
    );

    std::env::remove_var(token_env);
}

#[tokio::test]
async fn token_never_registers_on_a_lan_node() {
    // Wave 37 audit: a UDP reply is unauthenticated, so the
    // shared token must not ride to a LAN claim — not on the
    // probe (loopback-gated in `fetch_node`) and not in the
    // registration routed requests use. The loopback node
    // still authenticates.
    let token_env = "VIBE_LOCAL_TOKEN_LAN_TEST";
    std::env::set_var(token_env, "node-secret-lan");
    let registry = Registry::from_config(&AppConfig::minimal());
    let node = |id: &str, base: &str| DiscoveredNode {
        provider_id: id.to_string(),
        base_url: base.to_string(),
        models: vec![],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[
            node("vibe-local-192-168-1-50", "http://192.168.1.50:20129"),
            node("vibe-local", "http://127.0.0.1:20129"),
        ],
        &mut tracked,
        token_env,
    );
    let lan = registry
        .provider("vibe-local-192-168-1-50")
        .expect("lan registered");
    assert!(
        matches!(lan.auth, Auth::None),
        "LAN node carries no token auth: {:?}",
        lan.auth
    );
    assert!(
        lan.transport.headers.is_empty(),
        "LAN node carries no token header: {:?}",
        lan.transport.headers
    );
    let local = registry
        .provider("vibe-local")
        .expect("loopback registered");
    assert!(
        matches!(local.auth, Auth::Bearer { .. }),
        "loopback node still authenticates"
    );
    std::env::remove_var(token_env);
}

#[tokio::test]
async fn reconcile_registers_passthrough_openai_provider() {
    let registry = Registry::from_config(&AppConfig::minimal());
    let node = DiscoveredNode {
        provider_id: "vibe-local".to_string(),
        base_url: "http://127.0.0.1:20129".to_string(),
        models: vec![ModelSpec {
            id: "local-llama".to_string(),
            name: None,
            context: None,
            max_output: None,
            capabilities: Vec::new(),
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free: None,
            price_micros: None,
            quality: None,
            stated_latency: None,
            stated_limits: None,
            stated_offer: None,
        }],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[node],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );

    let provider = registry.provider("vibe-local").expect("registered");
    assert!(provider.passthrough);
    assert_eq!(provider.transport.format, WireFormat::OpenAi);
    assert_eq!(
        provider.transport.base_url,
        "http://127.0.0.1:20129/v1/chat/completions"
    );
    assert!(matches!(provider.auth, Auth::None));
    assert!(tracked.contains("vibe-local"));
}

#[tokio::test]
async fn reconcile_removes_stale_nodes() {
    let registry = Registry::from_config(&AppConfig::minimal());
    let node = DiscoveredNode {
        provider_id: "vibe-local-192-168-1-50".to_string(),
        base_url: "http://192.168.1.50:20129".to_string(),
        models: vec![],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[node],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    assert!(registry.provider("vibe-local-192-168-1-50").is_some());

    // Next pass: the node stopped responding (offline / thermal pause).
    reconcile(&registry, &[], &mut tracked, "VIBE_LOCAL_TOKEN_UNSET_TEST");
    assert!(
        registry.provider("vibe-local-192-168-1-50").is_none(),
        "a stale node must be removed from the registry"
    );
    assert!(tracked.is_empty());
}

#[tokio::test]
async fn reconcile_skips_operator_disabled_node_id() {
    // Disabled-id memory: discovery must not re-register a node id
    // the operator disabled; re-enabling lets the next pass in.
    let registry = Registry::from_config(&AppConfig::minimal());
    registry.set_provider_disabled("vibe-local", true);
    let node = DiscoveredNode {
        provider_id: "vibe-local".to_string(),
        base_url: "http://127.0.0.1:20129".to_string(),
        models: vec![],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        std::slice::from_ref(&node),
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    assert!(
        registry.provider("vibe-local").is_none(),
        "disabled node id must not be re-registered by discovery"
    );

    registry.set_provider_disabled("vibe-local", false);
    reconcile(
        &registry,
        &[node],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    assert!(
        registry.provider("vibe-local").is_some(),
        "re-enabled node registers on the next pass"
    );
}

fn node(id: &str, base: &str) -> DiscoveredNode {
    DiscoveredNode {
        provider_id: id.to_string(),
        base_url: base.to_string(),
        models: vec![],
    }
}

fn operator_provider(id: &str) -> ConfigProvider {
    let secret = SecretRef::Literal("operator-key".to_string());
    ConfigProvider {
        id: id.to_string(),
        display_name: "Operator's own".to_string(),
        transport: Transport {
            base_url: "https://operator.example/v1/chat/completions".to_string(),
            format: WireFormat::OpenAi,
            headers: vec![],
        },
        auth: Auth::Bearer {
            key_pool: KeyPool::single(secret.clone()),
        },
        models: vec![],
        passthrough: false,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
        key_pool: Arc::new(ProviderKeyPool::new(
            vec![secret],
            KeySelectionStrategy::RoundRobin,
        )),
        discovery_claim_base: None,
    }
}

#[tokio::test]
async fn reconcile_never_overwrites_or_deletes_operator_provider() {
    // The operator authored `vibe-local` themselves (credentialed,
    // different endpoint). A discovery pass for the canonical node
    // must not clobber it, and a later pass where the node is gone
    // must not delete it.
    let registry = Registry::from_config(&AppConfig::minimal());
    registry.set_runtime_provider(operator_provider("vibe-local"));
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[node("vibe-local", "http://127.0.0.1:20129")],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    let p = registry.provider("vibe-local").expect("operator provider");
    assert_eq!(p.display_name, "Operator's own");
    assert_eq!(
        p.transport.base_url,
        "https://operator.example/v1/chat/completions"
    );
    assert!(!tracked.contains("vibe-local"), "not discovery-owned");

    reconcile(&registry, &[], &mut tracked, "VIBE_LOCAL_TOKEN_UNSET_TEST");
    assert!(
        registry.provider("vibe-local").is_some(),
        "operator provider must survive a node-less pass"
    );
}

#[tokio::test]
async fn reconcile_never_registers_reserved_provider_ids() {
    // Defensive: node ids are `vibe-local*` by construction,
    // but a caller-built node naming a reserved id
    // (`auto`/`combo`/`alias`) must not mint a provider
    // surfaces would filter as a virtual entry.
    let registry = Registry::from_config(&AppConfig::minimal());
    let mut tracked = HashSet::new();
    let nodes: Vec<DiscoveredNode> = ["auto", "combo", "alias"]
        .iter()
        .map(|id| node(id, "http://127.0.0.1:20129"))
        .collect();
    reconcile(
        &registry,
        &nodes,
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    for reserved in ["auto", "combo", "alias"] {
        assert!(registry.provider(reserved).is_none(), "{reserved}");
        assert!(!tracked.contains(reserved), "{reserved}");
    }
}

#[tokio::test]
async fn reconcile_relinquishes_id_after_operator_takeover() {
    // Discovery registers the node; the operator then overwrites
    // the id with their own credentialed provider. The next pass
    // (node still up, then node gone) must leave it alone.
    let registry = Registry::from_config(&AppConfig::minimal());
    let mut tracked = HashSet::new();
    let n = node("vibe-local", "http://127.0.0.1:20129");
    reconcile(
        &registry,
        std::slice::from_ref(&n),
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    assert!(tracked.contains("vibe-local"));
    registry.set_runtime_provider(operator_provider("vibe-local"));

    reconcile(
        &registry,
        std::slice::from_ref(&n),
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    assert_eq!(
        registry.provider("vibe-local").unwrap().display_name,
        "Operator's own",
        "takeover must not be overwritten back"
    );
    reconcile(&registry, &[], &mut tracked, "VIBE_LOCAL_TOKEN_UNSET_TEST");
    assert!(
        registry.provider("vibe-local").is_some(),
        "takeover must not be deleted as stale"
    );
}

#[tokio::test]
async fn reconcile_preserves_key_pool_across_passes() {
    // A fresh pool every 15s pass resets key cooldowns/in-flight.
    // With the token unchanged, the pool Arc must be reused.
    let token_env = "VIBE_LOCAL_TOKEN_DISC_POOL_TEST";
    std::env::set_var(token_env, "node-secret");
    let registry = Registry::from_config(&AppConfig::minimal());
    let mut tracked = HashSet::new();
    let n = node("vibe-local", "http://127.0.0.1:20129");
    reconcile(&registry, std::slice::from_ref(&n), &mut tracked, token_env);
    let first = registry.provider("vibe-local").unwrap();
    first
        .key_pool
        .mark_cooldown(0, Some(Duration::from_secs(60)));
    assert_eq!(first.key_pool.healthy_keys(), 0);

    reconcile(&registry, std::slice::from_ref(&n), &mut tracked, token_env);
    let second = registry.provider("vibe-local").unwrap();
    assert!(
        Arc::ptr_eq(&first.key_pool, &second.key_pool),
        "key pool must survive a reconcile pass"
    );
    assert_eq!(
        second.key_pool.healthy_keys(),
        0,
        "cooldown must survive a reconcile pass"
    );

    // Same provider id, scheme change (http -> https, same
    // host:port): the endpoint moved, so an auth-retired key at
    // the old endpoint must not bench the new one — fresh pool.
    second.key_pool.mark_auth_fault(0);
    assert_eq!(second.key_pool.healthy_keys(), 0);
    let moved = node("vibe-local", "https://127.0.0.1:20129");
    reconcile(
        &registry,
        std::slice::from_ref(&moved),
        &mut tracked,
        token_env,
    );
    let third = registry.provider("vibe-local").unwrap();
    assert!(
        !Arc::ptr_eq(&second.key_pool, &third.key_pool),
        "scheme change must not carry the old key pool over"
    );
    assert_eq!(
        third.key_pool.healthy_keys(),
        1,
        "auth retirement at the old endpoint must not bench the new one"
    );
    std::env::remove_var(token_env);
}

#[tokio::test]
async fn invalid_and_excess_model_ids_are_dropped_and_capped() {
    // A node advertising empty/whitespace ids or thousands of
    // models must not pollute the registry: invalid ids are
    // dropped and the per-node list is capped.
    let mut data = vec![
        serde_json::json!({"id": ""}),
        serde_json::json!({"id": "has space"}),
        serde_json::json!({"id": "  padded  "}),
        serde_json::json!({"id": "ok-model"}),
    ];
    for i in 0..600 {
        data.push(serde_json::json!({"id": format!("m{i}")}));
    }
    let body = serde_json::json!({"data": data}).to_string();
    let mock = MockUpstream::json(200, "OK", &body).await;
    let base = base_of(&mock);
    let cfg = cfg_with(vec![], vec![base]);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    assert_eq!(nodes.len(), 1);
    let ids: Vec<&str> = nodes[0].models.iter().map(|m| m.id.as_str()).collect();
    assert!(ids.contains(&"ok-model"), "{ids:?}");
    assert!(!ids
        .iter()
        .any(|id| id.trim().is_empty() || id.contains(char::is_whitespace)));
    assert!(ids.len() <= 512, "model cap: {}", ids.len());
}

#[tokio::test]
async fn token_is_trimmed_and_empty_or_unsafe_token_is_unset() {
    // Surrounding whitespace is trimmed before the token rides a
    // header; an empty or non-header-safe token is treated as
    // unset (no header, no auth) instead of breaking the probe.
    for (name, value, expect_header) in [
        ("VIBE_LOCAL_TOKEN_TRIM_TEST", "  node-secret-xyz  ", true),
        ("VIBE_LOCAL_TOKEN_EMPTY_TEST", "   ", false),
        ("VIBE_LOCAL_TOKEN_UNSAFE_TEST", "bad\ntoken", false),
    ] {
        std::env::set_var(name, value);
        let mut mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
        let base = base_of(&mock);
        let mut cfg = cfg_with(vec![], vec![base]);
        cfg.token_env = name.to_string();
        let nodes = discover(&cfg, &reqwest::Client::new()).await;
        assert_eq!(nodes.len(), 1, "{name}");
        let wire = mock.request_text(0).await.to_lowercase();
        if expect_header {
            assert!(
                wire.contains("x-vibe-local-token: node-secret-xyz"),
                "trimmed token header: {wire}"
            );
        } else {
            assert!(
                !wire.contains("x-vibe-local-token"),
                "no token header for {name}: {wire}"
            );
        }
        // Reconcile agrees: unsafe/empty token registers no auth.
        let registry = Registry::from_config(&AppConfig::minimal());
        let mut tracked = HashSet::new();
        reconcile(&registry, &nodes, &mut tracked, name);
        let provider = registry
            .provider(&nodes[0].provider_id)
            .expect("registered");
        if expect_header {
            assert!(matches!(provider.auth, Auth::Bearer { .. }), "{name}");
        } else {
            assert!(matches!(provider.auth, Auth::None), "{name}");
        }
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn udp_reply_flood_cannot_evict_http_fallback() {
    // 40 distinct dead claims must not fill the 32-base cap and
    // starve the configured HTTP fallback: dedupe happens before
    // the cap and fallback slots are reserved.
    let mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let base = base_of(&mock);
    let sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind udp");
    let addr = sock.local_addr().expect("udp addr");
    let responder = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        if let Ok((_n, peer)) = sock.recv_from(&mut buf).await {
            for i in 0..40 {
                let claim = format!("http://127.0.0.1:{}", 49152 + i);
                let _ = sock.send_to(claim.as_bytes(), peer).await;
                // Pace replies so none are dropped by a full
                // receive buffer: the cap, not packet loss, is
                // what this test exercises.
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    });
    let mut cfg = cfg_with(vec![addr], vec![base.clone()]);
    cfg.recv_window = Duration::from_secs(2);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    responder.abort();
    assert!(
        nodes.iter().any(|n| n.base_url == base),
        "fallback node must survive the flood: {nodes:?}"
    );
}

#[tokio::test]
async fn invalid_claimed_port_is_skipped_not_fatal() {
    let mock = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let base = base_of(&mock);
    let (addr, responder) = udp_responder("http://127.0.0.1:99999".to_string()).await;
    let cfg = cfg_with(vec![addr], vec![base.clone()]);
    let nodes = discover(&cfg, &reqwest::Client::new()).await;
    responder.abort();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].base_url, base);
}

#[tokio::test]
async fn redirect_from_claimed_node_is_not_followed_with_token() {
    // A claimed node answering 302 to another host must not bounce
    // the probe — with X-Vibe-Local-Token, which reqwest does not
    // strip cross-host — to the redirect target. The production
    // client never follows redirects; a 3xx is "not a node".
    let token_env = "VIBE_LOCAL_TOKEN_REDIRECT_TEST";
    std::env::set_var(token_env, "node-secret-redirect");
    let target = MockUpstream::json(200, "OK", MODELS_JSON).await;
    let redirector = MockUpstream::json_with_headers(
        302,
        "",
        vec![(
            "location".to_string(),
            format!("{}/v1/models", base_of(&target)),
        )],
    )
    .await;
    let mut cfg = cfg_with(vec![], vec![base_of(&redirector)]);
    cfg.token_env = token_env.to_string();
    let nodes = discover(&cfg, &crate::default_client()).await;
    assert!(nodes.is_empty(), "3xx is not a node: {nodes:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        target.request_count(),
        0,
        "redirect target must never be contacted"
    );
    std::env::remove_var(token_env);
}

fn model_spec(id: &str) -> ModelSpec {
    ModelSpec {
        id: id.to_string(),
        name: None,
        context: None,
        max_output: None,
        capabilities: Vec::new(),
        effort_levels: None,
        supports_tools: None,
        supports_vision: None,
        free: None,
        price_micros: None,
        quality: None,
        stated_latency: None,
        stated_limits: None,
        stated_offer: None,
    }
}

fn execute_req(provider_id: &str, model: &str) -> vibe_router_core::UpstreamRequest {
    vibe_router_core::UpstreamRequest {
        provider_id: provider_id.to_string(),
        model: model.to_string(),
        body: serde_json::json!({"model": model, "messages": [{"role": "user", "content": "x"}]}),
        stream: false,
        operation: vibe_router_core::UpstreamOperation::Chat,
        multipart: None,
        connect_timeout: Duration::from_secs(5),
        first_chunk_timeout: Duration::from_secs(5),
        chunk_stall_timeout: Duration::from_secs(5),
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
        contact: vibe_router_core::ContactSignal::new(),
        ttft: vibe_router_core::TtftSignal::new(),
        send_budget: None,
        health_model: None,
    }
}

#[tokio::test]
async fn discovered_loopback_node_executes_under_default_ssrf_policy() {
    // Regression (audit HIGH): a discovered node registered and
    // listed, but the transport's default SSRF check blocked its
    // loopback target, so it could never execute without
    // allow_local_upstreams. The discovery claim mark must exempt
    // exactly this registration.
    use vibe_router_core::{UpstreamClient, UpstreamResponse};
    let mut mock =
        MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let base = base_of(&mock);
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    let node = DiscoveredNode {
        provider_id: "vibe-local-test".to_string(),
        base_url: base,
        models: vec![model_spec("local-llama")],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[node],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    // Default HttpUpstream: no allow_local_upstreams opt-in.
    let resp = crate::HttpUpstream::new(registry)
        .execute(execute_req("vibe-local-test", "local-llama"))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Json { status: 200, .. }),
        "discovered node must execute under default SSRF: {resp:?}"
    );
    let wire = mock.request_text(0).await;
    assert!(wire.contains("local-llama"), "{wire}");
}

#[tokio::test]
async fn unmarked_or_mismatched_local_provider_stays_ssrf_blocked() {
    use vibe_router_core::{TransportErrorKind, UpstreamClient, UpstreamResponse};
    let mock = MockUpstream::json(200, "OK", r#"{"choices":[{"message":{"content":"hi"}}]}"#).await;
    let base = base_of(&mock);

    // Same loopback endpoint, authored as a plain runtime provider
    // (no discovery mark): still blocked, never contacted.
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    let mut unmarked = operator_provider("plain-local");
    unmarked.transport.base_url = format!("{base}/v1/chat/completions");
    unmarked.models = vec![model_spec("local-llama")];
    unmarked.passthrough = true;
    registry.set_runtime_provider(unmarked);
    let resp = crate::HttpUpstream::new(registry)
        .execute(execute_req("plain-local", "local-llama"))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(ref e) if e.kind == TransportErrorKind::NotContacted),
        "unmarked loopback provider must stay blocked: {resp:?}"
    );
    assert_eq!(mock.request_count(), 0);

    // Discovery-marked, but the URL no longer matches the claim
    // (a clone carried the mark onto another endpoint): blocked
    // outright, not exempted and not reclassified.
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    let node = DiscoveredNode {
        provider_id: "vibe-local-test".to_string(),
        base_url: "http://127.0.0.1:20129".to_string(),
        models: vec![model_spec("local-llama")],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[node],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    let mut moved = (*registry.provider("vibe-local-test").unwrap()).clone();
    moved.transport.base_url = format!("{base}/v1/chat/completions");
    registry.set_runtime_provider(moved);
    let resp = crate::HttpUpstream::new(registry)
        .execute(execute_req("vibe-local-test", "local-llama"))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(ref e) if e.kind == TransportErrorKind::NotContacted),
        "claim-mismatched provider must stay blocked: {resp:?}"
    );
    assert_eq!(mock.request_count(), 0, "mock must never be contacted");
}

#[tokio::test]
async fn discovery_link_local_claim_never_rides_the_exemption() {
    // 169.254.0.0/16 is the cloud-metadata range: even a
    // discovery-marked claim there stays blocked.
    use vibe_router_core::{TransportErrorKind, UpstreamClient, UpstreamResponse};
    let registry = Arc::new(Registry::from_config(&AppConfig::minimal()));
    let node = DiscoveredNode {
        provider_id: "vibe-local-meta".to_string(),
        base_url: "http://169.254.169.254:20129".to_string(),
        models: vec![model_spec("local-llama")],
    };
    let mut tracked = HashSet::new();
    reconcile(
        &registry,
        &[node],
        &mut tracked,
        "VIBE_LOCAL_TOKEN_UNSET_TEST",
    );
    let resp = crate::HttpUpstream::new(registry)
        .execute(execute_req("vibe-local-meta", "local-llama"))
        .await;
    assert!(
        matches!(resp, UpstreamResponse::Transport(ref e) if e.kind == TransportErrorKind::NotContacted),
        "link-local claim must stay blocked: {resp:?}"
    );
}
