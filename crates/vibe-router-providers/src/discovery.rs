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
/// Cap on models ingested from one node: a LAN node is trusted to
/// exist, not to advertise an unbounded model list.
const MAX_NODE_MODELS: usize = 512;

/// Parse and validate a claimed node base (`http(s)://host[:port]`,
/// nothing else). One `Url::parse` up front rejects what the old
/// string-splitting accepted — out-of-range or non-numeric ports,
/// userinfo, paths, queries — so a malformed claim is skipped here
/// instead of failing (or worse, panicking) inside reqwest's
/// request builder at fetch time.
/// FNV-1a 64-bit, low 16 bits: a stable, specified hash for
/// discovery id suffixes (see the collision handling in
/// `discover_nodes`). Not cryptographic — it only disambiguates
/// sanitized host spellings.
fn fnv1a_16(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash & 0xffff
}

fn parse_claimed_base(base: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?.to_string();
    // Canonical host (wave 67 audit, extending wave 66):
    // the URL parser lowercases and normalizes IPv4/IPv6
    // spellings, but a trailing dot (`localhost.`,
    // `pocket.lan.` — insignificant in DNS) and an
    // IPv4-mapped IPv6 literal (`[::ffff:127.0.0.1]`) still
    // serialized as distinct hosts, so one node registered
    // twice and `localhost.` was not judged loopback (node
    // token withheld, UDP claim rejected). Fold both to the
    // one spelling every downstream verdict keys on.
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    if let Ok(std::net::IpAddr::V6(v6)) = bare.parse::<std::net::IpAddr>() {
        if let Some(v4) = v6.to_ipv4_mapped() {
            url.set_host(Some(&v4.to_string())).ok()?;
        }
    } else if bare.ends_with('.') {
        let trimmed = bare.trim_end_matches('.');
        if trimmed.is_empty() {
            return None;
        }
        url.set_host(Some(trimmed)).ok()?;
    }
    Some(url)
}

/// Host of a validated base, brackets stripped for IPv6 literals.
fn claimed_host(url: &reqwest::Url) -> &str {
    let host = url.host_str().unwrap_or("");
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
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

/// A claimed base is loopback when its host is `localhost` or
/// a loopback IP literal (127.0.0.0/8, `::1`, and the
/// IPv4-mapped spelling of a loopback address). This — not
/// merely "local" — is what the node token rides on
/// (wave 37 audit): a UDP reply is unauthenticated, so any
/// LAN host can answer a probe and claim its own address;
/// sending `VIBE_LOCAL_TOKEN` to that claim handed the
/// shared secret to whichever LAN device answered first.
/// LAN nodes are therefore discovered and registered
/// **without** the token: discovery's trust boundary is the
/// trusted LAN itself (a discovered LAN node receives the
/// prompts routed to it — see README), and the token only
/// authenticates the node on this machine.
fn claimed_base_is_loopback(base: &str) -> bool {
    match parse_claimed_base(base) {
        Some(url) => {
            let host = claimed_host(&url);
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<std::net::IpAddr>().is_ok_and(|ip| {
                    ip.is_loopback()
                        || match ip {
                            std::net::IpAddr::V6(v6) => {
                                v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                            }
                            std::net::IpAddr::V4(_) => false,
                        }
                })
        }
        None => false,
    }
}

/// A claimed base the transport may exempt from the local-network
/// SSRF block: `localhost` or a loopback/private/ULA IP literal —
/// the local-node ranges, minus link-local. A link-local claim
/// (169.254.0.0/16, fe80::/10) can be a real LAN node, but it is
/// also the cloud-metadata range, so it never rides the exemption;
/// neither does a public or otherwise non-local claim (an
/// operator-configured public HTTP fallback executes under the
/// ordinary public-target policy instead).
pub(crate) fn claimed_base_is_exempt_local(base: &str) -> bool {
    match parse_claimed_base(base) {
        Some(url) => {
            let host = claimed_host(&url);
            host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| crate::ssrf::is_discovery_local_ip(&ip))
        }
        None => false,
    }
}

