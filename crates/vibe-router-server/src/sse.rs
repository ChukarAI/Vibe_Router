//! Streaming: upstream chunks → client SSE response.
//!
//! Responsibilities, in order:
//!   * relay each chunk, rewriting its `model` field so the client sees the
//!     model string *it asked for* (a combo name stays a combo name) — the
//!     same contract the non-streaming path fulfils — and promoting a
//!     terminal `finish_reason: "stop"` after a complete tool call to
//!     `tool_calls` (wave 57 batch B), recorded frames included;
//!   * accumulate usage from the stream (last non-zero report wins, else an
//!     estimate — flagged as such all the way into storage);
//!   * hold a terminal usage-bearing chunk until `[DONE]`/EOF, have the
//!     caller record the usage row, and inject the recorded cost into
//!     that chunk before it (and `[DONE]`) reaches the client — the
//!     stream-cache recording keeps the pre-injection chunk, so a
//!     replay can state its own true `0`;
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
//! still recorded with whatever was streamed, and the stream ends with an
//! error frame followed by `[DONE]` (wave 93 batch C): the error frame is
//! the failure verdict clients notice, `[DONE]` is only the transport
//! terminator every chat stream ends with — it never books or caches as
//! a completion, exactly as `message_stop` follows an Anthropic error
//! event.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use vibe_router_core::{
    body_has_top_level_error, in_stream_error_status, openai_body_usable, read_canonical_usage,
    Candidate, ChoiceFrameMode, ChoiceTracker, PostTerminalBound, StreamEvent, UpstreamErrorFields,
    UpstreamResponse, Usage,
};
use vibe_router_translate::{
    chunk_is_pure_trailing_usage, encode_frame, ToolFinishStreamNormalizer, UsageAccumulator,
    DONE_TOKEN,
};

/// What happened when the stream finished.
pub struct StreamOutcome {
    pub usage: Usage,
    /// True when the client got a complete stream ending in `[DONE]`
    /// carrying at least one usable payload chunk. A shapeless
    /// stream (garbage / envelope-only chunks, then `[DONE]`) never
    /// completes: it books 502, not 200, and never enters the cache.
    /// This is *client receipt* and gates the stream cache: a
    /// disconnect on the held chunk or `[DONE]` leaves it false
    /// even when the upstream completed.
    pub completed: bool,
    /// True when the upstream itself completed (`[DONE]`/EOF
    /// with terminal evidence, usable payload, no in-stream
    /// error), whether or not the client stayed to receive
    /// the terminal frames (wave 81 batch B). Booking judges
    /// this, not client receipt: the same completion used to
    /// book 200 when a held usage chunk let the resolver
    /// record first and 499 when `include_usage: false`
    /// left the row to the caller after a `[DONE]`-send
    /// disconnect. Split from `completed` so cache
    /// eligibility keeps requiring client receipt.
    pub upstream_completed: bool,
    /// True when the relay stopped because the client went away
    /// (a send failed), as opposed to an upstream failure. Books
    /// 499/`client_disconnected` only when the upstream neither
    /// completed nor stated a typed terminal error (see
    /// `routes::stream_status`): a client that hung up
    /// (`curl | head`) did not fail the provider, and counting
    /// it as one corrupts failure rates.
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
    /// Caching requires `completed && terminal_marker_seen`.
    pub terminal_marker_seen: bool,
    /// True when usable content arrived but the stream ended
    /// with zero terminal evidence (wave 69 batch B): the
    /// answer is truncated. Books 502/`stream_truncated`,
    /// never completes, never caches, and the client gets an
    /// error frame instead of a synthesized `[DONE]`.
    pub truncated: bool,
    /// True when a terminal upstream verdict is known and
    /// it is a failure (truncation, stall/error terminal,
    /// error finish, shapeless stream; wave 84 batch B):
    /// fixed before any terminal send, so a disconnect on
    /// the error frame or held chunk cannot rewrite it as
    /// 499. False when the client left before any verdict
    /// (that disconnect is the 499) and on completion.
    pub upstream_failed: bool,
    /// True when the terminal cost resolver already recorded the
    /// usage row (the held usage chunk carried the recorded
    /// cost): the caller must not record a second row. False
    /// when no usage chunk was held (none arrived, the client
    /// opted out with `include_usage: false`, or the client
    /// disconnected before the terminal sequence) — the caller
    /// records exactly as it always has.
    pub usage_recorded: bool,
    /// The recorded cost the resolver returned, when it ran:
    /// `Some(micros)` priced, `None` unknown (unpriced / record
    /// failed — the held chunk then carries no cost fields,
    /// never a fabricated `0`).
    pub recorded_cost_micros: Option<u64>,
    /// A terminal `stop` was promoted to `tool_calls` because
    /// the choice streamed a complete tool call (wave 57
    /// batch B). Headers precede the terminal chunk, so this
    /// cannot ride a response header like the non-streaming
    /// `x-vibe-finish-reason-normalized`; the relay logs it
    /// and the outcome carries it for the caller.
    pub finish_reason_normalized: bool,
    /// Choices whose terminal label was finish-locked
    /// (wave 60 audit, identity wave 61): the
    /// relayed/recorded frames carry no lock marker, so
    /// the stream-cache entry carries these identities as
    /// metadata and a replay seeds its normalizer from
    /// them.
    pub finish_locked_choices: Vec<vibe_router_core::FinishLockedChoice>,
    /// The typed classification of an in-stream error
    /// payload (wave 76 audit): the usage row books this
    /// status instead of a generic 502 when the stream
    /// failed after first content. `None` for a clean
    /// stream and for untyped failures (stall, truncation).
    pub error_status: Option<u16>,
    /// The stated code of that same typed error payload
    /// (wave 82 batch B), bounded, stringified when
    /// numeric; `None` when it stated none (or no typed
    /// error arrived). Follows `error_status`'s verdict:
    /// first typed stands, upgraded only from the generic
    /// 502, code and status always from the same payload.
    /// The usage row books `upstream:<stated>`, else
    /// `upstream_error` for a typed row — never NULL.
    pub stated_error_code: Option<String>,
}

/// What the relay knows at the terminal sequence, handed to the
/// cost resolver so it can book the usage row *before* the held
/// usage chunk is released with the recorded cost injected.
pub struct TerminalStreamInfo {
    pub usage: Usage,
    /// The stream completed upstream (`[DONE]`/EOF, usable
    /// payload, no in-stream error). The held chunk and `[DONE]`
    /// have not been sent yet; a disconnect during the hold is
    /// reported on the outcome, but the row booked here keeps
    /// this status — the upstream work finished and its tokens
    /// were spent either way.
    pub upstream_completed: bool,
    pub client_disconnected: bool,
    pub terminal_marker_seen: bool,
    /// Truncated stream (see `StreamOutcome::truncated`): the
    /// resolver books `stream_truncated` on the 502 row.
    pub truncated: bool,
    /// Known terminal failure verdict (see
    /// `StreamOutcome::upstream_failed`).
    pub upstream_failed: bool,
    /// Typed in-stream error classification (see
    /// `StreamOutcome::error_status`).
    pub error_status: Option<u16>,
    /// Stated code of that typed error (see
    /// `StreamOutcome::stated_error_code`).
    pub stated_error_code: Option<String>,
}

/// Records the terminal usage row and returns its priced cost
/// in micro-dollars (`None` = unknown). Invoked at most once,
/// only when a usage-bearing terminal chunk was held and the
/// client was still connected when the terminal sequence began.
pub type CostResolver =
    Box<dyn FnOnce(TerminalStreamInfo) -> Pin<Box<dyn Future<Output = Option<u64>> + Send>> + Send>;

/// Relay knobs: stream-cache recording budget, whether a
/// terminal usage chunk is held for cost injection (false when
/// the client opted out with `stream_options.include_usage:
/// false` — usage is then never synthesized and an upstream
/// usage chunk relays stripped, exactly as before), and the
/// resolver that books the row during the hold.
pub struct RelayOptions {
    pub record_cap: Option<usize>,
    pub hold_usage_chunk: bool,
    pub cost_resolver: Option<CostResolver>,
    /// Request prompt estimate for disconnect booking
    /// (wave 85 batch A): a pre-terminal disconnect
    /// with no stated prompt books this estimate
    /// instead of a fabricated reported zero.
    pub prompt_estimate: u32,
}

