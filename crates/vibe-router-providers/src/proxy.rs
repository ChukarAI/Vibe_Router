//! Smart proxy diversification, tagged proxy pools, and Cloudflare Worker Relay.
//!
//! Reduces account/IP churn and proxy-bleed (no guarantee against
//! upstream bans):
//!   * Tagged proxy pools (`cf-worker`, `datacenter`, `residential`, `direct`).
//!   * Sticky IP affinity hashing: `proxy_index = fnv1a(key_identifier) % matching_pool.len()`.
//!     Each API key consistently routes through the same proxy instance to avoid IP-hopping fraud flags.
//!   * Built-in Cloudflare Worker Reverse-Proxy Relay script ready to deploy.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// Ready-to-deploy Cloudflare Worker JavaScript reverse-proxy relay script.
pub const CLOUDFLARE_WORKER_SCRIPT: &str = r#"/**
 * Vibe Router - Cloudflare Worker Relay
 * High-performance edge reverse-proxy for LLM APIs with SSE streaming support.
 *
 * Usage:
 *   1. Create a Cloudflare Worker (Workers & Pages -> Create Application -> Quick edit).
 *   2. Paste this entire script into the Worker's code editor and deploy.
 *   3. REQUIRED: set a Worker secret named RELAY_SECRET (Settings ->
 *      Variables and Secrets) to a long random value, and export the same
 *      value as VIBE_ROUTER_RELAY_SECRET in the Router's environment.
 *      Without it this relay refuses every request - an unauthenticated
 *      relay would be an open proxy on your Cloudflare account.
 *   4. Register the worker URL in Vibe Router as a proxy with tag `cf-worker`:
 *      vibe-router proxy add https://your-worker.your-subdomain.workers.dev --tag cf-worker
 *
 * Supported Headers:
 *   * X-Relay-Secret: Must match the Worker's RELAY_SECRET.
 *   * X-Target-URL: Overrides the upstream destination (e.g. https://api.openai.com/v1/chat/completions).
 *   * Authorization / X-API-Key: Forwarded directly to upstream.
 */

function secretMatches(provided, expected) {
  if (!provided || !expected || provided.length !== expected.length) return false;
  let diff = 0;
  for (let i = 0; i < provided.length; i++) {
    diff |= provided.charCodeAt(i) ^ expected.charCodeAt(i);
  }
  return diff === 0;
}

export default {
  async fetch(request, env, ctx) {
    if (!env.RELAY_SECRET) {
      return new Response(JSON.stringify({
        error: { message: "relay not configured: set the RELAY_SECRET Worker secret", type: "relay_error" }
      }), { status: 503, headers: { "Content-Type": "application/json" } });
    }
    if (!secretMatches(request.headers.get("X-Relay-Secret"), env.RELAY_SECRET)) {
      return new Response(JSON.stringify({
        error: { message: "unauthorized relay request", type: "relay_error" }
      }), { status: 401, headers: { "Content-Type": "application/json" } });
    }
    if (request.method === "OPTIONS") {
      return new Response(null, {
        status: 204,
        headers: {
          "Access-Control-Allow-Origin": "*",
          "Access-Control-Allow-Methods": "GET, POST, PUT, DELETE, OPTIONS",
          "Access-Control-Allow-Headers": "*",
          "Access-Control-Max-Age": "86400",
        },
      });
    }

    const url = new URL(request.url);
    let target = request.headers.get("X-Target-URL");
    if (!target) {
      target = "https://api.openai.com" + url.pathname + url.search;
    }

    const upstreamUrl = new URL(target);
    const newHeaders = new Headers(request.headers);
    newHeaders.delete("X-Target-URL");
    newHeaders.delete("X-Relay-Secret");
    newHeaders.set("Host", upstreamUrl.host);

    const upstreamReq = new Request(upstreamUrl.toString(), {
      method: request.method,
      headers: newHeaders,
      body: request.body,
      // Never follow redirects with the forwarded credentials:
      // a 3xx is surfaced to the router as-is (status + Location),
      // exactly like the router's own no-redirect transport. A
      // provider that legitimately redirects must be configured
      // at its final URL.
      redirect: "manual",
    });

    try {
      const response = await fetch(upstreamReq);
      const respHeaders = new Headers(response.headers);
      respHeaders.set("Access-Control-Allow-Origin", "*");
      respHeaders.set("X-Relayed-By", "Vibe-Router-Worker-Relay");

      return new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers: respHeaders,
      });
    } catch (err) {
      return new Response(JSON.stringify({
        error: {
          message: "Cloudflare Worker Relay upstream connect failed: " + err.message,
          type: "relay_error"
        }
      }), {
        status: 502,
        headers: {
          "Content-Type": "application/json",
          "Access-Control-Allow-Origin": "*",
        }
      });
    }
  }
};
"#;

/// Proxy tier tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyTag {
    CfWorker,
    Datacenter,
    Residential,
    Direct,
}

