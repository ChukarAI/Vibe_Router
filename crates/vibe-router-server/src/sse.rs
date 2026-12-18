//! Streaming: upstream chunks → client SSE response.
//!
//! Responsibilities, in order:
//!   * relay each chunk, rewriting its `model` field so the client sees the
//!     model string *it asked for* (a combo name stays a combo name) — the
//!     same contract the non-streaming path fulfils;
//!   * accumulate usage from the stream (last non-zero report wins, else an
//!     estimate — flagged as such all the way into storage);
//!   * detect client disconnect and stop relaying (the upstream pump notices
//!     its receiver dropped and tears the connection down);
//!   * terminate cleanly with `data: [DONE]`.
//!
//! The relay is channel-driven: frames are pushed into a bounded
//! `mpsc::Sender`, so backpressure is real (a slow client pauses the read
//! instead of buffering the whole stream) and a dropped receiver *is* the
//! disconnect signal — a failed send stops the relay immediately.
//!
//! A mid-stream upstream failure is terminal — the client already received
//! bytes, so failover is no longer possible. The failure is logged, usage is
//! still recorded with whatever was streamed, and the stream simply ends
//! without `[DONE]` so well-behaved clients notice truncation.

use std::time::Duration;

use vibe_router_core::{Candidate, StreamEvent, UpstreamResponse, Usage};
use vibe_router_translate::{encode_frame, UsageAccumulator, DONE_TOKEN};

/// What happened when the stream finished.
pub struct StreamOutcome {
    pub usage: Usage,
    /// True when the client got a complete stream ending in `[DONE]`.
    pub completed: bool,
    /// True when the relay stopped because the client went away
    /// (a send failed), as opposed to an upstream failure. Booked
    /// as 499/`client_disconnected`, never as a 502 upstream fault:
    /// a client that hung up (`curl | head`) did not fail the
    /// provider, and counting it as one corrupts failure rates.
    pub client_disconnected: bool,
    /// Data events sent to the client (for logging; not usage).
    pub events_sent: u32,
    /// Encoded frames for stream caching. Empty when recording was off
    /// or was invalidated (see `recording_truncated`).
    pub recorded_frames: Vec<Vec<u8>>,
    /// True when the recording hit the byte cap and was discarded:
    /// `recorded_frames` is then empty and the caller must not cache
    /// anything for this stream. A partial recording replayed later
    /// would serve a truncated stream with no `[DONE]`.
    pub recording_truncated: bool,
}

/// Cap on recorded stream-cache frames (32 MiB, matching the inbound body
/// limit). Recording is for the stream cache only; a multi-hour stream must
/// not grow the relay's memory without bound when nobody will cache it.
const MAX_RECORDED_BYTES: usize = 32 * 1024 * 1024;

/// Idle gap after which a streaming response emits a keep-alive
/// comment frame. Without it, proxies and clients with read
/// timeouts kill a healthy stream whose upstream is thinking
/// (long first-token or tool-call pauses), and a client that
/// disconnected during the pause is only noticed when the next
/// real frame finally arrives. Shared by the OpenAI relay and
/// the Anthropic stream loop so the two paths cannot drift.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// SSE comment frame sent on heartbeat ticks. A comment is
/// ignored by every SSE parser (OpenAI and Anthropic clients
/// alike), so it needs no protocol-specific ping event. It is
/// never recorded for the stream cache, never counted in
/// `events_sent`, and never touches usage.
pub const KEEPALIVE_FRAME: &[u8] = b": keep-alive\n\n";

/// Stream `response` into `out`, then report the outcome.
///
/// `out` carries encoded SSE frames (`data: …\n\n`). A send error means the
/// receiver is gone — the client disconnected — and stops the relay.
/// `requested_model` is the client's original model string, echoed into every
/// chunk. `record` selects whether frames are accumulated for the stream
/// cache at all: when no cache key exists there is nothing to record, and
/// accumulating anyway would pin the whole stream in memory for no reason.
pub async fn relay(
    candidate: &Candidate,
    response: UpstreamResponse,
    requested_model: &str,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
    record: bool,
) -> StreamOutcome {
    relay_with_heartbeat(
        candidate,
        response,
        requested_model,
        out,
        record,
        HEARTBEAT_INTERVAL,
    )
    .await
}

