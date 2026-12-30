//! The one SSRF address policy, shared by the catalog registration
//! check and the transport's per-request DNS re-check. The two used
//! to carry duplicate range tables that could drift apart (a range
//! blocked at registration but allowed at execution, or vice versa).
//!
//! Policy: a runtime/feed-authored provider may only target a
//! globally routable unicast address. Everything else — loopback,
//! RFC1918 private, link-local (cloud metadata), CGNAT shared
//! address space, benchmarking/documentation/reserved ranges,
//! multicast, and IPv6 forms that embed an IPv4 address (mapped,
//! compatible, NAT64, 6to4, Teredo) whose embedded address is
//! itself blocked — is refused.
//!
//! One deliberate split between a literal IP written in the URL
//! and an address a hostname *resolves* to. A literal is the
//! feed/operator explicitly choosing that destination, so the
//! full table applies. A DNS answer in the benchmarking range
//! 198.18.0.0/15 or a documentation range (192.0.2.0/24,
//! 198.51.100.0/24, 203.0.113.0/24, 2001:db8::/32) is not a
//! routable target at all: Clash-style fake-IP DNS resolvers
//! hand out exactly those placeholders for public hostnames and
//! intercept the connection, mapping it back to the hostname.
//! Blocking them as resolved answers therefore breaks every
//! public provider behind such a resolver while protecting
//! nothing — there is no host at the placeholder to reach.
//! So resolved answers exempt only those placeholder ranges;
//! every genuinely reachable non-public range (loopback,
//! RFC1918, link-local/metadata, CGNAT, ULA/site-local,
//! multicast, unspecified, and embeddings of a blocked IPv4)
//! stays blocked in both modes.
//!
//! Known residual, deliberately not redesigned here: the check
//! resolves the hostname and the connect resolves it again, so a
//! DNS answer that changes between the two (rebinding TOCTOU) is
//! not pinned. The per-request re-check narrows the window to
//! milliseconds; closing it needs resolver pinning in the HTTP
//! client, which reqwest does not expose.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// True when `ip`, written literally in a URL, must never be
/// dialled for a runtime/feed-authored provider (see module
/// docs for the range policy). Full table, no exemptions.
pub(crate) fn is_blocked_ip(ip: &IpAddr) -> bool {
    is_blocked(ip, false)
}

/// True when `ip`, returned by DNS for a hostname, must never
/// be dialled. Identical to [`is_blocked_ip`] except the
/// fake-IP placeholder ranges (198.18.0.0/15 benchmarking and
/// the documentation ranges) are allowed — see module docs.
pub(crate) fn is_blocked_resolved_ip(ip: &IpAddr) -> bool {
    is_blocked(ip, true)
}

/// Concurrent SSRF DNS checks allowed to occupy the
/// blocking pool (wave 106 batch B). Every send to a
/// runtime/feed provider re-resolves its host, and
/// `lookup_host` runs `getaddrinfo` on the blocking
/// pool with no concurrency cap: a wedged resolver
/// plus a request herd queued unbounded blocking
/// tasks (each caller timed out and failed closed,
/// but the queued lookups kept landing behind it,
/// starving storage scans of the same pool long after
/// the herd gave up). The gate bounds live lookups;
/// a caller that cannot get a permit inside its
/// existing check budget fails exactly as a lookup
/// timeout already did (transport: blocked; catalog:
/// retained, re-checked per request), so no verdict
/// semantics change. 32 is half the production
/// blocking pool (`max_blocking_threads(64)` in the
/// CLI): wave 109 batch B — the old 64 could occupy
/// every blocking thread under a wedged resolver,
/// queueing storage scans behind DNS despite this
/// comment's promise. Half the pool stays with
/// storage/other blocking work, and a healthy
/// resolver still drains a burst far inside the 3 s
/// check budget.
const MAX_CONCURRENT_DNS_CHECKS: usize = 32;
const _: () = assert!(MAX_CONCURRENT_DNS_CHECKS <= 32);

fn dns_gate() -> &'static Arc<tokio::sync::Semaphore> {
    static GATE: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DNS_CHECKS)))
}

