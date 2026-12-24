//! The HTTP server: OpenAI-compatible `/v1/*`, the dashboard's `/api/*`,
//! and the embedded UI — one port, one process.
//!
//! `serve` binds, installs the graceful-shutdown listener, and returns the
//! bound socket address before the router starts accepting, so the CLI (and
//! integration tests) can print — or connect to — a real endpoint without
//! sleeping against a race.
//!
//! The accept loop is hand-rolled over hyper instead of `axum::serve`
//! for one reason: axum never sets hyper's timer, and hyper's 30s
//! header-read timeout is warn-only without one (`Time::Empty` in
//! `hyper::server::conn::http1`) — a client that connects and trickles (or
//! never sends) request headers would hold its connection, task, and file
//! descriptor indefinitely, pre-auth and uncapped. Here every connection
//! gets a `TokioTimer` plus an explicit header-read timeout, so the whole
//! header block must arrive within [`HEADER_READ_TIMEOUT`] of the read
//! starting (trickling bytes does not extend the deadline). The connection
//! builder is hyper's http1 builder directly, not hyper-util's `auto`
//! builder: `auto` first sniffs up to 24 bytes for the HTTP/2 preface with
//! no deadline, so a connection that sends nothing (or trickles a preface
//! prefix) would still wait forever before the http1 timer ever arms —
//! and this server is http1-only anyway. Everything else mirrors axum's
//! serve loop: upgrades enabled, graceful shutdown via a watch channel
//! fanning out to per-connection `graceful_shutdown()`, and a 1s backoff
//! on accept errors (EMFILE) instead of a busy spin.
//!
//! The header timeout bounds each pre-header connection's
//! *lifetime*, not their *count*: within the 30s window the
//! accepted-connection count was unbounded (~13 KiB RSS + 1 FD
//! per idle connection; ~1,014 exhaust a 1024 soft FD limit
//! and starve legitimate clients and upstream connections
//! alike, and the concurrent-request gate never sees these
//! connections — they are pre-auth and pre-request). So the
//! accept loop also takes a permit from the connection gate
//! (`server.max_connections`, absent = hardware-profile
//! default) before spawning each connection task; excess
//! connections are accepted and closed immediately — never
//! left queueing in the kernel backlog — and counted on
//! `GET /api/status` as `connections.rejected_total`.
//!
//! Depends on: everything below it, and nothing above it.

#![forbid(unsafe_code)]

pub mod alerts;
pub mod assignment;
pub mod error;
pub mod guard;
pub mod metrics;
pub mod request_id;
pub mod routes;
pub mod sse;
pub mod state;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tower::ServiceExt as _;

use state::{AppState, ConcurrencyGate};

pub use state::{AppRouter, Auth};

/// Deadline for a client to transmit one complete request-header block,
/// counted from when hyper starts reading it. Bounds slowloris-style
/// pre-header connections (which sit before auth and outside the
/// concurrent-request gate) to 30s each; legitimate clients send headers
/// in one write, so this is generous. Applies to every request head on a
/// keep-alive connection, not just the first.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Serve on an already-bound `listener` until the process
/// is asked to stop.
///
/// The caller binds BEFORE building `AppState` (wave 76
/// batch B): building opens and migrates the SQLite
/// database, so a start that then failed to bind had
/// already created/mutated the DB file. With the listener
/// bound first, a failed bind leaves no side effects, and
/// a failed state build simply drops the listener.
///
/// The returned `SocketAddr` is live before the first accept: callers can
/// point clients at it immediately. Shutdown is Ctrl-C / SIGTERM; in-flight
/// requests finish first (open connections drain on graceful shutdown,
/// idle keep-alive connections are closed). The server task's `JoinHandle`
/// is returned alongside so the caller can await a bounded drain before
/// exiting instead of abandoning in-flight requests (the old code spawned
/// the server detached and never awaited it).
pub async fn serve(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
) -> Result<
    (std::net::SocketAddr, tokio::task::JoinHandle<()>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let (mut addrs, handle) = serve_many(state, vec![listener]).await?;
    Ok((addrs.remove(0), handle))
}