/// UDP replies must additionally claim the peer's own address (or loopback
/// when the peer is loopback), so a responder cannot point the router —
/// and its token — at a third party.
fn claimed_base_is_local_peer(base: &str, peer: std::net::IpAddr) -> bool {
    let Some(url) = parse_claimed_base(base) else {
        return false;
    };
    let host = claimed_host(&url);
    if host == "localhost" {
        return peer.is_loopback();
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip_is_local(ip) && (ip == peer || (ip.is_loopback() && peer.is_loopback())))
}

/// The shared node token from `token_env`, trimmed. An empty or
/// whitespace-only value is unset (a token file with a stray
/// newline must not register bearer auth with an empty secret),
/// and a value that is not header-safe visible ASCII is rejected
/// as unset rather than breaking the probe request builder.
/// `warn` is set on the fetch path; reconcile re-checks silently
/// so one pass warns once, not twice.
fn node_token(token_env: &str, warn: bool) -> Option<String> {
    // Safe lookup (wave 88 batch A): an invalid token env
    // name reads as unset, never a rejected-name lookup.
    let raw = vibe_router_core::lookup_env_var(token_env)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        if warn {
            tracing::warn!(
                env = token_env,
                "local-node token is set but empty; treating it as unset"
            );
        }
        return None;
    }
    if !trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        if warn {
            tracing::warn!(
                env = token_env,
                "local-node token is not header-safe; treating it as unset"
            );
        }
        return None;
    }
    Some(trimmed.to_string())
}