/// Resolve `host:port` for an SSRF check, bounded by
/// `timeout` end to end (gate wait plus lookup) and by
/// [`MAX_CONCURRENT_DNS_CHECKS`] live lookups. `None`
/// is every failure shape the callers already treat
/// as unresolvable: gate full past the budget, lookup
/// error, lookup past the budget, empty answer. An IP
/// literal answers itself with no lookup at all (the
/// same answer `lookup_host` echoes back), so literal
/// targets never queue behind a wedged resolver.
pub(crate) async fn resolve_host_bounded(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Option<Vec<SocketAddr>> {
    resolve_host_bounded_detailed(host, port, timeout)
        .await
        .ok()
}

/// Why a gated resolution produced no usable answers
/// (wave 108 batch B): the admin SSRF guard and the
/// webhook pinned-client builder distinguish these
/// verdicts in their errors/retries, where the
/// transport and catalog checks collapse them into
/// `None`. A saturated gate past the budget reads as
/// [`DnsResolveError::Timeout`], the verdict a wedged
/// lookup already produced at those callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsResolveError {
    Timeout,
    Lookup,
    Empty,
}

/// [`resolve_host_bounded`] with the failure verdict
/// kept (wave 108 batch B), for callers outside this
/// crate whose errors distinguish it. Same gate, same
/// budget, same literal shortcut.
pub async fn resolve_host_bounded_detailed(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, DnsResolveError> {
    let literal = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok();
    if let Some(ip) = literal {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    resolve_with_gate_detailed(dns_gate().clone(), host, port, timeout, |host, port| {
        use std::net::ToSocketAddrs;
        (host.as_str(), port)
            .to_socket_addrs()
            .map(|addrs| addrs.collect())
    })
    .await
}

/// [`resolve_host_bounded`] with the gate and the
/// blocking lookup injected, so tests can wedge the
/// resolver deterministically. The permit rides
/// inside the blocking task: a caller that times out
/// abandons the wait, never the accounting, so the
/// cap bounds lookups actually running (the wave-105
/// flight-owns-work lesson), not just callers waiting.
async fn resolve_with_gate_detailed<F>(
    gate: Arc<tokio::sync::Semaphore>,
    host: &str,
    port: u16,
    timeout: Duration,
    lookup: F,
) -> Result<Vec<SocketAddr>, DnsResolveError>
where
    F: FnOnce(String, u16) -> std::io::Result<Vec<SocketAddr>> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let task_deadline = std::time::Instant::now() + timeout;
    let permit = tokio::time::timeout_at(deadline, gate.acquire_owned())
        .await
        .map_err(|_| DnsResolveError::Timeout)?
        .map_err(|_| DnsResolveError::Lookup)?;
    let host = host.to_string();
    // Deadline at enqueue (wave 112 batch B): the
    // permit is acquired inside the budget, but the
    // task itself can queue behind a saturated pool
    // past it; starting the lookup then runs an
    // obsolete getaddrinfo holding the permit beside
    // fresh checks for a caller that already timed
    // out. A task starting past the deadline skips
    // the lookup and frees the permit at once (the
    // caller reads its own timeout verdict either
    // way). The deadline is taken at entry, so gate
    // wait counts against it like pool queue does.
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if std::time::Instant::now() >= task_deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "dns check deadline passed in the blocking pool queue",
            ));
        }
        lookup(host, port)
    });
    match tokio::time::timeout_at(deadline, task).await {
        Ok(Ok(Ok(addrs))) if !addrs.is_empty() => Ok(addrs),
        Ok(Ok(Ok(_))) => Err(DnsResolveError::Empty),
        // A task that skipped its lookup past the
        // deadline (or a lookup that itself timed out)
        // is the timeout verdict, not a lookup failure
        // (wave 156 batch B): with a zero/tiny budget
        // the task can return before `timeout_at`
        // fires, and collapsing it to `Lookup` made the
        // admin guard answer a terminal could-not-
        // resolve 400 for a budget that simply ran out.
        Ok(Ok(Err(e))) if e.kind() == std::io::ErrorKind::TimedOut => Err(DnsResolveError::Timeout),
        Ok(_) => Err(DnsResolveError::Lookup),
        Err(_) => Err(DnsResolveError::Timeout),
    }
}

/// [`resolve_with_gate_detailed`] collapsed to the
/// transport/catalog `None` verdict; kept for the
/// wave-106 gate test's original shape.
#[cfg(test)]
async fn resolve_with_gate<F>(
    gate: Arc<tokio::sync::Semaphore>,
    host: &str,
    port: u16,
    timeout: Duration,
    lookup: F,
) -> Option<Vec<SocketAddr>>
where
    F: FnOnce(String, u16) -> std::io::Result<Vec<SocketAddr>> + Send + 'static,
{
    resolve_with_gate_detailed(gate, host, port, timeout, lookup)
        .await
        .ok()
}