impl FromStr for ProxyTag {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cf-worker" | "cf_worker" | "cfworker" => Ok(ProxyTag::CfWorker),
            "datacenter" | "dc" => Ok(ProxyTag::Datacenter),
            "residential" | "res" => Ok(ProxyTag::Residential),
            "direct" => Ok(ProxyTag::Direct),
            other => Err(format!("unknown proxy tag: `{other}`")),
        }
    }
}

impl std::fmt::Display for ProxyTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProxyTag::CfWorker => write!(f, "cf-worker"),
            ProxyTag::Datacenter => write!(f, "datacenter"),
            ProxyTag::Residential => write!(f, "residential"),
            ProxyTag::Direct => write!(f, "direct"),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_weight() -> u32 {
    1
}

/// Where a proxy entry came from. `Stored` entries are
/// operator-authored (admin API / restored from storage) and
/// get the transport's use-time literal SSRF re-check: a
/// stored local/private proxy created while
/// `allow_local_upstreams` was on must stop serving when a
/// reload turns it off. `Discovered` entries (host env,
/// probed local VPN ports) are local by construction and
/// exempt — that is their whole point. Serialized additively
/// on `GET /api/proxies`; absent in older payloads = `Stored`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProxyOrigin {
    #[default]
    Stored,
    Discovered,
}

/// A registered proxy endpoint.
///
/// `Debug` is manual: the URL routinely embeds `user:pass@`
/// credentials (and query tokens), which a derived impl would
/// print verbatim.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyEntry {
    pub id: String,
    /// Upstream proxy URL, e.g. `http://proxy.internal:8080` or `https://worker.subdomain.workers.dev`
    pub url: String,
    pub tag: ProxyTag,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default)]
    pub origin: ProxyOrigin,
}

impl std::fmt::Debug for ProxyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyEntry")
            .field("id", &self.id)
            .field("url", &vibe_router_core::redact_url_for_log(&self.url))
            .field("tag", &self.tag)
            .field("enabled", &self.enabled)
            .field("weight", &self.weight)
            .field("origin", &self.origin)
            .finish()
    }
}

impl ProxyEntry {
    pub fn new(id: impl Into<String>, url: impl Into<String>, tag: ProxyTag) -> Self {
        Self {
            id: id.into(),
            url: url.into(),
            tag,
            enabled: true,
            weight: 1,
            origin: ProxyOrigin::Stored,
        }
    }

    /// Mark this entry auto-discovered (env / local probe).
    pub fn discovered(mut self) -> Self {
        self.origin = ProxyOrigin::Discovered;
        self
    }
}

/// FNV-1a 64-bit hash for deterministic sticky affinity.
pub fn fnv1a_hash(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deterministic sticky proxy index for a key identifier over a pool of size `pool_len`.
pub fn sticky_proxy_index(key_identifier: &str, pool_len: usize) -> usize {
    if pool_len == 0 {
        0
    } else {
        (fnv1a_hash(key_identifier) as usize) % pool_len
    }
}

/// Thread-safe manager for tagged proxies.
///
/// `Debug` is manual and delegates to [`ProxyEntry`]'s redacting
/// impl, so pool dumps never print proxy credentials.
#[derive(Default, Clone)]
pub struct ProxyPool {
    inner: Arc<RwLock<ProxyPoolInner>>,
}

/// Visible entries plus discovered entries shadowed by a
/// stored entry with the same id. Deleting the stored entry
/// reveals the shadow instead of losing the discovered proxy
/// until the next restart/discovery pass (the provider
/// registry's shadowed-runtime layering, for proxies).
#[derive(Default)]
struct ProxyPoolInner {
    proxies: Vec<ProxyEntry>,
    shadowed_discovered: HashMap<String, ProxyEntry>,
}

impl std::fmt::Debug for ProxyPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyPool")
            .field("proxies", &self.inner.read().proxies)
            .finish()
    }
}

