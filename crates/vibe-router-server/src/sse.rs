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
//! disconnect signal — a failed send stops the relay immediately. Each
//! send is deadline-bounded ([`CLIENT_SEND_DEADLINE`]): a client that
//! stops reading without disconnecting must not pin the relay (and the
//! concurrency permit held for it) forever.
//!
//! A mid-stream upstream failure is terminal — the client already received
//! bytes, so failover is no longer possible. The failure is logged, usage is
//! still recorded with whatever was streamed, and the stream simply ends
//! without `[DONE]` so well-behaved clients notice truncation.

use std::time::Duration;

use vibe_router_core::{openai_body_usable, Candidate, StreamEvent, UpstreamResponse, Usage};
use vibe_router_translate::{encode_frame, UsageAccumulator, DONE_TOKEN};

/// What happened when the stream finished.
pub struct StreamOutcome {
    pub usage: Usage,
    /// True when the client got a complete stream ending in `[DONE]`
    /// carrying at least one usable payload chunk. A shapeless
    /// stream (garbage / envelope-only chunks, then `[DONE]`) never
    /// completes: it books 502, not 200, and never enters the cache.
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
    /// True when the upstream itself signalled a proper end: a
    /// `[DONE]` token or a non-null, non-error `finish_reason`.
    /// Distinct from `completed`: the provider pump tolerates
    /// content-then-EOF (no `[DONE]`, no finish_reason) as a
    /// health success, and the relay synthesizes `[DONE]` for
    /// the client — but that stream may be truncated mid-answer,
    /// so it must never enter the stream cache. Caching requires
    /// `completed && terminal_marker_seen`; health booking keeps
    /// using `completed` alone.
    pub terminal_marker_seen: bool,
}

/// Absolute cap on recorded stream-cache frames (32 MiB, matching
/// the inbound body limit). The effective cap is the smaller of
/// this and the cache's stream partition: recording more than
/// the partition can hold spends relay memory on a stream that
/// can never be cached (a 1MB-partition VPS must not record
/// 32MiB per stream).
const MAX_RECORDED_BYTES: usize = 32 * 1024 * 1024;

/// Absolute cap on recorded frame COUNT. Bytes alone do not
/// bound recording memory: millions of tiny frames cost an outer
/// Vec slot plus an allocation each (~4M frames ≈ 96MB of slots
/// for a few MB of payload). 64k frames is far beyond any real
/// completion's chunk count.
const MAX_RECORDED_FRAMES: usize = 65_536;

/// Per-frame recording cost beyond payload: outer Vec slot +
/// allocation header/rounding, charged against the byte cap so
/// recorded memory tracks the cap, not just payload bytes.
const RECORDED_FRAME_OVERHEAD: usize = size_of::<Vec<u8>>() + 32;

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

/// Deadline for one frame send to the client channel. The
/// channel is bounded, so a client that stops reading fills it
/// and the next send blocks — without a deadline that pins the
/// relay task, the upstream connection, and the concurrency
/// permit the caller holds for the stream's whole life, for as
/// long as the client keeps the socket open. Two heartbeat
/// intervals (30s in production) is generous for a healthy
/// client: the send only blocks once 64 frames are already
/// queued undrained, and draining one frame in 30s is not a
/// live reader. On expiry the client is booked as disconnected
/// (499), the relay stops, and the permit is released.
/// Internal callers that run a shorter heartbeat (tests) scale
/// the deadline with it via [`send_deadline`].
pub const CLIENT_SEND_DEADLINE: Duration = Duration::from_secs(30);

/// The send deadline paired with a heartbeat interval:
/// two intervals, matching [`CLIENT_SEND_DEADLINE`] at the
/// production heartbeat.
pub(crate) fn send_deadline(heartbeat: Duration) -> Duration {
    heartbeat.saturating_mul(2).max(Duration::from_millis(1))
}

