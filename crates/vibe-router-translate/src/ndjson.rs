//! Newline-delimited JSON decoding for Ollama's `/api/chat`
//! stream: one JSON object per line, no SSE framing.
//!
//! Push-based like the SSE decoder: the transport hands over
//! bytes as they arrive (a line may split across any number of
//! transport chunks) and the decoder yields whole lines. Blank
//! lines are keep-alives and are skipped. The buffered
//! incomplete line is capped so a hostile or broken upstream
//! cannot grow memory without bound; complete lines drain as
//! they arrive, so a single transport chunk carrying many lines
//! is fine however large it is in total.

/// Why an NDJSON stream failed: the buffer cap was exceeded, or
/// a complete line was not valid UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NdjsonFailure {
    /// The buffered incomplete line passed the configured cap.
    Overflow,
    /// A complete line was not valid UTF-8 and cannot be repaired.
    InvalidUtf8,
}

impl NdjsonFailure {
    pub fn message(self) -> &'static str {
        match self {
            NdjsonFailure::Overflow => "upstream NDJSON stream exceeded the buffer cap",
            NdjsonFailure::InvalidUtf8 => "upstream NDJSON stream contained invalid UTF-8",
        }
    }
}

const DEFAULT_MAX_BUFFER: usize = 4 << 20; // 4 MiB

/// Incremental NDJSON line decoder.
#[derive(Debug)]
pub struct NdjsonDecoder {
    buf: Vec<u8>,
    /// Bytes at the head of `buf` already known to hold no
    /// `\n`, so an incomplete line fed in many chunks is
    /// scanned once, not per chunk (wave 68 audit).
    scanned: usize,
    /// No bytes consumed yet: a leading UTF-8 BOM is stripped.
    at_start: bool,
    max_buffer: usize,
    overflow: bool,
    failure: Option<NdjsonFailure>,
}

impl Default for NdjsonDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BUFFER)
    }
}

impl NdjsonDecoder {
    pub fn new(max_buffer: usize) -> Self {
        Self {
            buf: Vec::new(),
            scanned: 0,
            at_start: true,
            max_buffer,
            overflow: false,
            failure: None,
        }
    }

    /// True when the stream failed (cap or UTF-8) and must be abandoned.
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    /// Why the stream failed, if it did.
    pub fn failure(&self) -> Option<NdjsonFailure> {
        self.failure
    }

    fn fail(&mut self, kind: NdjsonFailure) {
        self.overflow = true;
        self.failure = Some(kind);
        self.buf.clear();
    }

    /// Feed bytes; return every line completed by this chunk
    /// (blank lines skipped, `\r\n` tolerated).
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        if self.overflow {
            return Vec::new();
        }
        let mut out = Vec::new();
        // Feed line-segment by line-segment so complete lines
        // drain instead of accumulating against the cap.
        let mut start = 0;
        for i in 0..bytes.len() {
            if bytes[i] == b'\n' {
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
    fn feed(&mut self, segment: &[u8], out: &mut Vec<String>) -> bool {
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
        while let Some(rel) = self.buf[self.scanned..].iter().position(|&b| b == b'\n') {
            let pos = self.scanned + rel;
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            // The remainder past the newline is unscanned.
            self.scanned = 0;
            if !self.emit(&line[..line.len() - 1], out) {
                return false;
            }
        }
        self.scanned = self.buf.len();
        if self.buf.len() > self.max_buffer {
            self.fail(NdjsonFailure::Overflow);
            return false;
        }
        true
    }

    /// Emit one complete line (without its `\n`): strip a
    /// trailing `\r`, skip blanks, require UTF-8.
    fn emit(&mut self, line: &[u8], out: &mut Vec<String>) -> bool {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            return true;
        }
        if line.len() > self.max_buffer {
            self.fail(NdjsonFailure::Overflow);
            return false;
        }
        match std::str::from_utf8(line) {
            Ok(text) => {
                out.push(text.to_string());
                true
            }
            Err(_) => {
                self.fail(NdjsonFailure::InvalidUtf8);
                false
            }
        }
    }

    /// Flush a trailing line at end-of-stream (the final object
    /// not followed by a newline). A trailing line that is not
    /// valid UTF-8 fails the stream and is NOT dispatched.
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.overflow {
            return out;
        }
        if self.at_start && b"\xef\xbb\xbf".starts_with(&self.buf) {
            self.buf.clear();
            self.scanned = 0;
            self.at_start = false;
        }
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            self.emit(&line, &mut out);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_across_chunks() {
        let mut d = NdjsonDecoder::default();
        assert!(d.push(b"{\"a\":").is_empty());
        assert_eq!(d.push(b"1}\n{\"b\":2"), vec!["{\"a\":1}".to_string()]);
        assert_eq!(d.push(b"}\n"), vec!["{\"b\":2}".to_string()]);
        assert!(d.finish().is_empty());
    }

    #[test]
    fn crlf_blank_lines_and_eof_flush() {
        let mut d = NdjsonDecoder::default();
        let out = d.push(b"\r\n{\"a\":1}\r\n\n  \n{\"b\":2}");
        assert_eq!(out, vec!["{\"a\":1}".to_string()]);
        // No trailing newline: EOF flushes the last line.
        assert_eq!(d.finish(), vec!["{\"b\":2}".to_string()]);
        assert!(d.finish().is_empty());
    }

    #[test]
    fn many_lines_in_one_chunk_drain_under_the_cap() {
        let mut d = NdjsonDecoder::new(64);
        let chunk = "{\"x\":1}\n".repeat(100);
        let out = d.push(chunk.as_bytes());
        assert_eq!(out.len(), 100);
        assert!(!d.overflowed());
    }

    #[test]
    fn overlong_incomplete_line_overflows() {
        let mut d = NdjsonDecoder::new(16);
        assert!(d.push(b"{\"aaaaaaaaaaaaaaaaaaaaaaaa").is_empty());
        assert!(d.overflowed());
        assert_eq!(d.failure(), Some(NdjsonFailure::Overflow));
        // Nothing further dispatches after failure.
        assert!(d.push(b"\"}\n").is_empty());
        assert!(d.finish().is_empty());
    }

    #[test]
    fn invalid_utf8_line_fails_without_dispatch() {
        let mut d = NdjsonDecoder::default();
        let out = d.push(b"{\"a\":1}\n\xff\xfe\n{\"b\":2}\n");
        assert_eq!(out, vec!["{\"a\":1}".to_string()]);
        assert!(d.overflowed());
        assert_eq!(d.failure(), Some(NdjsonFailure::InvalidUtf8));
    }

    #[test]
    fn bom_is_stripped_even_when_split() {
        let mut d = NdjsonDecoder::default();
        assert!(d.push(b"\xef").is_empty());
        assert_eq!(
            d.push(b"\xbb\xbf{\"a\":1}\n"),
            vec!["{\"a\":1}".to_string()]
        );
    }
    #[test]
    fn split_incomplete_line_stays_linear_and_exact() {
        // Wave 68 audit: the incomplete line was rescanned
        // for `\n` on every chunk. 3k chunks of one line
        // must stay fast and reassemble exactly (CRLF end).
        let mut d = NdjsonDecoder::default();
        let started = std::time::Instant::now();
        for _ in 0..3_000 {
            assert!(d.push(b"abcdefghij").is_empty());
        }
        let out = d.push(b"\r\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), 3_000 * 10);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "decoder took {:?} (quadratic rescan?)",
            started.elapsed()
        );
    }
}
