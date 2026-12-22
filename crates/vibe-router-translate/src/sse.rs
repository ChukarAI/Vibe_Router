//! Server-Sent Events: incremental decoding and frame writing.
//!
//! Decoding is push-based: the transport hands over bytes as they arrive and
//! the decoder yields whole events. A malformed or over-long stream is
//! reported rather than silently dropped, and no event is ever yielded half-
//! formed — a partially buffered event simply stays in the buffer.
//!
//! The buffer is capped so a hostile or broken upstream cannot make a
//! connection grow memory without bound.

use serde_json::Value;

/// The terminal SSE payload: `data: [DONE]`.
pub const DONE_TOKEN: &str = "[DONE]";

/// A decoded SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field, if present.
    pub event: Option<String>,
    /// Concatenated `data:` lines, joined with `\n` per the SSE spec.
    pub data: String,
}

impl SseEvent {
    pub fn data_only(data: impl Into<String>) -> Self {
        Self {
            event: None,
            data: data.into(),
        }
    }
}

/// Why an SSE stream failed: the buffer cap was exceeded, or a line was
/// not valid UTF-8. The two used to be conflated (both reported as
/// "exceeded the buffer cap"), which misdiagnosed a single bad byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseFailure {
    /// Buffered bytes (incomplete line + assembled `data:` lines) passed
    /// the configured cap.
    Overflow,
    /// A complete line was not valid UTF-8 and cannot be repaired.
    InvalidUtf8,
}

impl SseFailure {
    pub fn message(self) -> &'static str {
        match self {
            SseFailure::Overflow => "upstream SSE stream exceeded the buffer cap",
            SseFailure::InvalidUtf8 => "upstream SSE stream contained invalid UTF-8",
        }
    }
}

/// Incremental SSE decoder.
#[derive(Debug)]
pub struct SseDecoder {
    buf: Vec<u8>,
    /// No bytes consumed yet: a leading UTF-8 BOM is stripped.
    at_start: bool,
    /// Current event being assembled.
    event: Option<String>,
    data_lines: Vec<String>,
    /// Incremental charged bytes of `event` + `data_lines`
    /// (payload + per-line overhead), maintained on every
    /// mutation so the cap check is O(1) per line instead of
    /// re-summing every assembled line (wave 68 audit: a
    /// many-`data:`-line event was quadratic).
    assembled_bytes: usize,
    /// Bytes at the head of `buf` already known to hold no
    /// complete line terminator, so an incomplete line fed
    /// in many chunks is scanned once, not per chunk. A
    /// trailing `\r` is never counted as scanned: the next
    /// byte decides `\r\n` vs lone `\r`.
    scanned: usize,
    max_buffer: usize,
    overflow: bool,
    failure: Option<SseFailure>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BUFFER)
    }
}

const DEFAULT_MAX_BUFFER: usize = 4 << 20; // 4 MiB

impl SseDecoder {
    pub fn new(max_buffer: usize) -> Self {
        Self {
            buf: Vec::new(),
            at_start: true,
            event: None,
            data_lines: Vec::new(),
            assembled_bytes: 0,
            scanned: 0,
            max_buffer,
            overflow: false,
            failure: None,
        }
    }

    /// True when the stream exceeded the buffer cap and must be abandoned.
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    /// Why the stream failed, if it did.
    pub fn failure(&self) -> Option<SseFailure> {
        self.failure
    }

    /// Bytes currently buffered (incomplete line + assembled `data:` lines
    /// awaiting a blank-line dispatch). The cap applies to this total, not
    /// just the raw buffer: `data:` lines are drained out of `buf` into
    /// `data_lines`, so capping `buf` alone let a no-blank-line stream grow
    /// without bound. Each retained line is charged a fixed per-line
    /// overhead on top of its payload (the `String` header, its heap
    /// allocation's rounding, and the vec slot): charging payload alone
    /// let a `data: a\n` flood retain millions of tiny Strings under a
    /// 4 MiB cap. The assembled `event:` field is charged the same way.
    fn buffered_bytes(&self) -> usize {
        self.buf.len() + self.assembled_bytes
    }

    /// Charge one retained line (payload + overhead).
    fn charge(&mut self, payload_len: usize) {
        const PER_LINE_OVERHEAD: usize = 48;
        self.assembled_bytes += payload_len + PER_LINE_OVERHEAD;
    }

    /// Release one retained line's charge.
    fn release(&mut self, payload_len: usize) {
        const PER_LINE_OVERHEAD: usize = 48;
        self.assembled_bytes -= payload_len + PER_LINE_OVERHEAD;
    }

    fn fail(&mut self, kind: SseFailure) {
        self.overflow = true;
        self.failure = Some(kind);
        self.buf.clear();
    }

