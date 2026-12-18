//! Automatic discovery of local "Vibe Local" worker nodes (this PC and LAN
//! pocket workers).
//!
//! Two complementary probes, neither requiring a heavy mDNS stack:
//!   * a UDP magic packet (`VIBE_DISCOVER_V1`) sent to loopback and the local
//!     broadcast address on port 20131; a node answers with its base URL,
//!   * an HTTP fallback (`GET <base>/v1/models`) for hosts whose firewall drops
//!     UDP broadcasts.
//!
//! Every responding endpoint is queried for its OpenAI-shaped model list and
//! reconciled into the [`Registry`] as a passthrough OpenAI runtime provider.
//! Nodes that stop responding are removed on the next pass.
//!
//! Probe targets are injectable so tests stay hermetic: they point at an
//! ephemeral loopback UDP responder and a [`crate::mock::MockUpstream`] instead
//! of touching the real broadcast address.
//!
//! Depends on: vibe-router-core, vibe-router-config (via the registry).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use vibe_router_core::{
    Auth, Capability, KeyPool, KeySelectionStrategy, ModelSpec, SecretRef, StatedLatency,
    Transport, WireFormat,
};

use crate::pool::ProviderKeyPool;
use crate::{ConfigProvider, Registry};

/// Magic payload a Vibe Local node recognises as a discovery probe.
pub const PROBE_MAGIC: &str = "VIBE_DISCOVER_V1";
/// UDP port nodes listen on for discovery probes.
pub const DEFAULT_UDP_PORT: u16 = 20131;
/// HTTP port a local node serves its OpenAI-compatible API on.
pub const DEFAULT_HTTP_PORT: u16 = 20129;
/// Environment variable holding the shared local-node token, when set.
pub const TOKEN_ENV: &str = "VIBE_LOCAL_TOKEN";
/// Cap on a node's `/v1/models` body (2 MiB): a model list is small, and a
/// compromised or broken node must not OOM the router with one response.
const MAX_NODE_MODELS_BYTES: usize = 2 * 1024 * 1024;
/// Cap on distinct bases one discovery pass will fetch (reply-flood bound).
const MAX_DISCOVERED_BASES: usize = 32;

/// Host part of an `http(s)://host[:port]` base with no userinfo/path.
fn claimed_base_host(base: &str) -> Option<&str> {
    let rest = base
        .strip_prefix("http://")
        .or_else(|| base.strip_prefix("https://"))?;
    if rest.contains('@') || rest.contains(['/', '?', '#']) {
        return None;
    }
    let host = rest.rsplit_once(':').map_or(rest, |(h, _)| h);
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    (!host.is_empty()).then_some(host)
}

fn ip_is_local(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// A claimed base is local when its host is `localhost` or a
/// loopback/private/link-local IP literal. Public hostnames never qualify:
/// discovery is a LAN mechanism, and the node token rides on this check.
fn claimed_base_is_local(base: &str) -> bool {
    match claimed_base_host(base) {
        Some("localhost") => true,
        Some(host) => host.parse::<std::net::IpAddr>().is_ok_and(ip_is_local),
        None => false,
    }
}

/// UDP replies must additionally claim the peer's own address (or loopback
/// when the peer is loopback), so a responder cannot point the router —
/// and its token — at a third party.
fn claimed_base_is_local_peer(base: &str, peer: std::net::IpAddr) -> bool {
    if !claimed_base_is_local(base) {
        return false;
    }
    match claimed_base_host(base) {
        Some("localhost") => peer.is_loopback(),
        Some(host) => host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip == peer || (ip.is_loopback() && peer.is_loopback())),
        None => false,
    }
}