fn is_blocked(ip: &IpAddr, resolved: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(*v4, resolved),
        IpAddr::V6(v6) => is_blocked_v6(*v6, resolved),
    }
}

fn is_blocked_v4(v4: Ipv4Addr, resolved: bool) -> bool {
    let [a, b, c, _] = v4.octets();
    v4.is_loopback()               // 127.0.0.0/8
        || v4.is_private()         // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local()      // 169.254.0.0/16 (cloud metadata)
        || v4.is_unspecified()     // 0.0.0.0
        || v4.is_multicast()       // 224.0.0.0/4
        || a == 0                  // 0.0.0.0/8 "this network"
        || a >= 240                // 240.0.0.0/4 reserved (incl. broadcast)
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT shared space
        // Fake-IP placeholder ranges: blocked as literals,
        // allowed as DNS answers (module docs).
        || (!resolved && a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || (a == 192 && b == 0 && c == 0)        // 192.0.0.0/24 IETF special registry
        || (!resolved && a == 192 && b == 0 && c == 2)   // 192.0.2.0/24 TEST-NET-1
        || (!resolved && a == 198 && b == 51 && c == 100) // 198.51.100.0/24 TEST-NET-2
        || (!resolved && a == 203 && b == 0 && c == 113) // 203.0.113.0/24 TEST-NET-3
        || (a == 192 && b == 88 && c == 99) // 192.88.99.0/24 deprecated 6to4 relay
}

fn is_blocked_v6(v6: Ipv6Addr, resolved: bool) -> bool {
    let seg = v6.segments();
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return true; // ::1, ::, ff00::/8
    }
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true; // fe80::/10 link-local
    }
    if (seg[0] & 0xffc0) == 0xfec0 {
        return true; // fec0::/10 deprecated site-local
    }
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true; // fc00::/7 unique-local
    }
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return true; // 100::/64 discard-only
    }
    if !resolved && seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return true; // 2001:db8::/32 documentation (fake-IP placeholder when resolved)
    }
    if seg[0] == 0x3fff && (seg[1] & 0xf000) == 0 {
        return true; // 3fff::/20 documentation
    }
    if seg[0] == 0x2001 && seg[1] == 0x0002 {
        return true; // 2001:2::/48 benchmarking
    }
    if seg[0] == 0x2001 && (seg[1] & 0xfff0) == 0x0020 {
        return true; // 2001:20::/28 ORCHIDv2 (non-routable identifiers)
    }
    // Embedded-IPv4 forms: judge the IPv4 inside, which is where a
    // dual-stack resolver / translator actually connects.
    if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        // ::ffff:a.b.c.d (mapped) and ::a.b.c.d (compatible).
        // ::1 / :: already returned above, so the compatible unwrap
        // cannot misjudge them as 0.0.0.1 / 0.0.0.0.
        return is_blocked_v4(v4, resolved);
    }
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        // 64:ff9b::/96 NAT64 well-known prefix: embedded IPv4 is
        // the low 32 bits.
        return is_blocked_v4(embedded_v4(seg[6], seg[7]), resolved);
    }
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
        // 64:ff9b:1::/48 local-use NAT64: a translation prefix for
        // local networks, never a public destination. The embedded
        // address layout varies, so block the prefix outright.
        return true;
    }
    if seg[0] == 0x2002 {
        // 2002::/16 6to4: embedded IPv4 is segments 1..3.
        return is_blocked_v4(embedded_v4(seg[1], seg[2]), resolved);
    }
    if seg[0] == 0x2001 && seg[1] == 0 {
        // 2001::/32 Teredo: the server IPv4 is segments 2..4 and
        // the client IPv4 is the bitwise NOT of the low 32 bits.
        // Either endpoint being non-public makes the tunnel a
        // route into a blocked network.
        let server = embedded_v4(seg[2], seg[3]);
        let client = Ipv4Addr::from(!u32::from(embedded_v4(seg[6], seg[7])));
        return is_blocked_v4(server, resolved) || is_blocked_v4(client, resolved);
    }
    false
}