/// Choose the bases one pass will fetch: configured HTTP fallbacks
/// first (their slots are reserved — a UDP reply flood must not
/// evict the operator's configured node), then distinct UDP claims,
/// deduplicated *before* the cap so duplicates cannot fill it.
fn select_bases(udp_bases: Vec<String>, http_fallbacks: &[String], cap: usize) -> Vec<String> {
    // Dedupe on the canonical serialization (wave 67
    // audit): duplicate spellings of one endpoint
    // (`localhost.` beside `localhost`, a mapped literal
    // beside its IPv4 form) must not fill cap slots or
    // fetch twice — the same canonical form `fetch_node`
    // registers.
    let canonical = |base: &str| {
        parse_claimed_base(base.trim()).map(|url| url.as_str().trim_end_matches('/').to_string())
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for base in http_fallbacks {
        let Some(base) = canonical(base) else {
            tracing::warn!(
                base = base.trim(),
                "discovery HTTP fallback is not a valid node base; skipping"
            );
            continue;
        };
        if out.len() < cap && seen.insert(base.clone()) {
            out.push(base);
        }
    }
    for base in udp_bases {
        if out.len() >= cap {
            break;
        }
        if let Some(base) = canonical(&base) {
            if seen.insert(base.clone()) {
                out.push(base);
            }
        }
    }
    out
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
/// model list of every unique responding endpoint. Fetches run
/// concurrently, so one pass is bounded by roughly one
/// `http_timeout` instead of `MAX_DISCOVERED_BASES` sequential
/// timeouts stalling the rescan loop. `client` must not follow
/// redirects (see [`crate::default_client`]): the node token rides
/// on these requests and reqwest does not strip custom headers
/// cross-host, so a 3xx from a claimed node is "not a node", never
/// a bounce to an unvetted URL.
pub async fn discover(cfg: &DiscoveryConfig, client: &reqwest::Client) -> Vec<DiscoveredNode> {
    let mut udp_bases: Vec<String> = Vec::new();
    let mut seen_claims: HashSet<String> = HashSet::new();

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
                            // claimed base that parses as a bare local
                            // base AND matches the replying peer, so a
                            // LAN host cannot redirect the node token
                            // (sent below) to an arbitrary URL.
                            // Dedupe before the cap: duplicate claims
                            // must not fill it.
                            if udp_bases.len() < MAX_DISCOVERED_BASES
                                && claimed_base_is_local_peer(text, peer.ip())
                                && seen_claims.insert(text.to_string())
                            {
                                udp_bases.push(text.to_string());
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    let bases = select_bases(udp_bases, &cfg.http_fallbacks, MAX_DISCOVERED_BASES);
    let token = node_token(&cfg.token_env, true);
    let mut fetches = tokio::task::JoinSet::new();
    for base in bases {
        let client = client.clone();
        let token = token.clone();
        let http_timeout = cfg.http_timeout;
        fetches
            .spawn(async move { fetch_node(&client, &base, token.as_deref(), http_timeout).await });
    }
    let mut nodes = Vec::new();
    while let Some(joined) = fetches.join_next().await {
        if let Ok(Some(node)) = joined {
            nodes.push(node);
        }
    }
    // Deterministic id assignment: sort by base so collision
    // resolution does not depend on UDP reply order. Base
    // URLs are canonical by then (see `fetch_node`), so the
    // same node answering under two spellings (`127.1` and
    // `127.0.0.1`, `LOCALHOST` and `localhost` — wave 66
    // audit) carries one identical base and dedupes here;
    // the canonical loopback spellings (127.0.0.1 /
    // localhost) are likewise the same node answering twice
    // — keep one. Any other id collision (sanitized hosts
    // that differ only in punctuation) gets a stable hash
    // suffix from its base URL instead of silently
    // overwriting the first node in reconcile.
    // Tiebreak on provider_id so equal base URLs still
    // order deterministically.
    nodes.sort_by(|a, b| {
        a.base_url
            .cmp(&b.base_url)
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });
    let mut seen_bases: HashSet<String> = HashSet::new();
    let mut seen_canonical = false;
    nodes.retain(|node| {
        if !seen_bases.insert(node.base_url.clone()) {
            return false;
        }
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
            // FNV-1a, inline: the suffix must be identical across
            // restarts and Rust versions so a rediscovered node
            // keeps its provider id. `DefaultHasher` promises
            // neither (its algorithm is unspecified).
            let suffix = fnv1a_16(node.base_url.as_bytes());
            let mut candidate = format!("{}-{suffix:x}", node.provider_id);
            let mut n = 2;
            while used.contains(&candidate) {
                candidate = format!("{}-{suffix:x}-{n}", node.provider_id);
                n += 1;
            }
            node.provider_id = candidate;
        }
        used.insert(node.provider_id.clone());
    }
    nodes
}

/// Fetch one candidate base's model list. `None` for anything that
/// is not a healthy node: unparseable base, transport failure,
/// non-2xx (a 3xx included — redirects are never followed with the
/// node token), oversized/unparseable body, or no usable models.
async fn fetch_node(
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    http_timeout: Duration,
) -> Option<DiscoveredNode> {
    let claimed = parse_claimed_base(base)?;
    // Canonical base (wave 66 audit): the parsed URL's own
    // serialization — scheme/host lowercased, IPv4
    // shorthand/hex and IPv6 spellings normalized, a
    // stated default port dropped. The raw claim string
    // let one node register twice under two spellings
    // (`127.1` beside `127.0.0.1`); everything downstream
    // (provider id, display name, claim mark, transport
    // URL) now names the one canonical endpoint.
    let canonical_base = claimed.as_str().trim_end_matches('/').to_string();
    let models_url = claimed.join("/v1/models").ok()?;
    let mut req = client.get(models_url).timeout(http_timeout);
    // The shared token only ever goes to a loopback base
    // (wave 37 audit): a UDP-discovered LAN claim is
    // unauthenticated, so a LAN base — however local — never
    // receives it, on the probe or (see `reconcile`) on
    // routed requests.
    if let Some(t) = token {
        if claimed_base_is_loopback(base) {
            req = req
                .header("Authorization", format!("Bearer {t}"))
                .header("X-Vibe-Local-Token", t);
        }
    }
    let mut resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        tracing::debug!(base, status = %resp.status(), "discovery candidate is not a node");
        return None;
    }
    // A node is LAN-trusted, not memory-trusted: stream the model
    // list under a 2 MiB cap, aborting as soon as it is exceeded
    // instead of allocating the whole body first.
    let mut bytes = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > MAX_NODE_MODELS_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    let json = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    let arr = json.get("data")?.as_array()?;
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut models: Vec<ModelSpec> = Vec::new();
    for entry in arr {
        if models.len() >= MAX_NODE_MODELS {
            tracing::warn!(
                base,
                cap = MAX_NODE_MODELS,
                "node model list truncated at cap"
            );
            break;
        }
        if let Some(spec) = model_spec_from_entry(entry) {
            if seen_ids.insert(spec.id.clone()) {
                models.push(spec);
            }
        }
    }
    if models.is_empty() {
        return None;
    }
    Some(DiscoveredNode {
        provider_id: provider_id_for(&canonical_base),
        base_url: canonical_base,
        models,
    })
}

/// Parse one `/v1/models` entry from a discovered node. Advertised
/// metadata is carried through only when it has the exact stated type;
/// malformed or absent fields stay unknown (`None`), never coerced.
fn model_spec_from_entry(entry: &serde_json::Value) -> Option<ModelSpec> {
    let id = entry.get("id")?.as_str()?;
    // An empty or whitespace-carrying id cannot be addressed as
    // `provider/model`; drop the entry instead of registering a
    // model no request can name. Overlong (>256 bytes) and
    // control-carrying ids drop too (wave 38 audit): a node is
    // LAN-trusted, not memory/log-trusted, and its ids land in
    // health maps, logs, and the dashboard.
    if id.is_empty()
        || id.len() > 256
        || id.contains(char::is_whitespace)
        || id.chars().any(char::is_control)
    {
        return None;
    }
    // A stated 0 is a placeholder for "unknown", never a real
    // context/output window (same guard as the catalog feed).
    let u32_field = |name: &str| {
        entry
            .get(name)
            .and_then(|v| v.as_u64())
            .filter(|&v| v > 0)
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
            // Stated capability names, tolerant like the catalog
            // feed: only an array of strings states anything,
            // unknown names drop fail-closed.
            let names: Vec<String> = entry
                .get("capabilities")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .take(64)
                        .collect()
                })
                .unwrap_or_default();
            let mut caps = vibe_router_core::sanitize_capabilities(&names);
            if supports_tools == Some(true) && !caps.contains(&Capability::Tools) {
                caps.push(Capability::Tools);
            }
            if supports_vision == Some(true) && !caps.contains(&Capability::Vision) {
                caps.push(Capability::Vision);
            }
            // Wave 44 audit B6: explicit false strips a
            // contradicted positive at ingest.
            if supports_tools == Some(false) {
                caps.retain(|c| *c != Capability::Tools);
            }
            if supports_vision == Some(false) {
                caps.retain(|c| *c != Capability::Vision);
            }
            caps
        },
        effort_levels: entry.get("effort_levels").and_then(|v| {
            let levels: Option<Vec<String>> = v
                .as_array()?
                .iter()
                .map(|l| l.as_str().map(str::to_string))
                .collect();
            levels.and_then(|l| vibe_router_core::sanitize_effort_levels(&l))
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
        stated_limits: entry
            .get("limits")
            .and_then(crate::catalog::parse_stated_limits),
        stated_offer: crate::catalog::parse_stated_offer(
            entry.get("access_section").and_then(|v| v.as_str()),
            entry.get("billing"),
            bool_field("free"),
            entry.get("limits"),
            entry.get("claim_url").and_then(|v| v.as_str()),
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
    // The discovery mark must name the same base: an operator
    // provider that merely mimics the display/URL shape (built
    // via config/dashboard, mark `None`) is the operator's, never
    // discovery's to overwrite or delete — and never carries the
    // transport's local-target exemption.
    if p.discovery_claim_base.as_deref() != Some(base) {
        return false;
    }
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
    let token_set = node_token(token_env, false).is_some();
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
        // Reserved provider ids (`auto`/`combo`/`alias`)
        // never register from discovery. Ids are
        // `vibe-local*` by construction, so this only fires
        // for a caller-built node — refuse rather than mint
        // a provider surfaces would filter as virtual. Not
        // added to `current`: a previously tracked
        // registration under the id is stale-cleaned below.
        if vibe_router_core::is_reserved_provider_id(&node.provider_id) {
            tracing::warn!(
                provider = %node.provider_id,
                "discovered node id is reserved; discovery skipping it"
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
        // The token authenticates only the loopback node
        // (wave 37 audit): a LAN node's registration carries
        // no auth, so routed requests never send
        // `VIBE_LOCAL_TOKEN` to a UDP-discovered address.
        let (auth, fresh_pool, headers) = if token_set && claimed_base_is_loopback(&node.base_url) {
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
        let mut provider = ConfigProvider {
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
            billing: None,
            data_policy: None,
            allow_ollama_client_options: false,
            key_pool: Arc::new(fresh_pool),
            // Trust boundary (see ConfigProvider docs): this
            // mark is what lets the transport execute a
            // peer-validated local node under the default
            // SSRF policy. It is set only here, from the
            // claimed base discovery validated (UDP claims
            // must match the replying peer; HTTP fallbacks
            // are operator-configured), and the transport
            // re-checks that the claim is local and the URL
            // still matches it on every request.
            discovery_claim_base: Some(node.base_url.clone()),
        };
        // Preserve the live pool (cooldowns, in-flight, backoff,
        // auth retirement) only when it was built for this exact
        // endpoint presented the same way: a token appearing or
        // disappearing changes the key set, and the same id
        // surviving a scheme/host move (http -> https, same
        // host:port) is a new endpoint — a key retired at the
        // old one must not bench the new one.
        if let Some(existing) = &existing {
            if crate::same_pool_identity(existing, &provider) {
                provider.key_pool = existing.key_pool.clone();
            }
        }
        let installed = registry.set_runtime_provider_if(
            provider,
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
    let client = crate::default_client();
    let nodes = discover(&cfg, &client).await;
    reconcile(registry, &nodes, tracked, &cfg.token_env);
}

/// `vibe-local` for the canonical loopback node
/// (127.0.0.1/localhost on the default port — this id is
/// stable and must not gain a suffix), otherwise
/// `vibe-local-<sanitized-host>`, with `-<port>` appended when
/// the effective port is non-default so two nodes on one host
/// at different ports never collide.
///
/// Derived from the parsed URL, never the raw claim string
/// (wave 66 audit): parsing normalizes scheme/host case and
/// IPv4 shorthand/hex spellings, so every spelling of one
/// endpoint names the same id. An unparseable base never
/// reaches here from `fetch_node`; it still gets a
/// deterministic sanitized id rather than a panic.
fn provider_id_for(base: &str) -> String {
    let Some(url) = parse_claimed_base(base) else {
        let sanitized: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        return format!("vibe-local-{sanitized}");
    };
    let host = claimed_host(&url);
    let effective_port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    if (host == "127.0.0.1" || host == "localhost") && effective_port == DEFAULT_HTTP_PORT {
        return "vibe-local".to_string();
    }
    let sanitized: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if effective_port == DEFAULT_HTTP_PORT {
        format!("vibe-local-{sanitized}")
    } else {
        format!("vibe-local-{sanitized}-{effective_port}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        claimed_base_is_local_peer, claimed_base_is_loopback, fnv1a_16, model_spec_from_entry,
        node_token, parse_claimed_base, provider_id_for, select_bases,
    };

    #[test]
    fn invalid_token_env_name_is_unset_not_panic_wave88() {
        // Wave 88 batch A: an invalid token env name reads
        // as unset, like a missing variable, and is never
        // looked up.
        assert_eq!(node_token("A=B", false), None);
        assert_eq!(node_token("A\0B", false), None);
    }

    #[test]
    fn zero_context_and_max_output_ingest_as_unknown() {
        // M9: same placeholder guard as the catalog feed.
        let spec = model_spec_from_entry(&serde_json::json!({
            "id": "m", "context_length": 0, "max_output": 0
        }))
        .unwrap();
        assert_eq!(spec.context, None);
        assert_eq!(spec.max_output, None);
        let spec = model_spec_from_entry(&serde_json::json!({
            "id": "m", "context_length": 64000, "max_output": 2048
        }))
        .unwrap();
        assert_eq!(spec.context, Some(64000));
        assert_eq!(spec.max_output, Some(2048));
    }

    #[test]
    fn overlong_or_control_model_ids_drop() {
        // Wave 38 audit: ids are capped at 256 bytes and may
        // not carry control characters (whitespace already
        // dropped; \u{1} and \u{7f} are not whitespace).
        let at_cap = "m".repeat(256);
        assert!(model_spec_from_entry(&serde_json::json!({ "id": at_cap })).is_some());
        let over_cap = "m".repeat(257);
        assert!(model_spec_from_entry(&serde_json::json!({ "id": over_cap })).is_none());
        for id in ["a\u{1}b", "a\u{7f}b", "\u{1b}[31mred"] {
            assert!(
                model_spec_from_entry(&serde_json::json!({ "id": id })).is_none(),
                "{id:?}"
            );
        }
    }

    #[test]
    fn canonical_loopback_node_is_vibe_local() {
        assert_eq!(provider_id_for("http://127.0.0.1:20129"), "vibe-local");
        assert_eq!(provider_id_for("http://localhost:20129"), "vibe-local");
    }

    #[test]
    fn provider_id_uses_normalized_base_spelling() {
        // Wave 66 audit: validation parses the claimed base
        // as a URL (host lowercased, IPv4 shorthand/hex
        // normalized), but the id was derived from the raw
        // string, so one node answering under two spellings
        // registered twice under two ids and the canonical
        // dedupe never saw them as the same node.
        for base in [
            "http://LOCALHOST:20129",
            "http://127.1:20129",
            "http://0x7f.0.0.1:20129",
        ] {
            assert_eq!(provider_id_for(base), "vibe-local", "{base}");
        }
        assert_eq!(
            provider_id_for("http://POCKET.Worker.LAN:20129"),
            "vibe-local-pocket-worker-lan"
        );
        // Scheme case decides the effective default port.
        assert_eq!(
            provider_id_for("HTTPS://192.168.1.50"),
            provider_id_for("https://192.168.1.50:443")
        );
        assert_eq!(
            provider_id_for("https://192.168.1.50"),
            "vibe-local-192-168-1-50-443"
        );
    }

    #[test]
    fn trailing_dot_and_mapped_spellings_are_the_same_node() {
        // Wave 67 audit: a trailing dot is insignificant in
        // DNS and an IPv4-mapped IPv6 literal names the same
        // address, but neither spelling canonicalized — the
        // same node registered under a second provider id,
        // `localhost.` was not judged loopback (node token
        // withheld, no SSRF exemption, UDP claim rejected),
        // and duplicate spellings filled discovery slots.
        for base in [
            "http://localhost.:20129",
            "http://LOCALHOST.:20129",
            "http://[::ffff:127.0.0.1]:20129",
            "http://[::ffff:7f00:1]:20129",
        ] {
            assert_eq!(provider_id_for(base), "vibe-local", "{base}");
            assert!(claimed_base_is_loopback(base), "{base} is loopback");
        }
        assert_eq!(
            provider_id_for("http://pocket.worker.lan.:20129"),
            "vibe-local-pocket-worker-lan"
        );
        assert_eq!(
            provider_id_for("http://[::ffff:192.168.1.50]:20129"),
            "vibe-local-192-168-1-50"
        );
        // The canonical serialization itself drops the dot /
        // mapped form, so dedupe sees one base.
        assert_eq!(
            parse_claimed_base("http://localhost.:20129")
                .unwrap()
                .as_str(),
            "http://localhost:20129/"
        );
        assert_eq!(
            parse_claimed_base("http://[::ffff:127.0.0.1]:20129")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:20129/"
        );
        // A UDP claim spelled `localhost.` from a loopback
        // peer is the local node, like `localhost`.
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        assert!(claimed_base_is_local_peer("http://localhost.:20129", lo));
        // Duplicate spellings dedupe before the cap, in
        // canonical form.
        let selected = select_bases(
            vec![
                "http://localhost.:20129".to_string(),
                "http://[::ffff:192.168.1.50]:20129".to_string(),
            ],
            &[
                "http://localhost:20129".to_string(),
                "http://192.168.1.50:20129".to_string(),
            ],
            8,
        );
        assert_eq!(
            selected,
            [
                "http://localhost:20129".to_string(),
                "http://192.168.1.50:20129".to_string()
            ]
        );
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
        assert!(!claimed_base_is_loopback("http://10.0.0.5:20129"));
        assert!(!claimed_base_is_loopback("https://api.example.com"));
    }
    #[test]
    fn claimed_base_validation_rejects_bad_ports_and_shapes() {
        assert!(parse_claimed_base("http://127.0.0.1:20129").is_some());
        assert!(parse_claimed_base("http://[::1]:20129").is_some());
        assert!(parse_claimed_base("https://192.168.1.50").is_some());
        for bad in [
            "http://127.0.0.1:99999",
            "http://127.0.0.1:abc",
            "http://user:pass@127.0.0.1:20129",
            "http://127.0.0.1:20129/path",
            "http://127.0.0.1:20129/?q=1",
            "ftp://127.0.0.1:20129",
            "127.0.0.1:20129",
            "",
        ] {
            assert!(parse_claimed_base(bad).is_none(), "{bad}");
        }
        // IPv6 loopback without a port is loopback (the old
        // string split mangled it).
        assert!(claimed_base_is_loopback("http://[::1]"));
    }

    #[test]
    fn token_gate_is_loopback_only() {
        // Wave 37 audit: the node token rides only to
        // loopback bases; every LAN spelling is out.
        for base in [
            "http://127.0.0.1:20129",
            "http://127.5.0.9:20129",
            "http://localhost:20129",
            "http://LOCALHOST:20129",
            "http://[::1]:20129",
            "http://[::ffff:127.0.0.1]:20129",
        ] {
            assert!(claimed_base_is_loopback(base), "{base}");
        }
        for base in [
            "http://192.168.1.50:20129",
            "http://10.0.0.5:20129",
            "http://172.16.0.5:20129",
            "http://169.254.1.5:20129",
            "http://[fe80::1]:20129",
            "http://[fd00::1]:20129",
            "http://pocket.worker.lan:20129",
            "https://api.example.com",
            "http://user:pass@127.0.0.1:20129",
        ] {
            assert!(!claimed_base_is_loopback(base), "{base}");
        }
    }

    #[test]
    fn select_bases_dedupes_before_cap_and_reserves_fallback() {
        let fallbacks = vec!["http://127.0.0.1:20129".to_string()];
        // 40 duplicate claims + 40 distinct: fallback survives and
        // duplicates consume one slot.
        let mut udp: Vec<String> = (0..40)
            .map(|_| "http://127.0.0.1:30000".to_string())
            .collect();
        udp.extend((0..40).map(|i| format!("http://127.0.0.1:{}", 31000 + i)));
        let selected = select_bases(udp, &fallbacks, 32);
        assert_eq!(selected.len(), 32);
        assert_eq!(selected[0], "http://127.0.0.1:20129", "fallback reserved");
        assert_eq!(
            selected
                .iter()
                .filter(|b| b.as_str() == "http://127.0.0.1:30000")
                .count(),
            1,
            "duplicates deduped before the cap"
        );
    }

    #[test]
    fn fnv1a_suffix_is_stable_across_restarts() {
        // Published FNV-1a 64-bit test vectors, low 16 bits.
        // A rediscovered node must keep its provider id, so the
        // suffix algorithm is specified, not hasher-dependent.
        assert_eq!(fnv1a_16(b""), 0x2325);
        assert_eq!(fnv1a_16(b"a"), 0xec8c);
        assert_eq!(fnv1a_16(b"foobar"), 0x67e8);
    }
}