impl ProxyPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_proxies(proxies: Vec<ProxyEntry>) -> Self {
        let pool = Self::new();
        for proxy in proxies {
            match proxy.origin {
                ProxyOrigin::Stored => pool.add(proxy),
                ProxyOrigin::Discovered => {
                    pool.add_if_absent(proxy);
                }
            }
        }
        pool
    }

    /// Add or update a proxy entry by id. A stored entry
    /// displacing a discovered one stashes the discovered
    /// entry as a shadow (revealed when the stored entry is
    /// deleted); a discovered entry arriving over a stored one
    /// is stashed the same way and never displaces it.
    pub fn add(&self, proxy: ProxyEntry) {
        let mut inner = self.inner.write();
        if let Some(existing) = inner.proxies.iter().find(|p| p.id == proxy.id).cloned() {
            match (existing.origin, proxy.origin) {
                (ProxyOrigin::Discovered, ProxyOrigin::Stored) => {
                    inner.shadowed_discovered.insert(proxy.id.clone(), existing);
                }
                (ProxyOrigin::Stored, ProxyOrigin::Discovered) => {
                    inner.shadowed_discovered.insert(proxy.id.clone(), proxy);
                    return;
                }
                _ => {}
            }
        }
        inner.proxies.retain(|p| p.id != proxy.id);
        inner.proxies.push(proxy);
    }

    /// Add a proxy entry only when no entry with its id exists,
    /// returning whether it was inserted. Discovery uses this so
    /// a stored/configured entry (including one the operator
    /// disabled or reweighted) always wins over a rediscovered
    /// candidate with the same id; the refused discovered
    /// candidate is stashed as a shadow, so deleting the stored
    /// entry later reveals it instead of losing it until the
    /// next discovery pass.
    pub fn add_if_absent(&self, proxy: ProxyEntry) -> bool {
        let mut inner = self.inner.write();
        if let Some(existing) = inner.proxies.iter().find(|p| p.id == proxy.id) {
            if existing.origin == ProxyOrigin::Stored && proxy.origin == ProxyOrigin::Discovered {
                inner.shadowed_discovered.insert(proxy.id.clone(), proxy);
            }
            return false;
        }
        inner.proxies.push(proxy);
        true
    }

    /// Delete a proxy entry by id. Deleting a stored entry
    /// that shadowed a discovered one reveals the shadow (it
    /// becomes the visible entry; deleting again then hits
    /// the caller's discovered-only refusal).
    pub fn remove(&self, id: &str) -> bool {
        let mut inner = self.inner.write();
        let len_before = inner.proxies.len();
        inner.proxies.retain(|p| p.id != id);
        if inner.proxies.len() < len_before {
            if let Some(shadow) = inner.shadowed_discovered.remove(id) {
                inner.proxies.push(shadow);
            }
            true
        } else {
            inner.shadowed_discovered.remove(id).is_some()
        }
    }

    /// List all registered (visible) proxies. Shadowed
    /// discovered entries are not listed until revealed.
    pub fn list(&self) -> Vec<ProxyEntry> {
        self.inner.read().proxies.clone()
    }

    /// Number of active proxies.
    pub fn len(&self) -> usize {
        self.inner.read().proxies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().proxies.is_empty()
    }

    /// Auto-discover host environment proxies and local VPN ports (`10808`, `10809`, `7890`, `2080`).
    ///
    /// Discovery only fills gaps: an entry already registered
    /// under a discovered id (restored from storage, or
    /// configured) is kept as-is, so restarting never re-enables
    /// a proxy the operator disabled or resets its weight.
    pub fn auto_discover_local_proxies(&self) {
        // 1. Host proxy environment variables
        let env_keys = [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ];
        for key in &env_keys {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    if self.add_if_absent(ProxyEntry {
                        id: format!("env-{key}"),
                        url: trimmed.to_string(),
                        tag: ProxyTag::Direct,
                        enabled: true,
                        weight: 1,
                        origin: ProxyOrigin::Discovered,
                    }) {
                        tracing::info!(
                            env = key,
                            url = %redact_proxy_url(trimmed),
                            "discovered host proxy from env"
                        );
                    }
                    break;
                }
            }
        }

        // 2. Probe common local VPN ports (v2ray, Clash, Mihomo, Surge)
        let local_ports = [
            ("local-vpn-10808", "127.0.0.1:10808"),
            ("local-vpn-10809", "127.0.0.1:10809"),
            ("local-vpn-7890", "127.0.0.1:7890"),
            ("local-vpn-2080", "127.0.0.1:2080"),
        ];

        for (id, addr_str) in &local_ports {
            if let Ok(addr) = addr_str.parse() {
                if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(50))
                    .is_ok()
                    && self.add_if_absent(ProxyEntry {
                        id: id.to_string(),
                        url: format!("http://{addr_str}"),
                        tag: ProxyTag::Direct,
                        enabled: true,
                        weight: 1,
                        origin: ProxyOrigin::Discovered,
                    })
                {
                    tracing::info!(
                        id = id,
                        addr = addr_str,
                        "discovered active local VPN proxy"
                    );
                }
            }
        }
    }

    /// Select a sticky proxy deterministically for
    /// `key_identifier` with optional tag whitelist, weighted
    /// by each entry's `weight`: the hash lands in
    /// `[0, total_weight)` and a cumulative walk picks the
    /// entry whose span contains it, so a weight-3 proxy
    /// takes ~3x the keys of a weight-1 sibling while every
    /// key still sticks to one proxy. All weights 1 (the
    /// default) is exactly the old unweighted index.
    pub fn select_sticky(
        &self,
        key_identifier: &str,
        tag_whitelist: Option<&[ProxyTag]>,
    ) -> Option<ProxyEntry> {
        self.select_sticky_filtered(key_identifier, tag_whitelist, true)
    }

    /// [`Self::select_sticky`] with stored (runtime/admin-
    /// added) entries optionally excluded (wave 79 batch C):
    /// a provider whose secrets are host `env:`/`file:`
    /// references must never send its resolved secret
    /// through an admin-chosen relay, so the transport
    /// selects with `allow_stored = false` for it and only
    /// discovered (host-environment) proxies remain
    /// eligible; with none, traffic goes direct. Literal-key
    /// providers keep the full pool.
    pub fn select_sticky_filtered(
        &self,
        key_identifier: &str,
        tag_whitelist: Option<&[ProxyTag]>,
        allow_stored: bool,
    ) -> Option<ProxyEntry> {
        let inner = self.inner.read();
        let matching: Vec<&ProxyEntry> = inner
            .proxies
            .iter()
            .filter(|p| p.enabled)
            .filter(|p| allow_stored || p.origin != ProxyOrigin::Stored)
            .filter(|p| {
                if let Some(tags) = tag_whitelist {
                    tags.contains(&p.tag)
                } else {
                    true
                }
            })
            .collect();

        if matching.is_empty() {
            return None;
        }
        let total_weight: u64 = matching.iter().map(|p| u64::from(p.weight.max(1))).sum();
        let mut slot = fnv1a_hash(key_identifier) % total_weight;
        for entry in &matching {
            let weight = u64::from(entry.weight.max(1));
            if slot < weight {
                return Some((*entry).clone());
            }
            slot -= weight;
        }
        // Unreachable: slot < total_weight and the walk
        // subtracts exactly total_weight.
        matching.last().map(|entry| (*entry).clone())
    }
}