/// Serve on every already-bound listener (wave 78 batch C):
/// a hostname bind like `localhost` resolves to several
/// addresses (`::1` and `127.0.0.1`); binding only the
/// first silently refused the other family. One shutdown
/// signal drains all listeners together; the returned
/// handle completes when every accept loop has drained.
pub async fn serve_many(
    state: Arc<AppState>,
    listeners: Vec<tokio::net::TcpListener>,
) -> Result<
    (Vec<std::net::SocketAddr>, tokio::task::JoinHandle<()>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    if listeners.is_empty() {
        return Err("serve_many called with no listeners".into());
    }
    let mut addrs = Vec::with_capacity(listeners.len());
    for listener in &listeners {
        addrs.push(listener.local_addr()?);
    }
    if !state.inference_auth_enabled() {
        // No public exposure without auth (wave 78 batch E,
        // owner directive): open mode on anything but loopback
        // lets anyone on the network spend inference quota
        // (and, without distinct admin keys, use the admin
        // surface), so starting serve that way is refused —
        // not warned — unless the operator explicitly opted in
        // with server.allow_open_non_loopback. Admin keys
        // alone do not count as inference auth. Loopback open
        // is unchanged.
        let exposed: Vec<std::net::SocketAddr> = addrs
            .iter()
            .copied()
            .filter(|addr| !addr.ip().is_loopback())
            .collect();
        if !exposed.is_empty() {
            if state.allow_open_non_loopback() {
                for addr in &exposed {
                    tracing::warn!(
                        "server is open (no inference API keys configured) on \
                         non-loopback address {addr} by explicit \
                         server.allow_open_non_loopback opt-in: anyone who can \
                         reach the port can use it — set server.api_keys to \
                         require auth"
                    );
                }
            } else {
                let addr = exposed[0];
                return Err(format!(
                    "refusing to serve open (no inference API keys configured) \
                     on non-loopback address {addr}: anyone on the network \
                     could use it. Set server.api_keys (or server.api_key_env) \
                     to require auth, bind to loopback, or opt in explicitly \
                     with server.allow_open_non_loopback = true if something \
                     else bounds who can reach the port"
                )
                .into());
            }
        }
    }
    // The reload auth guard judges the actual listeners, not
    // just the configured host string.
    state.record_bound_addrs(&addrs);
    // Warm the assignment/models evidence flights from
    // boot (wave 93 batch B): the aggregates + proven
    // scans start now instead of on the first poll after
    // a restart, which then paid the cold bound with no
    // snapshot to serve stale. The dashboard totals/
    // costs flights warm beside them (wave 99 batch B)
    // so the first dashboard load joins owned scans
    // instead of claiming them cold.
    state.warm_model_evidence();
    state.warm_dashboard_caches();
    let app = routes::router(state.clone());

    // Readiness flips to `503 draining` the moment the
    // shutdown signal resolves, before the accept loops
    // stop and connections drain, so a probe that still
    // reaches this process during the drain is told the
    // truth. Liveness is unaffected while it serves.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let drain_state = state.clone();
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! {
                _ = ctrl_c => tracing::info!("ctrl-c received, shutting down"),
                _ = term.recv() => tracing::info!("SIGTERM received, shutting down"),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = ctrl_c => tracing::info!("ctrl-c received, shutting down"),
            }
        }
        drain_state.begin_drain();
        let _ = shutdown_tx.send(true);
    });

    let connections = state.connections.clone();
    let handle = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for listener in listeners {
            let app = app.clone();
            let connections = connections.clone();
            let mut shutdown_rx = shutdown_rx.clone();
            tasks.spawn(serve_listener(
                listener,
                app,
                HEADER_READ_TIMEOUT,
                connections,
                async move {
                    // Resolves when the signal task flips the
                    // watch (or drops it, which only happens
                    // if that task died — drain either way).
                    let _ = shutdown_rx.wait_for(|down| *down).await;
                },
            ));
        }
        while let Some(joined) = tasks.join_next().await {
            if let Err(e) = joined {
                tracing::error!("listener task ended with error: {e}");
            }
        }
    });
    Ok((addrs, handle))
}