/// Send one frame to the client channel under `deadline`.
/// `Err(())` means the receiver is gone *or* the deadline
/// expired with the frame still queued — both are the
/// client-disconnect signal every relay path already books.
pub(crate) async fn send_frame(
    out: &tokio::sync::mpsc::Sender<Vec<u8>>,
    frame: Vec<u8>,
    deadline: Duration,
) -> Result<(), ()> {
    match tokio::time::timeout(deadline, out.send(frame)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(()),
    }
}

/// Stream `response` into `out`, then report the outcome.
///
/// `out` carries encoded SSE frames (`data: …\n\n`). A send error means the
/// receiver is gone — the client disconnected — and stops the relay.
/// `requested_model` is the client's original model string, echoed into every
/// chunk. `record_cap` selects whether frames are accumulated for the
/// stream cache at all, and up to what byte budget (the cache's stream
/// partition): when no cache key exists there is nothing to record, and
/// accumulating anyway would pin the whole stream in memory for no reason.
pub async fn relay(
    candidate: &Candidate,
    response: UpstreamResponse,
    requested_model: &str,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
    record_cap: Option<usize>,
) -> StreamOutcome {
    relay_with_heartbeat(
        candidate,
        response,
        requested_model,
        out,
        record_cap,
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
    record_cap: Option<usize>,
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
            terminal_marker_seen: false,
        };
    };

    let mut outcome = StreamOutcome {
        usage: Usage::default(),
        completed: false,
        client_disconnected: false,
        events_sent: 0,
        recorded_frames: Vec::new(),
        recording_truncated: false,
        terminal_marker_seen: false,
    };
    let mut acc = UsageAccumulator::new();
    // An in-stream error payload (top-level `error`) means the stream
    // failed even if a terminal marker follows: it must not count as
    // completed (200 usage row) and must never enter the stream cache.
    let mut saw_error = false;
    // Terminal-marker tracking for the cache gate (see
    // `terminal_marker_seen`): `[DONE]` token or a real
    // finish_reason, and no error finish anywhere.
    let mut saw_done_token = false;
    let mut saw_finish_reason = false;
    let mut saw_error_finish = false;
    // At least one chunk carried usable payload (core predicate).
    // Garbage may forward to the client, but a stream of only
    // garbage/envelope must not complete or cache.
    let mut saw_usable = false;
    let record_cap = record_cap.map(|cap| cap.min(MAX_RECORDED_BYTES));
    // Frame-count bound derived from the byte cap: each frame
    // costs at least RECORDED_FRAME_OVERHEAD of recorded memory,
    // so cap/overhead frames already fill the budget.
    let max_recorded_frames = record_cap
        .map(|cap| (cap / RECORDED_FRAME_OVERHEAD).clamp(1, MAX_RECORDED_FRAMES))
        .unwrap_or(0);
    let mut recording = record_cap.is_some();
    let mut recorded_bytes = 0usize;

    // Reset-on-send heartbeat: the ticker only fires after a full
    // idle interval with nothing sent, and a failed keep-alive
    // send is the client-disconnect signal during a pause.
    let deadline = send_deadline(heartbeat);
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
                if send_frame(&out, KEEPALIVE_FRAME.to_vec(), deadline).await.is_err() {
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
                    saw_done_token = true;
                    // Terminate: pass [DONE] through untouched.
                    let frame = encode_frame(DONE_TOKEN);
                    push_recorded(
                        &mut outcome,
                        &mut recording,
                        &mut recorded_bytes,
                        record_cap.unwrap_or(0),
                        max_recorded_frames,
                        &frame,
                    );
                    if send_frame(&out, frame, deadline).await.is_err() {
                        outcome.client_disconnected = true;
                    } else if !saw_error && saw_usable {
                        outcome.completed = true;
                    }
                    break 'relay;
                }
                let (is_error, finish, usable) = inspect_chunk(&data);
                if usable {
                    saw_usable = true;
                }
                if is_error {
                    saw_error = true;
                }
                match finish.as_deref() {
                    Some("error") => saw_error_finish = true,
                    Some(_) => saw_finish_reason = true,
                    None => {}
                }
                acc.observe(&data);
                outcome.events_sent += 1;
                let payload = rewrite_model(&data, requested_model);
                let frame = encode_frame(&payload);
                push_recorded(
                    &mut outcome,
                    &mut recording,
                    &mut recorded_bytes,
                    record_cap.unwrap_or(0),
                    max_recorded_frames,
                    &frame,
                );
                if send_frame(&out, frame, deadline).await.is_err() {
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
                push_recorded(
                    &mut outcome,
                    &mut recording,
                    &mut recorded_bytes,
                    record_cap.unwrap_or(0),
                    max_recorded_frames,
                    &frame,
                );
                if send_frame(&out, frame, deadline).await.is_err() {
                    outcome.client_disconnected = true;
                } else if !saw_error && saw_usable {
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
    outcome.terminal_marker_seen =
        (saw_done_token || saw_finish_reason) && !saw_error_finish && !saw_error && saw_usable;
    outcome.usage = acc.finish();
    outcome
}

/// Inspect one chunk in a single parse: (is_error_payload,
/// finish_reason, has_usable_payload). The error test is an
/// OpenAI-shaped in-stream error: a JSON object whose top-level
/// `error` is present and non-null. The finish reason is the first
/// choice's non-null `finish_reason`, when any choice carries one.
/// Usable payload is core's predicate: envelope-only chunks
/// (`{"choices":[{}]}`, role/empty/finish-only deltas, usage-only)
/// and unparseable garbage carry none.
fn inspect_chunk(data: &str) -> (bool, Option<String>, bool) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
        return (false, None, false);
    };
    let is_error = v.get("error").is_some_and(|e| !e.is_null());
    let finish = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|choices| {
            choices
                .iter()
                .find_map(|c| c.get("finish_reason").and_then(|f| f.as_str()))
        })
        .map(str::to_string);
    let usable = !is_error && openai_body_usable(&v);
    (is_error, finish, usable)
}