/// Parse a `NO_PROXY`-style list into normalized entries: comma- or
/// whitespace-separated, trimmed, lowercased, empties dropped. Entry
/// forms honored by [`should_bypass_proxy`]: `*` (all hosts), a domain
/// (`example.com` or `.example.com`, matching the domain and its
/// subdomains), a literal IP (`127.0.0.1`, `::1`, `[::1]`), a CIDR
/// range (`192.168.1.0/24`, `fd00::/8`), and any of the host forms
/// with a `:port` suffix restricting the match to that port.
pub fn parse_no_proxy_entries(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t'])
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect()
}

/// The operator's `NO_PROXY` / `no_proxy` entries (uppercase wins,
/// matching reqwest's own `NoProxy::from_env` precedence). Read once
/// per proxy-client build; a changed environment needs a restart,
/// exactly like the system-proxy handling of the direct client.
pub fn no_proxy_entries_from_env() -> Vec<String> {
    match std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
        Ok(raw) => parse_no_proxy_entries(&raw),
        Err(_) => Vec::new(),
    }
}

/// Whether a request to `url` must bypass the forward proxy and go
/// direct. Two reasons:
///
///   * the target is local — loopback (127.0.0.0/8, `::1`,
///     `localhost` and its subdomains), RFC1918 / unique-local
///     private, link-local (169.254.0.0/16, fe80::/10), unspecified /
///     0.0.0.0/8, or an mDNS `.local` name. An egress proxy cannot
///     reach the operator's own loopback/LAN upstreams (a local
///     key-relay, Ollama, Vibe Local): sending those through it
///     fails with a connect error that masquerades as the upstream
///     being down. Public hosts are unaffected and still proxy.
///   * the host matches a `NO_PROXY` entry (see
///     [`parse_no_proxy_entries`]).
///
/// Deliberately literal-only: the decision inspects the URL's host
/// as written (IP literal, `localhost`, `.local`) and never resolves
/// DNS — a public hostname that resolves privately is the SSRF
/// guard's concern, not the proxy decision's, and a lookup here
/// would stall every request on the resolver.
pub fn should_bypass_proxy(url: &url::Url, no_proxy: &[String]) -> bool {
    let Some(host) = url.host() else {
        // No host to proxy to; reqwest connects direct anyway.
        return true;
    };
    let local = match host {
        url::Host::Ipv4(ip) => is_local_ip(&std::net::IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => is_local_ip(&std::net::IpAddr::V6(ip)),
        url::Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost"
                || domain.ends_with(".localhost")
                || domain == "local"
                || domain.ends_with(".local")
        }
    };
    local
        || no_proxy
            .iter()
            .any(|entry| no_proxy_entry_matches(entry, url))
}

/// Loopback / private / link-local / unspecified literal addresses:
/// the ranges an egress proxy must never be asked to reach.
fn is_local_ip(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        std::net::IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                // fe80::/10 link-local, fc00::/7 unique-local.
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xfe00) == 0xfc00
                || v6
                    .to_ipv4_mapped()
                    .or_else(|| v6.to_ipv4())
                    .is_some_and(|v4| is_local_ip(&std::net::IpAddr::V4(v4)))
        }
    }
}

