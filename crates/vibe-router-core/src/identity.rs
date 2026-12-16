//! Canonical model identity: "is this the same model?"
//!
//! The same open model is served under many spellings —
//! `deepseek/deepseek-chat` on OpenRouter, `deepseek-chat` on the
//! vendor's own API, `qwen/qwen3-32b` here and `qwen3-32b:free` there.
//! [`canonical_model_identity`] maps a served entry (provider + upstream
//! model id, plus the catalog display name when present) to one
//! canonical key so the registry can group same-model entries across
//! providers into an auto-combo.
//!
//! The bias is deliberately conservative: **a wrong merge is worse than
//! a missed one.** Two entries merge only when their normalized model
//! names are token-for-token identical after stripping purely
//! presentational differences:
//!
//!   * case, and `-` / `_` / `.` / space separators;
//!   * letter/digit boundaries (`qwen3-32b` ≡ `qwen-3-32b`,
//!     `llama3.3-70b` ≡ `llama-3.3-70b`, `gpt4o` ≡ `gpt-4o`);
//!   * a leading vendor segment (`deepseek/deepseek-chat` →
//!     `deepseek-chat`, `meta-llama/llama-3.3-70b-instruct` →
//!     `llama-3-3-70b-instruct`);
//!   * deal/alias suffixes (`:free`, `:nitro`, `:floor`, trailing
//!     `-free`, trailing `-latest`) and trailing quantization markers
//!     (`-gguf`, `-awq`, `-gptq`, `-fp8`, `-int4`, `-int8`).
//!
//! Everything else distinguishes: `deepseek-chat` ≠ `deepseek-reasoner`,
//! `qwen3-32b` ≠ `qwen3-8b`, instruct ≠ base, dated snapshots
//! (`gpt-4o-2024-08-06`) ≠ the rolling alias. Entries whose id carries
//! no recognizable model name (`free`, `model`, empty, …) return
//! `None` — identity-unclear — and belong in the registry's `others`
//! bucket, never in a same-model group.
//!
//! The key doubles as the auto-combo name: lowercase ASCII tokens
//! joined with `-`, with digit+letter size tokens re-merged
//! (`32b`, `70b`, `4o`) and single-letter+digit version tokens
//! re-merged (`v3`, `r1`, `o1`).

/// Deal/alias suffixes after `:` that say how an entry is sold, not
/// which model it is (OpenRouter variants). Any other `:suffix`
/// (e.g. Bedrock's `:0` version pin) is kept as distinguishing text.
const DEAL_SUFFIXES: [&str; 3] = ["free", "nitro", "floor"];

/// Trailing tokens that describe packaging, not identity.
const PACKAGING_TOKENS: [&str; 8] = [
    "free", "latest", "gguf", "awq", "gptq", "fp8", "int4", "int8",
];

/// Tokens that carry no model identity on their own. An id made only
/// of these (plus digits) is identity-unclear.
const GENERIC_TOKENS: [&str; 18] = [
    "free",
    "model",
    "models",
    "plain",
    "default",
    "auto",
    "router",
    "chat",
    "instruct",
    "base",
    "latest",
    "unknown",
    "misc",
    "others",
    "general",
    "standard",
    "completion",
    "completions",
];

/// Aggregator/gateway names that are never a model vendor. Used only
/// for the rescue path (a generic model part under a vendor prefix):
/// `deepseek/chat` is DeepSeek Chat, but `openrouter/free` is nobody.
const AGGREGATORS: [&str; 14] = [
    "openrouter",
    "together",
    "fireworks",
    "groq",
    "cerebras",
    "sambanova",
    "hyperbolic",
    "novita",
    "deepinfra",
    "siliconflow",
    "chutes",
    "huggingface",
    "hf",
    "ollama",
];

/// Canonical identity key for a served model entry, or `None` when the
/// identity is unclear. See the module docs for the exact rules.
///
/// `provider` is the registry provider id serving the entry; it is
/// consulted only to rescue a generic model part (`chat` served by
/// provider `deepseek`), never to split otherwise-identical ids — the
/// same model on OpenRouter and on Groq must produce the same key.
/// `name` is the catalog display name, used only when the id itself is
/// identity-unclear.
pub fn canonical_model_identity(
    provider: &str,
    upstream_id: &str,
    name: Option<&str>,
) -> Option<String> {
    identity_from_id(provider, upstream_id).or_else(|| name.and_then(identity_from_name))
}

