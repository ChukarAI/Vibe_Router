//! Client-stated request tags for cost/usage attribution
//! (wave 74 batch B).
//!
//! A client may label one inference request with up to
//! [`MAX_REQUEST_TAGS`] short tags (`feature=doc-summarizer`,
//! `env=prod`) so recorded usage and cost can be sliced by
//! the label afterwards. Two spellings, header first:
//! `x-vibe-tags: feature=doc-summarizer, env=prod` (with
//! `x-litellm-tags` accepted as a migration alias; both
//! present and differing is a loud 400), or a JSON body's
//! `metadata.tags: ["feature=doc-summarizer", "env=prod"]`
//! on the JSON surfaces. The header wins when both state
//! tags; the body spelling is still validated, so a
//! malformed `metadata.tags` is a loud 400 even beside a
//! valid header. Absent is untagged: no default tag is
//! ever fabricated.
//!
//! Honesty bounds, stated here once because every surface
//! inherits them:
//!
//! * Tags are self-asserted and untrusted. Any caller can
//!   claim any tag, so a tag is an attribution label, never
//!   an identity. Tags are never used for authentication,
//!   routing, affinity, rate limiting, budgets, or the
//!   prompt-cache key (the cache key already excludes the
//!   whole `metadata` field, and the headers are stripped
//!   at ingress), and per-tag budgets are out of scope.
//! * Header tags are stripped at ingress and never
//!   forwarded upstream. Body tags are read-only
//!   extraction: the body is forwarded exactly as it would
//!   be without this feature, so `metadata.tags` reaches
//!   the upstream inside `metadata` like any other
//!   metadata the client sent. Clients that must not leak
//!   a label upstream use the header spelling.
//! * A tag with unpriced rows states a cost floor, never
//!   an exact cost: unknown cost stays unpriced.
//!
//! This module is pure parsing/validation with no policy:
//! the server decides whether recording is enabled
//! (`usage.record_request_tags`), owns the echo header,
//! and threads the canonical set to the usage row.

/// Most distinct tags one request may carry. The bound
/// keeps the per-row side table and every by-tag aggregate
/// finite against a client minting labels per request.
pub const MAX_REQUEST_TAGS: usize = 8;

/// Longest single tag, in characters (the charset is
/// ASCII-only, so characters and bytes agree).
pub const MAX_REQUEST_TAG_CHARS: usize = 64;

/// One request's canonical tag set: sorted, deduplicated,
/// 1..=[`MAX_REQUEST_TAGS`] tags, each 1..=
/// [`MAX_REQUEST_TAG_CHARS`] chars of
/// `[A-Za-z0-9._:/=-]`. Constructed only through the
/// parsers below, so the canonical invariant holds
/// wherever the value travels: the echo header, the usage
/// row, and the side table all state the same set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestTags(Vec<String>);

impl RequestTags {
    /// The canonical tags, sorted.
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    /// Consume into the canonical tag list (the storage
    /// shape: `usage.tags` JSON plus one side row each).
    pub fn into_vec(self) -> Vec<String> {
        self.0
    }

    /// The canonical header form: sorted tags joined with
    /// `, `, as echoed on `x-vibe-router-tags`.
    pub fn canonical_header(&self) -> String {
        self.0.join(", ")
    }
}

/// True when `value` is one well-formed tag: 1..=
/// [`MAX_REQUEST_TAG_CHARS`] chars of `[A-Za-z0-9._:/=-]`.
/// No `@` (a tag is not an address or identity), no
/// whitespace, no control characters, nothing that needs
/// quoting in a header, a CSV cell, or a JSON key. The
/// one format definition shared by header parsing, body
/// extraction, and the `?tag=` lookup filter; the storage
/// crate duplicates it at its boundary (it depends on no
/// workspace crate), like the trace-id grammar.
pub fn is_valid_request_tag(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_REQUEST_TAG_CHARS
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'=' | b'-')
        })
}

