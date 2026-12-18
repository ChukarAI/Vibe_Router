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
    // Deterministic id assignment: sort by base so collision
    // resolution does not depend on UDP reply order. The
    // canonical loopback spellings (127.0.0.1 / localhost) are
    // the same node answering twice — keep one. Any other id
    // collision (sanitized hosts that differ only in
    // punctuation) gets a stable hash suffix from its base URL
    // instead of silently overwriting the first node in
    // reconcile.
    nodes.sort_by(|a, b| a.base_url.cmp(&b.base_url));
    let mut seen_canonical = false;
    nodes.retain(|node| {
        if node.provider_id == "vibe-local" {
            if seen_canonical {
                return false;
            }
            seen_canonical = true;
        }
        true
    });
    let mut used: HashSet<String> = HashSet::new();
    for node in &mut nodes {
        if used.contains(&node.provider_id) {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            node.base_url.hash(&mut hasher);
            let mut candidate = format!("{}-{:x}", node.provider_id, hasher.finish() & 0xffff);
            let mut n = 2;
            while used.contains(&candidate) {
                candidate = format!("{}-{:x}-{n}", node.provider_id, hasher.finish() & 0xffff);
                n += 1;
            }
            node.provider_id = candidate;
        }
        used.insert(node.provider_id.clone());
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

/// The shape of a discovery-owned registration, exactly as
/// [`reconcile`] writes it: passthrough OpenAI transport to
/// `<base>/v1/chat/completions`, display name naming that base,
/// and either no auth or the single env-token bearer + token
/// header. Anything else under a discovery id is the operator's
/// (authored via dashboard/API or restored from storage) and
/// discovery must never overwrite or delete it.
fn is_discovery_shape(p: &ConfigProvider) -> bool {
    if !p.passthrough || p.transport.format != WireFormat::OpenAi {
        return false;
    }
    let Some(base) = p
        .display_name
        .strip_prefix("Vibe Local (")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    if p.transport.base_url != format!("{base}/v1/chat/completions") {
        return false;
    }
    match &p.auth {
        Auth::None => p.key_pool.is_empty() && p.transport.headers.is_empty(),
        Auth::Bearer { key_pool } => {
            // Single env-token key, mirrored in the token header.
            let [SecretRef::Env(var)] = key_pool.keys.as_slice() else {
                return false;
            };
            p.key_pool.total_keys() == 1
                && p.transport.headers
                    == vec![("X-Vibe-Local-Token".to_string(), format!("env:{var}"))]
        }
        Auth::Header { .. } => false,
    }
}

/// Register discovered nodes as passthrough OpenAI runtime providers and remove
/// previously-discovered ids that no longer respond. `tracked` carries the ids
/// registered by earlier passes so staleness can be detected across scans.
///
/// Ownership: discovery only manages registrations it wrote —
/// an id in `tracked` whose current registration is still in
/// discovery shape (see `is_discovery_shape`). An operator
/// provider under a discovery id (never tracked, or a takeover
/// of a tracked id) is left exactly as authored, and ownership
/// is relinquished. Installs/removals are conditional
/// (`set_runtime_provider_if` / `remove_runtime_provider_if`)
/// so an operator write racing a pass cannot be clobbered.
/// The key pool is preserved across passes while the token
/// state is unchanged, so key cooldowns/in-flight survive the
/// 15s rescan instead of resetting every pass.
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
    let mut seen = HashSet::new();
    for node in nodes {
        if !seen.insert(node.provider_id.clone()) {
            tracing::warn!(
                provider = %node.provider_id,
                "discovery pass listed the same provider id twice; keeping the first node"
            );
            continue;
        }
        let owned = tracked.contains(&node.provider_id);
        let existing = registry.runtime_provider(&node.provider_id);
        if let Some(existing) = &existing {
            if !(owned && is_discovery_shape(existing)) {
                tracing::warn!(
                    provider = %node.provider_id,
                    "discovered node id is owned by an operator provider; discovery skipping it"
                );
                continue;
            }
        }
        if registry.is_file_provider(&node.provider_id) {
            // The file declaration serves this id; do not write a
            // shadow registration under it. A previously tracked
            // discovery shadow keeps its ownership claim so stale
            // cleanup can still remove it when the node vanishes.
            if owned && existing.is_some() {
                current.insert(node.provider_id.clone());
            }
            continue;
        }
        if registry.is_provider_disabled(&node.provider_id) {
            // Operator disabled this id: discovery must not
            // re-register it. It stays in `current` (the node is
            // still responding), so re-enabling lets the next pass
            // register it again.
            current.insert(node.provider_id.clone());
            continue;
        }
        let (auth, fresh_pool, headers) = if token_set {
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
        // Preserve the live pool (cooldowns, in-flight, backoff)
        // when the auth state it was built for is unchanged; a
        // token appearing/disappearing changes the key set and
        // gets a fresh pool.
        let key_pool = match &existing {
            Some(existing)
                if matches!(
                    (&existing.auth, &auth),
                    (Auth::None, Auth::None) | (Auth::Bearer { .. }, Auth::Bearer { .. })
                ) && existing.transport.headers == headers =>
            {
                existing.key_pool.clone()
            }
            _ => Arc::new(fresh_pool),
        };
        let installed = registry.set_runtime_provider_if(
            ConfigProvider {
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
                key_pool,
            },
            |current_registration, is_file, disabled| {
                !is_file
                    && !disabled
                    && match current_registration {
                        None => true,
                        Some(p) => owned && is_discovery_shape(p),
                    }
            },
        );
        if installed {
            current.insert(node.provider_id.clone());
        } else {
            tracing::warn!(
                provider = %node.provider_id,
                "discovered node registration refused: id changed hands during the pass"
            );
        }
    }

    for id in tracked.difference(&current) {
        // Only a still-discovery-shaped registration is ours to
        // remove; an operator takeover survives the node vanishing.
        registry.remove_runtime_provider_if(id, |current_registration| {
            current_registration.is_some_and(is_discovery_shape)
        });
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

/// `vibe-local` for the canonical loopback node
/// (127.0.0.1/localhost on the default port — this id is
/// stable and must not gain a suffix), otherwise
/// `vibe-local-<sanitized-host>`, with `-<port>` appended when
/// the effective port is non-default so two nodes on one host
/// at different ports never collide.
fn provider_id_for(base: &str) -> String {
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        match after_bracket.split_once(']') {
            Some((host, tail)) => (
                host,
                tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()),
            ),
            None => (authority, None),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                (host, p.parse::<u16>().ok())
            }
            _ => (authority, None),
        }
    };
    if (host == "127.0.0.1" || host == "localhost") && port == Some(DEFAULT_HTTP_PORT) {
        return "vibe-local".to_string();
    }
    let sanitized: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let effective_port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    if effective_port == DEFAULT_HTTP_PORT {
        format!("vibe-local-{sanitized}")
    } else {
        format!("vibe-local-{sanitized}-{effective_port}")
    }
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
            "vibe-local-127-0-0-1-20999"
        );
    }

    #[test]
    fn same_host_different_ports_do_not_collide() {
        assert_eq!(
            provider_id_for("http://192.168.1.50:20129"),
            "vibe-local-192-168-1-50"
        );
        assert_eq!(
            provider_id_for("http://192.168.1.50:20999"),
            "vibe-local-192-168-1-50-20999"
        );
        // No explicit port: the effective port is non-default
        // and must be named, or it collides with the :20129 node.
        assert_eq!(
            provider_id_for("http://192.168.1.50"),
            "vibe-local-192-168-1-50-80"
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