impl RelayOptions {
    pub fn new(record_cap: Option<usize>) -> Self {
        Self {
            record_cap,
            hold_usage_chunk: false,
            cost_resolver: None,
            prompt_estimate: 0,
        }
    }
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
/// chunk. `options.record_cap` selects whether frames are accumulated for
/// the stream cache at all, and up to what byte budget (the cache's stream
/// partition): when no cache key exists there is nothing to record, and
/// accumulating anyway would pin the whole stream in memory for no reason.
///
/// When `options.hold_usage_chunk` is set, a terminal usage-bearing
/// chunk (a `usage` object on a chunk with a `finish_reason`, or with
/// no usable payload of its own — the `include_usage` shape) is held
/// instead of relayed: at `[DONE]`/EOF the cost resolver records the
/// usage row and the recorded cost is injected into the held chunk
/// before it and `[DONE]` are sent. The recording keeps the
/// pre-injection (cost-stripped) chunk, so a stream-cache replay
/// states its own true `0`, never the miss's cost. A held chunk
/// followed by more upstream chunks was not terminal after all: it
/// flushes stripped, in order, and only the chunk held at the actual
/// terminal sequence carries cost — exactly one chunk ever does.
/// No usage chunk, no synthesis: a stream whose upstream never
/// reports usage ends exactly as it always has.
pub async fn relay(
    candidate: &Candidate,
    response: UpstreamResponse,
    requested_model: &str,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
    options: RelayOptions,
) -> StreamOutcome {
    relay_with_heartbeat(
        candidate,
        response,
        requested_model,
        out,
        options,
        HEARTBEAT_INTERVAL,
    )
    .await
}

/// How the upstream side ended, when it ended on its own terms.
/// A client disconnect is not a terminal kind: it aborts the relay
/// with no terminal sequence (the held chunk, if any, is dropped
/// and the resolver never runs — the caller books the 499).
enum Terminal {
    /// Upstream sent the `[DONE]` token.
    DoneToken,
    /// Upstream closed without `[DONE]` (`StreamEvent::Done`).
    /// `[DONE]` is synthesized with terminal evidence
    /// (a finish_reason); content-then-EOF with none is
    /// truncation and gets an error frame before it.
    Eof,
    /// Upstream failed mid-stream: error frame, then `[DONE]`.
    Error(String),
    /// Upstream truncated (content, then EOF with zero
    /// terminal evidence): error frame, then `[DONE]`.
    Truncated(String),
    /// The event channel closed with no terminal event
    /// (the pump died). A shapeless stream still owes the
    /// synthesized error frame then `[DONE]` (wave 94
    /// batch C); inventing a clean end would hide it.
    Closed,
}

/// [`relay`] with an explicit heartbeat interval (tests use a
/// short one; production always passes [`HEARTBEAT_INTERVAL`]).
pub(crate) async fn relay_with_heartbeat(
    candidate: &Candidate,
    response: UpstreamResponse,
    requested_model: &str,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
    options: RelayOptions,
    heartbeat: Duration,
) -> StreamOutcome {
    let RelayOptions {
        record_cap,
        hold_usage_chunk,
        mut cost_resolver,
        prompt_estimate,
    } = options;
    let UpstreamResponse::Stream { mut events, .. } = response else {
        // Callers only invoke this for streams; anything else is a bug.
        tracing::error!("relay called with a non-stream response");
        return StreamOutcome {
            usage: Usage::default(),
            completed: false,
            upstream_completed: false,
            client_disconnected: false,
            events_sent: 0,
            recorded_frames: Vec::new(),
            recording_truncated: false,
            terminal_marker_seen: false,
            truncated: false,
            upstream_failed: false,
            usage_recorded: false,
            recorded_cost_micros: None,
            finish_reason_normalized: false,
            finish_locked_choices: Vec::new(),
            error_status: None,
            stated_error_code: None,
        };
    };

    let mut outcome = StreamOutcome {
        usage: Usage::default(),
        completed: false,
        upstream_completed: false,
        client_disconnected: false,
        events_sent: 0,
        recorded_frames: Vec::new(),
        recording_truncated: false,
        terminal_marker_seen: false,
        truncated: false,
        upstream_failed: false,
        usage_recorded: false,
        recorded_cost_micros: None,
        finish_reason_normalized: false,
        finish_locked_choices: Vec::new(),
        error_status: None,
        stated_error_code: None,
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
    // A usable non-error choice has been seen (the
    // tracker's mixed-verdict half, wave 86 batch A):
    // garbage may forward to the client, but a stream
    // with no such choice must not complete or cache,
    // and an error sibling beside one does not fail it.
    let mut saw_usable = false;
    // Typed classifications, split top-level vs
    // choice-level (wave 86 batch A): the top-level
    // always punishes; the choice-level is pending
    // while a usable sibling may still arrive and is
    // resolved into the outcome only with no good
    // choice. `(status, stated code)` pairs ride
    // together (wave 82 batch B).
    let mut top_error: Option<(u16, Option<String>)> = None;
    let mut choice_error: Option<(u16, Option<String>)> = None;
    // Post-terminal gate (wave 79 audit, choice-scoped
    // wave 80): once every choice *seen so far* has
    // finished, later frames for those choices are
    // ignored whole (content, second finish, usage
    // riding either) except a pure trailing usage chunk
    // completing a terminal usage not yet stated, error
    // payloads (wave 76: an error after finish is still
    // the failure it states), a typed-error upgrade
    // for an error-finished choice, and a frame naming
    // a choice never seen
    // before: interleaved n>1 streams finish one choice
    // per frame, so a solo finish is not the stream's
    // terminal frame and the next choice's frames are
    // live content, not post-terminal junk. Booked
    // usage is then the terminal usage shown, on every
    // surface. Tracked identities cap at 4096 in the
    // shared core tracker (wave 84 batch B): the 4097th
    // distinct identity is malformed, never relayed, and
    // finishes from the evidence held instead of reading
    // as unseen and resetting the bound forever.
    let mut choices = ChoiceTracker::new();
    let mut terminal_seen = false;
    // Sides the terminal frame(s) stated (wave 85
    // batch A): a pure trailing chunk stating only the
    // missing side completes a split terminal bill
    // instead of reading as post-terminal junk; one
    // merely repeating a stated side stays junk.
    let mut terminal_usage_sides = (false, false);
    // Post-terminal pin bound (wave 83 batch B): ignored
    // frames after every seen choice finished are bounded
    // by count and elapsed; they no longer reset the
    // heartbeat, so a junk-forever upstream neither pins
    // the relay nor hides a client disconnect.
    let mut post_terminal = PostTerminalBound::new();
    let record_cap = record_cap.map(|cap| cap.min(MAX_RECORDED_BYTES));
    // Frame-count bound derived from the byte cap: each frame
    // costs at least RECORDED_FRAME_OVERHEAD of recorded memory,
    // so cap/overhead frames already fill the budget.
    let max_recorded_frames = record_cap
        .map(|cap| (cap / RECORDED_FRAME_OVERHEAD).clamp(1, MAX_RECORDED_FRAMES))
        .unwrap_or(0);
    let mut recording = record_cap.is_some();
    let mut recorded_bytes = 0usize;
    // The held terminal usage chunk (rewritten, cost-stripped),
    // awaiting the terminal sequence. Its stripped frame is
    // already in the recording, in stream order.
    let mut held: Option<serde_json::Value> = None;
    // Tool-call finish normalization state (wave 57 batch B):
    // a complete call ending `stop` relays as `tool_calls`,
    // recorded frames included.
    let mut finish_normalizer = ToolFinishStreamNormalizer::new();

    // Reset-on-send heartbeat: the ticker only fires after a full
    // idle interval with nothing sent, and a failed keep-alive
    // send is the client-disconnect signal during a pause.
    let deadline = send_deadline(heartbeat);
    let mut ticker = tokio::time::interval(heartbeat.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // interval's first tick is immediate; consume it
    let mut terminal: Option<Terminal> = None;
    // A complete clean/mixed terminal frame actually
    // relayed (or held for cost): a later disconnect
    // books its success (wave 86 batch A). A disconnect
    // detected on the finish frame's own send is still
    // the pre-terminal 499 (wave 81 batch B).
    let mut complete_terminal_relayed = false;
    'relay: loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => {
                    terminal = Some(Terminal::Closed);
                    break 'relay;
                }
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
                    terminal = Some(Terminal::DoneToken);
                    break 'relay;
                }
                let inspected_pre = inspect_chunk(&data);
                if choices.would_overflow(&inspected_pre.choices) {
                    // Malformed stream (wave 84 batch B):
                    // relay none of the overflow frame and
                    // finish from the existing evidence, the
                    // ignored-frame bound's verdict.
                    terminal = Some(bound_terminal(saw_usable, saw_error, saw_error_finish));
                    break 'relay;
                }
                let has_unseen_choice = choices.has_unseen(&inspected_pre.choices);
                let typed_upgrade = inspected_pre.stated_error_choices.iter().any(|identity| {
                    choices.is_error_finished(*identity) && !choices.has_typed_error_for(*identity)
                });
                if terminal_seen
                    && !inspected_pre.is_error
                    && !typed_upgrade
                    && !has_unseen_choice
                    && !(inspected_pre.pure_trailing_usage
                        && ((inspected_pre.prompt_stated && !terminal_usage_sides.0)
                            || (inspected_pre.completion_stated && !terminal_usage_sides.1)))
                {
                    // Ignored post-terminal frame: check the
                    // client is still there (no send happens
                    // on this path to notice otherwise), do
                    // not reset the heartbeat, and finish
                    // from the terminal evidence once the
                    // count/elapsed bound is exceeded.
                    if out.is_closed() {
                        outcome.client_disconnected = true;
                        break 'relay;
                    }
                    if post_terminal.note_ignored(Instant::now()) {
                        terminal = Some(bound_terminal(saw_usable, saw_error, saw_error_finish));
                        break 'relay;
                    }
                    continue 'relay;
                }
                if terminal_seen && has_unseen_choice {
                    // Reopened: the bound forgets the earlier
                    // terminal evidence entirely.
                    post_terminal.reset();
                    // A new choice reopens the stream: any
                    // usage stated for the earlier choices
                    // is not the terminal usage yet.
                    terminal_usage_sides = (false, false);
                } else if terminal_seen && post_terminal.note_preserved(Instant::now()) {
                    // A preserved frame (trailing usage /
                    // error) arriving past the elapsed bound
                    // is too late to preserve: finish from
                    // the evidence already held.
                    terminal = Some(bound_terminal(saw_usable, saw_error, saw_error_finish));
                    break 'relay;
                }
                // Shared choice processing (wave 86 batch
                // A): already-finished choices strip, the
                // typed choice error is remembered per
                // choice across split frames, and the
                // stripped frame is what relays and
                // records, so a cache replay matches.
                let terminal_seen_before = terminal_seen;
                let mut data = data;
                let mut frame_outcome = vibe_router_core::ChoiceFrameOutcome::default();
                if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&data) {
                    frame_outcome = choices.process_frame(&mut value, ChoiceFrameMode::RelayAll);
                    if frame_outcome.all_choices_stripped && !inspected_pre.pure_trailing_usage {
                        // Nothing live remains (a duplicate
                        // terminal, post-finish deltas):
                        // drop the frame whole, usage
                        // included, bounded like other
                        // ignored frames so junk beside a
                        // live sibling cannot pin the relay.
                        if out.is_closed() {
                            outcome.client_disconnected = true;
                            break 'relay;
                        }
                        if post_terminal.note_ignored(Instant::now()) {
                            terminal =
                                Some(bound_terminal(saw_usable, saw_error, saw_error_finish));
                            break 'relay;
                        }
                        continue 'relay;
                    }
                    data = value.to_string();
                }
                if !terminal_seen_before {
                    // A live frame resets the dropped-junk
                    // bound; terminal evidence below
                    // re-arms it.
                    post_terminal.reset();
                }
                let inspected = inspect_chunk(&data);
                terminal_seen = choices.all_finished();
                if terminal_seen {
                    post_terminal.observe_terminal(Instant::now());
                }
                if terminal_seen && (inspected.has_stated_usage || inspected.pure_trailing_usage) {
                    terminal_usage_sides.0 |= inspected.prompt_stated;
                    terminal_usage_sides.1 |= inspected.completion_stated;
                }
                saw_usable = choices.has_usable_good();
                if inspected.is_error {
                    saw_error = true;
                }
                // Typed classification, split by level:
                // first typed stands, upgraded only from
                // the generic 502 (the pump's rule).
                let note_typed = |slot: &mut Option<(u16, Option<String>)>,
                                  status: u16,
                                  code: Option<String>| {
                    match slot {
                        None => *slot = Some((status, code)),
                        Some((502, _)) if status != 502 => *slot = Some((status, code)),
                        _ => {}
                    }
                };
                if let Some(status) = inspected.error_status {
                    note_typed(&mut top_error, status, inspected.stated_error_code.clone());
                }
                let pending_choice_error = frame_outcome
                    .typed_error
                    .clone()
                    .or_else(|| choices.stated_typed_error());
                if let Some(error) = pending_choice_error {
                    note_typed(
                        &mut choice_error,
                        in_stream_error_status(&error).0,
                        UpstreamErrorFields::from_error_value(&error).stated_code(),
                    );
                }
                if frame_outcome.error_finish {
                    saw_error_finish = true;
                }
                if frame_outcome.clean_finish {
                    saw_finish_reason = true;
                }
                acc.observe(&data);
                outcome.events_sent += 1;
                // Terminal-shaped usage chunk: hold it for the
                // cost injection instead of relaying it now. A
                // usage object riding a content chunk with no
                // finish_reason is not terminal (some providers
                // report usage on every chunk) and relays
                // stripped like any other chunk — holding it
                // would lag the whole stream by one chunk.
                let hold_candidate = hold_usage_chunk
                    && inspected.has_usage_object
                    && !inspected.is_error
                    && (inspected.finish.is_some() || !inspected.usable);
                if hold_candidate {
                    if let Some((value, normalized)) =
                        rewrite_chunk_value(&data, requested_model, &mut finish_normalizer)
                    {
                        if normalized {
                            outcome.finish_reason_normalized = true;
                            tracing::info!(
                                candidate = %candidate,
                                "finish_reason stop normalized to tool_calls (complete tool call streamed)"
                            );
                        }
                        // A previously held chunk was not terminal
                        // after all: flush it stripped, in order,
                        // before holding this one. Only the chunk
                        // held at the terminal sequence carries
                        // cost.
                        if let Some(previous) = held.take() {
                            let frame = encode_frame(&previous.to_string());
                            if send_frame(&out, frame, deadline).await.is_err() {
                                tracing::debug!(candidate = %candidate, "client disconnected mid-stream");
                                outcome.client_disconnected = true;
                                break 'relay;
                            }
                            // The flushed frame was sent: it
                            // resets the heartbeat. Holding the
                            // new chunk below does not (wave 88
                            // batch C).
                            ticker.reset();
                        }
                        // Record pre-injection: the cache replay
                        // injects its own true 0.
                        let frame = encode_frame(&value.to_string());
                        push_recorded(
                            &mut outcome,
                            &mut recording,
                            &mut recorded_bytes,
                            record_cap.unwrap_or(0),
                            max_recorded_frames,
                            &frame,
                        );
                        held = Some(value);
                        if saw_usable && choices.all_finished() && !saw_error {
                            complete_terminal_relayed = true;
                        }
                        // No ticker reset: the held chunk was
                        // not sent, so the client's silence
                        // clock keeps running from the last
                        // sent frame (wave 88 batch C; wave 87
                        // parity — only a sent frame resets).
                        continue 'relay;
                    }
                    // Unparseable despite the inspection (cannot
                    // happen — inspection parsed it): fall through
                    // to the plain relay below.
                }
                // Any other chunk flushes a held chunk first, in
                // order and stripped: more upstream content means
                // the held chunk was not terminal.
                if let Some(previous) = held.take() {
                    let frame = encode_frame(&previous.to_string());
                    if send_frame(&out, frame, deadline).await.is_err() {
                        tracing::debug!(candidate = %candidate, "client disconnected mid-stream");
                        outcome.client_disconnected = true;
                        break 'relay;
                    }
                }
                let (payload, normalized) =
                    rewrite_model(&data, requested_model, &mut finish_normalizer);
                if normalized {
                    outcome.finish_reason_normalized = true;
                    tracing::info!(
                        candidate = %candidate,
                        "finish_reason stop normalized to tool_calls (complete tool call streamed)"
                    );
                }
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
                if saw_usable && choices.all_finished() && !saw_error {
                    complete_terminal_relayed = true;
                }
                ticker.reset();
            }
            StreamEvent::Done => {
                terminal = Some(Terminal::Eof);
                break 'relay;
            }
            StreamEvent::Error(message) => {
                // Terminal: bytes already went out; failover is impossible.
                tracing::warn!(candidate = %candidate, "stream failed mid-flight: {message}");
                terminal = Some(Terminal::Error(message));
                break 'relay;
            }
            StreamEvent::Truncated(message) => {
                tracing::warn!(candidate = %candidate, "stream truncated: {message}");
                terminal = Some(Terminal::Truncated(message));
                break 'relay;
            }
        }
    }

    // Resolve the split typed verdict (wave 86 batch
    // A): top-level always; choice-level only with no
    // usable good choice.
    let resolved_error = if saw_error {
        top_error.clone()
    } else if !saw_usable {
        choice_error.clone()
    } else {
        None
    };
    if let Some((status, code)) = resolved_error {
        outcome.error_status = Some(status);
        outcome.stated_error_code = code;
    }
    outcome.terminal_marker_seen =
        (saw_done_token || saw_finish_reason || choices.all_finished()) && !saw_error && saw_usable;
    outcome.usage = acc.finish();
    outcome.finish_locked_choices = finish_normalizer.locked_choices().to_vec();

    // Terminal sequence. A client disconnect before any
    // terminal event (terminal is None) skips it entirely:
    // the held chunk is dropped, the resolver never runs,
    // upstream completion was never observed, and the
    // caller books 499 (or the typed error status, when an
    // error payload already stated one) with the usage
    // accumulated so far.
    let Some(terminal) = terminal else {
        // Pre-terminal disconnect with no typed error
        // verdict (wave 85 batch A): book the
        // disconnect usage: stated prompt exact,
        // otherwise the request prompt estimate,
        // completion estimated from content seen,
        // never a reported 0/0 or a partial-unreadable
        // row for a known prompt.
        // A complete clean/mixed terminal already seen
        // books success even though the client left
        // before `[DONE]` (wave 86 batch A, pump parity);
        // a stated error with no good choice books its
        // typed status through `error_status` above.
        if complete_terminal_relayed {
            outcome.upstream_completed = true;
            outcome.upstream_failed = false;
        } else if saw_error || (saw_error_finish && !saw_usable) || outcome.error_status.is_some() {
            outcome.upstream_failed = true;
        }
        if outcome.client_disconnected
            && outcome.error_status.is_none()
            && !saw_error
            && !(saw_error_finish && !saw_usable)
            && !outcome.upstream_completed
        {
            outcome.usage = acc.finish_disconnected(prompt_estimate);
        }
        return outcome;
    };
    // Truncation: usable content, no terminal evidence, no
    // error payload. The pump reports it as Truncated; Eof/
    // Closed with the same shape is the same verdict defence
    // in depth (a Done over content with no marker must not
    // synthesize a clean end).
    let terminal_evidence = saw_done_token || saw_finish_reason || choices.all_finished();
    outcome.truncated = matches!(terminal, Terminal::Truncated(_))
        || (matches!(terminal, Terminal::Eof | Terminal::Closed)
            && saw_usable
            && !terminal_evidence
            && !saw_error);
    // Mixed good+error completes (wave 86 batch A):
    // the error-choice frame already relayed as stated,
    // `[DONE]` is still owed, and the row books 200
    // and caches. A top-level error never completes.
    let completed_upstream = matches!(terminal, Terminal::DoneToken | Terminal::Eof)
        && !saw_error
        && saw_usable
        && terminal_evidence;
    // Booking verdict, fixed before any terminal send can
    // fail: a disconnect on the held chunk, the error
    // frame, or `[DONE]` cannot rewrite it. A known
    // terminal failure (truncation/stall/error/shapeless)
    // is fixed the same way (wave 84 batch B).
    outcome.upstream_completed = completed_upstream;
    outcome.upstream_failed = !completed_upstream;
    let mut disconnected_during_hold = false;
    if let Some(mut value) = held.take() {
        if out.is_closed() && !(outcome.upstream_failed && cost_resolver.is_some()) {
            // The client left while the usage chunk was held
            // (or before it): do not book the row here — the
            // caller books exactly one row from
            // `upstream_completed` / `error_status` /
            // `upstream_failed`, so this disconnect books
            // the same status as one during the resolver
            // hold below.
            outcome.client_disconnected = true;
            return outcome;
        }
        if out.is_closed() {
            // Known failure verdict, client already gone:
            // the resolver still books that verdict (wave
            // 84 batch B); the held chunk is never sent.
            disconnected_during_hold = true;
        }
        if let Some(resolver) = cost_resolver.take() {
            // Record first, inject the recorded figure, then
            // release: body, stored row, and (where headers could
            // carry it) header are one number. Keep-alives ride
            // the hold so a slow store cannot idle-timeout the
            // client; a failed keep-alive is the disconnect
            // signal during the hold — the record still lands
            // exactly once (cancelling it mid-write could lose
            // or duplicate the row), the held chunk and `[DONE]`
            // are simply never sent.
            let info = TerminalStreamInfo {
                usage: outcome.usage,
                upstream_completed: completed_upstream,
                client_disconnected: disconnected_during_hold,
                terminal_marker_seen: outcome.terminal_marker_seen,
                truncated: outcome.truncated,
                upstream_failed: outcome.upstream_failed,
                error_status: outcome.error_status,
                stated_error_code: outcome.stated_error_code.clone(),
            };
            let mut record = resolver(info);
            let cost = if disconnected_during_hold {
                // Already known gone: book without
                // keep-alives.
                record.await
            } else {
                loop {
                    match tokio::time::timeout(heartbeat.max(Duration::from_millis(1)), &mut record)
                        .await
                    {
                        Ok(cost) => break cost,
                        Err(_) => {
                            if disconnected_during_hold {
                                // Already known gone: just await the
                                // record, no more keep-alives.
                                break record.await;
                            }
                            if send_frame(&out, KEEPALIVE_FRAME.to_vec(), deadline)
                                .await
                                .is_err()
                            {
                                tracing::debug!(candidate = %candidate, "client disconnected during terminal cost hold");
                                disconnected_during_hold = true;
                            }
                        }
                    }
                }
            };
            outcome.usage_recorded = true;
            outcome.recorded_cost_micros = cost;
            // Unknown cost strips (never a fabricated 0);
            // priced cost overwrites any upstream figure.
            inject_usage_cost(&mut value, cost);
        }
        if !disconnected_during_hold {
            let frame = encode_frame(&value.to_string());
            if send_frame(&out, frame, deadline).await.is_err() {
                // Disconnected during the hold (or in the race
                // just after it): the row, if booked, stands —
                // the upstream completed and its tokens were
                // spent — but nothing more is sent.
                outcome.client_disconnected = true;
                return outcome;
            }
        } else {
            outcome.client_disconnected = true;
            return outcome;
        }
    }
    // Failure terminals owe the client an error frame unless
    // an error payload chunk already reached it (Gemini/Ollama
    // converter error, in-stream error): a bare close after
    // content reads as a clean end to too many parsers.
    let error_frame = if saw_error {
        None
    } else if outcome.truncated {
        let message = match &terminal {
            Terminal::Truncated(message) => message.clone(),
            _ => {
                "upstream stream truncated: connection closed without a terminal marker".to_string()
            }
        };
        Some((message, "stream_truncated"))
    } else if let Terminal::Error(message) = &terminal {
        Some((message.clone(), "server_error"))
    } else if saw_error_finish && !saw_usable {
        Some((
            "upstream stream ended with an error finish_reason".to_string(),
            "server_error",
        ))
    } else if !completed_upstream && !saw_usable && choice_error.is_none() {
        // Shapeless stream (wave 94 batch C): only
        // envelope/garbage chunks, then a clean `[DONE]`,
        // EOF, or a dead pump — no error payload ever
        // reached the client, so the committed 200 read
        // as an empty success. Synthesize the error frame
        // (then `[DONE]` below) for every such terminal;
        // a stated choice error already relayed is the
        // error payload and is not duplicated.
        Some((
            "upstream stream ended without any content".to_string(),
            "server_error",
        ))
    } else {
        None
    };
    if let Some((message, code)) = error_frame {
        // The OpenAI envelope, consistent with the
        // non-streaming 502/503 siblings (`server_error`
        // type, `param` present), then `[DONE]` as the
        // transport terminator (wave 93 batch C: the
        // error frame alone left parsers waiting on a
        // stream that had already ended; booking and
        // cache eligibility are untouched — `completed`
        // stays false and the frame is never recorded).
        let frame = encode_frame(
            &serde_json::json!({
                "error": {"message": message, "type": "server_error",
                          "code": code, "param": null}
            })
            .to_string(),
        );
        outcome.events_sent += 1;
        if send_frame(&out, frame, deadline).await.is_err() {
            outcome.client_disconnected = true;
            return outcome;
        }
        if send_frame(&out, encode_frame(DONE_TOKEN), deadline)
            .await
            .is_err()
        {
            outcome.client_disconnected = true;
        }
        return outcome;
    }
    if saw_error || (!completed_upstream && !saw_usable && choice_error.is_some()) {
        // An error payload chunk already reached the
        // client (top-level, or a stated choice error with
        // no usable sibling); it still owes the `[DONE]`
        // terminator after it (wave 93 batch C), never a
        // completion and never a second error frame.
        if send_frame(&out, encode_frame(DONE_TOKEN), deadline)
            .await
            .is_err()
        {
            outcome.client_disconnected = true;
        }
        return outcome;
    }
    if matches!(terminal, Terminal::DoneToken)
        || (matches!(terminal, Terminal::Eof) && terminal_evidence && !saw_error && saw_usable)
    {
        // Terminate: `[DONE]` passed through, or synthesized on
        // EOF after a finish_reason so the client's parser sees
        // a well-formed stream end.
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
        } else if completed_upstream {
            outcome.completed = true;
        }
    }
    outcome
}

