//! Wave 83 batch C stream discipline, end to end through the
//! real binary: the serve banner is stdout, tracing logs are
//! stderr (ARCHITECTURE's stated contract — the fmt
//! subscriber used to default to stdout, so redirecting the
//! banner captured every log line). The same spawn pins the
//! banner's two-surface Auth line and the explicit
//! `server.log_dir` ignored-warning at serve startup.

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn drain_lines<R: std::io::Read + Send + 'static>(reader: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

fn collect_until(
    rx: &mpsc::Receiver<String>,
    needle: &str,
    deadline: Instant,
    sink: &mut Vec<String>,
) -> bool {
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                let found = line.contains(needle);
                sink.push(line);
                if found {
                    return true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
    false
}

fn collect_rest(rx: &mpsc::Receiver<String>, sink: &mut Vec<String>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => sink.push(line),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn serve_banner_stdout_logs_stderr_wave83() {
    // A free loopback port (bind-then-drop; the usual race
    // is acceptable for a spawn test, a lost race fails
    // loudly below rather than passing vacuously).
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir =
        std::env::temp_dir().join(format!("vibe-router-serve-streams-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("vibe-router.toml");
    // Short inference key -> key-hygiene tracing warning;
    // explicit log_dir -> dead-field tracing warning. Both
    // must land on stderr, neither on stdout.
    std::fs::write(
        &config,
        format!(
            "[server]\n\
             host = \"127.0.0.1\"\n\
             port = {port}\n\
             api_keys = [\"x\"]\n\
             log_dir = \"SENTINEL_LOG_DIR\"\n\
             auto_discover_proxies = false\n\
             auto_discover_local = false\n\
             [storage]\n\
             sqlite_path = \":memory:\"\n"
        ),
    )
    .unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_vibe-router"));
    command
        .args(["serve", "-c"])
        .arg(&config)
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for proxy in [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
    ] {
        command.env_remove(proxy);
    }
    let mut child = KillOnDrop(command.spawn().expect("spawn vibe-router serve"));
    let stdout_rx = drain_lines(child.0.stdout.take().unwrap());
    let stderr_rx = drain_lines(child.0.stderr.take().unwrap());

    let mut stdout_lines = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let banner_done = collect_until(
        &stdout_rx,
        "Press Ctrl+C to stop.",
        deadline,
        &mut stdout_lines,
    );
    let mut stderr_lines = Vec::new();
    // The warnings precede the banner; give stderr a short
    // window to deliver what is already written.
    let _ = collect_until(
        &stderr_rx,
        "server.log_dir is set but ignored",
        Instant::now() + Duration::from_secs(10),
        &mut stderr_lines,
    );
    let _ = child.0.kill();
    let _ = child.0.wait();
    collect_rest(&stdout_rx, &mut stdout_lines);
    collect_rest(&stderr_rx, &mut stderr_lines);
    let stdout = stdout_lines.join("\n");
    let stderr = stderr_lines.join("\n");
    std::fs::remove_dir_all(&dir).ok();

    assert!(
        banner_done,
        "banner never completed on stdout:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("VIBE ROUTER"), "banner on stdout: {stdout}");
    // Two-surface Auth line: inference keyed, no distinct
    // admin keys, so the dashboard accepts the inference keys.
    assert!(
        stdout.contains("inference API key required"),
        "banner states inference auth: {stdout}"
    );
    assert!(
        stdout.contains("dashboard admin accepts the inference keys"),
        "banner states dashboard admin auth: {stdout}"
    );
    // Tracing warnings on stderr only.
    assert!(
        stderr.contains("very short"),
        "key-hygiene warning on stderr: {stderr}"
    );
    assert!(
        stderr.contains("server.log_dir is set but ignored"),
        "log_dir warning on stderr: {stderr}"
    );
    assert!(
        !stdout.contains("very short") && !stdout.contains("log_dir"),
        "no log lines on stdout: {stdout}"
    );
    assert!(
        !stderr.contains("SENTINEL_LOG_DIR"),
        "log_dir value never echoed: {stderr}"
    );
}
