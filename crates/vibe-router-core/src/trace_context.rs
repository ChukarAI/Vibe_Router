//! W3C Trace Context propagation (wave 71 batch B).
//!
//! Pure parsing/validation of the client's `traceparent` /
//! `tracestate` headers, with no dependencies and no policy:
//! the server decides whether propagation is enabled, mints
//! the gateway span id, and threads the result to the
//! transport; this module only decides what a well-formed
//! header is.
//!
//! The contract is deliberately strict and fail-silent:
//! ANY validation failure means the header is ignored
//! entirely — tracing must never break inference, so a
//! malformed `traceparent` is never a 400. Uppercase hex is
//! invalid (the W3C grammar is lowercase-only; normalizing
//! and accepting would let two spellings of one trace id
//! diverge across hops). A bad `tracestate` is dropped alone
//! and never poisons a valid `traceparent`.
//!
//! This is propagation only. Nothing here creates, stores,
//! or exports spans; the gateway span id the server derives
//! is a hop identity for the forwarded `traceparent`, and no
//! span will appear in any tracing backend until an exporter
//! exists. `baggage` is a deliberate non-goal: the server
//! strips it at ingress and never forwards or stores it
//! (it routinely carries user/session identifiers).

/// Longest `tracestate` value forwarded verbatim. The W3C
/// spec caps the combined list at 512 chars for vendors;
/// 1024 leaves headroom for multi-vendor chains while still
/// bounding what one client can make every upstream attempt
/// carry. Over the cap the header is dropped alone.
pub const MAX_TRACESTATE_CHARS: usize = 1024;

/// One validated inbound `traceparent`, normalized for
/// forwarding: version is always emitted as `00` (a future
/// version's extra fields are ignored on ingress and never
/// relayed), and the flags byte is reduced to the sampled
/// bit alone (reserved bits are cleared, never forwarded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTraceparent {
    /// 32 lowercase hex chars, never all zero.
    pub trace_id: String,
    /// The client's span id: 16 lowercase hex chars, never
    /// all zero. Recorded nowhere; the forwarded parent is
    /// the gateway's own span id (see [`TraceContext`]).
    pub parent_id: String,
    /// Flags bit 0. Forwarded faithfully: an unsampled
    /// trace stays unsampled through this hop.
    pub sampled: bool,
}

/// The trace context for one client request: the validated
/// inbound trace, the gateway's own span id for this hop
/// (derived by the server from the minted request id, one
/// per client request, reused on every upstream attempt so
/// failover/rotation retries share one parent), and the
/// verbatim `tracestate` when it validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    trace_id: String,
    parent_id: String,
    sampled: bool,
    tracestate: Option<String>,
    gateway_span_id: String,
}

impl TraceContext {
    /// Assemble from a validated `traceparent`, the raw
    /// `tracestate` value when exactly one was sent (kept
    /// verbatim only when [`valid_tracestate`] passes,
    /// dropped alone otherwise), and the gateway span id
    /// (16 lowercase hex, nonzero — the server's derivation
    /// guarantees both).
    pub fn new(
        parsed: ParsedTraceparent,
        tracestate: Option<&str>,
        gateway_span_id: String,
    ) -> Self {
        Self {
            trace_id: parsed.trace_id,
            parent_id: parsed.parent_id,
            sampled: parsed.sampled,
            tracestate: tracestate
                .filter(|value| valid_tracestate(value))
                .map(str::to_string),
            gateway_span_id,
        }
    }

    /// The client's trace id (32 lowercase hex). The one
    /// value stored on the usage row and echoed on
    /// `x-vibe-trace-id`; never fabricated — a request with
    /// no valid inbound header has no `TraceContext` at all.
    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    /// The client's own span id from the inbound header.
    pub fn parent_id(&self) -> &str {
        &self.parent_id
    }

    /// Whether the sampled flag was set inbound.
    pub fn sampled(&self) -> bool {
        self.sampled
    }

