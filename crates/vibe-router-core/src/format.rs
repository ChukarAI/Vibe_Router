//! Wire formats understood by Vibe Router.
//!
//! The routing core carries OpenAI-shaped traffic. Anthropic,
//! Gemini, and Ollama are upstream-only formats: the transport
//! translates the canonical body to/from them for providers that
//! speak those protocols natively. There is no Gemini or Ollama
//! client surface.

/// A request/response wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WireFormat {
    /// OpenAI Chat Completions (`/v1/chat/completions`). The default.
    #[default]
    OpenAi,
    /// Anthropic Messages (`/v1/messages`). The transport translates OpenAI-shaped
    /// core traffic to/from this format for native Anthropic upstreams.
    Anthropic,
    /// Google Gemini `generateContent`. The configured `base_url`
    /// is a prefix (for example
    /// `https://generativelanguage.googleapis.com/v1beta`); the
    /// transport appends `/models/{model}:generateContent` (or
    /// `:streamGenerateContent?alt=sse` when streaming).
    Gemini,
    /// Ollama native chat (`/api/chat`, NDJSON streaming). The
    /// configured `base_url` is the full endpoint.
    Ollama,
    // No OpenAiResponses variant: `/v1/responses` is a client
    // surface only — requests translate into the canonical
    // OpenAI-chat shape at ingress (see vibe-router-translate's
    // `responses` module) and no upstream speaks it, so it never
    // reaches the transport as a wire format.
}

impl WireFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            WireFormat::OpenAi => "openai",
            WireFormat::Anthropic => "anthropic",
            WireFormat::Gemini => "gemini",
            WireFormat::Ollama => "ollama",
        }
    }
}

impl std::fmt::Display for WireFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WireFormat {
    type Err = UnknownFormat;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-chat" | "chat" => Ok(WireFormat::OpenAi),
            "anthropic" | "anthropic-messages" | "messages" | "claude" => Ok(WireFormat::Anthropic),
            // Exactly one spelling each: a near-miss like
            // `google` or `ollama-chat` is a config typo, not an
            // alias to guess at.
            "gemini" => Ok(WireFormat::Gemini),
            "ollama" => Ok(WireFormat::Ollama),
            other => Err(UnknownFormat(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownFormat(pub String);

impl std::fmt::Display for UnknownFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown wire format: {} (expected `openai`, `anthropic`, `gemini`, or `ollama`)",
            self.0
        )
    }
}

impl std::error::Error for UnknownFormat {}

/// Validate a Gemini provider `base_url`: it is a *prefix* the
/// transport appends `/models/{model}:generateContent` to, so a
/// query/fragment (the streaming suffix brings its own query) or
/// an already-complete endpoint (`:generateContent`,
/// `:streamGenerateContent`, or the OpenAI-compatible
/// `/chat/completions`) is a config error, not something to
/// append onto and 404 mysteriously at request time.
pub fn validate_gemini_base_url(base_url: &str) -> Result<(), String> {
    let url = base_url.trim();
    if url.contains('?') || url.contains('#') {
        return Err(
            "gemini base_url must be a prefix without a query or fragment \
             (for example `https://generativelanguage.googleapis.com/v1beta`); \
             the transport appends `/models/{model}:generateContent` itself"
                .to_string(),
        );
    }
    let path = url.trim_end_matches('/');
    for suffix in [
        ":generateContent",
        ":streamGenerateContent",
        "/chat/completions",
    ] {
        if path.ends_with(suffix) {
            return Err(format!(
                "gemini base_url must be a prefix, not a complete endpoint: \
                 remove the `{suffix}` suffix (the transport appends \
                 `/models/{{model}}:generateContent` itself)"
            ));
        }
    }
    Ok(())
}

/// The effective Gemini request URL for `model` under the
/// configured prefix. A `models/` prefix on the model id is
/// stripped (Gemini's own resource spelling), the model segment
/// is percent-encoded, and streaming selects
/// `:streamGenerateContent?alt=sse` so the reply is SSE-framed
/// like every other streaming upstream.
pub fn gemini_effective_url(base_url: &str, model: &str, stream: bool) -> Result<String, String> {
    validate_gemini_base_url(base_url)?;
    let model = model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    if model.is_empty() {
        return Err("gemini model id is empty".to_string());
    }
    let prefix = base_url.trim().trim_end_matches('/');
    let verb = if stream {
        ":streamGenerateContent?alt=sse"
    } else {
        ":generateContent"
    };
    Ok(format!(
        "{prefix}/models/{}{verb}",
        percent_encode_segment(model)
    ))
}

/// Percent-encode one URL path segment: everything outside the
/// RFC 3986 unreserved set is escaped, so a model id carrying
/// `/`, `:`, or whitespace cannot reshape the request path.
fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_and_ollama_parse_exactly() {
        assert_eq!("gemini".parse::<WireFormat>(), Ok(WireFormat::Gemini));
        assert_eq!(" Gemini ".parse::<WireFormat>(), Ok(WireFormat::Gemini));
        assert_eq!("ollama".parse::<WireFormat>(), Ok(WireFormat::Ollama));
        for bad in ["google", "gemini-chat", "ollama-chat", "generateContent"] {
            let err = bad.parse::<WireFormat>().unwrap_err();
            assert!(
                err.to_string()
                    .contains("`openai`, `anthropic`, `gemini`, or `ollama`"),
                "{err}"
            );
        }
        assert_eq!(WireFormat::Gemini.as_str(), "gemini");
        assert_eq!(WireFormat::Ollama.as_str(), "ollama");
    }

    #[test]
    fn gemini_url_appends_model_and_verb() {
        let base = "https://generativelanguage.googleapis.com/v1beta";
        assert_eq!(
            gemini_effective_url(base, "gemini-2.0-flash", false).unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:generateContent"
        );
        assert_eq!(
            gemini_effective_url(&format!("{base}/"), "models/gemini-2.0-flash", true).unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:streamGenerateContent?alt=sse"
        );
        // A model id cannot reshape the path.
        assert_eq!(
            gemini_effective_url(base, "a/b:c d", false).unwrap(),
            format!("{base}/models/a%2Fb%3Ac%20d:generateContent")
        );
        assert!(gemini_effective_url(base, "models/", false).is_err());
        assert!(gemini_effective_url(base, "", false).is_err());
    }

    #[test]
    fn gemini_base_url_rejects_complete_endpoints() {
        for bad in [
            "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent",
            "https://generativelanguage.googleapis.com/v1beta/models/m:streamGenerateContent",
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            "https://generativelanguage.googleapis.com/v1beta?key=x",
            "https://generativelanguage.googleapis.com/v1beta#frag",
            "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent/",
        ] {
            assert!(validate_gemini_base_url(bad).is_err(), "{bad}");
        }
        assert!(
            validate_gemini_base_url("https://generativelanguage.googleapis.com/v1beta/").is_ok()
        );
    }
}