    /// Feed bytes; return every event completed by this chunk.
    ///
    /// The cap bounds what is *buffered* (an incomplete line plus the
    /// `data:` lines of the event being assembled), not the size of
    /// one transport chunk: a single chunk larger than the cap that
    /// contains many complete events decodes fine, because complete
    /// lines drain as they arrive. The old code rejected any chunk
    /// that pushed the raw buffer over the cap before looking at it.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        if self.overflow {
            return Vec::new();
        }
        let mut out = Vec::new();
        // Feed line-segment by line-segment so complete events drain
        // instead of accumulating. Segments end at \n or \r; the
        // line splitter below resolves \r\n vs lone \r once the
        // following byte is known.
        let mut start = 0;
        for i in 0..bytes.len() {
            if bytes[i] == b'\n' || bytes[i] == b'\r' {
                if !self.feed(&bytes[start..=i], &mut out) {
                    return out;
                }
                start = i + 1;
            }
        }
        if start < bytes.len() {
            self.feed(&bytes[start..], &mut out);
        }
        out
    }

    /// Append one segment and drain every complete line. Returns
    /// false when the stream has failed and feeding must stop.
    fn feed(&mut self, segment: &[u8], out: &mut Vec<SseEvent>) -> bool {
        self.buf.extend_from_slice(segment);
        if self.at_start {
            const BOM: &[u8] = b"\xef\xbb\xbf";
            if self.buf.starts_with(BOM) {
                self.buf.drain(..BOM.len());
                self.scanned = 0;
                self.at_start = false;
            } else if BOM.starts_with(&self.buf) {
                // A split BOM: wait for the rest before deciding.
                return true;
            } else {
                self.at_start = false;
            }
        }
        // Split on complete lines only; the remainder stays buffered. SSE
        // line terminators may be \n, \r\n, or a lone \r.
        while let Some((line_len, consumed)) = find_line_end(&self.buf, self.scanned) {
            let line = self.buf[..line_len].to_vec();
            self.buf.drain(..consumed);
            // The remainder past the terminator is unscanned.
            self.scanned = 0;
            if let Err(kind) = self.consume_line(&line, out) {
                self.fail(kind);
                return false;
            }
            if self.buffered_bytes() > self.max_buffer {
                self.fail(SseFailure::Overflow);
                return false;
            }
        }
        // No complete line: everything buffered is scanned
        // except a trailing `\r` awaiting its deciding byte.
        self.scanned = self.buf.len() - usize::from(self.buf.last() == Some(&b'\r'));
        if self.buffered_bytes() > self.max_buffer {
            self.fail(SseFailure::Overflow);
            return false;
        }
        true
    }

    /// Flush any trailing event at end-of-stream (a final block not followed
    /// by a blank line). A trailing line that is not valid UTF-8 fails
    /// the stream (see [`SseDecoder::failure`]) and the partially
    /// assembled event is NOT dispatched: the caller must see the
    /// failure, not a clean-looking truncated event.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if self.overflow {
            // Already failed mid-stream: nothing further dispatches.
            return out;
        }
        if self.at_start && b"\xef\xbb\xbf".starts_with(&self.buf) {
            // Nothing but a (partial) BOM ever arrived.
            self.buf.clear();
            self.scanned = 0;
            self.at_start = false;
        }
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            if let Err(kind) = self.consume_line(&line, &mut out) {
                self.fail(kind);
                self.event = None;
                self.data_lines.clear();
                self.assembled_bytes = 0;
                return out;
            }
        }
        if let Some(ev) = self.take_event() {
            out.push(ev);
        }
        out
    }

    fn consume_line(&mut self, line: &[u8], out: &mut Vec<SseEvent>) -> Result<(), SseFailure> {
        // A blank line dispatches the buffered event.
        if line.is_empty() || line == b"\r" {
            if let Some(ev) = self.take_event() {
                out.push(ev);
            }
            return Ok(());
        }
        let text = match std::str::from_utf8(line) {
            Ok(t) => t,
            // Invalid UTF-8 mid-line: we cannot repair it, so fail the stream
            // rather than emit mojibake to the client.
            Err(_) => return Err(SseFailure::InvalidUtf8),
        };
        let text = text.trim_end_matches('\r');
        if text.starts_with(':') {
            return Ok(()); // comment
        }
        let (field, value) = match text.split_once(':') {
            // The spec removes a single leading space after the
            // colon; any further spaces are part of the value.
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (text, ""),
        };
        match field {
            "event" => {
                if let Some(old) = &self.event {
                    let old_len = old.len();
                    self.release(old_len);
                }
                self.charge(value.len());
                self.event = Some(value.to_string());
            }
            "data" => {
                self.charge(value.len());
                self.data_lines.push(value.to_string());
            }
            "id" | "retry" => {} // not used for LLM streams
            _ => {}
        }
        Ok(())
    }

    fn take_event(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        // Event and (when dispatched) data lines all leave
        // the assembled state here; an event-only frame's
        // data set is empty by definition.
        self.assembled_bytes = 0;
        if self.data_lines.is_empty() {
            // An event-only frame (keepalive `event: ping` with no
            // data) is not dispatched, per the SSE spec. Forwarding
            // it as an empty `data:` frame made clients parse a
            // phantom empty chunk.
            return None;
        }
        let data = std::mem::take(&mut self.data_lines).join("\n");
        Some(SseEvent { event, data })
    }
}

/// Find the end of the first complete line. Returns `(line_len, bytes_consumed)`
/// where bytes_consumed includes the terminator.
fn find_line_end(buf: &[u8], scanned: usize) -> Option<(usize, usize)> {
    for (i, &b) in buf.iter().enumerate().skip(scanned) {
        if b == b'\n' {
            return Some((i, i + 1));
        }
        if b == b'\r' {
            // \r\n is ONE terminator: consuming only the \r would leave
            // the \n as a blank line and dispatch the event early,
            // splitting event+data and multi-data CRLF frames.
            if buf.get(i + 1) == Some(&b'\n') {
                return Some((i, i + 2));
            }
            if i + 1 == buf.len() {
                // Buffer ends on \r: the \n may arrive in the next
                // chunk; wait rather than guess.
                return None;
            }
            return Some((i, i + 1));
        }
    }
    None
}

/// Write one SSE frame. `data` is already JSON-encoded by the
/// caller or the literal [`DONE_TOKEN`]. A payload containing
/// line breaks — exactly what [`SseDecoder`] produces from an
/// upstream event split across several `data:` lines — is
/// written as one `data:` line per payload line, so the client
/// reassembles the same payload instead of reading the tail as
/// bare field lines (or, after a blank line, a phantom event).
/// `\r\n` / lone `\r` breaks normalize to `\n`, the join the
/// decoder performs.
pub fn encode_frame(data: &str) -> Vec<u8> {
    if !data.contains(['\n', '\r']) {
        let mut out = Vec::with_capacity(data.len() + 8);
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(data.as_bytes());
        out.extend_from_slice(b"\n\n");
        return out;
    }
    let normalized = data.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = Vec::with_capacity(normalized.len() + 8);
    for line in normalized.split('\n') {
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    out.push(b'\n');
    out
}

/// Whether one canonical chunk is the pure trailing
/// usage chunk of the `include_usage` shape: a stated
/// usage object, no usable payload, no finish_reason,
/// no error (wave 79 audit). After a finish frame this
/// is the only frame that may still complete the
/// terminal usage; every other post-terminal frame
/// (content, a second finish, usage riding either) is
/// ignored whole on every surface, so booked usage is
/// the terminal usage shown.
pub fn chunk_is_pure_trailing_usage(value: &Value) -> bool {
    if vibe_router_core::body_has_top_level_error(value)
        || vibe_router_core::openai_body_usable(value)
    {
        return false;
    }
    let Some(usage) = value.get("usage").filter(|u| u.is_object()) else {
        return false;
    };
    if !vibe_router_core::read_canonical_usage(usage).stated {
        return false;
    }
    !value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.iter().any(|choice| {
                choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .is_some_and(|finish| !finish.trim().is_empty())
            })
        })
}