fn identity_from_id(provider: &str, upstream_id: &str) -> Option<String> {
    let id = strip_deal_suffix(upstream_id.trim());
    if id.is_empty() {
        return None;
    }
    // Vendor-prefixed ids: `vendor/model`. The model part is the last
    // segment; everything before it is vendor/namespace text.
    // Bedrock-style `vendor.model-name` gets the same treatment when
    // the head is a plain vendor word and the tail names a model on
    // its own (`anthropic.claude-sonnet-4`); a version dot
    // (`gemini-2.0-flash`, `deepseek.v3`) never triggers it.
    let (vendor, model_part) = match id.rsplit_once('/') {
        Some((vendor, model)) => (Some(vendor.to_string()), model.to_string()),
        None => match id.split_once('.') {
            Some((head, tail))
                if head.len() >= 3
                    && head.chars().all(|c| c.is_ascii_alphabetic())
                    && key_from_tokens(strip_packaging(&tokenize(tail))).is_some_and(|k| {
                        k.chars().any(|c| c.is_ascii_alphabetic()) && k.len() > 3
                    }) =>
            {
                (Some(head.to_string()), tail.to_string())
            }
            _ => (None, id.clone()),
        },
    };
    let model_part = model_part.as_str();
    let tokens = tokenize(model_part);
    let tokens = strip_packaging(&tokens);
    if let Some(key) = key_from_tokens(tokens) {
        return Some(key);
    }
    // Rescue: a variant-word model part under a real vendor prefix
    // still names a model (`deepseek/chat` → `deepseek-chat`). A model
    // part that is only a deal/generic word (`deepseek/free`,
    // `vendor/model`, `vendor/unknown`, bare `free`) names nothing,
    // whoever serves it.
    const RESCUE_TOKENS: [&str; 16] = [
        "chat", "instruct", "base", "reasoner", "coder", "vision", "turbo", "mini", "flash", "pro",
        "max", "plus", "large", "small", "lite", "omni",
    ];
    if tokens.len() != 1 || !RESCUE_TOKENS.contains(&tokens[0].as_str()) {
        return None;
    }
    let vendor_text = vendor.as_deref().unwrap_or(provider);
    if is_aggregator(vendor_text) {
        return None;
    }
    let mut combined = tokenize(vendor_text);
    // `meta-llama/llama-…` style overlap: don't repeat the boundary
    // token when the vendor already ends with the model's first token.
    if combined.last() == tokens.first() {
        combined.pop();
    }
    combined.extend(tokens.iter().cloned());
    key_from_tokens(&combined)
}

/// Display-name fallback: `DeepSeek: DeepSeek V3 (free)` → the part
/// after the colon, parentheticals removed, then the same pipeline.
/// Requires at least two tokens — a one-word name is not evidence.
fn identity_from_name(name: &str) -> Option<String> {
    let mut text = name.trim().to_string();
    // Drop parenthetical qualifiers: "(free)", "(preview)", …
    while let Some(open) = text.find('(') {
        match text[open..].find(')') {
            Some(close) => text.replace_range(open..=open + close, " "),
            None => break,
        }
    }
    // "Vendor: Model Name" — the model name follows the colon. (A
    // deal suffix was already handled by the id path; a colon here is
    // the display-name separator.)
    let text = match text.rsplit_once(':') {
        Some((_, after)) if !after.trim().is_empty() => after.trim().to_string(),
        _ => text,
    };
    let tokens = tokenize(&text);
    let tokens = strip_packaging(&tokens);
    if tokens.len() < 2 {
        return None;
    }
    key_from_tokens(tokens)
}

/// Strip a trailing `:free` / `:nitro` / `:floor` deal suffix.
/// Case-insensitive; anything else after the colon is kept.
fn strip_deal_suffix(id: &str) -> String {
    if let Some((head, suffix)) = id.rsplit_once(':') {
        if DEAL_SUFFIXES.iter().any(|d| suffix.eq_ignore_ascii_case(d)) {
            return head.to_string();
        }
    }
    id.to_string()
}

/// Lowercase, split on any non-alphanumeric, and split letter/digit
/// boundaries so spelling variants tokenize identically:
/// `qwen3-32b` and `qwen-3-32b` both → `[qwen, 3, 32, b]`.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_is_digit: Option<bool> = None;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            let is_digit = ch.is_ascii_digit();
            if current_is_digit == Some(!is_digit) {
                tokens.push(std::mem::take(&mut current));
            }
            current.push(ch.to_ascii_lowercase());
            current_is_digit = Some(is_digit);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
            current_is_digit = None;
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Drop trailing packaging tokens (`-free`, `-latest`, `-gguf`, …),
/// repeatedly, but never the last remaining token.
fn strip_packaging(tokens: &[String]) -> &[String] {
    let mut end = tokens.len();
    while end > 1 && PACKAGING_TOKENS.contains(&tokens[end - 1].as_str()) {
        end -= 1;
    }
    &tokens[..end]
}

fn is_aggregator(vendor: &str) -> bool {
    let tokens = tokenize(vendor);
    // Keyless catalog endpoints register as `radar-<slug>`; the slug is
    // an endpoint name, not a model vendor.
    if tokens.first().map(String::as_str) == Some("radar") {
        return true;
    }
    tokens.len() == 1 && AGGREGATORS.contains(&tokens[0].as_str())
}

