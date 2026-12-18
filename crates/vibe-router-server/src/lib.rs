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
//! Depends on: everything below it, and nothing above it.

#![forbid(unsafe_code)]

pub mod assignment;
pub mod error;
pub mod guard;
pub mod routes;
pub mod sse;
pub mod state;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tower::ServiceExt as _;

use state::AppState;

pub use state::{AppRouter, Auth};

/// Deadline for a client to transmit one complete request-header block,
/// counted from when hyper starts reading it. Bounds slowloris-style
/// pre-header connections (which sit before auth and outside the
/// concurrent-request gate) to 30s each; legitimate clients send headers
/// in one write, so this is generous. Applies to every request head on a
/// keep-alive connection, not just the first.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Bind and serve until the process is asked to stop.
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
    bind: &str,
) -> Result<
    (std::net::SocketAddr, tokio::task::JoinHandle<()>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    if !state.auth.lock().enabled() {
        // Open mode on anything but loopback is a live footgun: anyone on
        // the network can spend inference quota. Say so loudly at startup.
        let host = bind.split(':').next().unwrap_or("");
        if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
            tracing::warn!(
                "server is open (no API keys configured) on non-loopback address {bind}: \
                 anyone on the network can use it — set server.api_keys"
            );
        }
    }
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let addr = listener.local_addr()?;

    let shutdown = async {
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
    };

    let handle = tokio::spawn(async move {
        serve_listener(listener, app, HEADER_READ_TIMEOUT, shutdown).await;
    });
    Ok((addr, handle))
}

/// Accept loop: serve `app` on `listener` until `shutdown` resolves, then
/// stop accepting and drain open connections. Split from [`serve`] so
/// tests can inject a short header-read timeout and a synthetic shutdown
/// signal against a bare router, without process signals or `AppState`.
async fn serve_listener<F>(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    header_read_timeout: Duration,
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

    // Drain tracking: each connection task holds a receiver clone and
    // drops it on exit; after the accept loop breaks, `close_tx.closed()`
    // resolves when the last connection has finished.
    let (close_tx, close_rx) = tokio::sync::watch::channel(());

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
        let close_rx = close_rx.clone();
        tokio::spawn(async move {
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
            drop(close_rx);
        });
    }

    drop(close_rx);
    drop(listener);
    tracing::trace!(
        "waiting for {} connection task(s) to drain",
        close_tx.receiver_count()
    );
    close_tx.closed().await;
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
    /// header timeout; returns the address, a shutdown trigger, and the
    /// server task handle.
    async fn spawn_test_server(
        app: axum::Router,
        header_read_timeout: Duration,
    ) -> (
        SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(serve_listener(
            listener,
            app,
            header_read_timeout,
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        (addr, shutdown_tx, handle)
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
        let (addr, _shutdown, _handle) =
            spawn_test_server(ok_router(), Duration::from_millis(300)).await;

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
        let (addr, _shutdown, _handle) =
            spawn_test_server(ok_router(), Duration::from_secs(30)).await;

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
        let (addr, shutdown_tx, handle) = spawn_test_server(app, Duration::from_secs(30)).await;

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
}