/// One normalized `NO_PROXY` entry against a target URL. Literal
/// matching only — no DNS (see [`should_bypass_proxy`]).
fn no_proxy_entry_matches(entry: &str, url: &url::Url) -> bool {
    if entry == "*" {
        return true;
    }
    // Tolerate a scheme/path in the entry (`http://host/`): only the
    // authority is meaningful in a bypass list.
    let entry = match entry.split_once("://") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next().unwrap_or(rest),
        None => entry,
    };
    // Optional `:port` restriction. A bare IPv6 literal contains
    // colons of its own, so only split when what remains is a
    // hostname/IPv4 (no colon) or a bracketed IPv6.
    let (host_part, port_part) = split_entry_port(entry);
    if let Some(port) = port_part {
        if url.port_or_known_default() != Some(port) {
            return false;
        }
    }
    let host_part = host_part
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host_part)
        .trim_start_matches('.')
        .trim_end_matches('.');
    if host_part.is_empty() {
        return false;
    }
    // CIDR entry: matches a literal IP inside the range.
    if let Some((addr, prefix)) = host_part.split_once('/') {
        if let (Ok(network), Ok(prefix)) = (addr.parse::<std::net::IpAddr>(), prefix.parse::<u32>())
        {
            return match url.host() {
                Some(url::Host::Ipv4(ip)) => {
                    cidr_contains(&network, prefix, &std::net::IpAddr::V4(ip))
                }
                Some(url::Host::Ipv6(ip)) => {
                    cidr_contains(&network, prefix, &std::net::IpAddr::V6(ip))
                }
                _ => false,
            };
        }
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => host_part
            .parse::<std::net::IpAddr>()
            .is_ok_and(|entry_ip| entry_ip == std::net::IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => host_part
            .parse::<std::net::IpAddr>()
            .is_ok_and(|entry_ip| entry_ip == std::net::IpAddr::V6(ip)),
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == host_part || domain.ends_with(&format!(".{host_part}"))
        }
        None => false,
    }
}

/// Split a trailing `:port` off a `NO_PROXY` entry when it is
/// unambiguously a port (see [`no_proxy_entry_matches`]).
fn split_entry_port(entry: &str) -> (&str, Option<u16>) {
    if let Some(rest) = entry.strip_prefix('[') {
        // `[::1]` or `[::1]:8080`.
        if let Some((inside, after)) = rest.split_once(']') {
            if after.is_empty() {
                return (entry, None);
            }
            if let Some(port) = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()) {
                // Keep the brackets; the caller strips them. The
                // host slice must come from `entry`, so recompute
                // its length: `[` + inside + `]`.
                return (&entry[..inside.len() + 2], Some(port));
            }
        }
        return (entry, None);
    }
    match entry.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => match port.parse::<u16>() {
            Ok(port) => (host, Some(port)),
            Err(_) => (entry, None),
        },
        _ => (entry, None),
    }
}

/// Whether `ip` lies inside `network/prefix`. Families must match;
/// an over-long prefix matches nothing.
fn cidr_contains(network: &std::net::IpAddr, prefix: u32, ip: &std::net::IpAddr) -> bool {
    let (network_bits, ip_bits, width) = match (network, ip) {
        (std::net::IpAddr::V4(n), std::net::IpAddr::V4(i)) => {
            (u32::from(*n) as u128, u32::from(*i) as u128, 32)
        }
        (std::net::IpAddr::V6(n), std::net::IpAddr::V6(i)) => (u128::from(*n), u128::from(*i), 128),
        _ => return false,
    };
    if prefix > width {
        return false;
    }
    if prefix == 0 {
        return true;
    }
    let shift = width - prefix;
    (network_bits >> shift) == (ip_bits >> shift)
}