fn invalid_tag_message(source: &str) -> String {
    format!(
        "{source} tags must be 1-{MAX_REQUEST_TAG_CHARS} characters of \
         [A-Za-z0-9._:/=-] (no `@`, whitespace, or control characters), \
         at most {MAX_REQUEST_TAGS} distinct tags"
    )
}

/// Canonicalize already-split tag strings: validate each,
/// dedupe, sort, bound the distinct count. `source` names
/// the stating surface in the loud 400 message.
fn canonicalize(tags: Vec<String>, source: &str) -> Result<RequestTags, String> {
    if tags.is_empty() || tags.iter().any(|tag| !is_valid_request_tag(tag)) {
        return Err(invalid_tag_message(source));
    }
    let mut tags = tags;
    tags.sort();
    tags.dedup();
    if tags.len() > MAX_REQUEST_TAGS {
        return Err(invalid_tag_message(source));
    }
    Ok(RequestTags(tags))
}

/// Parse one tags header value (`x-vibe-tags` or the
/// `x-litellm-tags` alias): comma-separated tags, optional
/// whitespace around each item trimmed (the list-header
/// convention). An empty value, an empty item (leading,
/// trailing, or doubled comma), an over-long or
/// out-of-charset tag, and more than [`MAX_REQUEST_TAGS`]
/// distinct tags are all a loud `Err(message)` for the
/// caller's surface 400, never silently dropped or
/// truncated. Duplicate/multiple header values are the
/// caller's concern (the header map owns multiplicity);
/// this parses exactly one joined value. `header` names
/// the spelling the client used, for the message.
pub fn parse_request_tags_header(raw: &str, header: &str) -> Result<RequestTags, String> {
    let source = format!("`{header}` header");
    let items: Vec<String> = raw.split(',').map(|item| item.trim().to_string()).collect();
    canonicalize(items, &source)
}

/// Extract `metadata.tags` from a JSON request body,
/// read-only: the body is never mutated here and is
/// forwarded exactly as it arrived (so body tags reach
/// the upstream inside `metadata`; see the module docs).
///
/// `Ok(None)` when the body states no tags: no `metadata`,
/// `metadata: null`, a non-object `metadata` (forwarded
/// untouched, as before this feature; only an object can
/// carry `tags`), or an object without a `tags` key.
/// `Err(message)` when `metadata.tags` is present but is
/// not an array of 1..=[`MAX_REQUEST_TAGS`] distinct
/// well-formed tag strings: an invalid shape is a loud
/// 400, never silently ignored, because the client
/// believes the request is labelled.
pub fn extract_body_request_tags(body: &serde_json::Value) -> Result<Option<RequestTags>, String> {
    let Some(tags) = body
        .get("metadata")
        .and_then(serde_json::Value::as_object)
        .and_then(|metadata| metadata.get("tags"))
    else {
        return Ok(None);
    };
    let Some(items) = tags.as_array() else {
        return Err("`metadata.tags` must be an array of tag strings, e.g. \
             [\"feature=doc-summarizer\", \"env=prod\"]"
            .to_string());
    };
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        let Some(tag) = item.as_str() else {
            return Err("`metadata.tags` must be an array of tag strings, e.g. \
                 [\"feature=doc-summarizer\", \"env=prod\"]"
                .to_string());
        };
        strings.push(tag.to_string());
    }
    canonicalize(strings, "`metadata.tags`").map(Some)
}