    /// The verbatim `tracestate` to forward, when it
    /// validated. Never stored, never echoed to the client.
    pub fn tracestate(&self) -> Option<&str> {
        self.tracestate.as_deref()
    }

    /// Take the `tracestate` out for the server's
    /// guardrails scan (wave 89 batch A: it forwarded
    /// verbatim, unscanned, while every other forwarded
    /// carrier scanned). Pair with [`Self::set_tracestate`]
    /// to put back what may still forward.
    pub fn take_tracestate(&mut self) -> Option<String> {
        self.tracestate.take()
    }

    /// Put back a (possibly guardrails-cleared)
    /// `tracestate`: kept only when it still validates,
    /// dropped alone otherwise, exactly as on ingress.
    pub fn set_tracestate(&mut self, tracestate: Option<String>) {
        self.tracestate = tracestate.filter(|value| valid_tracestate(value));
    }

    /// This hop's span id (16 lowercase hex, nonzero).
    pub fn gateway_span_id(&self) -> &str {
        &self.gateway_span_id
    }

    /// The `traceparent` value for the response echo and
    /// every upstream attempt:
    /// `00-<trace-id>-<gateway-span-id>-<01|00>`. Version
    /// normalized to `00`, reserved flag bits cleared, the
    /// sampled bit forwarded faithfully.
    pub fn outbound_traceparent(&self) -> String {
        format!(
            "00-{}-{}-{}",
            self.trace_id,
            self.gateway_span_id,
            if self.sampled { "01" } else { "00" }
        )
    }
}

fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// True when `value` is a well-formed trace id: exactly 32
/// lowercase hex chars, not all zero. The one format
/// definition shared by header parsing and the
/// `?trace_id=` lookup filter.
pub fn is_valid_trace_id(value: &str) -> bool {
    value.len() == 32 && is_lower_hex(value.as_bytes()) && value.bytes().any(|b| b != b'0')
}

/// Parse and strictly validate one `traceparent` header
/// value. `None` on any failure — the caller ignores the
/// header entirely and the request proceeds untraced.
///
/// Rules (W3C Trace Context): `version-traceid-parentid-flags`
/// with lowercase hex throughout and no whitespace anywhere.
/// Version `ff` is forbidden. Version `00` is exactly 55
/// chars / 4 fields. A future version (`01`..=`fe`) is at
/// least 55 chars, and either exactly 55 or byte 55 is `-`
/// introducing extra fields, which are ignored (the
/// outbound value normalizes to version `00`). Trace-id is
/// 32 hex nonzero, parent-id 16 hex nonzero, flags 2 hex
/// of which only bit 0 (sampled) is read.
pub fn parse_traceparent(value: &str) -> Option<ParsedTraceparent> {
    let bytes = value.as_bytes();
    // No whitespace anywhere (leading/trailing/internal):
    // header parsers trim OWS at the edges already, so any
    // whitespace still present is inside the value and the
    // grammar has no place for it.
    if bytes.iter().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    if bytes.len() < 55 {
        return None;
    }
    // Fixed field offsets: vv(0..2) -(2) trace(3..35) -(35)
    // parent(36..52) -(52) flags(53..55).
    if bytes[2] != b'-' || bytes[35] != b'-' || bytes[52] != b'-' {
        return None;
    }
    let version = &value[0..2];
    if !is_lower_hex(version.as_bytes()) || version == "ff" {
        return None;
    }
    if version == "00" {
        if bytes.len() != 55 {
            return None;
        }
    } else if bytes.len() > 55 && bytes[55] != b'-' {
        // Future version: extra fields must be dash-led;
        // anything else glued to the flags field is invalid.
        return None;
    }
    let trace_id = &value[3..35];
    if !is_valid_trace_id(trace_id) {
        return None;
    }
    let parent_id = &value[36..52];
    if !is_lower_hex(parent_id.as_bytes()) || parent_id.bytes().all(|b| b == b'0') {
        return None;
    }
    let flags = &value[53..55];
    if !is_lower_hex(flags.as_bytes()) {
        return None;
    }
    let flags_byte = u8::from_str_radix(flags, 16).ok()?;
    Some(ParsedTraceparent {
        trace_id: trace_id.to_string(),
        parent_id: parent_id.to_string(),
        sampled: flags_byte & 0x01 != 0,
    })
}