/// Where and how to probe. Defaults target the real local/LAN surfaces; tests
/// override the targets to keep discovery off the network.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    /// UDP destinations for the magic probe.
    pub udp_targets: Vec<SocketAddr>,
    /// Base URLs (`http://host:port`, no path) probed directly over HTTP.
    pub http_fallbacks: Vec<String>,
    /// How long to listen for UDP answers after sending the probes.
    pub recv_window: Duration,
    /// Per-request HTTP timeout when fetching a node's model list.
    pub http_timeout: Duration,
    /// Environment variable name read for the node token. Configurable so tests
    /// can isolate their credential from the real `VIBE_LOCAL_TOKEN`.
    pub token_env: String,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            udp_targets: vec![
                SocketAddr::from(([127, 0, 0, 1], DEFAULT_UDP_PORT)),
                SocketAddr::from(([255, 255, 255, 255], DEFAULT_UDP_PORT)),
            ],
            http_fallbacks: vec![format!("http://127.0.0.1:{DEFAULT_HTTP_PORT}")],
            recv_window: Duration::from_millis(400),
            http_timeout: Duration::from_secs(2),
            token_env: TOKEN_ENV.to_string(),
        }
    }
}

/// A responding node with its ingested model list.
#[derive(Debug, Clone)]
pub struct DiscoveredNode {
    /// Registry provider id (`vibe-local` or `vibe-local-<sanitized-host>`).
    pub provider_id: String,
    /// Base URL with no path, e.g. `http://192.168.1.50:20129`.
    pub base_url: String,
    /// Models advertised by `GET <base>/v1/models`.
    pub models: Vec<ModelSpec>,
}