/// Accumulate token usage out of streamed chunks.
///
/// Providers disagree about where usage appears: some put `usage` on the
/// final chunk, some on every chunk, some only with `stream_options.
/// include_usage`. We take the *last non-zero* usage we see, which is correct
/// for all three shapes, and fall back to estimating from content length when
/// the provider sent nothing — an honest estimate beats a silent zero.
#[derive(Debug, Default, Clone)]
pub struct UsageAccumulator {
    prompt: u32,
    completion: u32,
    cache_read: u32,
    cache_creation: u32,
    /// Either spelling stated the prompt side in some
    /// chunk (wave 84 batch B): aggregate one-sidedness
    /// is judged on stated sides, not on the last
    /// non-zero values, so split-chunk sides combine and
    /// an explicit zero counts as stated.
    prompt_stated: bool,
    completion_stated: bool,
    /// A stated token field arrived in an unreadable
    /// spelling (wave 78 audit): the row books unpriced.
    unreadable: bool,
    /// A stated token field exceeded the sanity bound
    /// (wave 82 batch C): capped counts kept for display,
    /// estimated + unreadable at finish, books unpriced —
    /// the same verdict the non-stream extractor gives
    /// the same bill.
    absurd: bool,
    /// Characters of assistant text seen, for the fallback estimate.
    content_chars: usize,
    reasoning_chars: usize,
}

/// Characters in a string field, zero when absent or not
/// a string.
fn str_chars(value: Option<&Value>) -> usize {
    value
        .and_then(Value::as_str)
        .map_or(0, |text| text.chars().count())
}

/// Counted characters in a content/refusal value: a plain
/// string, or a parts array's text/refusal/transcript
/// fields (a nested `audio.transcript` counts only when
/// the part states no top-level transcript, so a mirrored
/// transcript counts once). Media `data`/URL payloads are
/// never counted (wave 87 batch B).
fn content_value_chars(value: Option<&Value>) -> usize {
    match value {
        Some(Value::String(text)) => text.chars().count(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| {
                let transcript = str_chars(part.get("transcript"));
                let nested_transcript = if transcript == 0 {
                    part.get("audio")
                        .map_or(0, |audio| str_chars(audio.get("transcript")))
                } else {
                    0
                };
                str_chars(part.get("text"))
                    + str_chars(part.get("refusal"))
                    + transcript
                    + nested_transcript
            })
            .sum(),
        _ => 0,
    }
}