/// The terminal verdict when the post-terminal bound
/// cuts a stream (wave 83 batch B): finish honestly from
/// the evidence held — clean evidence completes as EOF
/// (the terminal sequence synthesizes `[DONE]`), an error
/// finish / error payload / shapeless stream ends as the
/// failure it already stated, never a fabricated clean
/// end and never truncation over stated terminal evidence.
fn bound_terminal(saw_usable: bool, saw_error: bool, saw_error_finish: bool) -> Terminal {
    if saw_error_finish && !saw_usable {
        Terminal::Error("upstream stream ended with an error finish_reason".to_string())
    } else if saw_error {
        Terminal::Error("upstream stream ended with an error".to_string())
    } else if !saw_usable {
        Terminal::Error("upstream stream ended without any content".to_string())
    } else {
        Terminal::Eof
    }
}

/// One chunk's inspection, in a single parse.
struct InspectedChunk {
    /// OpenAI-shaped in-stream error under the shared
    /// top-level-error predicate (wave 78 audit): a bare
    /// `type: "error"` chunk is an error; empty/false/blank
    /// `error` beside usable payload is not.
    is_error: bool,
    /// The error payload's typed classification, when
    /// `is_error` (core's shared verdict).
    error_status: Option<u16>,
    /// The error payload's stated code, bounded and
    /// stringified, when it stated one.
    stated_error_code: Option<String>,
    /// The chunk's terminal label across all choices: an
    /// error finish on any choice wins over a clean
    /// sibling's (wave 74 audit), else the first non-blank
    /// `finish_reason` any choice carries.
    finish: Option<String>,
    /// Core's usable-payload predicate: envelope-only chunks
    /// (`{"choices":[{}]}`, role/empty/finish-only deltas,
    /// usage-only) and unparseable garbage carry none.
    usable: bool,
    /// A top-level `usage` object is present (the terminal
    /// cost-hold candidate test; `usage: null` on non-final
    /// `include_usage` chunks is not usage-bearing).
    has_usage_object: bool,
    /// Each choice in the chunk as `(identity,
    /// finished)`: identity is the explicit `index`
    /// when stated, else the array position, tagged so
    /// the two never alias (the finish normalizer's
    /// identity rule); finished is a non-blank
    /// finish_reason on that choice. The relay tracks
    /// these across frames (wave 80 audit): terminal
    /// is every *seen* choice finished, not every
    /// choice in one frame.
    choices: Vec<((bool, u64), bool)>,
    /// Identities stating a typed choice error in this
    /// frame (wave 86 batch A typed-upgrade detection).
    stated_error_choices: Vec<(bool, u64)>,
    /// The pure trailing usage chunk (see
    /// `chunk_is_pure_trailing_usage`).
    pure_trailing_usage: bool,
    /// The usage object states a token field.
    has_stated_usage: bool,
    /// Which sides the usage object stated (wave 85
    /// batch A split terminal usage).
    prompt_stated: bool,
    completion_stated: bool,
}