/// Redact userinfo (`user:pass@`) from a proxy URL for logging.
/// Proxy URLs routinely embed credentials, and the invalid-proxy /
/// fallback paths logged the raw URL — putting the proxy password
/// in the log file. Anything that is not recognizably
/// `scheme://userinfo@host...` is returned unchanged; a string with
/// an `@` before any `/` after the scheme always has its userinfo
/// replaced, parseable or not (fail closed on the secret).
pub fn redact_proxy_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    match authority.rfind('@') {
        Some(at) => format!("{}://***@{}", &url[..scheme_end], &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// Redact a URL for a log line: userinfo plus the whole query
/// string and fragment, either of which can carry a credential
/// (query tokens, signed-URL tokens). Feed/proxy URLs are
/// operator-configured and routinely credentialed; a mismatch
/// or failure log must never echo the secret back. The shared
/// implementation lives in core so every crate's `Debug` impl
/// redacts identically; this wrapper keeps the established
/// providers path.
pub fn redact_url_for_log(url: &str) -> String {
    vibe_router_core::redact_url_for_log(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sticky_affinity_hashing_consistency() {
        let key_a = "sk-live-alpha-123456789";
        let key_b = "sk-live-beta-987654321";
        let pool_size = 5;

        let idx_a1 = sticky_proxy_index(key_a, pool_size);
        let idx_a2 = sticky_proxy_index(key_a, pool_size);
        let idx_b = sticky_proxy_index(key_b, pool_size);

        assert_eq!(
            idx_a1, idx_a2,
            "identical key must yield identical proxy index"
        );
        assert!(idx_a1 < pool_size);
        assert!(idx_b < pool_size);
    }

    #[test]
    fn test_proxy_pool_tag_filtering() {
        let pool = ProxyPool::new();
        pool.add(ProxyEntry::new(
            "p1",
            "http://worker.test",
            ProxyTag::CfWorker,
        ));
        pool.add(ProxyEntry::new(
            "p2",
            "http://dc.test",
            ProxyTag::Datacenter,
        ));
        pool.add(ProxyEntry::new(
            "p3",
            "http://res.test",
            ProxyTag::Residential,
        ));

        let key = "sk-test-key";

        // Filter only cf-worker
        let selected_cf = pool
            .select_sticky(key, Some(&[ProxyTag::CfWorker]))
            .unwrap();
        assert_eq!(selected_cf.id, "p1");
        assert_eq!(selected_cf.tag, ProxyTag::CfWorker);

        // Filter datacenter or residential
        let selected_other = pool
            .select_sticky(key, Some(&[ProxyTag::Datacenter, ProxyTag::Residential]))
            .unwrap();
        assert!(selected_other.id == "p2" || selected_other.id == "p3");

        // Filter tag with no matches
        let none = pool.select_sticky(key, Some(&[ProxyTag::Direct]));
        assert!(none.is_none());
    }

    #[test]
    fn test_proxy_tag_parsing() {
        assert_eq!("cf-worker".parse::<ProxyTag>().unwrap(), ProxyTag::CfWorker);
        assert_eq!(
            "datacenter".parse::<ProxyTag>().unwrap(),
            ProxyTag::Datacenter
        );
        assert_eq!(
            "residential".parse::<ProxyTag>().unwrap(),
            ProxyTag::Residential
        );
        assert_eq!("direct".parse::<ProxyTag>().unwrap(), ProxyTag::Direct);
        assert!("invalid".parse::<ProxyTag>().is_err());
    }

    #[test]
    fn test_cloudflare_worker_script_contains_essentials() {
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("X-Target-URL"));
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("Vibe Router - Cloudflare Worker Relay"));
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("export default"));
    }

    /// Env-mutating discovery tests share `HTTPS_PROXY`; serialize
    /// them so they cannot interleave.
    static ENV_PROXY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_proxy_test_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_PROXY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn test_auto_discover_local_proxies_from_env() {
        let _guard = env_proxy_test_guard();
        std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:9999");
        let pool = ProxyPool::new();
        pool.auto_discover_local_proxies();
        let list = pool.list();
        assert!(list.iter().any(|p| p.url == "http://127.0.0.1:9999"));
        std::env::remove_var("HTTPS_PROXY");
    }

    #[test]
    fn discovery_does_not_overwrite_stored_proxy() {
        // Wave 25: startup discovery ran after stored proxies were
        // restored and `add` replaced by id, so a stored proxy the
        // operator had disabled (or reweighted) came back enabled
        // with weight 1 on every restart. The stored layer wins.
        let _guard = env_proxy_test_guard();
        let pool = ProxyPool::new();
        pool.add(ProxyEntry {
            id: "env-HTTPS_PROXY".to_string(),
            url: "http://stored.example:8080".to_string(),
            tag: ProxyTag::Datacenter,
            enabled: false,
            weight: 7,
            origin: ProxyOrigin::Stored,
        });
        std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:9999");
        pool.auto_discover_local_proxies();
        std::env::remove_var("HTTPS_PROXY");
        let stored: Vec<_> = pool
            .list()
            .into_iter()
            .filter(|p| p.id == "env-HTTPS_PROXY")
            .collect();
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert_eq!(stored[0].url, "http://stored.example:8080");
        assert!(!stored[0].enabled, "disabled stored proxy re-enabled");
        assert_eq!(stored[0].weight, 7);
        assert_eq!(stored[0].tag, ProxyTag::Datacenter);

        // The mechanism both discovery paths share: first writer
        // wins, later candidates with the same id are refused.
        assert!(!pool.add_if_absent(ProxyEntry::new(
            "env-HTTPS_PROXY",
            "http://other.example:8080",
            ProxyTag::Direct,
        )));
        assert!(pool.add_if_absent(ProxyEntry::new(
            "discovered-candidate",
            "http://127.0.0.1:7890",
            ProxyTag::Direct,
        )));
    }

    #[test]
    fn deleting_stored_proxy_reveals_shadowed_discovered() {
        // Stored-over-discovered: the discovered entry is
        // stashed, not destroyed, and delete reveals it.
        let pool = ProxyPool::new();
        assert!(pool.add_if_absent(
            ProxyEntry::new("env-HTTPS_PROXY", "http://127.0.0.1:7890", ProxyTag::Direct)
                .discovered()
        ));
        pool.add(ProxyEntry::new(
            "env-HTTPS_PROXY",
            "http://stored.example:8080",
            ProxyTag::Datacenter,
        ));
        let list = pool.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].origin, ProxyOrigin::Stored);
        assert!(pool.remove("env-HTTPS_PROXY"));
        let list = pool.list();
        assert_eq!(list.len(), 1, "shadow revealed: {list:?}");
        assert_eq!(list[0].origin, ProxyOrigin::Discovered);
        assert_eq!(list[0].url, "http://127.0.0.1:7890");
        // Delete-again removes the discovered entry itself
        // (the API layer 409s before reaching here).
        assert!(pool.remove("env-HTTPS_PROXY"));
        assert!(pool.is_empty());
        assert!(!pool.remove("env-HTTPS_PROXY"));

        // Discovered-after-stored (restart order: restore, then
        // discovery): refused as visible, stashed as shadow.
        let pool = ProxyPool::new();
        pool.add(ProxyEntry::new(
            "env-HTTPS_PROXY",
            "http://stored.example:8080",
            ProxyTag::Datacenter,
        ));
        assert!(!pool.add_if_absent(
            ProxyEntry::new("env-HTTPS_PROXY", "http://127.0.0.1:7890", ProxyTag::Direct)
                .discovered()
        ));
        assert_eq!(pool.list()[0].origin, ProxyOrigin::Stored);
        assert!(pool.remove("env-HTTPS_PROXY"));
        let list = pool.list();
        assert_eq!(list.len(), 1, "shadow revealed: {list:?}");
        assert_eq!(list[0].origin, ProxyOrigin::Discovered);
    }

    #[test]
    fn weighted_sticky_selection_honors_weight() {
        let pool = ProxyPool::new();
        let mut heavy = ProxyEntry::new("heavy", "http://heavy.example", ProxyTag::Direct);
        heavy.weight = 9;
        pool.add(heavy);
        pool.add(ProxyEntry::new(
            "light",
            "http://light.example",
            ProxyTag::Direct,
        ));
        let mut heavy_count = 0;
        for i in 0..1000 {
            let picked = pool.select_sticky(&format!("key-{i}"), None).unwrap();
            // Sticky: same key, same proxy, every time.
            assert_eq!(
                pool.select_sticky(&format!("key-{i}"), None).unwrap().id,
                picked.id
            );
            if picked.id == "heavy" {
                heavy_count += 1;
            }
        }
        assert!(
            (800..=970).contains(&heavy_count),
            "weight 9:1 should take ~90% of keys, got {heavy_count}/1000"
        );

        // All weights 1: identical to the unweighted index.
        let pool = ProxyPool::new();
        for id in ["a", "b", "c", "d"] {
            pool.add(ProxyEntry::new(
                id,
                format!("http://{id}.example"),
                ProxyTag::Direct,
            ));
        }
        for i in 0..200 {
            let key = format!("key-{i}");
            let expected = ["a", "b", "c", "d"][sticky_proxy_index(&key, 4)];
            assert_eq!(pool.select_sticky(&key, None).unwrap().id, expected);
        }
    }

    #[test]
    fn proxy_origin_defaults_to_stored_and_serializes_additively() {
        // Older payloads without `origin` read as stored; new
        // payloads carry it (additive on GET /api/proxies).
        let old: ProxyEntry = serde_json::from_value(serde_json::json!({
            "id": "p", "url": "http://proxy.example", "tag": "direct"
        }))
        .unwrap();
        assert_eq!(old.origin, ProxyOrigin::Stored);
        let shown = serde_json::to_value(old.discovered()).unwrap();
        assert_eq!(shown["origin"], "discovered");
    }

    #[test]
    fn redact_proxy_url_strips_userinfo() {
        assert_eq!(
            redact_proxy_url("http://user:pass@proxy.example:8080"),
            "http://***@proxy.example:8080"
        );
        assert_eq!(
            redact_proxy_url("socks5://user:pass@10.0.0.1:1080/path"),
            "socks5://***@10.0.0.1:1080/path"
        );
        // No userinfo: unchanged. An @ in the path is not userinfo.
        assert_eq!(
            redact_proxy_url("http://proxy.example:8080"),
            "http://proxy.example:8080"
        );
        assert_eq!(
            redact_proxy_url("http://proxy.example/a@b"),
            "http://proxy.example/a@b"
        );
        // Unparseable garbage with userinfo still fails closed.
        assert_eq!(
            redact_proxy_url("ht!tp://user:pass@host"),
            "ht!tp://***@host"
        );
        assert_eq!(redact_proxy_url("not a url"), "not a url");
    }

    #[test]
    fn debug_never_prints_proxy_credentials() {
        let entry = ProxyEntry::new(
            "px",
            "http://user:SENTINEL_PROXY_ENTRY@proxy.example:8080?token=SENTINEL_PROXY_QUERY",
            ProxyTag::Direct,
        );
        let pool = ProxyPool::with_proxies(vec![entry.clone()]);
        for dbg in [format!("{entry:?}"), format!("{pool:?}")] {
            assert!(!dbg.contains("SENTINEL_PROXY_ENTRY"), "{dbg}");
            assert!(!dbg.contains("SENTINEL_PROXY_QUERY"), "{dbg}");
            assert!(dbg.contains("proxy.example"), "{dbg}");
        }
    }

    #[test]
    fn redact_url_for_log_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redact_url_for_log("https://user:pass@feed.example/c.json?api_key=sekrit#frag"),
            "https://***@feed.example/c.json"
        );
        assert_eq!(
            redact_url_for_log("https://feed.example/c.json?token=sekrit"),
            "https://feed.example/c.json"
        );
        assert_eq!(
            redact_url_for_log("https://feed.example/c.json"),
            "https://feed.example/c.json"
        );
    }

    fn bypass(target: &str, no_proxy: &str) -> bool {
        let url = url::Url::parse(target).unwrap();
        should_bypass_proxy(&url, &parse_no_proxy_entries(no_proxy))
    }

    #[test]
    fn local_upstreams_bypass_the_proxy() {
        // Loopback v4 (whole 127/8) and v6, localhost names.
        assert!(bypass("http://127.0.0.1:20142/v1/chat/completions", ""));
        assert!(bypass("http://127.5.0.9:8080/", ""));
        assert!(bypass("http://[::1]:8080/", ""));
        assert!(bypass("http://localhost:11434/", ""));
        assert!(bypass("http://api.localhost:8080/", ""));
        assert!(bypass("http://LOCALHOST.:8080/", ""));
        // RFC1918 private + unique-local v6.
        assert!(bypass("http://10.0.0.5:8080/", ""));
        assert!(bypass("http://172.16.3.4:8080/", ""));
        assert!(bypass("http://172.31.255.1:8080/", ""));
        assert!(bypass("http://192.168.1.20:8080/", ""));
        assert!(bypass("http://[fd00::1]:8080/", ""));
        // Link-local v4/v6 and mDNS .local.
        assert!(bypass("http://169.254.10.1:8080/", ""));
        assert!(bypass("http://[fe80::1]:8080/", ""));
        assert!(bypass("http://ollama.local:11434/", ""));
        // IPv4-mapped loopback.
        assert!(bypass("http://[::ffff:127.0.0.1]:8080/", ""));
    }

    #[test]
    fn public_upstreams_still_proxy() {
        assert!(!bypass("https://api.openai.com/v1/chat/completions", ""));
        assert!(!bypass("https://openrouter.ai/api/v1", ""));
        assert!(!bypass("http://8.8.8.8:8080/", ""));
        // Just outside the private ranges.
        assert!(!bypass("http://172.32.0.1:8080/", ""));
        assert!(!bypass("http://192.169.0.1:8080/", ""));
        assert!(!bypass("http://11.0.0.1:8080/", ""));
        assert!(!bypass("http://[2606:4700::1]:8080/", ""));
        // Lookalike names are not local.
        assert!(!bypass("https://localhost.example.com/", ""));
        assert!(!bypass("https://notlocal.example.com/", ""));
        assert!(!bypass("https://example.local.com/", ""));
    }

    #[test]
    fn no_proxy_entries_are_honored() {
        // Exact domain + subdomain suffix; leading dot equivalent.
        assert!(bypass("https://example.com/", "example.com"));
        assert!(bypass("https://api.example.com/", "example.com"));
        assert!(bypass("https://api.example.com/", ".example.com"));
        assert!(!bypass("https://notexample.com/", "example.com"));
        assert!(!bypass("https://example.com.evil.com/", "example.com"));
        // Wildcard bypasses everything.
        assert!(bypass("https://api.openai.com/", "*"));
        // Literal IPs, bracketed v6, CIDR ranges.
        assert!(bypass("http://198.19.0.1:8080/", "198.19.0.1"));
        assert!(bypass("http://[fd8b::1]:8080/", "[fd8b::1]"));
        assert!(bypass("http://198.19.0.7:8080/", "198.19.0.0/24"));
        assert!(!bypass("http://198.19.1.7:8080/", "198.19.0.0/24"));
        assert!(bypass("http://[fd8b:4f84::9]:8080/", "fd8b::/16"));
        // Port restriction: only the named port bypasses.
        assert!(bypass("http://example.com:8080/", "example.com:8080"));
        assert!(!bypass("http://example.com:9090/", "example.com:8080"));
        assert!(bypass("http://[::1]:8080/", "[::1]:8080"));
        // Whitespace/comma mix, case-insensitive.
        assert!(bypass(
            "https://api.example.com/",
            " localhost, EXAMPLE.com  other.test"
        ));
        // A domain entry never matches an IP host and vice versa
        // (no DNS in the proxy decision).
        assert!(!bypass("http://8.8.8.8/", "example.com"));
        assert!(!bypass("https://example.com/", "8.8.8.8"));
    }

    #[test]
    fn worker_relay_script_fails_closed_without_secret() {
        // The shipped relay must never be an unauthenticated open proxy.
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("env.RELAY_SECRET"));
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("X-Relay-Secret"));
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("unauthorized relay request"));
    }

    #[test]
    fn worker_relay_script_never_follows_redirects_with_credentials() {
        // The relay forwards Authorization / X-API-Key; following
        // a 3xx would re-send them to a host the router never
        // vetted. Manual mode surfaces the 3xx to the router.
        assert!(CLOUDFLARE_WORKER_SCRIPT.contains("redirect: \"manual\""));
        assert!(!CLOUDFLARE_WORKER_SCRIPT.contains("redirect: \"follow\""));
    }
}