/// [`relay`] with an explicit heartbeat interval (tests use a
/// short one; production always passes [`HEARTBEAT_INTERVAL`]).
pub(crate) async fn relay_with_heartbeat(
    candidate: &Candidate,
    response: UpstreamResponse,
    requested_model: &str,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
    record: bool,
    heartbeat: Duration,
) -> StreamOutcome {
    let UpstreamResponse::Stream { mut events, .. } = response else {
        // Callers only invoke this for streams; anything else is a bug.
        tracing::error!("relay called with a non-stream response");
        return StreamOutcome {
            usage: Usage::default(),
            completed: false,
            client_disconnected: false,
            events_sent: 0,
            recorded_frames: Vec::new(),
            recording_truncated: false,
        };
    };

    let mut outcome = StreamOutcome {
        usage: Usage::default(),
        completed: false,
        client_disconnected: false,
        events_sent: 0,
        recorded_frames: Vec::new(),
        recording_truncated: false,
    };
    let mut acc = UsageAccumulator::new();
    // An in-stream error payload (top-level `error`) means the stream
    // failed even if a terminal marker follows: it must not count as
    // completed (200 usage row) and must never enter the stream cache.
    let mut saw_error = false;
    let mut recording = record;
    let mut recorded_bytes = 0usize;

    // Reset-on-send heartbeat: the ticker only fires after a full
    // idle interval with nothing sent, and a failed keep-alive
    // send is the client-disconnect signal during a pause.
    let mut ticker = tokio::time::interval(heartbeat.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // interval's first tick is immediate; consume it
    'relay: loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => break 'relay,
            },
            _ = ticker.tick() => {
                if out.send(KEEPALIVE_FRAME.to_vec()).await.is_err() {
                    tracing::debug!(candidate = %candidate, "client disconnected during stream pause");
                    outcome.client_disconnected = true;
                    break 'relay;
                }
                ticker.reset();
                continue 'relay;
            }
        };
        match event {
            StreamEvent::Chunk(data) => {
                if data.trim() == DONE_TOKEN {
                    // Terminate: pass [DONE] through untouched.
                    let frame = encode_frame(DONE_TOKEN);
                    push_recorded(&mut outcome, &mut recording, &mut recorded_bytes, &frame);
                    if out.send(frame).await.is_err() {
                        outcome.client_disconnected = true;
                    } else if !saw_error {
                        outcome.completed = true;
                    }
                    break 'relay;
                }
                if is_error_payload(&data) {
                    saw_error = true;
                }
                acc.observe(&data);
                outcome.events_sent += 1;
                let payload = rewrite_model(&data, requested_model);
                let frame = encode_frame(&payload);
                push_recorded(&mut outcome, &mut recording, &mut recorded_bytes, &frame);
                if out.send(frame).await.is_err() {
                    // Client gone: stop relaying. Dropping `events` tears the
                    // upstream connection down via the pump task.
                    tracing::debug!(candidate = %candidate, "client disconnected mid-stream");
                    outcome.client_disconnected = true;
                    break 'relay;
                }
                ticker.reset();
            }
            StreamEvent::Done => {
                // Upstream closed without [DONE]: synthesize it so the
                // client's parser sees a well-formed stream end.
                let frame = encode_frame(DONE_TOKEN);
                push_recorded(&mut outcome, &mut recording, &mut recorded_bytes, &frame);
                if out.send(frame).await.is_err() {
                    outcome.client_disconnected = true;
                } else if !saw_error {
                    outcome.completed = true;
                }
                break 'relay;
            }
            StreamEvent::Error(message) => {
                // Terminal: bytes already went out; failover is impossible.
                tracing::warn!(candidate = %candidate, "stream failed mid-flight: {message}");
                break 'relay;
            }
        }
    }
    outcome.usage = acc.finish();
    outcome
}