/// Run one discovery pass: probe UDP targets and HTTP fallbacks, then fetch the
/// model list of every unique responding endpoint.
pub async fn discover(cfg: &DiscoveryConfig, client: &reqwest::Client) -> Vec<DiscoveredNode> {
    let mut bases: Vec<String> = Vec::new();

    if !cfg.udp_targets.is_empty() {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await {
            let _ = sock.set_broadcast(true);
            for target in &cfg.udp_targets {
                let _ = sock.send_to(PROBE_MAGIC.as_bytes(), target).await;
            }
            let deadline = tokio::time::Instant::now() + cfg.recv_window;
            let mut buf = [0u8; 512];
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                match tokio::time::timeout(deadline - now, sock.recv_from(&mut buf)).await {
                    Ok(Ok((n, peer))) => {
                        if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                            let text = text.trim().trim_end_matches('/');
                            // A UDP reply is unauthenticated: only accept a
                            // claimed base that is a local address AND
                            // matches the replying peer, so a LAN host
                            // cannot redirect the node token (sent below)
                            // to an arbitrary URL.
                            if bases.len() < MAX_DISCOVERED_BASES
                                && claimed_base_is_local_peer(text, peer.ip())
                            {
                                bases.push(text.to_string());
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    for base in &cfg.http_fallbacks {
        bases.push(base.trim_end_matches('/').to_string());
    }

    let mut seen = HashSet::new();
    bases.retain(|b| seen.insert(b.clone()));

    let token = std::env::var(&cfg.token_env).ok();
    let mut nodes = Vec::new();
    for base in bases.into_iter().take(MAX_DISCOVERED_BASES) {
        let mut req = client
            .get(format!("{base}/v1/models"))
            .timeout(cfg.http_timeout);
        // The shared token only ever goes to a validated local base —
        // never to a public or userinfo-carrying URL.
        if let Some(t) = &token {
            if claimed_base_is_local(&base) {
                req = req
                    .header("Authorization", format!("Bearer {t}"))
                    .header("X-Vibe-Local-Token", t);
            }
        }
        let Ok(mut resp) = req.send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        // A node is LAN-trusted, not memory-trusted: stream the model
        // list under a 2 MiB cap, aborting as soon as it is exceeded
        // instead of allocating the whole body first.
        let mut bytes = Vec::new();
        let mut over_cap = false;
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > MAX_NODE_MODELS_BYTES {
                        over_cap = true;
                        break;
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => {
                    over_cap = true;
                    break;
                }
            }
        }
        if over_cap {
            continue;
        }
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(arr) = json.get("data").and_then(|d| d.as_array()) else {
            continue;
        };
        let models: Vec<ModelSpec> = arr.iter().filter_map(model_spec_from_entry).collect();
        if models.is_empty() {
            continue;
        }
        nodes.push(DiscoveredNode {
            provider_id: provider_id_for(&base),
            base_url: base,
            models,
        });
    }
    nodes
}

/// Parse one `/v1/models` entry from a discovered node. Advertised
/// metadata is carried through only when it has the exact stated type;
/// malformed or absent fields stay unknown (`None`), never coerced.
fn model_spec_from_entry(entry: &serde_json::Value) -> Option<ModelSpec> {
    let id = entry.get("id")?.as_str()?;
    let u32_field = |name: &str| {
        entry
            .get(name)
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
    };
    let bool_field = |name: &str| entry.get(name).and_then(|v| v.as_bool());
    let supports_tools = bool_field("supports_tools");
    let supports_vision = bool_field("supports_vision");
    Some(ModelSpec {
        id: id.to_string(),
        name: None,
        context: u32_field("context_length"),
        max_output: u32_field("max_output"),
        capabilities: {
            let mut caps = Vec::new();
            if supports_tools == Some(true) {
                caps.push(Capability::Tools);
            }
            if supports_vision == Some(true) {
                caps.push(Capability::Vision);
            }
            caps
        },
        effort_levels: entry.get("effort_levels").and_then(|v| {
            let levels: Option<Vec<String>> = v
                .as_array()?
                .iter()
                .map(|l| l.as_str().map(str::to_string))
                .collect();
            levels.map(|l| vibe_router_core::sanitize_effort_levels(&l))
        }),
        supports_tools,
        supports_vision,
        free: bool_field("free"),
        // Same tolerant price shapes as the catalog feed: a bare
        // `0` is a stated zero price, a bare positive total has no
        // prompt/completion split and stays unknown.
        price_micros: entry
            .get("price_micros")
            .and_then(crate::catalog::parse_price_micros),
        quality: vibe_router_core::QualitySignal::stated(
            entry
                .get("tier")
                .and_then(|v| v.as_str())
                .and_then(vibe_router_core::QualityTier::parse),
            entry.get("quality_score").and_then(|v| v.as_f64()),
            entry
                .get("quality_source")
                .and_then(|v| v.as_str().map(str::to_string)),
        ),
        stated_latency: StatedLatency::stated(
            entry
                .get("latency_p50_ms")
                .and_then(crate::catalog::parse_opt_u64)
                .or_else(|| {
                    entry
                        .get("latency_ms")
                        .and_then(crate::catalog::parse_opt_u64)
                }),
            entry.get("success_rate").and_then(|v| v.as_f64()),
            entry.get("samples").and_then(crate::catalog::parse_opt_u64),
        ),
    })
}

/// Register discovered nodes as passthrough OpenAI runtime providers and remove
/// previously-discovered ids that no longer respond. `tracked` carries the ids
/// registered by earlier passes so staleness can be detected across scans.
pub fn reconcile(
    registry: &Registry,
    nodes: &[DiscoveredNode],
    tracked: &mut HashSet<String>,
    token_env: &str,
) {
    let token_set = std::env::var(token_env).is_ok();
    // One rebuild for the whole reconcile, not one per node: readers
    // keep the pre-scan snapshot until the batch publishes.
    let _batch = registry.batch();
    let mut current = HashSet::new();
    for node in nodes {
        current.insert(node.provider_id.clone());
        if registry.is_provider_disabled(&node.provider_id) {
            // Operator disabled this id: discovery must not
            // re-register it. It stays in `current` (the node is
            // still responding), so re-enabling lets the next pass
            // register it again.
            continue;
        }
        let (auth, key_pool, headers) = if token_set {
            let secret = SecretRef::Env(token_env.to_string());
            (
                Auth::Bearer {
                    key_pool: KeyPool::single(secret.clone()),
                },
                ProviderKeyPool::new(vec![secret], KeySelectionStrategy::RoundRobin),
                vec![("X-Vibe-Local-Token".to_string(), format!("env:{token_env}"))],
            )
        } else {
            (Auth::None, ProviderKeyPool::empty(), Vec::new())
        };
        registry.set_runtime_provider(ConfigProvider {
            id: node.provider_id.clone(),
            display_name: format!("Vibe Local ({})", node.base_url),
            transport: Transport {
                base_url: format!("{}/v1/chat/completions", node.base_url),
                format: WireFormat::OpenAi,
                headers,
            },
            auth,
            models: node.models.clone(),
            passthrough: true,
            key_pool: Arc::new(key_pool),
        });
    }

    for id in tracked.difference(&current) {
        registry.remove_runtime_provider(id);
    }
    *tracked = current;
}

/// Convenience for the serve loop: one pass with the default probe surfaces and
/// a fresh HTTP client, reconciled into `registry`.
pub async fn scan_and_reconcile(registry: &Registry, tracked: &mut HashSet<String>) {
    let cfg = DiscoveryConfig::default();
    let client = reqwest::Client::new();
    let nodes = discover(&cfg, &client).await;
    reconcile(registry, &nodes, tracked, &cfg.token_env);
}

/// `vibe-local` for the canonical loopback node, otherwise
/// `vibe-local-<sanitized-host>` for LAN workers.
fn provider_id_for(base: &str) -> String {
    let hostport = base.split("://").nth(1).unwrap_or(base);
    let hostport = hostport.split('/').next().unwrap_or(hostport);
    if hostport == format!("127.0.0.1:{DEFAULT_HTTP_PORT}")
        || hostport == format!("localhost:{DEFAULT_HTTP_PORT}")
    {
        return "vibe-local".to_string();
    }
    let host = hostport.split(':').next().unwrap_or(hostport);
    let sanitized: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("vibe-local-{sanitized}")
}

#[cfg(test)]
mod tests {
    use super::{claimed_base_is_local, claimed_base_is_local_peer, provider_id_for};

    #[test]
    fn canonical_loopback_node_is_vibe_local() {
        assert_eq!(provider_id_for("http://127.0.0.1:20129"), "vibe-local");
        assert_eq!(provider_id_for("http://localhost:20129"), "vibe-local");
    }

    #[test]
    fn lan_node_uses_sanitized_host() {
        assert_eq!(
            provider_id_for("http://192.168.1.50:20129"),
            "vibe-local-192-168-1-50"
        );
        assert_eq!(
            provider_id_for("http://pocket.worker.lan:20129"),
            "vibe-local-pocket-worker-lan"
        );
    }

    #[test]
    fn non_default_loopback_port_is_not_canonical() {
        assert_eq!(
            provider_id_for("http://127.0.0.1:20999"),
            "vibe-local-127-0-0-1"
        );
    }

    #[test]
    fn claimed_base_must_be_local_and_match_peer() {
        use std::net::IpAddr;
        let peer: IpAddr = "192.168.1.50".parse().unwrap();
        assert!(claimed_base_is_local_peer(
            "http://192.168.1.50:20129",
            peer
        ));
        // Public claim, third-party claim, userinfo, and path all reject.
        assert!(!claimed_base_is_local_peer(
            "https://attacker.example",
            peer
        ));
        assert!(!claimed_base_is_local_peer(
            "http://192.168.1.99:20129",
            peer
        ));
        assert!(!claimed_base_is_local_peer(
            "http://user:pass@192.168.1.50:20129",
            peer
        ));
        assert!(!claimed_base_is_local_peer(
            "http://192.168.1.50:20129/path",
            peer
        ));
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(claimed_base_is_local_peer("http://localhost:20129", lo));
        assert!(!claimed_base_is_local_peer("http://localhost:20129", peer));
        assert!(claimed_base_is_local("http://10.0.0.5:20129"));
        assert!(!claimed_base_is_local("https://api.example.com"));
    }
}