fn inspect_chunk(data: &str) -> InspectedChunk {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
        return InspectedChunk {
            is_error: false,
            error_status: None,
            stated_error_code: None,
            finish: None,
            usable: false,
            has_usage_object: false,
            choices: Vec::new(),
            stated_error_choices: Vec::new(),
            pure_trailing_usage: false,
            has_stated_usage: false,
            prompt_stated: false,
            completion_stated: false,
        };
    };
    let is_error = body_has_top_level_error(&v);
    // Typed classification from the top-level error
    // only: a choice-level typed error is the tracker's
    // pending verdict (wave 86 batch A), resolved by
    // the relay against the usable-good half.
    let (error_status, stated_error_code) = if is_error {
        let generic = serde_json::json!({"type": "api_error"});
        let error = v.get("error").unwrap_or(&generic);
        (
            Some(in_stream_error_status(error).0),
            UpstreamErrorFields::from_error_value(error).stated_code(),
        )
    } else {
        (None, None)
    };
    // Scan every choice (wave 74 audit): first-non-blank
    // let choice 0's `stop` mask choice 1's `error` in
    // the same chunk, booking a failed n=2 stream clean
    // and cache-eligible. An error finish anywhere is
    // the chunk's label; otherwise the first non-blank
    // label stands. Trimmed (wave 71 audit): a
    // whitespace-only finish proves nothing, and a
    // padded `"error "` is the error it states.
    let mut finish: Option<String> = None;
    if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
        for choice in choices {
            if let Some(label) = choice
                .get("finish_reason")
                .and_then(|f| f.as_str())
                .map(str::trim)
                .filter(|f| !f.is_empty())
            {
                if label == "error" {
                    finish = Some(label.to_string());
                    break;
                }
                if finish.is_none() {
                    finish = Some(label.to_string());
                }
            }
        }
    }
    let usable = !is_error && openai_body_usable(&v);
    let has_usage_object = v.get("usage").is_some_and(|u| u.is_object());
    let choices = v
        .get("choices")
        .and_then(|c| c.as_array())
        .map(|choices| {
            choices
                .iter()
                .enumerate()
                .map(|(position, choice)| {
                    let identity = match choice.get("index").and_then(|i| i.as_u64()) {
                        Some(index) => (true, index),
                        None => (false, position as u64),
                    };
                    let finished = choice
                        .get("finish_reason")
                        .and_then(|f| f.as_str())
                        .is_some_and(|f| !f.trim().is_empty());
                    (identity, finished)
                })
                .collect()
        })
        .unwrap_or_default();
    let stated_error_choices = v
        .get("choices")
        .and_then(|c| c.as_array())
        .map(|choices| {
            choices
                .iter()
                .enumerate()
                .filter(|(_, choice)| {
                    vibe_router_core::openai_choice_stated_error(choice).is_some()
                })
                .map(|(position, choice)| {
                    vibe_router_core::stream_choice_identity(position, choice)
                })
                .collect()
        })
        .unwrap_or_default();
    let pure_trailing_usage = chunk_is_pure_trailing_usage(&v);
    let canonical_usage = v
        .get("usage")
        .filter(|u| u.is_object())
        .map(read_canonical_usage);
    let has_stated_usage = canonical_usage.is_some_and(|u| u.stated);
    InspectedChunk {
        is_error,
        error_status,
        stated_error_code,
        finish,
        usable,
        has_usage_object,
        choices,
        stated_error_choices,
        pure_trailing_usage,
        has_stated_usage,
        prompt_stated: canonical_usage.is_some_and(|u| u.prompt_stated),
        completion_stated: canonical_usage.is_some_and(|u| u.completion_stated),
    }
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
/// `usage.cost_details` are stripped here: the only cost a client
/// ever sees is the router's recorded figure, injected into the
/// held terminal chunk after recording (see [`relay`]) or into a
/// non-streaming body / stream-cache replay by the caller. The
/// recorded frames inherit the strip, so stream-cache recordings
/// carry no router cost and a replay states its own true `0`.
fn rewrite_chunk_value(
    data: &str,
    requested_model: &str,
    finish_normalizer: &mut ToolFinishStreamNormalizer,
) -> Option<(serde_json::Value, bool)> {
    match serde_json::from_str::<serde_json::Value>(data) {
        Ok(mut v) if v.is_object() => {
            // Promote a terminal `stop` after a complete tool
            // call to `tool_calls` (wave 57 batch B); every
            // other label passes through untouched.
            let normalized = finish_normalizer.observe_chunk(&mut v);
            // Internal stated-prompt marker (wave 85
            // batch A): booking observed it; the client
            // and the stream cache never see it.
            if let Some(obj) = v.as_object_mut() {
                obj.remove("_vibe_stated_prompt");
            }
            v["model"] = serde_json::Value::String(requested_model.to_string());
            if let Some(usage) = v.get_mut("usage").and_then(|u| u.as_object_mut()) {
                usage.remove("cost");
                usage.remove("cost_micros");
                usage.remove("cost_details");
            }
            // Impossible/unreadable usage (wave 83 batch
            // D): normalize the emitted chunk (the booking
            // accumulator already observed the original and
            // keeps its unpriced verdict); recorded frames
            // inherit the sane spelling.
            vibe_router_core::normalize_body_usage(&mut v);
            if v.get("created").is_none() {
                let created = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                v["created"] = serde_json::Value::from(created);
            }
            Some((v, normalized))
        }
        _ => None,
    }
}

/// [`rewrite_chunk_value`] as a payload string. Chunks that fail to
/// parse pass through untouched: dropping a chunk over a cosmetic
/// rewrite would corrupt the client's view of the conversation far
/// worse than a mismatched model label.
fn rewrite_model(
    data: &str,
    requested_model: &str,
    finish_normalizer: &mut ToolFinishStreamNormalizer,
) -> (String, bool) {
    match rewrite_chunk_value(data, requested_model, finish_normalizer) {
        Some((v, normalized)) => (v.to_string(), normalized),
        None => (data.to_string(), false),
    }
}