fn embedded_v4(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

/// True when `ip` is a local address a *discovery-validated* node
/// may legitimately sit on: loopback, RFC1918 private, or IPv6
/// unique-local — but never link-local (169.254.0.0/16 / fe80::/10,
/// the cloud-metadata range) and never the AWS IPv6 metadata
/// address inside ULA space. This is the exact exemption the
/// transport grants a discovery-owned registration; every other
/// address (public, CGNAT, metadata, …) stays blocked for it, so a
/// claim that no longer matches the validated local base cannot
/// ride the exemption to a non-local target.
pub(crate) fn is_discovery_local_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            if *v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254) {
                return false; // fd00:ec2::254 cloud metadata
            }
            if v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return v4.is_loopback() || v4.is_private();
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(s: &str) -> bool {
        is_blocked_ip(&s.parse::<IpAddr>().unwrap())
    }

    fn resolved_blocked(s: &str) -> bool {
        is_blocked_resolved_ip(&s.parse::<IpAddr>().unwrap())
    }

    #[test]
    fn blocked_ranges_table() {
        for ip in [
            // Loopback / private / link-local / unspecified / this-network.
            "127.0.0.1",
            "127.5.0.9",
            "10.0.0.5",
            "172.16.3.4",
            "172.31.255.1",
            "192.168.1.20",
            "169.254.169.254",
            "0.0.0.0",
            "0.1.2.3",
            // CGNAT shared address space.
            "100.64.0.1",
            "100.100.100.200",
            "100.127.255.254",
            // Benchmarking.
            "198.18.0.1",
            "198.19.255.1",
            // Documentation.
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            // IETF special / deprecated relay.
            "192.0.0.1",
            "192.88.99.1",
            // Multicast / reserved / broadcast.
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            // IPv6 loopback/unspecified/link-local/ULA/site-local/multicast.
            "::1",
            "::",
            "fe80::1",
            "febf::1",
            "fd00::1",
            "fc00::1",
            "fec0::1",
            "ff02::1",
            // Discard / documentation / benchmarking / ORCHID.
            "100::1",
            "2001:db8::1",
            "3fff::1",
            "2001:2::1",
            "2001:20::1",
            // Embedded blocked IPv4: mapped, compatible, NAT64,
            // local-use NAT64, 6to4, Teredo (server and client).
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::a9fe:a9fe", // 169.254.169.254
            "64:ff9b::7f00:1",    // 127.0.0.1
            "64:ff9b:1::1",
            "2002:7f00:1::1", // 6to4 embedding 127.0.0.1
            "2002:a9fe:a9fe::1",
            "2001:0:7f00:1::1",          // Teredo server 127.0.0.1
            "2001:0:808:808::80ff:fffe", // Teredo client ~127.0.0.1
        ] {
            assert!(blocked(ip), "{ip} must be blocked");
        }
        for ip in [
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",   // just outside 172.16/12
            "100.63.255.1", // just below CGNAT
            "100.128.0.1",  // just above CGNAT
            "198.17.0.1",   // just below benchmarking /15
            "198.20.0.1",   // just above
            "192.0.3.1",
            "223.255.255.1", // just below multicast
            "2606:4700::1",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",          // NAT64 embedding a public v4
            "2002:808:808::1",           // 6to4 embedding a public v4
            "2001:0:808:808::f7f7:f7f7", // Teredo public server+client
        ] {
            assert!(!blocked(ip), "{ip} must be allowed");
        }
    }

    #[test]
    fn resolved_fake_ip_placeholders_allowed_but_reachable_ranges_blocked() {
        // Fake-IP DNS placeholders: allowed as DNS answers…
        for ip in [
            "198.18.0.1",
            "198.18.12.34",
            "198.19.255.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            // Embeddings of a placeholder inherit the exemption.
            "::ffff:198.18.0.1",
            "64:ff9b::c612:1", // NAT64 embedding 198.18.0.1
            "8.8.8.8",
            "2606:4700::1",
        ] {
            assert!(!resolved_blocked(ip), "resolved {ip} must be allowed");
        }
        // …but the same addresses written literally in a URL
        // stay blocked (full table, no exemption).
        for ip in [
            "198.18.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            "::ffff:198.18.0.1",
        ] {
            assert!(blocked(ip), "literal {ip} must be blocked");
        }
        // Genuinely reachable non-public ranges stay blocked as
        // DNS answers too — the exemption is placeholders only.
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.3.4",
            "192.168.1.20",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "0.1.2.3",
            "192.0.0.1",
            "192.88.99.1",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "fec0::1",
            "ff02::1",
            "100::1",
            "3fff::1",
            "2001:2::1",
            "2001:20::1",
            // Embeddings of blocked IPv4, incl. NAT64 metadata.
            "::ffff:169.254.169.254",
            "::ffff:100.100.100.200",
            "64:ff9b::a9fe:a9fe", // NAT64 embedding 169.254.169.254
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:a9fe:a9fe::1", // 6to4 embedding metadata
            "2001:0:7f00:1::1",  // Teredo server loopback
        ] {
            assert!(resolved_blocked(ip), "resolved {ip} must be blocked");
        }
    }

    #[test]
    fn discovery_local_table() {
        let local = |s: &str| is_discovery_local_ip(&s.parse::<IpAddr>().unwrap());
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.5",
            "192.168.1.50",
            "::1",
            "fd00::5",
            "fc00::5",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.50",
        ] {
            assert!(local(ip), "{ip} is a discovery-local address");
        }
        for ip in [
            // Metadata / link-local never rides the exemption.
            "169.254.169.254",
            "169.254.1.5",
            "fe80::1",
            "fd00:ec2::254",
            // Non-local targets stay blocked for discovery claims.
            "8.8.8.8",
            "100.64.0.1",
            "0.0.0.0",
            "::ffff:169.254.169.254",
            "2606:4700::1",
        ] {
            assert!(!local(ip), "{ip} must not ride the discovery exemption");
        }
    }

    #[tokio::test]
    async fn dns_check_gate_bounds_live_lookups_wave106() {
        // Wave 106 batch B: per-send SSRF lookups had no
        // concurrency cap, so a wedged resolver plus a
        // herd queued unbounded blocking-pool tasks
        // behind callers that had already timed out.
        // With the gate saturated by one wedged lookup,
        // a second check must fail inside its budget
        // WITHOUT starting another lookup; once the
        // wedged lookup lands, checks flow again. The
        // permit rides the blocking task, so the first
        // caller's own timeout cannot free the slot
        // early either.
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let wedged_lookup = {
            let entered = entered.clone();
            let release = release.clone();
            move |_host: String, port: u16| {
                entered.fetch_add(1, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(vec![SocketAddr::from(([203, 0, 113, 7], port))])
            }
        };
        // First caller wedges in the resolver and times
        // out; its lookup keeps the only permit.
        let first = resolve_with_gate(
            gate.clone(),
            "wedged.example",
            443,
            Duration::from_millis(150),
            wedged_lookup,
        )
        .await;
        let entered_after_first = entered.load(Ordering::SeqCst);
        // Second caller: gate full past its budget, and
        // crucially no second lookup ever starts.
        let second_entered = entered.clone();
        let second = resolve_with_gate(
            gate.clone(),
            "queued.example",
            443,
            Duration::from_millis(150),
            move |_host: String, port: u16| {
                second_entered.fetch_add(1, Ordering::SeqCst);
                Ok(vec![SocketAddr::from(([203, 0, 113, 8], port))])
            },
        )
        .await;
        let entered_after_second = entered.load(Ordering::SeqCst);
        // Resolver recovers: the wedged lookup lands,
        // the permit frees, checks flow again. Release
        // before asserting so a failing run cannot wedge
        // the test runtime's blocking-pool shutdown.
        release.store(true, Ordering::SeqCst);
        assert!(first.is_none(), "wedged lookup times out");
        assert_eq!(entered_after_first, 1);
        assert!(second.is_none(), "saturated gate fails inside budget");
        assert_eq!(
            entered_after_second, 1,
            "no second lookup queued behind the wedged resolver"
        );
        let third = resolve_with_gate(
            gate.clone(),
            "recovered.example",
            443,
            Duration::from_secs(5),
            |_host: String, port: u16| Ok(vec![SocketAddr::from(([203, 0, 113, 9], port))]),
        )
        .await;
        assert_eq!(
            third,
            Some(vec![SocketAddr::from(([203, 0, 113, 9], 443))]),
            "gate frees once the wedged lookup lands"
        );
        // IP literals never touch the gate or resolver.
        let literal = resolve_host_bounded("198.18.0.7", 8443, Duration::from_millis(1)).await;
        assert_eq!(
            literal,
            Some(vec![SocketAddr::from(([198, 18, 0, 7], 8443))])
        );
        let literal6 = resolve_host_bounded("[::1]", 443, Duration::from_millis(1)).await;
        assert_eq!(
            literal6,
            Some(vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443)])
        );
    }

    #[test]
    fn dns_gate_leaves_blocking_pool_for_storage_wave109() {
        // Wave 109 batch B: the gate admitted 64 live
        // lookups and production caps the blocking pool
        // at 64 threads (cli `max_blocking_threads(64)`),
        // so a wedged resolver could occupy every
        // blocking thread and storage scans queued
        // behind DNS despite the gate comment claiming
        // the pool's remaining threads stayed with
        // storage. The gate must leave at least half
        // the pool to storage/other blocking work.
        assert_eq!(
            dns_gate().available_permits(),
            MAX_CONCURRENT_DNS_CHECKS,
            "gate is built at the stated cap"
        );
    }

    #[tokio::test]
    async fn dns_detailed_verdicts_ride_the_gate_wave108() {
        // Wave 108 batch B: the admin SSRF guard and the
        // webhook pinned-client builder resolved through
        // bare `lookup_host` with only a caller timeout —
        // the wave-106 herd class the transport/catalog
        // checks already gated. Serial admin mutations
        // (or webhook retries) against a wedged resolver
        // each abandoned a blocking getaddrinfo, piling
        // queued lookups that starved storage scans of
        // the same pool. Both now ride this gate through
        // the detailed form, which keeps the verdicts
        // those callers distinguish (timeout vs lookup
        // failure vs empty answer) instead of collapsing
        // them into the transport's `None`.
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let entered = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let wedged = {
            let entered = entered.clone();
            let release = release.clone();
            move |_host: String, port: u16| {
                entered.fetch_add(1, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(vec![SocketAddr::from(([203, 0, 113, 7], port))])
            }
        };
        let first = resolve_with_gate_detailed(
            gate.clone(),
            "wedged.example",
            443,
            Duration::from_millis(150),
            wedged,
        )
        .await;
        let second_entered = entered.clone();
        let second = resolve_with_gate_detailed(
            gate.clone(),
            "queued.example",
            443,
            Duration::from_millis(150),
            move |_host: String, port: u16| {
                second_entered.fetch_add(1, Ordering::SeqCst);
                Ok(vec![SocketAddr::from(([203, 0, 113, 8], port))])
            },
        )
        .await;
        let entered_after_second = entered.load(Ordering::SeqCst);
        release.store(true, Ordering::SeqCst);
        assert_eq!(first, Err(DnsResolveError::Timeout));
        assert_eq!(
            second,
            Err(DnsResolveError::Timeout),
            "saturated gate reads as the timeout verdict callers already handle"
        );
        assert_eq!(
            entered_after_second, 1,
            "no second lookup queued behind the wedged resolver"
        );
        // Lookup failure and empty answer stay distinct.
        let failed = resolve_with_gate_detailed(
            gate.clone(),
            "nx.example",
            443,
            Duration::from_secs(5),
            |_host: String, _port: u16| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such host",
                ))
            },
        )
        .await;
        assert_eq!(failed, Err(DnsResolveError::Lookup));
        let empty = resolve_with_gate_detailed(
            gate.clone(),
            "empty.example",
            443,
            Duration::from_secs(5),
            |_host: String, _port: u16| Ok(Vec::new()),
        )
        .await;
        assert_eq!(empty, Err(DnsResolveError::Empty));
    }

    #[test]
    fn dns_lookup_queued_past_deadline_never_runs_wave112() {
        // Wave 112 batch B: the gate permit is acquired
        // inside the caller's budget, but the blocking
        // task then queued behind a saturated pool past
        // the deadline and still ran its getaddrinfo
        // obsolete, holding the permit beside fresh
        // checks for a caller that already timed out.
        // A task starting past the deadline must skip
        // the lookup and free the permit at once.
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // Park the pool's only blocking thread.
            let release = Arc::new(AtomicBool::new(false));
            let parked = Arc::new(AtomicBool::new(false));
            let park = {
                let release = release.clone();
                let parked = parked.clone();
                tokio::task::spawn_blocking(move || {
                    parked.store(true, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })
            };
            while !parked.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let entered = Arc::new(AtomicUsize::new(0));
            let lookup_entered = entered.clone();
            let verdict = resolve_with_gate_detailed(
                Arc::new(tokio::sync::Semaphore::new(1)),
                "queued.example",
                443,
                Duration::from_millis(150),
                move |_host: String, port: u16| {
                    lookup_entered.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![SocketAddr::from(([203, 0, 113, 8], port))])
                },
            )
            .await;
            // Pool drains after the caller gave up: the
            // queued task starts now, past its deadline.
            release.store(true, Ordering::SeqCst);
            park.await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(verdict, Err(DnsResolveError::Timeout));
            assert_eq!(
                entered.load(Ordering::SeqCst),
                0,
                "obsolete lookup never runs past its deadline"
            );
        });
    }
}