/// Whether a `tracestate` value may be forwarded verbatim:
/// at most [`MAX_TRACESTATE_CHARS`] chars of visible ASCII
/// plus horizontal tab (the W3C value grammar's character
/// set, minus the structural checks — the value is relayed
/// byte-for-byte, never parsed, stored, or echoed, so the
/// gate is about what may ride an upstream header, not
/// about vendor semantics). Empty is invalid: an empty
/// header states nothing and forwards nothing.
pub fn valid_tracestate(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_TRACESTATE_CHARS
        && value
            .bytes()
            .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PARENT: &str = "00f067aa0ba902b7";

    fn tp(version: &str, trace: &str, parent: &str, flags: &str) -> String {
        format!("{version}-{trace}-{parent}-{flags}")
    }

    #[test]
    fn valid_sampled_and_unsampled_parse() {
        let sampled = parse_traceparent(&tp("00", TRACE, PARENT, "01")).unwrap();
        assert_eq!(sampled.trace_id, TRACE);
        assert_eq!(sampled.parent_id, PARENT);
        assert!(sampled.sampled);
        let unsampled = parse_traceparent(&tp("00", TRACE, PARENT, "00")).unwrap();
        assert!(!unsampled.sampled);
    }

    #[test]
    fn reserved_flag_bits_are_cleared_not_forwarded() {
        // 0xff / 0xfe: only bit 0 survives into the
        // outbound value (01 / 00), reserved bits cleared.
        for (flags, sampled, outbound_flags) in [("ff", true, "01"), ("fe", false, "00")] {
            let parsed = parse_traceparent(&tp("00", TRACE, PARENT, flags)).unwrap();
            assert_eq!(parsed.sampled, sampled, "{flags}");
            let ctx = TraceContext::new(parsed, None, "0123456789abcdef".into());
            assert_eq!(
                ctx.outbound_traceparent(),
                format!("00-{TRACE}-0123456789abcdef-{outbound_flags}")
            );
        }
    }

    #[test]
    fn future_version_normalizes_and_extra_fields_ignored() {
        let parsed = parse_traceparent(&tp("01", TRACE, PARENT, "01")).unwrap();
        assert_eq!(parsed.trace_id, TRACE);
        let with_extra =
            parse_traceparent(&format!("{}-extra-field", tp("0a", TRACE, PARENT, "01"))).unwrap();
        assert_eq!(with_extra, parsed);
        let ctx = TraceContext::new(with_extra, None, "0123456789abcdef".into());
        assert!(
            ctx.outbound_traceparent().starts_with("00-"),
            "outbound version normalized to 00: {}",
            ctx.outbound_traceparent()
        );
        // Extra bytes glued to the flags without a dash, and
        // a bare trailing dash with nothing after it at a
        // future version (dash-led empty field is still
        // dash-led; the grammar tolerates it and we ignore
        // the tail either way).
        assert!(parse_traceparent(&format!("{}x", tp("01", TRACE, PARENT, "01"))).is_none());
        assert!(parse_traceparent(&format!("{}-", tp("01", TRACE, PARENT, "01"))).is_some());
    }

    #[test]
    fn invalid_traceparents_are_ignored_entirely() {
        let cases = [
            tp("ff", TRACE, PARENT, "01"),                      // forbidden version
            tp("00", &"0".repeat(32), PARENT, "01"),            // zero trace-id
            tp("00", TRACE, &"0".repeat(16), "01"),             // zero parent-id
            tp("00", &TRACE.to_uppercase(), PARENT, "01"),      // uppercase trace
            tp("00", TRACE, &PARENT.to_uppercase(), "01"),      // uppercase parent
            tp("0A", TRACE, PARENT, "01"),                      // uppercase version
            tp("00", TRACE, PARENT, "0A"),                      // uppercase flags
            tp("00", TRACE, PARENT, "1"),                       // short flags (54 chars)
            format!("{}0", tp("00", TRACE, PARENT, "01")),      // v00 overlong
            format!("{}-extra", tp("00", TRACE, PARENT, "01")), // v00 extra field
            tp("00", &TRACE[..31], PARENT, "01"),               // short trace-id
            tp("00", TRACE, &PARENT[..15], "01"),               // short parent-id
            format!("00-{}-{}-01", TRACE, PARENT).replace('-', " "), // spaces
            format!(" 00-{TRACE}-{PARENT}-01"),                 // leading space
            format!("00-{TRACE}-{PARENT}-01 "),                 // trailing space
            format!("00-{TRACE}-{PARENT}-0 1"),                 // internal space
            format!("00-{TRACE}-{PARENT}-01\t"),                // trailing tab
            String::new(),
            "garbage".to_string(),
            tp("zz", TRACE, PARENT, "01"), // non-hex version
            tp("00", "4bf92f3577b34da6a3ce929d0e0e473g", PARENT, "01"), // non-hex trace
            tp("00", TRACE, PARENT, "zz"), // non-hex flags
        ];
        for case in cases {
            assert!(parse_traceparent(&case).is_none(), "must reject: {case:?}");
        }
    }

    #[test]
    fn tracestate_rules_drop_alone() {
        assert!(valid_tracestate("rojo=00f067aa0ba902b7,congo=t61rcWkgMzE"));
        assert!(valid_tracestate("a=b\tc=d"));
        assert!(!valid_tracestate(""));
        assert!(!valid_tracestate(&"a".repeat(MAX_TRACESTATE_CHARS + 1)));
        assert!(valid_tracestate(&"a".repeat(MAX_TRACESTATE_CHARS)));
        assert!(!valid_tracestate("a=b\nc=d"));
        assert!(!valid_tracestate("a=b\u{7f}"));
        assert!(!valid_tracestate("a=bé"));
        // A bad tracestate drops alone; the traceparent
        // still assembles.
        let parsed = parse_traceparent(&tp("00", TRACE, PARENT, "01")).unwrap();
        let ctx = TraceContext::new(
            parsed.clone(),
            Some("bad\nstate"),
            "0123456789abcdef".into(),
        );
        assert_eq!(ctx.tracestate(), None);
        assert_eq!(ctx.trace_id(), TRACE);
        let mut ctx = TraceContext::new(parsed, Some("rojo=abc"), "0123456789abcdef".into());
        assert_eq!(ctx.tracestate(), Some("rojo=abc"));
        // Take/setter for the guardrails scan: take empties,
        // a valid value restores, an invalid one drops alone.
        assert_eq!(ctx.take_tracestate().as_deref(), Some("rojo=abc"));
        assert_eq!(ctx.tracestate(), None);
        ctx.set_tracestate(Some("rojo=def".into()));
        assert_eq!(ctx.tracestate(), Some("rojo=def"));
        ctx.set_tracestate(Some("bad\nstate".into()));
        assert_eq!(ctx.tracestate(), None);
        ctx.set_tracestate(None);
        assert_eq!(ctx.tracestate(), None);
    }

    #[test]
    fn trace_id_validation_matches_lookup_grammar() {
        assert!(is_valid_trace_id(TRACE));
        assert!(!is_valid_trace_id(&"0".repeat(32)));
        assert!(!is_valid_trace_id(&TRACE.to_uppercase()));
        assert!(!is_valid_trace_id(&TRACE[..31]));
        assert!(!is_valid_trace_id(&format!("{TRACE}0")));
        assert!(!is_valid_trace_id(""));
    }
}