/// Mirror the recorded per-request cost into a response body's
/// `usage` object, so clients that never read headers still see
/// what the request cost: `usage.cost` in USD (micro-dollars /
/// 1e6) beside the exact integer `usage.cost_micros`, the same
/// figure the `x-vibe-router-cost-micros` header carries where
/// headers can carry it.
///
/// `Some(m)` overwrites any upstream-sent cost (the router's
/// recorded figure is the one the operator's rates produced)
/// and drops `cost_details`, whose breakdown would describe
/// the upstream's pricing, not the router's. `None` — cost
/// unknown (unpriced, or the usage record failed) — removes
/// `cost`/`cost_micros`/`cost_details` rather than letting an
/// upstream figure masquerade as the router's, exactly as the
/// cost header is omitted then. A body with no `usage` object
/// is left untouched: usage is never synthesized just to carry
/// cost. Cache hits and stream-cache replays pass a true
/// `Some(0)`.
///
/// Streaming OpenAI chat carries the cost in the held terminal
/// usage chunk (see [`relay`]); the cost *header* is still
/// absent on streams, because headers go out before the cost
/// exists. Anthropic/Responses streams are the remaining
/// exception: their terminal events are translator-generated,
/// so no `usage.cost` is injected there (non-streaming
/// Anthropic/Responses bodies carry it like chat).
pub(crate) fn inject_usage_cost(body: &mut serde_json::Value, cost_micros: Option<u64>) {
    let Some(usage) = body.get_mut("usage").and_then(|u| u.as_object_mut()) else {
        return;
    };
    match cost_micros {
        Some(micros) => {
            usage.insert(
                "cost".to_string(),
                serde_json::json!(micros as f64 / 1_000_000.0),
            );
            usage.insert("cost_micros".to_string(), serde_json::json!(micros));
            usage.remove("cost_details");
        }
        None => {
            usage.remove("cost");
            usage.remove("cost_micros");
            usage.remove("cost_details");
        }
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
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
            RelayOptions::new(record_cap),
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
    async fn wave78_bare_type_error_and_false_error_relay() {
        // Bare {"type":"error"} after content used to
        // complete as fake success (stream-cache eligible).
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(r#"{"type":"error"}"#.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(!outcome.completed, "bare type:error must not complete");

        // `error: false` beside usable content is a success
        // envelope, not a relay error.
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"error":false,"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(outcome.completed, "error:false beside content completes");
    }

    #[tokio::test]
    async fn post_finish_frames_ignored_whole_booked_usage_is_terminal() {
        // Wave 79 audit: content+finish stop+usage, then
        // more content, finish length+usage 999, [DONE].
        // Chat relayed the post-finish content and booked
        // the last usage while Anthropic/Responses dropped
        // the content and showed the first usage priced
        // from the last. Post-terminal frames are ignored
        // whole on every surface; booked usage is the
        // terminal usage shown.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#
                        .into(),
                ),
                StreamEvent::Chunk(chunk("POST")),
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"length"}],"usage":{"prompt_tokens":999,"completion_tokens":999}}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(outcome.completed, "{frames:?}");
        assert!(
            !frames.iter().any(|f| f.contains("POST")),
            "post-finish content relayed: {frames:?}"
        );
        assert!(
            !frames
                .iter()
                .any(|f| f.contains("999") || f.contains("length")),
            "post-finish finish/usage relayed: {frames:?}"
        );
        assert_eq!(outcome.usage, Usage::reported(3, 1));
        assert!(
            !outcome
                .recorded_frames
                .iter()
                .any(|f| String::from_utf8_lossy(f).contains("POST")),
            "post-finish content recorded for cache replay"
        );
        // Finish without usage, then the canonical trailing
        // pure-usage chunk: still the terminal usage.
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#
                        .into(),
                ),
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(outcome.completed);
        assert_eq!(outcome.usage, Usage::reported(3, 1));
        // Finish without usage, then content carrying the
        // 999 usage: ignored whole, terminal usage is the
        // best-known (estimated), never the post-finish 999.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#
                        .into(),
                ),
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"POST"},"finish_reason":"length"}],"usage":{"prompt_tokens":999,"completion_tokens":999}}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(!frames.iter().any(|f| f.contains("POST")), "{frames:?}");
        assert_ne!(outcome.usage.prompt_tokens, 999, "{:?}", outcome.usage);
        assert_ne!(outcome.usage.completion_tokens, 999, "{:?}", outcome.usage);
    }

    #[tokio::test]
    async fn split_terminal_usage_combines_sides_wave85() {
        // Wave 85 batch A: a finish chunk stating only
        // the prompt side made the trailing
        // completion-only usage chunk post-terminal
        // junk, so it was dropped and the row booked
        // partial/unreadable. A pure trailing chunk
        // stating a side the terminal frame did not
        // completes the bill (either order); one
        // merely repeating a stated side stays junk.
        for (finish_usage, trailing_usage) in [
            (r#"{"prompt_tokens":10}"#, r#"{"completion_tokens":5}"#),
            (r#"{"completion_tokens":5}"#, r#"{"prompt_tokens":10}"#),
        ] {
            let (frames, outcome) = run(
                vec![
                    StreamEvent::Chunk(format!(
                        r#"{{"id":"c1","choices":[{{"index":0,"delta":{{"content":"hi"}},"finish_reason":"stop"}}],"usage":{finish_usage}}}"#
                    )),
                    StreamEvent::Chunk(format!(
                        r#"{{"id":"c1","choices":[],"usage":{trailing_usage}}}"#
                    )),
                    StreamEvent::Chunk(DONE_TOKEN.into()),
                ],
                "m",
            )
            .await;
            assert!(outcome.completed, "{frames:?}");
            assert_eq!(outcome.usage, Usage::reported(10, 5), "{frames:?}");
            assert!(
                frames.iter().any(|f| f.contains(trailing_usage)),
                "trailing side delivered: {frames:?}"
            );
        }
        // Repeat of the stated side only: still dropped.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#
                        .into(),
                ),
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[],"usage":{"prompt_tokens":999}}"#.into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert_eq!(outcome.usage, Usage::reported(10, 5), "{frames:?}");
        assert!(!frames.iter().any(|f| f.contains("999")), "{frames:?}");
    }

    #[tokio::test]
    async fn post_terminal_junk_forever_is_bounded_and_finishes_from_evidence() {
        // Wave 83 batch B: content+finish, then ignored
        // frames forever, never [DONE]. The relay pinned
        // (heartbeat reset per junk frame) until the
        // upstream or client gave up. The bound finishes
        // honestly from the terminal evidence; trailing
        // usage and a typed error inside the bound are
        // still preserved.
        let finish = r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#;
        let junk = r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"POST"},"finish_reason":null}]}"#;
        let run_open = |events: Vec<StreamEvent>| async move {
            let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(4096);
            for event in events {
                etx.send(event).await.expect("event queued");
            }
            // Sender stays open: no EOF, no [DONE] — only
            // the bound can end the relay.
            let resp = UpstreamResponse::Stream {
                status: 200,
                events: erx,
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4096);
            let collector = tokio::spawn(async move {
                let mut frames = Vec::new();
                while let Some(bytes) = rx.recv().await {
                    frames.push(String::from_utf8_lossy(&bytes).trim().to_string());
                }
                frames
            });
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                relay(
                    &Candidate::direct("a/x"),
                    resp,
                    "m",
                    tx,
                    RelayOptions::new(Some(MAX_RECORDED_BYTES)),
                ),
            )
            .await
            .expect("bound ends the relay without EOF/[DONE]");
            drop(etx);
            let frames = collector.await.expect("collector ok");
            (frames, outcome)
        };
        // Junk forever after finish: completes, [DONE]
        // synthesized, junk never relayed.
        let mut events = vec![StreamEvent::Chunk(finish.into())];
        events.extend((0..300).map(|_| StreamEvent::Chunk(junk.into())));
        let (frames, outcome) = run_open(events).await;
        assert!(outcome.completed, "{frames:?}");
        assert!(outcome.upstream_completed);
        assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));
        assert!(!frames.iter().any(|f| f.contains("POST")), "{frames:?}");
        // Trailing usage inside the bound is preserved,
        // then junk is bounded.
        let mut events = vec![
            StreamEvent::Chunk(finish.into()),
            StreamEvent::Chunk(
                r#"{"id":"c1","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#
                    .into(),
            ),
        ];
        events.extend((0..300).map(|_| StreamEvent::Chunk(junk.into())));
        let (_frames, outcome) = run_open(events).await;
        assert!(outcome.completed);
        assert_eq!(outcome.usage, Usage::reported(3, 1));
        // A typed error inside the bound still surfaces
        // and books failure, not the clean finish.
        let mut events = vec![StreamEvent::Chunk(finish.into())];
        events.extend((0..10).map(|_| StreamEvent::Chunk(junk.into())));
        events.push(StreamEvent::Chunk(
            r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#.into(),
        ));
        events.extend((0..300).map(|_| StreamEvent::Chunk(junk.into())));
        let (_frames, outcome) = run_open(events).await;
        assert!(!outcome.completed, "typed error after finish books failure");
        assert_eq!(outcome.error_status, Some(429));
    }

    #[tokio::test]
    async fn choice_tracking_overflow_finishes_from_evidence() {
        // Wave 84 batch B: tracked choices cap at 4096; the
        // 4097th distinct identity always read as unseen,
        // reset the post-terminal bound on every frame, and
        // relayed forever. It is a malformed stream: stop
        // relaying (zero overflow frames) and finish from
        // the evidence held.
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(8192);
        tokio::spawn(async move {
            for index in 0..4096u64 {
                let frame = format!(
                    r#"{{"id":"c1","choices":[{{"index":{index},"delta":{{"content":"hi"}},"finish_reason":"stop"}}]}}"#
                );
                if etx.send(StreamEvent::Chunk(frame)).await.is_err() {
                    return;
                }
            }
            for _ in 0..200 {
                let frame = r#"{"id":"c1","choices":[{"index":4096,"delta":{"content":"OVERFLOW"},"finish_reason":"stop"}]}"#;
                if etx.send(StreamEvent::Chunk(frame.into())).await.is_err() {
                    return;
                }
            }
            // Sender stays open past the repeats: only the
            // overflow verdict can end the relay.
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8192);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).trim().to_string());
            }
            frames
        });
        // Generous bound: 4096 relayed frames under
        // parallel test load on a small VM.
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            relay(
                &Candidate::direct("a/x"),
                resp,
                "m",
                tx,
                RelayOptions::new(None),
            ),
        )
        .await
        .expect("overflow verdict ends the relay");
        let frames = collector.await.expect("collector ok");
        assert!(outcome.completed, "clean evidence completes");
        assert!(outcome.upstream_completed);
        assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));
        assert!(
            !frames.iter().any(|f| f.contains("OVERFLOW")),
            "no overflow frame relayed"
        );
    }

    #[tokio::test]
    async fn choice_level_typed_error_books_typed() {
        // Wave 84 batch B: a choice-level typed error after
        // content booked a generic 502; the relay booking
        // classification read only the top-level error.
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","retry_after":120}}]}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(!outcome.completed);
        assert_eq!(outcome.error_status, Some(429));
        // No stated `code` field: top-level parity books
        // `upstream_error`, never a fabricated stated code.
        assert_eq!(outcome.stated_error_code, None);
    }

    #[tokio::test]
    async fn interleaved_choices_finish_independently_not_post_terminal() {
        // Wave 80 audit: n>1 choices interleaved one per
        // frame. Choice 0 finishing must not make choice
        // 1's later frames "post-terminal": they were
        // dropped whole and the truncated stream cached;
        // a later error finish on choice 1 was likewise
        // ignored and booked clean.
        let frame = |index: u64, content: &str, finish: &str| {
            StreamEvent::Chunk(format!(
                r#"{{"id":"c1","choices":[{{"index":{index},"delta":{{"content":"{content}"}},"finish_reason":{finish}}}]}}"#
            ))
        };
        let (frames, outcome) = run(
            vec![
                frame(0, "first", "null"),
                frame(0, "", r#""stop""#),
                frame(1, "SECOND", "null"),
                frame(1, "", r#""stop""#),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(outcome.completed, "{frames:?}");
        assert!(
            frames.iter().any(|f| f.contains("SECOND")),
            "choice 1 content dropped: {frames:?}"
        );
        assert!(
            outcome
                .recorded_frames
                .iter()
                .any(|f| String::from_utf8_lossy(f).contains("SECOND")),
            "choice 1 missing from cache recording"
        );
        assert!(outcome.terminal_marker_seen);

        // Same shape, choice 1 ends in error: wave 86
        // batch A mixed verdict — choice 0's usable clean
        // finish serves, the error frame relays as stated,
        // and the stream completes cacheable (this half
        // previously pinned the order-dependent failure).
        let (frames, outcome) = run(
            vec![
                frame(0, "first", "null"),
                frame(0, "", r#""stop""#),
                frame(1, "SECOND", "null"),
                frame(1, "", r#""error""#),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(
            frames.iter().any(|f| f.contains("SECOND")),
            "choice 1 content dropped: {frames:?}"
        );
        assert!(outcome.completed, "mixed verdict serves: {frames:?}");
        assert!(outcome.terminal_marker_seen);
        assert_eq!(outcome.error_status, None);
        assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));
    }

    #[tokio::test]
    async fn upstream_usage_cost_is_stripped_from_streamed_chunks() {
        // Without the cost hold (include_usage opted out, or no
        // resolver wired): an upstream-sent cost must not reach
        // the client — or the stream-cache recording — as if it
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
    async fn stop_finish_after_complete_tool_call_is_normalized() {
        // Wave 57 batch B (9Router issue 6196 shape): complete
        // tool-call deltas ending `finish_reason: "stop"` reach
        // OpenAI clients as `tool_calls`, recorded frames
        // included; a length finish and a nameless call never
        // promote, and multi-choice promotion is per choice.
        let call = r#"{"id":"s1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f","arguments":"{}"}}]},"finish_reason":null},{"index":1,"delta":{"content":"hi"},"finish_reason":null}]}"#;
        let finish = r#"{"id":"s1","choices":[{"index":0,"delta":{},"finish_reason":"stop"},{"index":1,"delta":{},"finish_reason":"stop"}]}"#;
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(call.into()),
                StreamEvent::Chunk(finish.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "my-combo",
        )
        .await;
        assert!(outcome.completed);
        let value: serde_json::Value = frames
            .iter()
            .filter_map(|f| f.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
            .find(|v| v["choices"][0]["finish_reason"].is_string())
            .expect("terminal chunk");
        assert_eq!(
            value["choices"][0]["finish_reason"], "tool_calls",
            "{value}"
        );
        assert_eq!(value["choices"][1]["finish_reason"], "stop", "{value}");
        // The stream-cache recording carries the normalized label.
        assert!(
            outcome
                .recorded_frames
                .iter()
                .any(|f| String::from_utf8_lossy(f).contains("\"finish_reason\":\"tool_calls\"")),
            "{:?}",
            outcome.recorded_frames
        );

        for (chunks, expected) in [
            (
                vec![
                    call.to_string(),
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#.into(),
                ],
                "length",
            ),
            (
                vec![
                    r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"arguments":"{}"}}]},"finish_reason":null}]}"#.into(),
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.into(),
                ],
                "stop",
            ),
        ] {
            let mut events: Vec<StreamEvent> =
                chunks.into_iter().map(StreamEvent::Chunk).collect();
            events.push(StreamEvent::Chunk(DONE_TOKEN.into()));
            let (frames, _) = run(events, "my-combo").await;
            assert!(
                frames
                    .iter()
                    .any(|f| f.contains(&format!("\"finish_reason\":\"{expected}\""))),
                "{expected}: {frames:?}"
            );
            assert!(
                !frames
                    .iter()
                    .any(|f| f.contains("\"finish_reason\":\"tool_calls\"")),
                "{frames:?}"
            );
        }
    }

    #[tokio::test]
    async fn upstream_done_without_marker_is_truncated() {
        // Wave 69 batch B: Done over content with no [DONE]/
        // finish_reason is truncation: error frame, no
        // synthesized [DONE], not completed.
        let (frames, outcome) = run(
            vec![StreamEvent::Chunk(chunk("hi")), StreamEvent::Done],
            "a/x",
        )
        .await;
        assert!(!outcome.completed);
        assert!(outcome.truncated);
        assert!(
            frames.last().is_some_and(|f| f.contains("[DONE]")),
            "error frame then [DONE] terminator (wave 93): {frames:?}"
        );
        assert!(
            frames.iter().any(|s| s.contains("stream_truncated")),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn empty_finish_reason_is_not_terminal_evidence() {
        // Wave 70 audit: `finish_reason: ""` proves nothing;
        // content then EOF after it is truncation at the relay
        // too, never a synthesized [DONE].
        let fin = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":""}]}"#;
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(fin.into()),
                StreamEvent::Done,
            ],
            "a/x",
        )
        .await;
        assert!(!outcome.completed);
        assert!(outcome.truncated);
        assert!(
            frames.last().is_some_and(|f| f.contains("[DONE]")),
            "error frame then [DONE] terminator (wave 93): {frames:?}"
        );
        assert!(
            frames.iter().any(|s| s.contains("stream_truncated")),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn whitespace_finish_reason_is_not_terminal_evidence() {
        // Wave 71 audit: the wave-70 empty-string rule left
        // its whitespace sibling open: `finish_reason: " "`
        // counted as terminal evidence and masked
        // content-then-EOF truncation as a clean success,
        // and a padded `"error "` read as a clean finish
        // instead of the error it states.
        for fin in [
            r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":" "}]}"#,
            r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":" error "}]}"#,
        ] {
            let (frames, outcome) = run(
                vec![
                    StreamEvent::Chunk(chunk("hi")),
                    StreamEvent::Chunk(fin.into()),
                    StreamEvent::Done,
                ],
                "a/x",
            )
            .await;
            assert!(!outcome.completed, "{fin}");
            assert!(
                frames.last().is_some_and(|f| f.contains("[DONE]")),
                "{fin}: error frame then [DONE] (wave 93): {frames:?}"
            );
            assert!(
                frames.iter().any(|s| s.contains("\"error\"")),
                "{fin}: {frames:?}"
            );
        }
        // The whitespace-only spelling is truncation; the
        // padded error is an error finish, not truncation.
        let fin = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"  "}]}"#;
        let (_frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(fin.into()),
                StreamEvent::Done,
            ],
            "a/x",
        )
        .await;
        assert!(outcome.truncated);
    }

    #[tokio::test]
    async fn multi_choice_mixed_verdict_serves_wave86() {
        // Wave 86 batch A: stop on choice 0 beside error
        // on choice 1 is the mixed verdict non-streaming
        // already serves — completion, cache eligibility,
        // the error choice relayed as stated, then [DONE]
        // (wave 74 pinned the opposite).
        let content = r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"a"},"finish_reason":null},{"index":1,"delta":{"content":"b"},"finish_reason":null}]}"#;
        let fin = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"},{"index":1,"delta":{},"finish_reason":"error"}]}"#;
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(content.into()),
                StreamEvent::Chunk(fin.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(outcome.completed, "{frames:?}");
        assert!(outcome.terminal_marker_seen, "cache eligible: {frames:?}");
        assert_eq!(outcome.error_status, None);
        assert!(
            frames
                .iter()
                .any(|f| f.contains(r#""finish_reason":"error""#)),
            "error choice relayed as stated: {frames:?}"
        );
        assert!(
            !frames
                .iter()
                .any(|f| f.contains("upstream stream ended with an error finish_reason")),
            "no synthesized error frame: {frames:?}"
        );
        assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));
    }

    #[tokio::test]
    async fn mixed_orderings_complete_and_record_wave86() {
        // Wave 86 batch A: error-first, good-first and
        // same-frame mixed streams all complete, relay the
        // error choice as stated, end with [DONE], book no
        // typed status and record exactly the client view.
        let error = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited","retry_after":120}}]}"#;
        let good = r#"{"id":"c1","choices":[{"index":1,"delta":{"content":"real"},"finish_reason":"stop"}]}"#;
        let same = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited"}},{"index":1,"delta":{"content":"real"},"finish_reason":"stop"}]}"#;
        for events in [vec![error, good], vec![good, error], vec![same]] {
            let mut scripted: Vec<StreamEvent> = events
                .into_iter()
                .map(|c| StreamEvent::Chunk(c.into()))
                .collect();
            scripted.push(StreamEvent::Chunk(DONE_TOKEN.into()));
            let (frames, outcome) = run(scripted, "m").await;
            assert!(outcome.completed, "{frames:?}");
            assert!(outcome.upstream_completed, "{frames:?}");
            assert!(!outcome.upstream_failed, "{frames:?}");
            assert!(outcome.terminal_marker_seen, "{frames:?}");
            assert_eq!(outcome.error_status, None, "{frames:?}");
            assert_eq!(outcome.stated_error_code, None, "{frames:?}");
            assert!(frames.iter().any(|f| f.contains("real")), "{frames:?}");
            assert!(
                frames.iter().any(|f| f.contains("rate_limited")),
                "error choice relayed as stated: {frames:?}"
            );
            assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));
            let recorded: Vec<String> = outcome
                .recorded_frames
                .iter()
                .map(|f| String::from_utf8_lossy(f).trim().to_string())
                .collect();
            assert_eq!(recorded, frames, "replay matches client view");
        }
    }

    #[tokio::test]
    async fn all_error_and_top_level_error_still_fail_wave86() {
        // All choices error: typed booking, no completion.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited"}},{"index":1,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited"}}]}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(!outcome.completed, "{frames:?}");
        assert!(!outcome.terminal_marker_seen, "{frames:?}");
        assert_eq!(outcome.error_status, Some(429));
        assert_eq!(outcome.stated_error_code.as_deref(), Some("rate_limited"));
        // Wave 93 batch C: [DONE] terminates after the
        // error frame; completed/terminal evidence above
        // still book the failure.
        assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));

        // Top-level error beside good content keeps the
        // failure policy (never the mixed verdict).
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(chunk("real")),
                StreamEvent::Chunk(
                    r#"{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited"}}"#
                        .into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(!outcome.completed, "{frames:?}");
        assert!(!outcome.terminal_marker_seen, "{frames:?}");
        assert_eq!(outcome.error_status, Some(429));
        assert_eq!(outcome.stated_error_code.as_deref(), Some("rate_limited"));
    }

    #[tokio::test]
    async fn split_typed_choice_error_both_orders_wave86() {
        // Wave 86 batch A: finish and error object in
        // separate frames, either order, classify 429
        // with the stated code.
        let stated = r#"{"choices":[{"index":0,"delta":{},"finish_reason":null,"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited","retry_after":120}}]}"#;
        let finish = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"error"}]}"#;
        for events in [vec![stated, finish], vec![finish, stated]] {
            let mut scripted: Vec<StreamEvent> = events
                .into_iter()
                .map(|c| StreamEvent::Chunk(c.into()))
                .collect();
            scripted.push(StreamEvent::Chunk(DONE_TOKEN.into()));
            let (frames, outcome) = run(scripted, "m").await;
            assert!(!outcome.completed, "{frames:?}");
            assert_eq!(outcome.error_status, Some(429), "{frames:?}");
            assert_eq!(
                outcome.stated_error_code.as_deref(),
                Some("rate_limited"),
                "{frames:?}"
            );
        }
    }

    #[tokio::test]
    async fn duplicate_terminal_and_post_finish_deltas_stripped_wave86() {
        // Wave 86 batch A: a duplicate error terminal
        // after clean finishes (with inflated usage) and
        // post-finish deltas beside a live sibling never
        // reach the client, the recording or the booking.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"stop"},{"index":1,"delta":{"content":"b"},"finish_reason":null}]}"#
                        .into(),
                ),
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"LATE"},"finish_reason":null},{"index":1,"delta":{"content":"c"},"finish_reason":"stop"}]}"#
                        .into(),
                ),
                StreamEvent::Chunk(
                    r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error"}}],"usage":{"prompt_tokens":99,"completion_tokens":99}}"#
                        .into(),
                ),
                StreamEvent::Chunk(
                    r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#.into(),
                ),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "m",
        )
        .await;
        assert!(outcome.completed, "{frames:?}");
        assert_eq!(outcome.error_status, None, "{frames:?}");
        assert_eq!(outcome.usage, Usage::reported(3, 2), "{frames:?}");
        assert!(!frames.iter().any(|f| f.contains("LATE")), "{frames:?}");
        assert!(
            !frames.iter().any(|f| f.contains("slow down")),
            "{frames:?}"
        );
        assert_eq!(frames.last().map(String::as_str), Some("data: [DONE]"));
        assert!(
            !outcome
                .recorded_frames
                .iter()
                .any(|f| String::from_utf8_lossy(f).contains("LATE")),
            "recording stores the stripped frame"
        );
    }

    #[tokio::test]
    async fn disconnect_verdict_snapshot_wave86() {
        // Wave 86 batch A: disconnect after a stated typed
        // error books the failure; after a complete mixed
        // terminal books success; content-only stays the
        // neutral 499 shape.
        async fn disconnect_after(chunks: Vec<String>) -> StreamOutcome {
            let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
            let owned = chunks;
            let producer = tokio::spawn(async move {
                for chunk in owned {
                    let _ = etx.send(StreamEvent::Chunk(chunk)).await;
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
                drop(etx);
            });
            let resp = UpstreamResponse::Stream {
                status: 200,
                events: erx,
                dropped_fields: Vec::new(),
                served_format: None,
                served_allow_ollama_client_options: false,
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
            let relay = tokio::spawn(async move {
                relay_with_heartbeat(
                    &Candidate::direct("a/x"),
                    resp,
                    "a/x",
                    tx,
                    RelayOptions::new(Some(MAX_RECORDED_BYTES)),
                    Duration::from_millis(20),
                )
                .await
            });
            // Drain the scripted frames, then disconnect
            // during the upstream pause.
            tokio::time::sleep(Duration::from_millis(100)).await;
            while rx.try_recv().is_ok() {}
            drop(rx);
            let outcome = tokio::time::timeout(Duration::from_secs(2), relay)
                .await
                .expect("relay terminates on disconnect")
                .expect("relay ok");
            producer.abort();
            outcome
        }

        let outcome = disconnect_after(vec![
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error","code":"rate_limited"}}]}"#.into(),
        ])
        .await;
        assert!(outcome.client_disconnected);
        assert!(outcome.upstream_failed, "stated error books failure");
        assert_eq!(outcome.error_status, Some(429));
        assert_eq!(outcome.stated_error_code.as_deref(), Some("rate_limited"));

        let outcome = disconnect_after(vec![
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"error","error":{"message":"slow down","type":"rate_limit_error"}},{"index":1,"delta":{"content":"real"},"finish_reason":"stop"}]}"#.into(),
        ])
        .await;
        assert!(outcome.client_disconnected);
        assert!(
            outcome.upstream_completed,
            "complete mixed terminal books success"
        );
        assert!(!outcome.upstream_failed);
        assert_eq!(outcome.error_status, None);

        let outcome = disconnect_after(vec![chunk("hi")]).await;
        assert!(outcome.client_disconnected);
        assert!(!outcome.upstream_completed);
        assert!(
            !outcome.upstream_failed,
            "content-only disconnect is neutral"
        );
        assert_eq!(outcome.error_status, None);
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
        assert!(
            !outcome.completed,
            "[DONE] after an error frame is no completion"
        );
        assert!(
            !outcome.client_disconnected,
            "upstream failure must not masquerade as a client disconnect"
        );
        assert_eq!(outcome.events_sent, 2);
        // No usage reported → estimated from what streamed.
        assert!(outcome.usage.estimated);
        assert_eq!(outcome.usage.completion_tokens, 0); // "par" = 3 chars / 4
        assert_eq!(
            frames.len(),
            3,
            "pre-failure chunk + error frame + [DONE]: {frames:?}"
        );
        assert!(frames[1].contains("\"error\""), "{frames:?}");
        assert!(
            frames[1].contains("\"type\":\"server_error\""),
            "{frames:?}"
        );
        assert!(frames[1].contains("\"param\":null"), "{frames:?}");
        assert!(frames[2].contains("[DONE]"), "{frames:?}");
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        drop(rx); // client is already gone
        let outcome = relay(
            &Candidate::direct("a/x"),
            resp,
            "a/x",
            tx,
            RelayOptions::new(Some(MAX_RECORDED_BYTES)),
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
    async fn shapeless_stream_error_frame_before_done_wave94() {
        // Wave 94 batch C: an early-committed chat stream
        // whose upstream sent only shapeless chunks ended
        // as a clean `[DONE]` (DoneToken), a bare close
        // (Eof), or silence (Closed) with no error frame,
        // so parsers read a failed stream as an empty
        // success. Every non-completed terminal with no
        // error payload already relayed now synthesizes
        // the error frame, then `[DONE]`; booking and
        // cache eligibility are untouched.
        let garbage = r#"{"choices":[{}]}"#;
        for (label, events) in [
            (
                "DoneToken",
                vec![
                    StreamEvent::Chunk(garbage.into()),
                    StreamEvent::Chunk(DONE_TOKEN.into()),
                ],
            ),
            (
                "Eof",
                vec![StreamEvent::Chunk(garbage.into()), StreamEvent::Done],
            ),
            ("Closed", vec![StreamEvent::Chunk(garbage.into())]),
            ("ClosedEmpty", vec![]),
        ] {
            let (frames, outcome) = run(events, "a/x").await;
            assert!(!outcome.completed, "{label}: {frames:?}");
            assert!(outcome.upstream_failed, "{label}: {frames:?}");
            assert!(!outcome.terminal_marker_seen, "{label}: {frames:?}");
            assert_eq!(
                frames.last().map(String::as_str),
                Some("data: [DONE]"),
                "{label}: error frame then [DONE]: {frames:?}"
            );
            let error_at = frames.len() - 2;
            assert!(
                frames[error_at].contains("\"error\"") && frames[error_at].contains("server_error"),
                "{label}: synthesized error frame before [DONE]: {frames:?}"
            );
            assert!(
                !outcome
                    .recorded_frames
                    .iter()
                    .any(|f| String::from_utf8_lossy(f).contains("server_error")),
                "{label}: the synthesized frame is never recorded"
            );
        }
        // A stated top-level error payload already reached
        // the client: no second synthesized frame, just
        // the `[DONE]` terminator after it.
        let (frames, outcome) = run(
            vec![
                StreamEvent::Chunk(r#"{"error":{"message":"boom","type":"api_error"}}"#.into()),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            "a/x",
        )
        .await;
        assert!(!outcome.completed, "{frames:?}");
        assert_eq!(frames.len(), 2, "error payload + [DONE]: {frames:?}");
        assert!(frames[0].contains("boom"), "{frames:?}");
        assert_eq!(frames[1], "data: [DONE]");
    }

    #[tokio::test]
    async fn empty_stream_reports_zero_and_incomplete() {
        // Wave 94 batch C: the empty (Closed) stream owes
        // the synthesized error frame then `[DONE]`; usage
        // still reports zero and nothing completes.
        let (frames, outcome) = run(vec![], "a/x").await;
        assert!(!outcome.completed);
        assert_eq!(frames.len(), 2, "error frame + [DONE]: {frames:?}");
        assert!(frames[0].contains("server_error"), "{frames:?}");
        assert_eq!(frames[1], "data: [DONE]");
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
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
            "a/x",
            tx,
            RelayOptions::new(None),
        )
        .await;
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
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
            RelayOptions::new(Some(MAX_RECORDED_BYTES)),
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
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
            RelayOptions::new(Some(MAX_RECORDED_BYTES)),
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
    async fn held_terminal_chunk_does_not_reset_heartbeat_wave88() {
        // Wave 88 batch C: holding a terminal usage chunk
        // reset the heartbeat ticker although nothing was
        // sent to the client, delaying the keep-alive past
        // a full interval of client-visible silence. Only a
        // sent frame resets it (wave 87 parity).
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        tokio::spawn(async move {
            let _ = etx.send(StreamEvent::Chunk(chunk("Hel"))).await;
            tokio::time::sleep(Duration::from_millis(120)).await;
            // Terminal usage chunk: held for cost, not sent.
            let _ = etx
                .send(StreamEvent::Chunk(
                    r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#.into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = etx.send(StreamEvent::Chunk(DONE_TOKEN.into())).await;
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            frames
        });
        let mut options = RelayOptions::new(Some(MAX_RECORDED_BYTES));
        options.hold_usage_chunk = true;
        let outcome = relay_with_heartbeat(
            &Candidate::direct("a/x"),
            resp,
            "a/x",
            tx,
            options,
            Duration::from_millis(200),
        )
        .await;
        let frames = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        assert!(outcome.completed, "{frames:?}");
        let keepalive_at = frames.iter().position(|f| f.as_str() == ": keep-alive\n\n");
        let held_at = frames.iter().position(|f| f.contains("prompt_tokens"));
        assert!(
            matches!((keepalive_at, held_at), (Some(k), Some(h)) if k < h),
            "keep-alive due 200ms after the sent content frame, \
             before the held chunk releases: {frames:?}"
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let relay = tokio::spawn(async move {
            relay_with_heartbeat(
                &Candidate::direct("a/x"),
                resp,
                "a/x",
                tx,
                RelayOptions::new(Some(MAX_RECORDED_BYTES)),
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let relay = tokio::spawn(async move {
            relay_with_heartbeat(
                &Candidate::direct("a/x"),
                resp,
                "a/x",
                tx,
                RelayOptions::new(Some(MAX_RECORDED_BYTES)),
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
    async fn eof_without_terminal_marker_is_truncated_not_cacheable() {
        // Wave 69 batch B (was M2 tolerance): content-then-EOF
        // (no finish_reason) is a truncated failure: error frame, then [DONE]:
        // not completed, error frame with stream_truncated, no
        // synthesized [DONE], never cacheable.
        let (frames, outcome) = run(
            vec![StreamEvent::Chunk(chunk("hi")), StreamEvent::Done],
            "a/x",
        )
        .await;
        assert!(!outcome.completed, "truncation is not completion");
        assert!(outcome.truncated);
        assert!(
            !outcome.terminal_marker_seen,
            "EOF without [DONE]/finish_reason must not enter the cache"
        );
        assert!(
            frames.last().is_some_and(|f| f.contains("[DONE]")),
            "truncation error then [DONE] (wave 93): {frames:?}"
        );
        assert!(
            frames.iter().any(|f| f.contains("stream_truncated")),
            "{frames:?}"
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
    /// Drive `relay` with explicit options (cost hold tests).
    async fn run_with_options(
        events: Vec<StreamEvent>,
        options: RelayOptions,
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
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4096);
        let collector = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(bytes) = rx.recv().await {
                frames.push(String::from_utf8_lossy(&bytes).trim().to_string());
            }
            frames
        });
        let outcome = relay(&Candidate::direct("a/x"), resp, "a/x", tx, options).await;
        let frames = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finished")
            .expect("collector ok");
        (frames, outcome)
    }

    fn hold_options(
        cost: Option<u64>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<(Usage, bool)>>>,
    ) -> RelayOptions {
        RelayOptions {
            record_cap: Some(MAX_RECORDED_BYTES),
            hold_usage_chunk: true,
            prompt_estimate: 0,
            cost_resolver: Some(Box::new(move |info: TerminalStreamInfo| {
                seen.lock()
                    .unwrap()
                    .push((info.usage, info.upstream_completed));
                Box::pin(async move { cost })
            })),
        }
    }

    fn usage_chunk(prompt: u64, completion: u64) -> String {
        format!(
            r#"{{"id":"c1","object":"chat.completion.chunk","model":"hidden/upstream","choices":[],"usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion},"cost":9.99,"cost_micros":9990000,"cost_details":{{"upstream":true}}}}}}"#
        )
    }

    #[tokio::test]
    async fn held_terminal_usage_chunk_carries_recorded_cost() {
        // The terminal usage chunk is held until [DONE], the
        // resolver books the row, and the recorded cost (not the
        // upstream's 9.99) rides the chunk before [DONE]. The
        // stream-cache recording stays pre-injection.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (frames, outcome) = run_with_options(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(usage_chunk(4, 2)),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            hold_options(Some(12), seen.clone()),
        )
        .await;
        assert!(outcome.completed);
        assert!(outcome.usage_recorded);
        assert_eq!(outcome.recorded_cost_micros, Some(12));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(Usage::reported(4, 2), true)],
            "resolver saw the final usage exactly once"
        );
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert!(frames[1].contains("\"cost_micros\":12"), "{frames:?}");
        assert!(frames[1].contains("\"cost\":0.000012"), "{frames:?}");
        assert!(!frames[1].contains("cost_details"), "{frames:?}");
        assert!(!frames[1].contains("9.99"), "{frames:?}");
        assert_eq!(frames[2], "data: [DONE]");
        // Recording is pre-injection: replay injects its own 0.
        for frame in &outcome.recorded_frames {
            let text = String::from_utf8_lossy(frame);
            assert!(!text.contains("cost"), "recorded frame: {text}");
        }
        assert_eq!(outcome.recorded_frames.len(), 3);
    }

    #[tokio::test]
    async fn held_terminal_usage_chunk_unknown_cost_stays_absent() {
        // Unpriced: cost fields absent, never a fabricated 0 —
        // and the row was still booked by the resolver.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (frames, outcome) = run_with_options(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(usage_chunk(4, 2)),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            hold_options(None, seen),
        )
        .await;
        assert!(outcome.completed);
        assert!(outcome.usage_recorded);
        assert_eq!(outcome.recorded_cost_micros, None);
        for frame in &frames {
            assert!(!frame.contains("cost"), "{frame}");
        }
        assert!(
            frames.iter().any(|f| f.contains("\"prompt_tokens\":4")),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn no_usage_chunk_never_synthesizes_usage_or_records() {
        // include_usage with an upstream that never reports: no
        // usage chunk is invented to carry cost, and the caller
        // keeps the booking (resolver untouched).
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (frames, outcome) = run_with_options(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            hold_options(Some(12), seen.clone()),
        )
        .await;
        assert!(outcome.completed);
        assert!(!outcome.usage_recorded);
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert!(!frames.join("").contains("usage"), "{frames:?}");
    }

    #[tokio::test]
    async fn only_the_terminal_usage_chunk_carries_cost() {
        // Usage riding a content chunk (no finish) relays
        // stripped without lagging the stream; a held chunk
        // followed by more content flushes stripped; only the
        // chunk held at [DONE] carries the recorded cost.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let content_usage = r#"{"id":"c1","choices":[{"index":0,"delta":{"content":"a"},"finish_reason":null}],"usage":{"prompt_tokens":1,"completion_tokens":1,"cost":9.99}}"#;
        let (frames, outcome) = run_with_options(
            vec![
                StreamEvent::Chunk(content_usage.into()),
                StreamEvent::Chunk(usage_chunk(2, 2)),
                StreamEvent::Chunk(chunk("b")),
                StreamEvent::Chunk(usage_chunk(4, 2)),
                StreamEvent::Chunk(DONE_TOKEN.into()),
            ],
            hold_options(Some(12), seen),
        )
        .await;
        assert!(outcome.completed);
        let cost_frames: Vec<&String> = frames
            .iter()
            .filter(|f| f.contains("cost_micros"))
            .collect();
        assert_eq!(cost_frames.len(), 1, "{frames:?}");
        assert!(cost_frames[0].contains("\"prompt_tokens\":4"), "{frames:?}");
        assert_eq!(frames.last().unwrap(), "data: [DONE]");
        // Order preserved: a, usage(2), b, usage(4)+cost, DONE.
        assert!(frames[0].contains("\"content\":\"a\""), "{frames:?}");
        assert!(frames[1].contains("\"prompt_tokens\":2"), "{frames:?}");
        assert!(frames[2].contains("\"content\":\"b\""), "{frames:?}");
    }

    #[tokio::test]
    async fn held_usage_chunk_injects_on_clean_eof_without_done_token() {
        // Upstream EOF after a finish_reason (no [DONE] token):
        // clean end, the held chunk still carries the recorded
        // cost, then [DONE] is synthesized.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let fin = r#"{"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let (frames, outcome) = run_with_options(
            vec![
                StreamEvent::Chunk(chunk("hi")),
                StreamEvent::Chunk(fin.into()),
                StreamEvent::Chunk(usage_chunk(4, 2)),
                StreamEvent::Done,
            ],
            hold_options(Some(7), seen),
        )
        .await;
        assert!(outcome.completed);
        assert!(!outcome.truncated);
        assert!(outcome.usage_recorded);
        assert!(
            frames.iter().any(|f| f.contains("\"cost_micros\":7")),
            "{frames:?}"
        );
        assert_eq!(frames.last().unwrap(), "data: [DONE]");
    }

    #[tokio::test]
    async fn disconnect_during_cost_hold_records_once_and_sends_nothing_more() {
        // The client hangs up while the resolver is recording:
        // the record lands exactly once (never cancelled
        // mid-write), the held chunk and [DONE] are not sent,
        // and the outcome reports the disconnect so the caller
        // does not book a second row.
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let release_rx = std::sync::Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let records = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let records2 = records.clone();
        let options = RelayOptions {
            record_cap: Some(MAX_RECORDED_BYTES),
            hold_usage_chunk: true,
            prompt_estimate: 0,
            cost_resolver: Some(Box::new(move |_info: TerminalStreamInfo| {
                let rx = release_rx.lock().unwrap().take().unwrap();
                let records = records2.clone();
                Box::pin(async move {
                    let _ = rx.await;
                    records.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(12)
                })
            })),
        };
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        tokio::spawn(async move {
            let _ = etx.send(StreamEvent::Chunk(chunk("hi"))).await;
            let _ = etx.send(StreamEvent::Chunk(usage_chunk(4, 2))).await;
            let _ = etx.send(StreamEvent::Chunk(DONE_TOKEN.into())).await;
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let relay = tokio::spawn(async move {
            relay_with_heartbeat(
                &Candidate::direct("a/x"),
                resp,
                "a/x",
                tx,
                options,
                Duration::from_millis(20),
            )
            .await
        });
        let first = rx.recv().await.expect("content frame");
        assert!(String::from_utf8_lossy(&first).contains("hi"));
        // Let the relay reach the hold, then hang up during it.
        tokio::time::sleep(Duration::from_millis(60)).await;
        drop(rx);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = release_tx.send(());
        let outcome = tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay must finish after the record lands")
            .expect("relay ok");
        assert_eq!(
            records.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one record"
        );
        assert!(outcome.usage_recorded);
        assert!(outcome.client_disconnected);
        assert!(!outcome.completed);
    }

    #[tokio::test]
    async fn disconnect_while_usage_chunk_held_never_invokes_resolver() {
        // Held chunk, upstream pause, client leaves: the failed
        // keep-alive ends the relay, the resolver never runs,
        // and the caller books the 499.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let options = hold_options(Some(12), seen.clone());
        let (etx, erx) = tokio::sync::mpsc::channel::<StreamEvent>(16);
        let producer = tokio::spawn(async move {
            let _ = etx.send(StreamEvent::Chunk(chunk("hi"))).await;
            let _ = etx.send(StreamEvent::Chunk(usage_chunk(4, 2))).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(etx);
        });
        let resp = UpstreamResponse::Stream {
            status: 200,
            events: erx,
            dropped_fields: Vec::new(),
            served_format: None,
            served_allow_ollama_client_options: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let relay = tokio::spawn(async move {
            relay_with_heartbeat(
                &Candidate::direct("a/x"),
                resp,
                "a/x",
                tx,
                options,
                Duration::from_millis(20),
            )
            .await
        });
        let _first = rx.recv().await.expect("content frame");
        drop(rx);
        let outcome = tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay must terminate on disconnect during hold")
            .expect("relay ok");
        producer.abort();
        assert!(outcome.client_disconnected);
        assert!(!outcome.usage_recorded);
        assert!(seen.lock().unwrap().is_empty(), "resolver untouched");
        assert_eq!(outcome.usage, Usage::reported(4, 2));
    }

    #[test]
    fn inject_usage_cost_priced_overwrites_upstream_cost_and_drops_details() {
        let mut body = serde_json::json!({
            "id": "c1",
            "usage": {
                "prompt_tokens": 7,
                "completion_tokens": 5,
                "cost": 9.99,
                "cost_micros": 9_990_000,
                "cost_details": {"upstream": true}
            }
        });
        inject_usage_cost(&mut body, Some(12));
        assert_eq!(body["usage"]["cost_micros"], 12);
        assert_eq!(body["usage"]["cost"].as_f64(), Some(0.000012));
        assert!(body["usage"].get("cost_details").is_none(), "{body}");
        assert_eq!(body["usage"]["prompt_tokens"], 7);
        assert_eq!(body["usage"]["completion_tokens"], 5);
    }

    #[test]
    fn inject_usage_cost_zero_is_a_true_zero() {
        let mut body = serde_json::json!({"usage": {"prompt_tokens": 7, "completion_tokens": 5}});
        inject_usage_cost(&mut body, Some(0));
        assert_eq!(body["usage"]["cost_micros"], 0);
        assert_eq!(body["usage"]["cost"].as_f64(), Some(0.0));
    }

    #[test]
    fn inject_usage_cost_unknown_strips_upstream_cost_fields() {
        let mut body = serde_json::json!({
            "usage": {
                "prompt_tokens": 7,
                "cost": 1.5,
                "cost_micros": 1_500_000,
                "cost_details": {"upstream": true}
            }
        });
        inject_usage_cost(&mut body, None);
        for field in ["cost", "cost_micros", "cost_details"] {
            assert!(body["usage"].get(field).is_none(), "{field}: {body}");
        }
        assert_eq!(body["usage"]["prompt_tokens"], 7);
    }

    #[test]
    fn inject_usage_cost_never_synthesizes_usage() {
        for cost in [Some(12), Some(0), None] {
            let mut body = serde_json::json!({"id": "c1", "choices": []});
            inject_usage_cost(&mut body, cost);
            assert!(body.get("usage").is_none(), "{cost:?}: {body}");
        }
        for mut body in [
            serde_json::json!({"usage": null}),
            serde_json::json!({"usage": "lots"}),
            serde_json::json!({"usage": 42}),
            serde_json::json!(["usage"]),
            serde_json::json!("usage"),
        ] {
            let before = body.clone();
            inject_usage_cost(&mut body, Some(12));
            assert_eq!(body, before);
            inject_usage_cost(&mut body, None);
            assert_eq!(body, before);
        }
    }

    #[test]
    fn inject_usage_cost_is_micros_over_a_million_usd() {
        let mut body = serde_json::json!({"usage": {}});
        inject_usage_cost(&mut body, Some(1_234_567));
        assert_eq!(body["usage"]["cost_micros"], 1_234_567);
        assert_eq!(body["usage"]["cost"].as_f64(), Some(1.234567));
    }
}