/// Accept loop: serve `app` on `listener` until `shutdown` resolves, then
/// stop accepting and drain open connections. Split from [`serve`] so
/// tests can inject a short header-read timeout, a small connection
/// gate, and a synthetic shutdown signal against a bare router,
/// without process signals or `AppState`.
async fn serve_listener<F>(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    header_read_timeout: Duration,
    connections: Arc<ConcurrencyGate>,
    shutdown: F,
) where
    F: Future<Output = ()> + Send + 'static,
{
    // Shutdown fan-out, mirroring axum's graceful-shutdown serve: the
    // signal task drops the only receiver once `shutdown` resolves, so
    // `signal_tx.closed()` fires in the accept loop and in every
    // connection task at once.
    let (signal_tx, signal_rx) = tokio::sync::watch::channel(());
    let signal_tx = Arc::new(signal_tx);
    tokio::spawn(async move {
        shutdown.await;
        drop(signal_rx);
    });

    // Connection tasks are owned by this JoinSet, never
    // detached: after the accept loop breaks, joining the set
    // is the drain (graceful shutdown lets in-flight requests
    // finish), and dropping the set — the server task aborted
    // after a drain timeout — aborts every connection task
    // with it, so handlers cannot keep running (and recording
    // usage) past the caller's shutdown barriers.
    let mut connection_tasks = tokio::task::JoinSet::new();

    loop {
        let (tcp_stream, remote_addr) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(conn) => conn,
                Err(e) if is_connection_error(&e) => continue,
                Err(e) => {
                    // EMFILE and friends: the process is out of file
                    // descriptors and accepting will keep failing until
                    // some connection closes. Log and back off instead
                    // of busy-spinning (axum/hyper sleep 1s here), but
                    // stay responsive to shutdown during the backoff.
                    tracing::error!("accept error: {e}");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                        _ = signal_tx.closed() => break,
                    }
                }
            },
            _ = signal_tx.closed() => break,
        };

        // Connection cap, reject-don't-queue like the request
        // gate: take the permit before spawning anything, so a
        // saturated server spends no task/FD beyond the accept
        // itself on excess connections. Closing at once (rather
        // than leaving the connection in the kernel backlog)
        // gives the client a prompt, retryable failure instead
        // of a hang, and keeps the backlog free for the moment
        // a slot opens. No backoff here: accept succeeded, and
        // sleeping would only delay legitimate connections
        // behind a flood. The rejection is counted on the gate
        // (`connections.rejected_total`); per-connection logging
        // stays at trace so a flood cannot flood the log.
        let permit = match connections.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                tracing::trace!("connection {remote_addr} rejected: connection cap reached");
                drop(tcp_stream);
                continue;
            }
        };

        tracing::trace!("connection {remote_addr} accepted");

        // Same body mapping axum applies: hyper's `Incoming` becomes
        // axum's `Body` before the router sees the request.
        let tower_service =
            app.clone()
                .map_request(|req: axum::extract::Request<hyper::body::Incoming>| {
                    req.map(axum::body::Body::new)
                });
        let hyper_service = TowerToHyperService::new(tower_service);

        let signal_tx = Arc::clone(&signal_tx);
        connection_tasks.spawn(async move {
            // Held for the connection's whole life — including
            // the graceful-shutdown drain below — and released
            // when the task exits, freeing the slot for a new
            // connection.
            let _permit = permit;
            // The fix: a real timer makes the header-read timeout
            // enforceable. Without it hyper only warns and waits
            // forever for the header block. The http1 builder is used
            // directly (not hyper-util's `auto`) so the timer arms at
            // accept, before the first byte — see the module docs.
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout);
            // Upgrades enabled for parity with axum::serve (websockets).
            let conn = builder
                .serve_connection(TokioIo::new(tcp_stream), hyper_service)
                .with_upgrades();
            tokio::pin!(conn);
            let signal_closed = signal_tx.closed();
            tokio::pin!(signal_closed);

            let mut shutdown_signalled = false;
            loop {
                tokio::select! {
                    result = &mut conn => {
                        if let Err(e) = result {
                            // Routine when a client disconnects mid-request
                            // or the header-read timeout fires.
                            tracing::trace!("connection {remote_addr} ended: {e}");
                        }
                        break;
                    }
                    _ = &mut signal_closed, if !shutdown_signalled => {
                        shutdown_signalled = true;
                        // Finish the in-flight request, then close;
                        // idle keep-alive connections close at once.
                        conn.as_mut().graceful_shutdown();
                    }
                }
            }

            tracing::trace!("connection {remote_addr} closed");
        });
        // Reap finished connection tasks so the set does not
        // accumulate a completed entry per connection for the
        // process lifetime.
        while connection_tasks.try_join_next().is_some() {}
    }

    drop(listener);
    tracing::trace!(
        "waiting for {} connection task(s) to drain",
        connection_tasks.len()
    );
    while connection_tasks.join_next().await.is_some() {}
}