/// The loud refusal when the operator disabled tag
/// recording (`usage.record_request_tags = false`) and a
/// request carries tags anyway: naming the switch beats
/// silently dropping labels the client believes are
/// recorded (the `allow_client_deadline` precedent).
pub const REQUEST_TAGS_DISABLED_MESSAGE: &str = "request tags are disabled by the operator \
     (`usage.record_request_tags` is off); omit `x-vibe-tags` / \
     `x-litellm-tags` / `metadata.tags`, or ask the operator to \
     enable tag recording";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn header_parses_canonicalizes_and_echoes_sorted() {
        let tags =
            parse_request_tags_header("env=prod, feature=doc-summarizer", "x-vibe-tags").unwrap();
        assert_eq!(tags.as_slice(), ["env=prod", "feature=doc-summarizer"]);
        assert_eq!(tags.canonical_header(), "env=prod, feature=doc-summarizer");
        // Duplicates dedupe; surrounding whitespace trims.
        let tags = parse_request_tags_header(" b ,a,b ", "x-vibe-tags").unwrap();
        assert_eq!(tags.as_slice(), ["a", "b"]);
        // Full charset, key=value and bare spellings.
        let tags = parse_request_tags_header(
            "team:core/api.v2_beta-1, plain, k=v/x:y.z_w-9",
            "x-litellm-tags",
        )
        .unwrap();
        assert_eq!(tags.as_slice().len(), 3);
        // Exactly the caps pass.
        let eight = (0..8)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            parse_request_tags_header(&eight, "x-vibe-tags")
                .unwrap()
                .as_slice()
                .len(),
            8
        );
        let longest = "a".repeat(MAX_REQUEST_TAG_CHARS);
        assert!(parse_request_tags_header(&longest, "x-vibe-tags").is_ok());
    }

    #[test]
    fn header_rejects_empty_bad_charset_and_overflow() {
        for raw in [
            "",
            " ",
            ",",
            "a,",
            ",a",
            "a,,b",
            "a b",
            "user@example.com",
            "a+b",
            "a#b",
            "a\tb",
            "é",
            "a\"b",
            "a;b",
        ] {
            let err = parse_request_tags_header(raw, "x-vibe-tags").expect_err(raw);
            assert!(err.contains("x-vibe-tags"), "{raw:?}: {err}");
        }
        let nine = (0..9)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_request_tags_header(&nine, "x-vibe-tags").is_err());
        let too_long = "a".repeat(MAX_REQUEST_TAG_CHARS + 1);
        assert!(parse_request_tags_header(&too_long, "x-vibe-tags").is_err());
        // The alias names itself in the message.
        let err = parse_request_tags_header("a b", "x-litellm-tags").unwrap_err();
        assert!(err.contains("x-litellm-tags"), "{err}");
    }

    #[test]
    fn body_extraction_shapes() {
        // Absent spellings state no tags.
        for body in [
            json!({}),
            json!({"metadata": null}),
            json!({"metadata": {}}),
            json!({"metadata": {"user_id": "u1"}}),
            json!({"metadata": "opaque"}),
            json!([]),
        ] {
            assert_eq!(extract_body_request_tags(&body).unwrap(), None, "{body}");
        }
        let tags = extract_body_request_tags(&json!({
            "metadata": {"tags": ["env=prod", "feature=doc-summarizer", "env=prod"]}
        }))
        .unwrap()
        .unwrap();
        assert_eq!(tags.as_slice(), ["env=prod", "feature=doc-summarizer"]);
        // Present but malformed is loud, never ignored.
        for body in [
            json!({"metadata": {"tags": "env=prod"}}),
            json!({"metadata": {"tags": []}}),
            json!({"metadata": {"tags": [1]}}),
            json!({"metadata": {"tags": [null]}}),
            json!({"metadata": {"tags": ["a b"]}}),
            json!({"metadata": {"tags": ["user@example.com"]}}),
            json!({"metadata": {"tags": ["a", "b", "c", "d", "e", "f", "g", "h", "i"]}}),
        ] {
            let err = extract_body_request_tags(&body).expect_err(&body.to_string());
            assert!(err.contains("metadata.tags"), "{body}: {err}");
        }
    }

    #[test]
    fn tag_grammar_matches_lookup_filter() {
        assert!(is_valid_request_tag("feature=doc-summarizer"));
        assert!(is_valid_request_tag("a"));
        assert!(!is_valid_request_tag(""));
        assert!(!is_valid_request_tag("a b"));
        assert!(!is_valid_request_tag("a@b"));
        assert!(!is_valid_request_tag(&"a".repeat(65)));
    }
}