/// Record one frame for the stream cache when recording is on. Once the
/// byte or frame-count cap is hit the whole recording is discarded and marked
/// truncated: keeping the partial frames would let the caller cache a
/// stream that replays without its tail or `[DONE]`. The client still
/// receives every frame either way — recording is a cache concern,
/// never a relay concern.
fn push_recorded(
    outcome: &mut StreamOutcome,
    recording: &mut bool,
    recorded_bytes: &mut usize,
    byte_cap: usize,
    frame_cap: usize,
    frame: &[u8],
) {
    if !*recording {
        return;
    }
    let cost = frame.len().saturating_add(RECORDED_FRAME_OVERHEAD);
    if outcome.recorded_frames.len() >= frame_cap || recorded_bytes.saturating_add(cost) > byte_cap
    {
        *recording = false;
        outcome.recording_truncated = true;
        outcome.recorded_frames.clear();
        outcome.recorded_frames.shrink_to_fit();
        return;
    }
    *recorded_bytes += cost;
    outcome.recorded_frames.push(frame.to_vec());
}

/// Rewrite a chunk's `model` field to the client's requested string, and
/// synthesize `created` when the upstream omitted it (OpenAI clients expect
/// the field on every chunk; the old relay passed chunks through without
/// it). An upstream-provided value is never overwritten.
///
/// Upstream-sent `usage.cost` / `usage.cost_micros` /
/// `usage.cost_details` are stripped: streaming carries no
/// router `usage.cost` (the documented exception — the cost is
/// not known until the stream ends and is recorded, the same
/// reason the cost header is absent on streams), and an
/// upstream figure must not masquerade as the router's. The
/// recorded frames inherit the strip, so stream-cache replays
/// are clean too.
///
/// Chunks that fail to parse pass through untouched: dropping a chunk over a
/// cosmetic rewrite would corrupt the client's view of the conversation far
/// worse than a mismatched model label.
fn rewrite_model(data: &str, requested_model: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(data) {
        Ok(mut v) if v.is_object() => {
            v["model"] = serde_json::Value::String(requested_model.to_string());
            if let Some(usage) = v.get_mut("usage").and_then(|u| u.as_object_mut()) {
                usage.remove("cost");
                usage.remove("cost_micros");
                usage.remove("cost_details");
            }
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
        run_with_cap(events, requested_model, Some(MAX_RECORDED_BYTES)).await
    }

    async fn run_with_cap(
        events: Vec<StreamEvent>,
        requested_model: &str,
        record_cap: Option<usize>,
    ) -> (Vec<String>, StreamOutcome) {
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(4096);
        tokio::spawn(async move {
            for e in events {
                if etx.send(e).await.is_err() {
                    break;
                }
            }
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4096);
        // The collector holds only rx; dropping tx in the collector's scope
        // is how a "disconnect" is simulated by tests that want one.
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).trim().to_string());
            }
            frames
        });
        let outcome = relay(
            &Candidate::direct("a/x"),
            resp,
            requested_model,
            tx,
            record_cap,
        )
        .await;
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
    async fn upstream_usage_cost_is_stripped_from_streamed_chunks() {
        // Streaming carries no usage.cost (documented
        // exception): an upstream-sent cost must not reach the
        // client — or the stream-cache recording — as if it
        // were the router's recorded figure.
        let usage_chunk = r#"{"id":"c1","object":"chat.completion.chunk","model":"hidden/upstream","choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2,"cost":1.5,"cost_micros":1500000,"cost_details":{"upstream":true}}}"#;
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(usage_chunk.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "my-combo",
        )
        .await;
        assert!(outcome.completed);
        assert_eq!(outcome.usage, Usage::reported(4, 2));
        for frame in &frames {
            assert!(!frame.contains("\"cost\""), "{frame}");
            assert!(!frame.contains("cost_micros"), "{frame}");
            assert!(!frame.contains("cost_details"), "{frame}");
        }
        // Token usage itself still relays.
        assert!(
            frames.iter().any(|f| f.contains("\"prompt_tokens\":4")),
            "{frames:?}"
        );
        // Recorded frames inherit the strip (clean replays).
        for frame in &outcome.recorded_frames {
            let text = String::from_utf8_lossy(frame);
            assert!(!text.contains("cost"), "{text}");
        }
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
        let outcome = relay(
            &Candidate::direct("a/x"),
            resp,
            "a/x",
            tx,
            Some(MAX_RECORDED_BYTES),
        )
        .await;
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
        // Forwarding is unchanged — a chunk the relay cannot parse
        // still reaches the client verbatim. What changed (shapeless
        // stream verdict): garbage alone no longer *completes* the
        // stream. The old assertion pinned completed=true over a
        // stream with zero usable payload, which booked a 200 row
        // and cached the garbage for replay.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk("not-json{{".into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(
            !outcome.completed,
            "garbage + [DONE] delivered no completion"
        );
        assert!(
            !outcome.terminal_marker_seen,
            "garbage stream must never enter the cache"
        );
        assert!(
            frames.iter().any(|s| s.contains("not-json{{")),
            "unparseable chunks must be forwarded, not dropped: {frames:?}"
        );
    }

    #[tokio::test]
    async fn shapeless_chunks_do_not_complete_or_cache() {
        // Envelope-only chunks + [DONE]: forwarded, but neither
        // completed (200 row) nor cacheable.
        for garbage in [
            r#"{"choices":[{}]}"#,
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ] {
            let (_frames, outcome) = run(
                vec![
                    StreamEvent::Chunk(garbage.into()),
                    StreamEvent::Chunk(DONE_TOKEN.into()),
                ],
                "a/x",
            )
            .await;
            assert!(!outcome.completed, "{garbage}");
            assert!(!outcome.terminal_marker_seen, "{garbage}");
        }
        // The same garbage beside real content is tolerated.
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(r#"{"choices":[{}]}"#.into()),
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(outcome.completed);
        assert!(outcome.terminal_marker_seen);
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
        let outcome = relay(&Candidate::direct("a/x"), resp, "a/x", tx, None).await;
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
        let outcome = relay(
            &Candidate::direct("a/x"),
            resp,
            "a/x",
            tx,
            Some(MAX_RECORDED_BYTES),
        )
        .await;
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
            Some(MAX_RECORDED_BYTES),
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
                Some(MAX_RECORDED_BYTES),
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

    #[tokio::test]
    async fn stalled_client_terminates_relay_and_releases() {
        // Receiver held open but never read: once the channel
        // fills, the relay send must hit its deadline and end as
        // a client disconnect instead of pinning the relay task
        // (and the concurrency permit its caller holds) forever.
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(64);
        tokio::spawn(async move {
            for i in 0..50 {
                if etx
                    .send(StreamEvent::Chunk(chunk(&format!("c{i}"))))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = etx.send(StreamEvent::Chunk(DONE_TOKEN.into())).await;
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let relay = tokio::spawn(async move {
            relay_with_heartbeat(
                &Candidate::direct("a/x"),
                resp,
                "a/x",
                tx,
                Some(MAX_RECORDED_BYTES),
                Duration::from_millis(20),
            )
            .await
        });
        let outcome = tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("stalled client must terminate the relay")
            .expect("relay ok");
        assert!(!outcome.completed);
        assert!(
            outcome.client_disconnected,
            "stall books as client_disconnected"
        );
    }

    #[tokio::test]
    async fn eof_without_terminal_marker_completes_but_is_not_cacheable() {
        // M2: content-then-EOF (no [DONE], no finish_reason) is
        // tolerated as completed for health booking, but the
        // stream may be truncated mid-answer — it must not be
        // marked cacheable.
        let (_frames, outcome) = run(
            vec![StreamEvent::Chunk(chunk("hi")), StreamEvent::Done],
            "a/x",
        )
        .await;
        assert!(outcome.completed, "health tolerance unchanged");
        assert!(
            !outcome.terminal_marker_seen,
            "EOF without [DONE]/finish_reason must not enter the cache"
        );
    }

    #[tokio::test]
    async fn finish_reason_without_done_token_is_cacheable() {
        let fin = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(fin.into()),
                StreamEvent::Done,
            ],
            "a/x",
        )
        .await;
        assert!(outcome.completed);
        assert!(outcome.terminal_marker_seen);
    }

    #[tokio::test]
    async fn done_token_is_cacheable_and_error_finish_is_not() {
        let (_f, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(outcome.terminal_marker_seen);
        let err_fin = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"error"}]}"#;
        let (_f, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(err_fin.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(
            !outcome.terminal_marker_seen,
            "error-finished stream must not enter the cache"
        );
    }

    #[tokio::test]
    async fn recording_cap_follows_partition_not_fixed_32mib() {
        // M3: a small stream partition must bound recording —
        // frames past the cap discard the recording while the
        // client still receives everything.
        let events: Vec<StreamEvent> = (0..20)
            .map(|_| StreamEvent::Chunk(chunk(&"x".repeat(200))))
            .chain([StreamEvent::Chunk(DONE_TOKEN.into())])
            .collect();
        let (frames, outcome) = run_with_cap(events, "a/x", Some(1024)).await;
        assert!(outcome.completed);
        assert!(outcome.recording_truncated, "partition cap must truncate");
        assert!(outcome.recorded_frames.is_empty());
        assert_eq!(frames.len(), 21, "client receives every frame");
    }

    #[tokio::test]
    async fn recording_frame_count_is_capped() {
        // M3: tiny frames are bounded by count, not just bytes —
        // each costs a Vec slot + allocation beyond its payload.
        // 70k one-byte frames fit the 32MiB byte cap easily; the
        // 65_536 frame-count cap is what truncates.
        // Usable chunks: shapeless one-byte frames would no longer
        // complete the stream (see shapeless_chunks_do_not_complete),
        // and this test pins the recording cap on a completed one.
        let events: Vec<StreamEvent> = (0..70_000)
            .map(|_| StreamEvent::Chunk(chunk("x")))
            .chain([StreamEvent::Chunk(DONE_TOKEN.into())])
            .collect();
        let (frames, outcome) = run_with_cap(events, "a/x", Some(MAX_RECORDED_BYTES)).await;
        assert!(outcome.completed);
        assert!(outcome.recording_truncated, "frame-count cap must truncate");
        assert!(outcome.recorded_frames.is_empty());
        assert_eq!(frames.len(), 70_001, "client receives every frame");
    }
}