/// Accept errors caused by the peer vanishing before accept completes:
/// retry immediately, they say nothing about listener health.
fn is_connection_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// Spawn `serve_listener` on an ephemeral port with an injectable
    /// header timeout and connection cap; returns the address, a
    /// shutdown trigger, the server task handle, and the connection
    /// gate (for open/rejected counts).
    async fn spawn_test_server(
        app: axum::Router,
        header_read_timeout: Duration,
        max_connections: usize,
    ) -> (
        SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
        Arc<ConcurrencyGate>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let connections = ConcurrencyGate::new(max_connections);
        let handle = tokio::spawn(serve_listener(
            listener,
            app,
            header_read_timeout,
            connections.clone(),
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        (addr, shutdown_tx, handle, connections)
    }

    /// Poll until the connection gate reports `want` open
    /// connections (accepts/releases are async from the test's
    /// side of the socket).
    async fn wait_for_open(gate: &ConcurrencyGate, want: usize) {
        for _ in 0..200 {
            if gate.snapshot().1 == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "gate open count never reached {want}: {:?}",
            gate.snapshot()
        );
    }

    /// Wave 78 batch C: `serve_many` answers on every
    /// listener (the `localhost` = `::1` + `127.0.0.1`
    /// shape), not just the first resolved address.
    #[tokio::test]
    async fn serve_many_answers_on_all_listeners() {
        let cfg =
            vibe_router_config::AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").unwrap();
        let state = Arc::new(AppState::build(&cfg, None).await.unwrap());
        let v4 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = v4.local_addr().unwrap().port();
        // IPv6 may be unavailable in some sandboxes; the
        // v4+v4-second-port shape still proves multi-listen,
        // but prefer the real dual-family pair.
        let second = match tokio::net::TcpListener::bind(("::1", port)).await {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        };
        let (addrs, handle) = serve_many(state, vec![v4, second]).await.unwrap();
        assert_eq!(addrs.len(), 2);
        for addr in &addrs {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"GET /healthz HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            let resp = read_response(&mut stream).await;
            assert!(resp.contains("200"), "{addr}: {resp}");
        }
        handle.abort();
    }

    /// Wave 78 batch E (owner directive: no public exposure
    /// without auth): serving open (no inference keys) on a
    /// non-loopback listener is refused, naming the address
    /// and the fix. Admin keys alone do not count as
    /// inference auth. The explicit opt-in serves; loopback
    /// open is unchanged.
    #[tokio::test]
    async fn serve_refuses_open_non_loopback_without_opt_in() {
        // Admin-keyed but inference-open: still refused.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n[server]\nadmin_keys = [\"sk-admin-only\"]\n",
        )
        .unwrap();
        let state = Arc::new(AppState::build(&cfg, None).await.unwrap());
        assert!(!state.inference_auth_enabled());
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        match serve_many(state, vec![listener]).await {
            Ok((_, handle)) => {
                handle.abort();
                panic!("open non-loopback serve must be refused");
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains(&addr.to_string()), "{msg}");
                assert!(msg.contains("server.api_keys"), "{msg}");
                assert!(msg.contains("allow_open_non_loopback"), "{msg}");
            }
        }

        // Explicit opt-in: serves open on non-loopback.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n[server]\nallow_open_non_loopback = true\n",
        )
        .unwrap();
        let state = Arc::new(AppState::build(&cfg, None).await.unwrap());
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (addrs, handle) = serve_many(state, vec![listener])
            .await
            .expect("opt-in open non-loopback serves");
        assert_eq!(addrs.len(), 1);
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let resp = read_response(&mut stream).await;
        assert!(resp.contains("200"), "{resp}");
        handle.abort();

        // Loopback open: unchanged, no opt-in needed.
        let cfg =
            vibe_router_config::AppConfig::parse_str("[storage]\nsqlite_path = \"\"\n").unwrap();
        let state = Arc::new(AppState::build(&cfg, None).await.unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_addrs, handle) = serve_many(state, vec![listener])
            .await
            .expect("loopback open serves");
        handle.abort();
    }

    fn ok_router() -> axum::Router {
        axum::Router::new().route("/", axum::routing::get(|| async { "ok" }))
    }

    /// Read one HTTP/1.1 response (headers + Content-Length body).
    async fn read_response(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("response within 5s")
                .expect("read response");
            assert!(n > 0, "connection closed before response headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
        let content_length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map(|v| v.trim().parse().expect("content-length parses"))
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("response body within 5s")
                .expect("read response body");
            assert!(n > 0, "connection closed mid-body");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf[..header_end + content_length]).into_owned()
    }

    #[tokio::test]
    async fn partial_headers_are_closed_at_the_header_timeout() {
        let (addr, _shutdown, _handle, _gate) =
            spawn_test_server(ok_router(), Duration::from_millis(300), 128).await;

        // Slowloris variants, each then silence: a partial header
        // block; nothing at all; and a partial HTTP/2-preface prefix
        // (which would park hyper-util's `auto` builder in its
        // unbounded version sniff — the reason lib.rs drives hyper's
        // http1 builder directly). All must be closed by the server
        // at ~the injected timeout; before this fix they lived
        // indefinitely.
        // (prefix, waits-for-timeout): the preface prefix is a bogus
        // HTTP/2.0 request line to the http1 parser, so hyper answers
        // 400 and closes at once instead of waiting out the timeout —
        // either way the connection does not linger.
        for (prefix, waits_for_timeout) in [
            (&b"GET / HTTP/1.1\r\nHost: localhost\r\n"[..], true),
            (&b""[..], true),
            (&b"PRI * HTTP/2.0\r\n"[..], false),
        ] {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            if !prefix.is_empty() {
                stream.write_all(prefix).await.unwrap();
            }
            let started = std::time::Instant::now();
            let mut received = Vec::new();
            loop {
                let mut buf = [0u8; 64];
                let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                    .await
                    .expect("server closes the connection within 5s")
                    .expect("read after header timeout");
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            let elapsed = started.elapsed();
            assert!(
                received.is_empty()
                    || String::from_utf8_lossy(&received).starts_with("HTTP/1.1 400"),
                "no successful answer to partial headers: {:?}",
                String::from_utf8_lossy(&received)
            );
            if waits_for_timeout {
                assert!(
                    elapsed >= Duration::from_millis(200),
                    "closed by the 300ms timeout, not instantly: {elapsed:?}"
                );
            }
            assert!(
                elapsed < Duration::from_secs(3),
                "closed promptly after the timeout: {elapsed:?}"
            );
        }
    }

    #[tokio::test]
    async fn normal_and_keep_alive_requests_are_served() {
        let (addr, _shutdown, _handle, _gate) =
            spawn_test_server(ok_router(), Duration::from_secs(30), 128).await;

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        for _ in 0..2 {
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let response = read_response(&mut stream).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.ends_with("ok"), "{response}");
        }
    }

    #[tokio::test]
    async fn graceful_shutdown_drains_in_flight_and_closes_idle() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .route(
                "/slow",
                axum::routing::get(move || {
                    let started_tx = Arc::clone(&started_tx);
                    async move {
                        if let Some(tx) = started_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        "done"
                    }
                }),
            );
        let (addr, shutdown_tx, handle, _gate) =
            spawn_test_server(app, Duration::from_secs(30), 128).await;

        // An idle keep-alive connection: shutdown must close it, not
        // wait on it.
        let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
        idle.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let response = read_response(&mut idle).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");

        // An in-flight slow request.
        let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("slow handler starts")
            .expect("started signal");

        shutdown_tx.send(()).expect("shutdown trigger");

        // The in-flight request still completes in full.
        let response = read_response(&mut slow).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("done"), "{response}");

        // The idle connection is closed by the server.
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), idle.read(&mut buf))
            .await
            .expect("idle connection closed within 5s")
            .expect("read idle connection");
        assert_eq!(n, 0, "idle keep-alive closed on shutdown");

        // The server task drains and exits promptly (it does not wait
        // out the 30s header timeout or hang on the idle connection).
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server drains within 5s")
            .expect("server task");

        // Listener is gone: new connections are refused.
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "no new connections after shutdown"
        );
    }

    #[tokio::test]
    async fn aborting_the_server_task_cuts_in_flight_connections() {
        // Regression: connection tasks were detached spawns, so
        // aborting the server task after a drain timeout (the
        // CLI's shutdown path) left handlers running — they
        // kept recording usage after the shutdown barriers.
        // The accept loop must own its connection tasks so
        // aborting it aborts them too.
        use std::sync::atomic::{AtomicBool, Ordering};
        let handler_dropped = Arc::new(AtomicBool::new(false));
        let flag = handler_dropped.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let app = axum::Router::new().route(
            "/slow",
            axum::routing::get(move || {
                let started_tx = Arc::clone(&started_tx);
                let flag = flag.clone();
                async move {
                    let _set = SetOnDrop(flag);
                    if let Some(tx) = started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    "done"
                }
            }),
        );
        let (addr, _shutdown_tx, handle, gate) =
            spawn_test_server(app, Duration::from_secs(30), 128).await;
        let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("slow handler starts")
            .expect("started signal");
        assert!(!handler_dropped.load(Ordering::SeqCst));

        handle.abort();
        let _ = handle.await;

        // The handler future is cancelled promptly, not left
        // running detached for its full 60s.
        for _ in 0..200 {
            if handler_dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            handler_dropped.load(Ordering::SeqCst),
            "aborting the server task cancelled the in-flight handler"
        );
        wait_for_open(&gate, 0).await;
    }

    #[tokio::test]
    async fn excess_connections_are_closed_promptly_and_slots_free_on_close() {
        // Cap 2, header timeout long enough that only the cap —
        // not the timeout — can close anything during the test.
        let (addr, shutdown_tx, handle, gate) =
            spawn_test_server(ok_router(), Duration::from_secs(30), 2).await;

        // Saturate the cap with pre-header connections: one
        // silent, one partial-header. These are exactly the
        // connections the request gate never sees.
        let silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut partial = tokio::net::TcpStream::connect(addr).await.unwrap();
        partial
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        wait_for_open(&gate, 2).await;

        // A third, well-behaved connection is accepted and
        // closed at once — not queued in the backlog until a
        // slot frees or the header timeout fires.
        let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _ = excess
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let started = std::time::Instant::now();
        let mut buf = [0u8; 64];
        // EOF or a reset (closing with unread request bytes can
        // RST); either is a prompt rejection, never a 200.
        let read = tokio::time::timeout(Duration::from_secs(2), excess.read(&mut buf))
            .await
            .expect("excess connection closed promptly, not queued");
        match read {
            Ok(0) => {}
            Ok(n) => panic!(
                "excess connection was served: {:?}",
                String::from_utf8_lossy(&buf[..n])
            ),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "rejection is immediate: {:?}",
            started.elapsed()
        );
        assert_eq!(gate.snapshot(), (2, 2, 1), "one counted rejection");

        // Freeing a slot admits the next connection, which is
        // served normally.
        drop(silent);
        wait_for_open(&gate, 1).await;
        let mut admitted = tokio::net::TcpStream::connect(addr).await.unwrap();
        admitted
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let response = read_response(&mut admitted).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(gate.snapshot(), (2, 2, 1));

        // Graceful shutdown still drains promptly with the cap
        // saturated by an idle keep-alive connection: it is
        // closed, not waited out. (The partial-header
        // connection is dropped first: hyper's
        // `graceful_shutdown` waits out the header-read timeout
        // on a half-sent request head — pre-existing behavior
        // the CLI's 10s bounded drain already caps — and this
        // test pins the connection cap, not that wait.)
        drop(partial);
        wait_for_open(&gate, 1).await;
        shutdown_tx.send(()).expect("shutdown trigger");
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server drains within 5s")
            .expect("server task");
        assert_eq!(gate.snapshot().1, 0, "all permits released on drain");
    }

    #[tokio::test]
    async fn connection_gate_resize_admits_after_grow_and_converges_after_shrink() {
        // The reload path resizes this same gate in place; pin
        // the accept-loop-visible behavior: growing admits new
        // connections without a restart, shrinking never revokes
        // held ones but rejects new ones until drain converges.
        let (addr, _shutdown, _handle, gate) =
            spawn_test_server(ok_router(), Duration::from_secs(30), 1).await;

        let _held = tokio::net::TcpStream::connect(addr).await.unwrap();
        wait_for_open(&gate, 1).await;

        // Saturated at 1: excess is closed.
        let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), excess.read(&mut buf))
            .await
            .expect("closed promptly")
            .unwrap_or(0);
        assert_eq!(n, 0, "excess closed at cap 1");

        // Grow to 2 (config reload): the next connection is
        // admitted and served while the first stays held.
        gate.resize(2);
        let mut admitted = tokio::net::TcpStream::connect(addr).await.unwrap();
        admitted
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let response = read_response(&mut admitted).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        wait_for_open(&gate, 2).await;

        // Shrink to 1 with 2 held: neither is revoked (the
        // keep-alive connection still answers), but a third is
        // rejected until one drains.
        gate.resize(1);
        admitted
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let response = read_response(&mut admitted).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(2), excess.read(&mut buf))
            .await
            .expect("closed promptly")
            .unwrap_or(0);
        assert_eq!(n, 0, "excess closed while held exceeds shrunken cap");
    }
}