impl UsageAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one decoded chunk. Ignores non-JSON and `[DONE]` payloads.
    pub fn observe(&mut self, data: &str) {
        if data.trim() == DONE_TOKEN || data.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        // All choices count: a multi-choice stream (`n > 1`) used to be
        // estimated from `choices[0]` alone. Every output
        // carrier the usable predicate recognises counts
        // toward the estimate (wave 87 batch B): a reply
        // delivered only as a legacy `function_call`, a
        // custom/flattened tool call, an audio transcript,
        // a refusal/transcript content part, or a
        // message-shaped (non-delta) chunk used to estimate
        // as zero. Base64/media `data` payloads never
        // count: they are not text output, and counting
        // them would bill a blob as thousands of tokens.
        if let Some(choices) = value.get("choices").and_then(|c| c.as_array()) {
            for choice in choices {
                if let Some(text) = choice.get("text").and_then(Value::as_str) {
                    self.content_chars += text.chars().count();
                }
                for carrier in ["delta", "message"] {
                    if let Some(msg) = choice.get(carrier) {
                        self.observe_message_like(msg);
                    }
                }
            }
        }
        if let Some(u) = value.get("usage") {
            self.observe_usage_value(u, false);
        }
        // Internal stated-prompt marker (wave 85 batch
        // A): the Anthropic converter carries the
        // message_start prompt side on the opening
        // chunk so booking knows the exact prompt
        // before any terminal usage. Prompt side only;
        // the pump strips this key from OpenAI-format
        // upstream frames, so only the converter can
        // state it.
        if let Some(u) = value.get("_vibe_stated_prompt") {
            self.observe_usage_value(u, true);
        }
    }

    /// Count one delta/message object's output carriers
    /// toward the fallback estimate (see `observe`).
    fn observe_message_like(&mut self, msg: &Value) {
        self.content_chars += content_value_chars(msg.get("content"));
        self.content_chars += content_value_chars(msg.get("refusal"));
        // Tool-call name/argument text is output too: a
        // tool-only reply used to estimate as zero
        // completion tokens. Nested `function`/`custom`
        // carriers win; the flattened name/arguments/input
        // spelling counts only when the nested carriers
        // stated nothing, so a mirrored call counts once.
        let mut tool_chars = 0usize;
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let nested = ["function", "custom"]
                    .iter()
                    .filter_map(|carrier| call.get(carrier))
                    .map(|inner| {
                        str_chars(inner.get("name"))
                            + str_chars(inner.get("arguments"))
                            + str_chars(inner.get("input"))
                    })
                    .sum::<usize>();
                tool_chars += if nested > 0 {
                    nested
                } else {
                    str_chars(call.get("name"))
                        + str_chars(call.get("arguments"))
                        + str_chars(call.get("input"))
                };
            }
        }
        // Legacy `function_call`, unless `tool_calls`
        // already carried the call (the mirrored spelling
        // counts once).
        if tool_chars == 0 {
            if let Some(fc) = msg.get("function_call") {
                tool_chars += str_chars(fc.get("name")) + str_chars(fc.get("arguments"));
            }
        }
        self.content_chars += tool_chars;
        // Audio output counts by its transcript, never by
        // its base64 `data`.
        if let Some(audio) = msg.get("audio") {
            self.content_chars += str_chars(audio.get("transcript"));
        }
        // Reasoning summaries are billed as output on
        // several providers. When a provider sends the
        // same text as both `reasoning_content` and
        // `reasoning`, count it once: prefer
        // `reasoning_content`.
        let reasoning = msg
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .or_else(|| msg.get("reasoning").and_then(Value::as_str));
        if let Some(text) = reasoning {
            self.reasoning_chars += text.chars().count();
        }
    }

    fn observe_usage_value(&mut self, u: &Value, prompt_only: bool) {
        // One canonical reader for every spelling (wave
        // 78 audit): prompt/completion preferred,
        // input/output fallback, Anthropic top-level
        // cache added back into the prompt total,
        // stated-but-unreadable fields flagged for
        // unpriced booking instead of silently zeroed.
        let read = vibe_router_core::read_canonical_usage(u);
        let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        // Last non-zero wins; some providers report 0 on
        // early chunks.
        if let Some(p) = read.prompt_tokens.filter(|p| *p > 0) {
            self.prompt = sat(p);
        }
        if !prompt_only {
            if let Some(c) = read.completion_tokens.filter(|c| *c > 0) {
                self.completion = sat(c);
            }
            self.completion_stated |= read.completion_stated;
        }
        if read.cache_read_input_tokens > 0 {
            self.cache_read = sat(read.cache_read_input_tokens);
        }
        if read.cache_creation_input_tokens > 0 {
            self.cache_creation = sat(read.cache_creation_input_tokens);
        }
        self.prompt_stated |= read.prompt_stated;
        self.unreadable |= read.unreadable;
        self.absurd |= read.absurd;
    }

    /// Final usage: reported if present, otherwise estimated (~4 chars per
    /// token, the usual rule of thumb for English prose). The `estimated`
    /// flag carries which one it was — an estimate is never silently passed
    /// off as provider-reported.
    pub fn finish(&self) -> vibe_router_core::Usage {
        let est = ((self.content_chars + self.reasoning_chars) / 4) as u32;
        // A prompt-only usage report must not zero the completion
        // estimate: the provider told us the prompt cost, not
        // that the reply was free. Mixed reported/estimated is
        // flagged estimated — never passed off as fully reported.
        let completion = if self.completion > 0 {
            self.completion
        } else {
            est
        };
        // One-sided aggregate bill (wave 84 batch B):
        // exactly one side stated across every chunk, or
        // cache tokens stated beside no prompt side at
        // all, is the partial bill the non-streaming
        // extractor books estimated + unreadable (unpriced)
        // — never priced on the readable side beside a
        // fabricated/estimated other side. No usage at
        // all stays the plain estimate.
        let partial = self.prompt_stated != self.completion_stated
            || (!self.prompt_stated
                && !self.completion_stated
                && (self.cache_read > 0 || self.cache_creation > 0));
        let estimated = self.absurd
            || partial
            || self.completion == 0 && est > 0
            || self.prompt == 0 && self.completion == 0;
        // Cache subsets clamp to the prompt total (wave
        // 83 batch D): prompt and cache can arrive in
        // different chunks, so the per-chunk clamp in the
        // canonical reader is not enough at finish. A
        // prompt total of zero (stated or never stated)
        // keeps no cache subset (wave 84 batch B).
        let cache_read = self.cache_read.min(self.prompt);
        let cache_creation = self.cache_creation.min(self.prompt - cache_read);
        vibe_router_core::Usage {
            prompt_tokens: self.prompt,
            completion_tokens: completion,
            estimated,
            cache_read_input_tokens: cache_read,
            cache_creation_input_tokens: cache_creation,
            unreadable: self.unreadable || self.absurd || partial,
            ..Default::default()
        }
    }

    /// Usage for a pre-terminal client disconnect (wave
    /// 85 batch A): no terminal bill will arrive, so a
    /// one-sided stated bill is not the partial-bill
    /// unreadable verdict `finish` books for a
    /// completed stream. A stated prompt stays exact
    /// (the Anthropic message_start marker included);
    /// an unstated prompt falls back to the request
    /// prompt estimate instead of a fabricated 0;
    /// completion is the stated count or the content
    /// estimate. Estimated unless both sides were
    /// stated readably; unreadable only for an
    /// unreadable/absurd stated field.
    pub fn finish_disconnected(&self, prompt_estimate: u32) -> vibe_router_core::Usage {
        let mut usage = self.finish();
        if !self.prompt_stated {
            usage.prompt_tokens = prompt_estimate;
        }
        let both_stated = self.prompt_stated && self.completion_stated;
        let content_est = ((self.content_chars + self.reasoning_chars) / 4) as u32;
        usage.estimated = !(both_stated && !self.unreadable && !self.absurd)
            || (self.completion == 0 && content_est > 0);
        usage.unreadable = self.unreadable || self.absurd;
        // Cache subsets clamp to the (possibly
        // estimated) prompt total, as in `finish`.
        usage.cache_read_input_tokens = usage.cache_read_input_tokens.min(usage.prompt_tokens);
        usage.cache_creation_input_tokens = usage
            .cache_creation_input_tokens
            .min(usage.prompt_tokens - usage.cache_read_input_tokens);
        usage
    }

    pub fn estimated(&self) -> bool {
        self.finish().estimated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode_all(chunks: &[&str]) -> Vec<SseEvent> {
        let mut d = SseDecoder::default();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(d.push(c.as_bytes()));
        }
        out.extend(d.finish());
        out
    }

    #[test]
    fn decodes_two_events_from_one_chunk() {
        let evs = decode_all(&["data: {\"a\":1}\n\ndata: {\"b\":2}\n\n"]);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].data, "{\"a\":1}");
        assert_eq!(evs[1].data, "{\"b\":2}");
    }

    #[test]
    fn reassembles_events_split_across_chunks() {
        let evs = decode_all(&["data: hel", "lo wor", "ld\n", "\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "hello world");
    }

    #[test]
    fn handles_crlf_and_lone_cr() {
        let evs = decode_all(&["data: a\r\n\r\ndata: b\r\r"]);
        assert_eq!(
            evs.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn crlf_event_and_multi_data_stay_one_frame() {
        let evs =
            decode_all(&["event: message_stop\r\ndata: {\"a\":1}\r\ndata: {\"b\":2}\r\n\r\n"]);
        assert_eq!(evs.len(), 1, "{evs:?}");
        assert_eq!(evs[0].event.as_deref(), Some("message_stop"));
        assert_eq!(evs[0].data, "{\"a\":1}\n{\"b\":2}");
        // CRLF split across chunk boundaries must not split the frame.
        let evs = decode_all(&["data: x\r", "\n\r", "\n"]);
        assert_eq!(evs.len(), 1, "{evs:?}");
        assert_eq!(evs[0].data, "x");
    }

    #[test]
    fn joins_multiple_data_lines() {
        let evs = decode_all(&["data: one\ndata: two\n\n"]);
        assert_eq!(evs[0].data, "one\ntwo");
    }

    #[test]
    fn skips_comments_and_unknown_fields() {
        let evs = decode_all(&[": keep-alive\nevent: foo\nid: 7\ndata: hi\n\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "hi");
        assert_eq!(evs[0].event.as_deref(), Some("foo"));
    }

    #[test]
    fn done_token_survives() {
        let evs = decode_all(&["data: [DONE]\n\n"]);
        assert_eq!(evs[0].data, DONE_TOKEN);
    }

    #[test]
    fn flushes_trailing_event_without_blank_line() {
        let evs = decode_all(&["data: tail"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "tail");
    }

    #[test]
    fn overflow_is_reported_not_broken() {
        let mut d = SseDecoder::new(16);
        let out = d.push(&[b'x'; 40]);
        assert!(out.is_empty());
        assert!(d.overflowed());
        assert_eq!(d.failure(), Some(SseFailure::Overflow));
        // Still safe to feed afterwards.
        assert!(d.push(b"data: y\n\n").is_empty());
    }

    #[test]
    fn data_lines_without_blank_line_are_capped_too() {
        // 2,000 × ~4 KiB `data:` lines and no blank line: the old code
        // drained every line out of the capped buffer into the uncapped
        // `data_lines` vec and never tripped the cap.
        let mut d = SseDecoder::default(); // 4 MiB cap
        let line = format!("data: {}\n", "x".repeat(4090));
        let mut tripped = false;
        for _ in 0..2000 {
            d.push(line.as_bytes());
            if d.overflowed() {
                tripped = true;
                break;
            }
        }
        assert!(tripped, "cap must trip well before 8 MiB of data lines");
        assert_eq!(d.failure(), Some(SseFailure::Overflow));
    }

    #[test]
    fn invalid_utf8_is_not_reported_as_overflow() {
        let mut d = SseDecoder::default();
        let out = d.push(b"data: ok\n\n");
        assert_eq!(out.len(), 1);
        let out = d.push(b"data: \xff\xfe\n\n");
        assert!(out.is_empty());
        assert!(d.overflowed());
        assert_eq!(d.failure(), Some(SseFailure::InvalidUtf8));
    }

    #[test]
    fn frame_round_trips() {
        let frame = encode_frame(r#"{"x":1}"#);
        assert_eq!(frame, b"data: {\"x\":1}\n\n");
        let evs = decode_all(&[std::str::from_utf8(&frame).unwrap()]);
        assert_eq!(evs[0].data, r#"{"x":1}"#);
    }

    #[test]
    fn usage_takes_last_nonzero_report() {
        let mut u = UsageAccumulator::new();
        u.observe(r#"{"choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":5,"completion_tokens":0}}"#);
        u.observe(r#"{"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#);
        let f = u.finish();
        assert_eq!((f.prompt_tokens, f.completion_tokens), (5, 3));
        assert!(!u.estimated());
    }

    #[test]
    fn usage_estimates_when_provider_says_nothing() {
        let mut u = UsageAccumulator::new();
        u.observe(r#"{"choices":[{"delta":{"content":"01234567890123456789"}}]}"#);
        let f = u.finish();
        assert_eq!(f.prompt_tokens, 0);
        assert_eq!(f.completion_tokens, 5); // 20 chars / 4
        assert!(u.estimated());
    }

    #[test]
    fn disconnect_usage_keeps_stated_prompt_and_estimates_rest_wave85() {
        // Wave 85 batch A: a pre-terminal client
        // disconnect booked prompt 0 when usage was
        // terminal-only, and a known Anthropic prompt
        // (message_start marker) booked partial/
        // unreadable. Disconnect usage keeps a stated
        // prompt exactly, falls back to the request
        // prompt estimate when none was stated,
        // estimates completion from content seen, and
        // flags estimated; unreadable only for an
        // unreadable/absurd stated field.
        let mut u = UsageAccumulator::new();
        u.observe(
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}],"_vibe_stated_prompt":{"prompt_tokens":11,"cache_read_input_tokens":4}}"#,
        );
        u.observe(r#"{"choices":[{"delta":{"content":"01234567890123456789"}}]}"#);
        let f = u.finish_disconnected(999);
        assert_eq!(f.prompt_tokens, 11, "{f:?}");
        assert_eq!(f.cache_read_input_tokens, 4, "{f:?}");
        assert_eq!(f.completion_tokens, 5, "{f:?}");
        assert!(f.estimated && !f.unreadable, "{f:?}");

        let mut u = UsageAccumulator::new();
        u.observe(r#"{"choices":[{"delta":{"content":"01234567890123456789"}}]}"#);
        let f = u.finish_disconnected(42);
        assert_eq!((f.prompt_tokens, f.completion_tokens), (42, 5), "{f:?}");
        assert!(f.estimated && !f.unreadable, "{f:?}");

        // Both sides stated readably before the
        // disconnect: reported, not estimated.
        let mut u = UsageAccumulator::new();
        u.observe(r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#);
        let f = u.finish_disconnected(42);
        assert_eq!(f, vibe_router_core::Usage::reported(10, 5));

        // An unreadable stated field stays unreadable.
        let mut u = UsageAccumulator::new();
        u.observe(r#"{"choices":[],"usage":{"prompt_tokens":"x","completion_tokens":5}}"#);
        let f = u.finish_disconnected(42);
        assert!(f.unreadable, "{f:?}");
    }

    #[test]
    fn usage_ignores_done_and_garbage() {
        let mut u = UsageAccumulator::new();
        u.observe(DONE_TOKEN);
        u.observe("not json at all");
        u.observe("");
        assert!(u.finish().is_zero());
    }

    #[test]
    fn counts_reasoning_toward_output_estimate() {
        let mut u = UsageAccumulator::new();
        u.observe(
            r#"{"choices":[{"delta":{"reasoning_content":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}]}"#,
        );
        assert_eq!(u.finish().completion_tokens, 8);
    }

    #[test]
    fn bom_is_stripped_even_when_split_across_chunks() {
        // Item 11: a UTF-8 BOM made the first frame's field name
        // unrecognizable and the event vanished.
        let mut d = SseDecoder::default();
        let mut out = Vec::new();
        out.extend(d.push(b"\xef"));
        out.extend(d.push(b"\xbb\xbfdata: hello\n\n"));
        out.extend(d.finish());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, "hello");
        // Whole BOM in one chunk.
        let evs = decode_all(&["\u{feff}data: x\n\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "x");
    }

    #[test]
    fn event_only_frames_are_not_dispatched_as_empty_data() {
        // Item 11.
        let evs = decode_all(&["event: ping\n\ndata: real\n\n"]);
        assert_eq!(evs.len(), 1, "{evs:?}");
        assert_eq!(evs[0].data, "real");
        // A trailing event-only frame at EOF likewise.
        let evs = decode_all(&["data: a\n\nevent: ping\n"]);
        assert_eq!(evs.len(), 1, "{evs:?}");
    }

    #[test]
    fn single_chunk_over_cap_of_complete_events_decodes() {
        // Item 11: the cap bounds buffered bytes, not chunk size.
        let mut d = SseDecoder::new(1024);
        let chunk = "data: x\n\n".repeat(500); // ~4.5 KiB in one chunk
        let out = d.push(chunk.as_bytes());
        assert_eq!(out.len(), 500);
        assert!(!d.overflowed());
        // A single incomplete line over the cap still overflows.
        let mut d = SseDecoder::new(1024);
        let out = d.push(format!("data: {}", "y".repeat(2048)).as_bytes());
        assert!(out.is_empty());
        assert!(d.overflowed());
    }

    #[test]
    fn usage_estimate_counts_tool_arguments() {
        // Item 9: a tool-only reply estimated as zero before.
        let mut u = UsageAccumulator::new();
        u.observe(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"f","arguments":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}]}}]}"#,
        );
        // 32 argument chars + 1 name char = 33 / 4 = 8.
        assert_eq!(u.finish().completion_tokens, 8);
    }

    #[test]
    fn usage_estimate_counts_every_output_carrier_wave87() {
        // Wave 87 batch B: the fallback estimate ignored
        // whole output carriers, so a reply delivered only
        // through one of them estimated as zero completion
        // tokens. Each case carries exactly 32 counted
        // chars (8 estimated tokens); base64 `data`
        // payloads beside them must not count.
        let a28 = "a".repeat(28);
        let a32 = "a".repeat(32);
        let b64 = "A".repeat(400);
        let cases: Vec<(&str, serde_json::Value)> = vec![
            (
                "legacy function_call",
                json!({"choices":[{"delta":{"function_call":{"name":"func","arguments":a28}}}]}),
            ),
            (
                "custom tool input",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"type":"custom","custom":{"name":"func","input":a28}}]}}]}),
            ),
            (
                "flattened tool name/arguments",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"name":"func","arguments":a28}]}}]}),
            ),
            (
                "flattened tool name/input",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"name":"func","input":a28}]}}]}),
            ),
            (
                "audio transcript, not audio data",
                json!({"choices":[{"delta":{"audio":{"transcript":a32,"data":b64}}}]}),
            ),
            (
                "content-part refusal",
                json!({"choices":[{"delta":{"content":[{"type":"refusal","refusal":a32}]}}]}),
            ),
            (
                "content-part transcript, not part data",
                json!({"choices":[{"delta":{"content":[{"type":"audio","transcript":a32,"data":b64}]}}]}),
            ),
            (
                "nested audio-part transcript, not data",
                json!({"choices":[{"delta":{"content":[{"type":"audio","audio":{"transcript":a32,"data":b64}}]}}]}),
            ),
            (
                "refusal parts array",
                json!({"choices":[{"delta":{"refusal":[{"type":"refusal","refusal":a32}]}}]}),
            ),
            (
                "message-shaped content",
                json!({"choices":[{"message":{"role":"assistant","content":a32},"finish_reason":"stop"}]}),
            ),
            (
                "message-shaped tool call",
                json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"func","arguments":a28}}]},"finish_reason":"tool_calls"}]}),
            ),
            (
                "message-shaped refusal",
                json!({"choices":[{"message":{"refusal":a32},"finish_reason":"stop"}]}),
            ),
            (
                "message-shaped audio transcript",
                json!({"choices":[{"message":{"audio":{"transcript":a32,"data":b64}},"finish_reason":"stop"}]}),
            ),
            (
                "legacy text choice",
                json!({"choices":[{"text":a32,"finish_reason":"stop"}]}),
            ),
        ];
        for (name, chunk) in cases {
            let mut u = UsageAccumulator::new();
            u.observe(&chunk.to_string());
            assert_eq!(
                u.finish().completion_tokens,
                8,
                "{name}: 32 counted chars = 8 estimated tokens"
            );
            assert!(u.finish().estimated, "{name}");
        }
        // Base64/media payloads alone are not text output:
        // counting them would bill an image/audio blob as
        // thousands of completion tokens.
        for (name, chunk) in [
            (
                "audio data only",
                json!({"choices":[{"delta":{"audio":{"data":b64}}}]}),
            ),
            (
                "content-part data only",
                json!({"choices":[{"delta":{"content":[{"type":"audio","data":b64}]}}]}),
            ),
            (
                "image url only",
                json!({"choices":[{"delta":{"content":[{"type":"image_url","image_url":{"url":b64}}]}}]}),
            ),
        ] {
            let mut u = UsageAccumulator::new();
            u.observe(&chunk.to_string());
            assert_eq!(u.finish().completion_tokens, 0, "{name}");
        }
    }

    #[test]
    fn usage_estimate_does_not_double_count_reasoning() {
        // Item 9: reasoning_content + reasoning with the same text.
        let mut u = UsageAccumulator::new();
        u.observe(
            r#"{"choices":[{"delta":{"reasoning_content":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","reasoning":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}]}"#,
        );
        assert_eq!(u.finish().completion_tokens, 8);
    }

    #[test]
    fn streamed_usage_records_cache_tokens() {
        let mut acc = UsageAccumulator::new();
        acc.observe(&json!({"choices": [{"delta": {"content": "hello world hello"}}]}).to_string());
        acc.observe(
            &json!({"choices": [], "usage": {
                "prompt_tokens": 100, "completion_tokens": 5,
                "prompt_tokens_details": {"cached_tokens": 40},
                "cache_creation_input_tokens": 10
            }})
            .to_string(),
        );
        let usage = acc.finish();
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cache_read_input_tokens, 40);
        assert_eq!(usage.cache_creation_input_tokens, 10);
        assert!(!usage.estimated);

        // OpenAI cache-write spelling records the same field.
        let mut acc = UsageAccumulator::new();
        acc.observe(
            &json!({"choices": [], "usage": {
                "prompt_tokens": 100, "completion_tokens": 5,
                "prompt_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 25}
            }})
            .to_string(),
        );
        assert_eq!(acc.finish().cache_creation_input_tokens, 25);

        // Responses spelling: cache read under
        // `input_tokens_details` records too (wave 45 added
        // the write side of that object but not the read).
        let mut acc = UsageAccumulator::new();
        acc.observe(
            &json!({"choices": [], "usage": {
                "input_tokens": 100, "output_tokens": 5,
                "input_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 25}
            }})
            .to_string(),
        );
        let usage = acc.finish();
        // Wave 78 audit: the input/output spelling is the
        // bill, not just its cache detail — prompt/completion
        // used to record 0 beside the cache counts. Responses
        // `input_tokens` already includes cached tokens, so
        // no addition here.
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cache_read_input_tokens, 40);
        assert_eq!(usage.cache_creation_input_tokens, 25);
        assert!(!usage.estimated);
    }

    #[test]
    fn streamed_usage_spelling_preference_and_anthropic_cache() {
        // Anthropic spelling: `input_tokens` excludes cache
        // reads/creations (top-level fields), so the
        // canonical prompt total adds them back — cache is a
        // subset of prompt, never beside it.
        let mut acc = UsageAccumulator::new();
        acc.observe(
            &json!({"choices": [], "usage": {
                "input_tokens": 60, "output_tokens": 5,
                "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 10
            }})
            .to_string(),
        );
        let usage = acc.finish();
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cache_read_input_tokens, 30);
        assert_eq!(usage.cache_creation_input_tokens, 10);

        // Both spellings stated: prompt/completion wins,
        // never added to input/output.
        let mut acc = UsageAccumulator::new();
        acc.observe(
            &json!({"choices": [], "usage": {
                "prompt_tokens": 100, "completion_tokens": 5,
                "input_tokens": 60, "output_tokens": 3,
                "cache_read_input_tokens": 30
            }})
            .to_string(),
        );
        let usage = acc.finish();
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 5);
    }

    #[test]
    fn streamed_unreadable_token_fields_flag_unpriced() {
        // Wave 78 audit: a stated-but-unreadable token field
        // (float/string/negative) silently zeroed and the
        // row priced on the other side; non-stream books
        // the same bill unpriced. The flag carries that
        // verdict to storage.
        for usage in [
            json!({"prompt_tokens": 40.0, "completion_tokens": 5}),
            json!({"prompt_tokens": "40", "completion_tokens": 5}),
            json!({"prompt_tokens": 40, "completion_tokens": -5}),
            json!({"input_tokens": 40.0, "output_tokens": 5}),
            json!({"prompt_tokens": 40, "completion_tokens": 5,
                   "cache_read_input_tokens": "30"}),
        ] {
            let mut acc = UsageAccumulator::new();
            acc.observe(&json!({"choices": [], "usage": usage}).to_string());
            assert!(acc.finish().unreadable, "{usage}");
        }
        // Provably-zero spellings and plain integers are
        // readable bills, not unreadable ones.
        for usage in [
            json!({"prompt_tokens": 0.0, "completion_tokens": 5}),
            json!({"prompt_tokens": "0", "completion_tokens": 5}),
            json!({"prompt_tokens": 40, "completion_tokens": 5}),
        ] {
            let mut acc = UsageAccumulator::new();
            acc.observe(&json!({"choices": [], "usage": usage}).to_string());
            assert!(!acc.finish().unreadable, "{usage}");
        }
        // Absurd magnitude (wave 82 batch C): capped display,
        // estimated + unreadable, books unpriced like the
        // non-stream extractor.
        let mut acc = UsageAccumulator::new();
        acc.observe(
            &json!({"choices": [], "usage": {
                "prompt_tokens": 1_000_000_000_000_000_000u64,
                "completion_tokens": 5
            }})
            .to_string(),
        );
        let usage = acc.finish();
        assert_eq!(usage.prompt_tokens, u32::MAX);
        assert!(usage.estimated && usage.unreadable, "{usage:?}");
    }

    #[test]
    fn prompt_only_usage_does_not_zero_completion_estimate() {
        let mut acc = UsageAccumulator::new();
        acc.observe(&json!({"choices": [{"delta": {"content": "x".repeat(400)}}]}).to_string());
        acc.observe(&json!({"choices": [], "usage": {"prompt_tokens": 50}}).to_string());
        let usage = acc.finish();
        assert_eq!(usage.prompt_tokens, 50, "reported prompt kept");
        assert_eq!(
            usage.completion_tokens, 100,
            "completion estimated, not zeroed"
        );
        assert!(usage.estimated, "mixed reported/estimated is flagged");
        assert!(usage.unreadable, "one-sided bill books unpriced");
    }

    #[test]
    fn one_sided_streaming_usage_books_unpriced() {
        // Wave 84 batch B: a one-sided streaming bill priced
        // as complete (completion-only beside prompt 0;
        // prompt-only beside an estimated completion);
        // non-streaming books the same bill partial,
        // estimated + unreadable. Sides arriving in
        // different chunks still combine, and an explicit
        // stated zero counts as stated.
        for usage in [
            json!({"completion_tokens": 5}),
            json!({"output_tokens": 5}),
            json!({"prompt_tokens": null, "completion_tokens": 5}),
            json!({"prompt_tokens": 50}),
            json!({"input_tokens": 50}),
            // Cache tokens beside no prompt side at all:
            // the subset cannot survive a prompt total
            // that was never stated.
            json!({"completion_tokens": 5, "cache_read_input_tokens": 40}),
            json!({"cache_read_input_tokens": 40}),
        ] {
            let mut acc = UsageAccumulator::new();
            acc.observe(&json!({"choices": [{"delta": {"content": "x".repeat(400)}}]}).to_string());
            acc.observe(&json!({"choices": [], "usage": usage}).to_string());
            let finished = acc.finish();
            assert!(
                finished.estimated && finished.unreadable,
                "{usage}: {finished:?}"
            );
            if usage.get("prompt_tokens").is_none() && usage.get("input_tokens").is_none() {
                assert_eq!(finished.cache_read_input_tokens, 0, "{usage}");
            }
        }
        // Split chunks: prompt side first, completion side
        // in a later chunk (and the input/output spelling)
        // combine to a readable bill.
        for (first, second) in [
            (
                json!({"prompt_tokens": 50}),
                json!({"completion_tokens": 5}),
            ),
            (json!({"input_tokens": 50}), json!({"output_tokens": 5})),
            (
                json!({"completion_tokens": 5}),
                json!({"prompt_tokens": 50}),
            ),
        ] {
            let mut acc = UsageAccumulator::new();
            acc.observe(&json!({"choices": [], "usage": first}).to_string());
            acc.observe(&json!({"choices": [], "usage": second}).to_string());
            let finished = acc.finish();
            assert_eq!(
                (finished.prompt_tokens, finished.completion_tokens),
                (50, 5)
            );
            assert!(!finished.estimated && !finished.unreadable, "{finished:?}");
        }
        // Explicit stated zero on either side is stated.
        for usage in [
            json!({"prompt_tokens": 0, "completion_tokens": 5}),
            json!({"input_tokens": 0, "output_tokens": 5}),
            json!({"prompt_tokens": 50, "completion_tokens": 0}),
        ] {
            let mut acc = UsageAccumulator::new();
            acc.observe(&json!({"choices": [], "usage": usage}).to_string());
            let finished = acc.finish();
            assert!(!finished.unreadable, "{usage}: {finished:?}");
        }
    }

    #[test]
    fn tiny_data_line_flood_trips_cap_on_per_line_overhead() {
        // Batch C audit: buffered_bytes counted only the 1-byte
        // payload of each `data: a` line, so a 4 KiB cap needed
        // >4,096 retained Strings (each far larger than 1 byte)
        // and a 4 MiB cap needed millions. Per-line overhead is
        // charged now: the cap trips after ~cap/49 lines.
        let mut d = SseDecoder::new(4096);
        let mut lines = 0usize;
        while !d.overflowed() && lines < 64_000 {
            d.push(b"data: a\n");
            lines += 1;
        }
        assert!(d.overflowed(), "tiny-line flood never tripped the cap");
        assert_eq!(d.failure(), Some(SseFailure::Overflow));
        assert!(
            lines < 1_000,
            "cap tripped only after {lines} tiny lines (overhead not charged)"
        );
        // The `event:` field is buffered state too and counts
        // against the same cap.
        let mut d = SseDecoder::new(64);
        d.push(format!("event: {}\n", "x".repeat(200)).as_bytes());
        assert!(d.overflowed(), "oversized event field not charged");
        assert_eq!(d.failure(), Some(SseFailure::Overflow));
    }

    #[test]
    fn multi_line_data_comments_and_leading_space_follow_spec() {
        // Wave 19 deferred sweep: an event split across several
        // `data:` lines joins with `\n`, comment/heartbeat lines
        // inside the event neither dispatch nor corrupt it, an
        // empty `data:` line contributes an empty line, and only
        // ONE leading space after the colon is stripped (the SSE
        // spec removes a single U+0020; further spaces are data).
        let evs = decode_all(&[
            ": heartbeat\n",
            "data: {\"a\":\n",
            ": mid-event ping\n",
            "data:  1}\n",
            "data:\n",
            "data: tail\n",
            "\n",
            ": keep-alive\n\n",
            "data: next\n\n",
        ]);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert_eq!(evs[0].data, "{\"a\":\n 1}\n\ntail");
        assert_eq!(evs[1].data, "next");
        // No space after the colon is equally valid, and a bare
        // `data` line is a field with an empty value.
        let evs = decode_all(&["data:x\ndata\n\ndata: y\n\n"]);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert_eq!(evs[0].data, "x\n");
        assert_eq!(evs[1].data, "y");
    }

    #[test]
    fn encode_frame_splits_multi_line_data_into_data_lines() {
        // Wave 19 deferred sweep: encode_frame wrote the payload
        // verbatim after one `data: ` prefix, so a payload with
        // embedded newlines (exactly what the decoder produces
        // from a multi-`data:`-line upstream event) reached the
        // client as one data line plus bare field lines — the
        // tail was dropped or, with a blank line, dispatched as
        // a phantom extra event. Each payload line must get its
        // own `data:` prefix so the frame round-trips.
        for payload in [
            "one\ntwo",
            "one\n\ntwo",
            "trailing\n",
            "x\n\ndata: evil",
            "crlf\r\nlines",
            "lone\rcr",
        ] {
            let frame = encode_frame(payload);
            let text = String::from_utf8(frame).unwrap();
            let evs = decode_all(&[&text]);
            assert_eq!(evs.len(), 1, "payload {payload:?} framed as {text:?}");
            assert_eq!(
                evs[0].data,
                payload.replace("\r\n", "\n").replace('\r', "\n"),
                "payload {payload:?} framed as {text:?}"
            );
        }
        // Single-line framing is byte-identical to before.
        assert_eq!(encode_frame("x"), b"data: x\n\n");
    }

    #[test]
    fn many_data_lines_and_split_incomplete_line_stay_linear() {
        // Wave 68 audit regression: buffered_bytes re-summed
        // every assembled data line per line (quadratic in a
        // many-line event), and an incomplete line was
        // rescanned per chunk. Generous bound: the old code
        // needs seconds in debug at this size, the new code
        // milliseconds. Cap semantics unchanged (the event
        // below fits the default cap and dispatches whole).
        let mut d = SseDecoder::default();
        let started = std::time::Instant::now();
        for _ in 0..30_000 {
            assert!(d.push(b"data: x\n").is_empty());
        }
        let out = d.push(b"\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data.matches('x').count(), 30_000);
        // One long incomplete line in many small chunks,
        // ending in a split CRLF: the trailing `\r` must
        // not be marked scanned (the `\n` completes it as
        // one terminator, not a blank line).
        let mut d = SseDecoder::default();
        assert!(d.push(b"data: ").is_empty());
        for _ in 0..3_000 {
            assert!(d.push(b"abcdefghij").is_empty());
        }
        assert!(d.push(b"\r").is_empty());
        let out = d.push(b"\n\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data.len(), 3_000 * 10);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "decoder took {:?} (quadratic rescan?)",
            started.elapsed()
        );
    }

    #[test]
    fn finish_with_invalid_utf8_trailing_line_fails_without_dispatch() {
        // Batch C audit: finish() swallowed the trailing line's
        // InvalidUtf8 and dispatched the partial event as clean.
        let mut d = SseDecoder::default();
        assert!(d.push(b"data: partial\n").is_empty());
        assert!(d.push(b"data: \xff\xfe").is_empty());
        let out = d.finish();
        assert!(out.is_empty(), "partial event dispatched: {out:?}");
        assert!(d.overflowed());
        assert_eq!(d.failure(), Some(SseFailure::InvalidUtf8));
    }
}