/// True for an OpenAI-shaped in-stream error payload: a JSON object
/// whose top-level `error` is present and non-null.
fn is_error_payload(data: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(data)
        .ok()
        .and_then(|v| v.get("error").cloned())
        .is_some_and(|e| !e.is_null())
}

/// Record one frame for the stream cache when recording is on. Once the
/// byte cap is hit the whole recording is discarded and marked
/// truncated: keeping the partial frames would let the caller cache a
/// stream that replays without its tail or `[DONE]`. The client still
/// receives every frame either way — recording is a cache concern,
/// never a relay concern.
fn push_recorded(
    outcome: &mut StreamOutcome,
    recording: &mut bool,
    recorded_bytes: &mut usize,
    frame: &[u8],
) {
    if !*recording {
        return;
    }
    if *recorded_bytes + frame.len() > MAX_RECORDED_BYTES {
        *recording = false;
        outcome.recording_truncated = true;
        outcome.recorded_frames.clear();
        outcome.recorded_frames.shrink_to_fit();
        return;
    }
    *recorded_bytes += frame.len();
    outcome.recorded_frames.push(frame.to_vec());
}

/// Rewrite a chunk's `model` field to the client's requested string, and
/// synthesize `created` when the upstream omitted it (OpenAI clients expect
/// the field on every chunk; the old relay passed chunks through without
/// it). An upstream-provided value is never overwritten.
///
/// Chunks that fail to parse pass through untouched: dropping a chunk over a
/// cosmetic rewrite would corrupt the client's view of the conversation far
/// worse than a mismatched model label.
fn rewrite_model(data: &str, requested_model: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(data) {
        Ok(mut v) if v.is_object() => {
            v["model"] = serde_json::Value::String(requested_model.to_string());
            if v.get("created").is_none() {
                let created = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                v["created"] = serde_json::Value::from(created);
            }
            v.to_string()
        }
        _ => data.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn chunk(content: &str) -> String {
        format!(
            r#"{{"id":"c1","object":"chat.completion.chunk","model":"hidden/upstream","choices":[{{"index":0,"delta":{{"content":"{content}"}},"finish_reason":null}}]}}"#
        )
    }

    /// Drive `relay` with a scripted stream and collect the frames it sends.
    async fn run(events: Vec<StreamEvent>, requested_model: &str) -> (Vec<String>, StreamOutcome) {
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        for e in events {
            etx.send(e).await.unwrap();
        }
        drop(etx);
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        // The collector holds only rx; dropping tx in the collector's scope
        // is how a "disconnect" is simulated by tests that want one.
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).trim().to_string());
            }
            frames
        });
        let outcome = relay(&Candidate::direct("a/x"), resp, requested_model, tx, true).await;
        // rx is drained by the collector; give it a moment to finish.
        let frames = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        (frames, outcome)
    }

    #[tokio::test]
    async fn relays_chunks_with_model_rewritten() {
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("Hel")),
                StreamEvent::Chunk(chunk("lo")),
                StreamEvent::Chunk(
                    r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#.into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "my-combo",
        )
        .await;
        assert!(outcome.completed);
        assert_eq!(outcome.events_sent, 3);
        // Model rewritten to what the client asked for.
        assert!(frames[0].contains("\"model\":\"my-combo\""), "{frames:?}");
        assert!(!frames[0].contains("hidden/upstream"), "{frames:?}");
        // [DONE] forwarded as the terminal frame.
        assert_eq!(frames.last().unwrap(), "data: [DONE]");
        // Usage reported, not estimated.
        assert_eq!(outcome.usage, Usage::reported(4, 2));
    }

    #[tokio::test]
    async fn upstream_done_without_marker_is_synthesized() {
        let (frames, outcome) = run(
            vec![StreamEvent::Chunk(chunk("hi")), StreamEvent::Done],
            "a/x",
        )
        .await;
        assert!(outcome.completed);
        assert!(frames.iter().any(|s| s.contains("[DONE]")));
    }

    #[tokio::test]
    async fn mid_stream_error_is_terminal_and_records_partial() {
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("par")),
                StreamEvent::Error("upstream exploded".into()),
            ],
            "a/x",
        )
        .await;
        assert!(!outcome.completed, "no [DONE] after a mid-stream failure");
        assert!(
            !outcome.client_disconnected,
            "upstream failure must not masquerade as a client disconnect"
        );
        assert_eq!(outcome.events_sent, 1);
        // No usage reported → estimated from what streamed.
        assert!(outcome.usage.estimated);
        assert_eq!(outcome.usage.completion_tokens, 0); // "par" = 3 chars / 4
        assert_eq!(frames.len(), 1, "only the pre-failure chunk went out");
    }

    #[tokio::test]
    async fn in_stream_error_payload_is_not_completed_or_cacheable() {
        // An upstream error chunk followed by [DONE] is a failed stream:
        // completed stays false so the caller neither records 200 nor
        // caches the error for replay.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("par")),
                StreamEvent::Chunk(r#"{"error":{"message":"boom","type":"api_error"}}"#.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(!outcome.completed, "error payload must not complete");
        assert!(
            frames.iter().any(|f| f.contains("boom")),
            "the client still sees the provider error: {frames:?}"
        );
    }

    #[tokio::test]
    async fn client_disconnect_stops_relay() {
        // One frame of buffer, then the receiver goes away.
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        tokio::spawn(async move {
            for i in 0..50 {
                let _ = etx.send(StreamEvent::Chunk(chunk(&format!("c{i}")))).await;
            }
            let _ = etx.send(StreamEvent::Chunk(DONE_TOKEN.into())).await;
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        drop(rx); // client is already gone
        let outcome = relay(&Candidate::direct("a/x"), resp, "a/x", tx, true).await;
        assert!(!outcome.completed);
        assert!(
            outcome.client_disconnected,
            "a gone client is a disconnect, not an upstream failure"
        );
        // The very first send fails; at most the buffered first chunk counts.
        assert!(outcome.events_sent <= 1, "{}", outcome.events_sent);
    }

    #[tokio::test]
    async fn unparseable_chunk_passes_through_untouched() {
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk("not-json{{".into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(outcome.completed);
        assert!(
            frames.iter().any(|s| s.contains("not-json{{")),
            "unparseable chunks must be forwarded, not dropped: {frames:?}"
        );
    }

    #[tokio::test]
    async fn empty_stream_reports_zero_and_incomplete() {
        let (frames, outcome) = run(vec![], "a/x").await;
        assert!(!outcome.completed);
        assert_eq!(outcome.events_sent, 0);
        assert!(frames.is_empty());
        assert!(outcome.usage.is_zero());
    }

    #[tokio::test]
    async fn chunks_carry_created_when_upstream_omits_it() {
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(outcome.completed);
        assert!(frames[0].contains("\"created\":"), "{}", frames[0]);
    }

    #[tokio::test]
    async fn no_recording_without_a_stream_cache_key() {
        // With no cache key there is nothing to record: the relay must not
        // pin the whole stream in memory for no reason.
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        for e in [
            StreamEvent::Chunk(chunk("a")),
            StreamEvent::Chunk(chunk("b")),
        ] {
            etx.send(e).await.unwrap();
        }
        etx.send(StreamEvent::Chunk(DONE_TOKEN.into()))
            .await
            .unwrap();
        drop(etx);
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).trim().to_string());
            }
            frames
        });
        let outcome = relay(&Candidate::direct("a/x"), resp, "a/x", tx, false).await;
        assert!(outcome.completed);
        assert!(outcome.recorded_frames.is_empty());
        let frames = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        assert_eq!(
            frames.len(),
            3,
            "client still receives everything: {frames:?}"
        );
    }

    #[tokio::test]
    async fn recorded_frames_over_the_byte_cap_are_discarded_not_cached() {
        // 33 one-megabyte chunks: recording must stop at 32 MiB while the
        // client keeps receiving every frame.
        let big = "y".repeat(1024 * 1024);
        let mut events: Vec<StreamEvent> =
            (0..33).map(|_| StreamEvent::Chunk(chunk(&big))).collect();
        events.push(StreamEvent::Chunk(DONE_TOKEN.into()));
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(64);
        for e in events {
            etx.send(e).await.unwrap();
        }
        drop(etx);
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let collector = tokio::spawn(async move {
            let mut n = 0;
            while rx.recv().await.is_some() {
                n += 1;
            }
            n
        });
        let outcome = relay(&Candidate::direct("a/x"), resp, "a/x", tx, true).await;
        assert!(outcome.completed);
        assert_eq!(outcome.events_sent, 33);
        // The recording is invalidated as a whole: partial frames must
        // not survive for the caller to cache and replay truncated.
        assert!(outcome.recording_truncated, "cap hit must mark truncation");
        assert!(
            outcome.recorded_frames.is_empty(),
            "partial recording must be discarded, got {} frames",
            outcome.recorded_frames.len()
        );
        let sent = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        assert_eq!(sent, 34, "all frames + [DONE] reach the client");
    }
    #[tokio::test]
    async fn heartbeat_keepalive_on_idle_gap_without_touching_counters_or_cache() {
        // Upstream pauses longer than the heartbeat interval: the
        // client gets SSE comment keep-alives, but they must not
        // count as events, enter the stream-cache recording, or
        // affect usage — and [DONE] still terminates the stream.
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        tokio::spawn(async move {
            let _ = etx.send(StreamEvent::Chunk(chunk("Hel"))).await;
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = etx
                .send(StreamEvent::Chunk(
                    r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#.into(),
                ))
                .await;
            let _ = etx.send(StreamEvent::Chunk(DONE_TOKEN.into())).await;
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            frames
        });
        let outcome = relay_with_heartbeat(
            &Candidate::direct("a/x"),
            resp,
            "a/x",
            tx,
            true,
            Duration::from_millis(20),
        )
        .await;
        let frames = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        assert!(outcome.completed);
        assert_eq!(outcome.events_sent, 2, "keep-alives are not events");
        assert_eq!(outcome.usage, Usage::reported(4, 2));
        let keepalives = frames
            .iter()
            .filter(|f| f.as_str() == ": keep-alive\n\n")
            .count();
        assert!(
            keepalives >= 2,
            "idle gap must yield keep-alives: {frames:?}"
        );
        assert_eq!(frames.last().map(|f| f.trim()), Some("data: [DONE]"));
        // Recording holds exactly the real frames + [DONE].
        assert_eq!(outcome.recorded_frames.len(), 3, "{frames:?}");
        assert!(
            outcome
                .recorded_frames
                .iter()
                .all(|f| !f.starts_with(b": keep-alive")),
            "keep-alives must never enter the stream cache"
        );
    }

    #[tokio::test]
    async fn idle_disconnect_terminates_relay_promptly() {
        // Client goes away during an upstream pause: the failed
        // keep-alive send ends the relay within ~one interval
        // instead of hanging until the next real frame.
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        let producer = tokio::spawn(async move {
            let _ = etx.send(StreamEvent::Chunk(chunk("hi"))).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(etx);
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let relay = tokio::spawn(async move {
            relay_with_heartbeat(
                &Candidate::direct("a/x"),
                resp,
                "a/x",
                tx,
                true,
                Duration::from_millis(20),
            )
            .await
        });
        let _first = rx.recv().await.expect("first frame");
        drop(rx); // client disconnects mid-pause
        let outcome = tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay must terminate promptly on idle disconnect")
            .expect("relay ok");
        producer.abort();
        assert!(!outcome.completed);
        assert!(outcome.client_disconnected);
        assert_eq!(outcome.events_sent, 1);
    }
}