/// Render tokens as a canonical key, or `None` when they carry no
/// recognizable identity: every token generic, or no alphabetic token
/// of length ≥ 2 and no letter+digit pair (`o1`, `r1` are models;
/// `32b` alone and `m` alone are not).
fn key_from_tokens(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    let has_named_token = tokens
        .iter()
        .any(|t| t.len() >= 2 && t.chars().all(|c| c.is_ascii_alphabetic()));
    let has_letter_digit_pair = tokens.windows(2).any(|w| {
        w[0].len() == 1
            && w[0].chars().all(|c| c.is_ascii_alphabetic())
            && w[1].chars().all(|c| c.is_ascii_digit())
    });
    if !has_named_token && !has_letter_digit_pair {
        return None;
    }
    if tokens
        .iter()
        .all(|t| GENERIC_TOKENS.contains(&t.as_str()) || t.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(render(tokens))
}

/// Join tokens with `-`, re-merging digit+single-letter (`32-b` →
/// `32b`, `4-o` → `4o`) and single-letter+digit (`v-3` → `v3`) so the
/// key reads like the model name it stands for. Purely presentational:
/// equality is decided by the token sequence either way.
fn render(tokens: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for token in tokens {
        let merge = match parts.last() {
            Some(prev) => {
                let prev_digit = prev.chars().all(|c| c.is_ascii_digit());
                let token_digit = token.chars().all(|c| c.is_ascii_digit());
                // 32+b, 4+o (size/variant letter after a number), but
                // not after a merged size (32b+a stays split).
                (prev_digit && token.len() == 1 && !token_digit)
                    // v+3, r+1, o+1 (version letter before a number).
                    || (prev.len() == 1
                        && prev.chars().all(|c| c.is_ascii_alphabetic())
                        && token_digit)
            }
            None => false,
        };
        if merge {
            parts.last_mut().expect("checked above").push_str(token);
        } else {
            parts.push(token.clone());
        }
    }
    parts.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(provider: &str, upstream: &str) -> Option<String> {
        canonical_model_identity(provider, upstream, None)
    }

    #[test]
    fn same_model_across_providers_matches() {
        // (provider, upstream id) pairs that are the same model; every
        // row must collapse to one key.
        let groups: &[&[(&str, &str)]] = &[
            &[
                ("openrouter", "deepseek/deepseek-chat"),
                ("deepseek", "deepseek-chat"),
                ("groq", "DeepSeek_Chat"),
                ("some-gateway", "deepseek/deepseek-chat:free"),
                ("deepseek", "chat"), // vendor rescue via provider
                ("openrouter", "deepseek/chat"),
            ],
            &[
                ("openrouter", "qwen/qwen3-32b"),
                ("together", "qwen3-32b:free"),
                ("groq", "Qwen3-32B"),
                ("ollama", "qwen-3-32b"),
                ("siliconflow", "Qwen/Qwen3-32B"),
            ],
            &[
                ("openrouter", "meta-llama/llama-3.3-70b-instruct"),
                ("groq", "llama-3.3-70b-versatile"), // NOT this group; see below
            ],
            &[
                ("openrouter", "openai/gpt-4o"),
                ("openai", "gpt-4o"),
                ("azure", "GPT4o"),
            ],
            &[
                ("openrouter", "deepseek/deepseek-r1"),
                ("deepseek", "deepseek-reasoner"), // NOT this group; see below
            ],
            &[
                ("openrouter", "google/gemini-2.0-flash-001"),
                ("google", "gemini-2.0-flash-001"),
            ],
            &[
                ("openrouter", "mistralai/mistral-7b-instruct"),
                ("mistral", "mistral-7b-instruct"),
                ("ollama", "mistral-7b-instruct-gguf"),
            ],
            &[
                ("openrouter", "anthropic/claude-sonnet-4"),
                ("anthropic", "claude-sonnet-4"),
                ("bedrock", "anthropic.claude-sonnet-4"),
            ],
        ];
        for group in groups {
            // The llama-versatile and deepseek-reasoner rows are
            // deliberate non-members documented in the next test; skip
            // the second element of those two groups here.
            let members: Vec<(&str, &str)> = group
                .iter()
                .copied()
                .filter(|(_, u)| *u != "llama-3.3-70b-versatile" && *u != "deepseek-reasoner")
                .collect();
            let keys: Vec<_> = members.iter().map(|(p, u)| id(p, u)).collect();
            assert!(
                keys.iter().all(|k| k.is_some()),
                "{members:?} must all have identities, got {keys:?}"
            );
            assert!(
                keys.windows(2).all(|w| w[0] == w[1]),
                "{members:?} must share one key, got {keys:?}"
            );
        }
        assert_eq!(
            id("openrouter", "deepseek/deepseek-chat").as_deref(),
            Some("deepseek-chat")
        );
        assert_eq!(
            id("openrouter", "qwen/qwen3-32b").as_deref(),
            Some("qwen-3-32b")
        );
        assert_eq!(
            id("openrouter", "meta-llama/llama-3.3-70b-instruct").as_deref(),
            Some("llama-3-3-70b-instruct")
        );
    }

    #[test]
    fn different_models_do_not_match() {
        let pairs: &[(&str, &str)] = &[
            ("deepseek-chat", "deepseek-reasoner"),
            ("deepseek-r1", "deepseek-reasoner"),
            ("qwen3-32b", "qwen3-8b"),
            ("qwen3-32b", "qwen2.5-32b"),
            ("llama-3.3-70b-instruct", "llama-3.3-70b-versatile"),
            ("llama-3.1-8b-instruct", "llama-3.1-8b"),
            ("gpt-4o", "gpt-4o-mini"),
            ("gpt-4o", "gpt-4o-2024-08-06"),
            ("claude-sonnet-4", "claude-opus-4"),
            ("claude-3-5-sonnet", "claude-3-7-sonnet"),
            ("gemini-2.0-flash", "gemini-2.0-flash-lite"),
            ("deepseek-v3", "deepseek-v3.1"),
            ("qwen3-30b-a3b", "qwen3-32b"),
            ("mistral-7b-instruct", "mistral-7b-instruct-v0.3"),
        ];
        for (a, b) in pairs {
            let (ka, kb) = (id("p", a), id("p", b));
            assert!(ka.is_some() && kb.is_some(), "{a}/{b}: {ka:?} {kb:?}");
            assert_ne!(ka, kb, "{a} and {b} are different models");
        }
    }

    #[test]
    fn unclear_identity_is_none() {
        for (provider, upstream) in [
            ("openrouter", "free"),
            ("openrouter", "openrouter/free"),
            ("openrouter", "vendor/free"),
            ("openrouter", "vendor/model:free"),
            ("openrouter", "vendor/plain:free"),
            ("radar-some-endpoint", "free"),
            ("groq", ""),
            ("groq", "  "),
            ("groq", "model"),
            ("groq", "default"),
            ("groq", "auto"),
            ("groq", "m"),
            ("groq", "32b"),
            ("openrouter", ":free"),
        ] {
            assert_eq!(
                id(provider, upstream),
                None,
                "{provider}/{upstream} must be identity-unclear"
            );
        }
    }

    #[test]
    fn catalog_feed_shapes() {
        // Id formats as they appear in the Radar feed / catalog tests.
        assert_eq!(
            id("openrouter", "inclusionai/ling-3.2-flash:free").as_deref(),
            Some("ling-3-2-flash")
        );
        assert_eq!(
            id("openrouter", "vendor/tool-a:free").as_deref(),
            Some("tool-a")
        );
        // `unknown` alone is generic: no identity.
        assert_eq!(id("openrouter", "vendor/unknown:free"), None);
        assert_eq!(
            id("legacy", "legacy-model").as_deref(),
            Some("legacy-model")
        );
        assert_eq!(id("catpub", "m1").as_deref(), Some("m1"));
    }

    #[test]
    fn name_fallback_only_when_id_unclear() {
        assert_eq!(
            canonical_model_identity("openrouter", "free", Some("DeepSeek: DeepSeek Chat (free)"))
                .as_deref(),
            Some("deepseek-chat")
        );
        assert_eq!(
            canonical_model_identity("openrouter", "free", Some("Qwen3 32B")),
            id("x", "qwen3-32b")
        );
        // A clear id wins over a contradictory name.
        assert_eq!(
            canonical_model_identity("openrouter", "qwen/qwen3-32b", Some("DeepSeek Chat"))
                .as_deref(),
            Some("qwen-3-32b")
        );
        // One-word or generic names are not evidence.
        assert_eq!(
            canonical_model_identity("openrouter", "free", Some("Free")),
            None
        );
        assert_eq!(
            canonical_model_identity("openrouter", "free", Some("Chat Model")),
            None
        );
    }

    #[test]
    fn deal_and_packaging_suffixes_strip() {
        assert_eq!(id("p", "qwen3-32b:nitro"), id("p", "qwen3-32b"));
        assert_eq!(id("p", "qwen3-32b:floor"), id("p", "qwen3-32b"));
        assert_eq!(id("p", "qwen3-32b-free"), id("p", "qwen3-32b"));
        assert_eq!(id("p", "mistral-large-latest"), id("p", "mistral-large"));
        // A non-deal colon suffix is distinguishing (Bedrock pin).
        assert_ne!(
            id("bedrock", "meta.llama3-70b-instruct-v1:0"),
            id("groq", "llama3-70b-instruct")
        );
    }
}
