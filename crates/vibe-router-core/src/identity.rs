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
//! A model part with no distinguishing named token — a bare variant
//! word (`flash`, `pro`, `mini`, …) or a generic+variant compound
//! (`chat-v2`, `instruct-7b`, `model-v2`) — never merges on its own:
//! it is rescued through its vendor prefix (`google/flash` →
//! `google-flash`, distinct from `deepseek/flash`), and under an
//! aggregator prefix it names nobody (`None`).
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

/// Trailing tokens that describe packaging/deal, not identity. The
/// quantization markers `fp8` / `int4` / `int8` tokenize into pairs
/// (`[fp, 8]`, `[int, 4]`, `[int, 8]`) and are stripped as pairs by
/// [`strip_packaging`]; they never appear as single tokens.
const PACKAGING_TOKENS: [&str; 7] = ["free", "latest", "gguf", "awq", "gptq", "nitro", "floor"];

/// Variant/descriptor words: they qualify a model family but name
/// none on their own. A model part made only of these (plus generic
/// words, versions, and sizes) must be rescued through its vendor
/// prefix or stay identity-unclear — bare `flash` under two vendors
/// is two different models.
const VARIANT_TOKENS: [&str; 21] = [
    "chat",
    "instruct",
    "base",
    "reasoner",
    "coder",
    "vision",
    "turbo",
    "mini",
    "flash",
    "pro",
    "max",
    "plus",
    "large",
    "small",
    "lite",
    "omni",
    "nano",
    "thinking",
    "reasoning",
    "preview",
    "embedding",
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
    // the head is a plain vendor word (`anthropic.claude-sonnet-4`,
    // `deepseek.v3.1`, `phi.3-mini`); a version dot inside a family
    // name (`gemini-2.0-flash`, `llama3.3-70b`) never triggers it
    // because the head is not purely alphabetic. A tail that names
    // its family in ≤3 rendered chars (`example.com`) is not a
    // vendor split either — the dot is part of the name.
    let (vendor, model_part) = match id.rsplit_once('/') {
        Some((vendor, model)) => (Some(vendor.to_string()), model.to_string()),
        None => match id.split_once('.') {
            Some((head, tail))
                if head.len() >= 3
                    && head.chars().all(|c| c.is_ascii_alphabetic())
                    && !tail.is_empty()
                    && {
                        let tail_owned = tokenize(tail);
                        let tail_tokens = strip_packaging(&tail_owned);
                        !has_distinguishing_token(tail_tokens) || render(tail_tokens).len() > 3
                    } =>
            {
                (Some(head.to_string()), tail.to_string())
            }
            _ => (None, id.clone()),
        },
    };
    let tokens = tokenize(&model_part);
    let tokens = strip_packaging(&tokens);
    if let Some(key) = key_from_tokens(tokens) {
        return Some(key);
    }
    // Rescue: a model part with no distinguishing named token — a
    // bare variant word (`deepseek/flash`), a generic+variant
    // compound (`vendor-a/chat-v2`, `instruct-7b`), a version/size
    // tail (`deepseek.v3.1`, `phi.3-mini`) — still names a model
    // through its vendor prefix. Under an aggregator prefix, or
    // with no vendor at all, it names nobody: merging bare `flash`
    // across vendors is exactly the wrong merge this module exists
    // to prevent. A part that is only deal/generic words
    // (`deepseek/free`, `vendor/model`, `vendor/unknown`) names
    // nothing whoever serves it.
    if !rescue_eligible(tokens) {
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
/// Display-name fallback: `DeepSeek: DeepSeek V3 (free)` → the part
/// after the vendor colon, deal parentheticals removed, then the
/// same pipeline. Requires at least two tokens — a one-word name is
/// not evidence.
///
/// Parenthetical content that distinguishes (`(0324)`, `(Instruct)`,
/// `(Thinking)`) is kept as tokens: dropping it merged dated
/// snapshots and instruct/base variants. Only deal/packaging
/// parentheticals (`(free)`, `(nitro)`, `(fp8)`) drop.
///
/// The colon splits only when it really is a vendor separator: a
/// single named token before it and a distinguishing name after it
/// (`DeepSeek: DeepSeek V3`). Otherwise the whole name is the model
/// name (`GPT-4o: Mini` → `gpt-4o-mini`, `Llama: 3.3 70B Instruct`
/// keeps its family instead of merging vendorlessly).
fn identity_from_name(name: &str) -> Option<String> {
    let mut text = name.trim().to_string();
    // Resolve parentheticals one at a time.
    while let Some(open) = text.find('(') {
        let Some(close) = text[open..].find(')') else {
            break;
        };
        let inner = &text[open + 1..open + close];
        let inner_tokens = tokenize(inner);
        if strip_packaging(&inner_tokens).is_empty() {
            // Deal/packaging qualifier: drop it entirely.
            text.replace_range(open..=open + close, " ");
        } else {
            // Distinguishing qualifier: keep its content as plain
            // tokens (the parentheses themselves are separators).
            let kept = format!(" {} ", &text[open + 1..open + close]);
            text.replace_range(open..=open + close, &kept);
        }
    }
    let text = match text.split_once(':') {
        Some((before, after)) => {
            let before_tokens = tokenize(before);
            let after_tokens = tokenize(after);
            let after_tokens = strip_packaging(&after_tokens);
            if before_tokens.len() == 1
                && has_distinguishing_token(&before_tokens)
                && has_distinguishing_token(after_tokens)
            {
                after.trim().to_string()
            } else {
                text.clone()
            }
        }
        None => text.clone(),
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
/// repeatedly, including the tokenized quantization pairs
/// (`-fp8` → `[fp, 8]`, `-int4` → `[int, 4]`, `-int8` → `[int, 8]`).
/// Every token may be stripped: a bare `gguf` / `fp8` / `nitro` is
/// packaging with no model behind it and must end up empty
/// (identity-unclear), not as a key of its own.
fn strip_packaging(tokens: &[String]) -> &[String] {
    let mut end = tokens.len();
    loop {
        if end >= 2 {
            let (a, b) = (&tokens[end - 2], &tokens[end - 1]);
            if (a == "fp" && b == "8") || (a == "int" && (b == "4" || b == "8")) {
                end -= 2;
                continue;
            }
        }
        if end >= 1 && PACKAGING_TOKENS.contains(&tokens[end - 1].as_str()) {
            end -= 1;
            continue;
        }
        break;
    }
    &tokens[..end]
}

fn is_aggregator(vendor: &str) -> bool {
    let tokens = tokenize(vendor);
    // The namespace root decides: `openrouter/models` and
    // `radar-<slug>` (keyless catalog endpoints; the slug is an
    // endpoint name, not a model vendor) are aggregators even
    // though more tokens follow.
    tokens
        .first()
        .is_some_and(|t| t == "radar" || AGGREGATORS.contains(&t.as_str()))
}

/// True when `tokens` carry a named token that distinguishes one
/// model family from another: an alphabetic token of length ≥ 2
/// that is neither generic nor a variant descriptor, or a
/// letter+digit family pair (`o1`, `r1`, `m1` — but not `v3`,
/// which is a version marker, not a family).
fn has_distinguishing_token(tokens: &[String]) -> bool {
    tokens.iter().any(|t| {
        t.len() >= 2
            && t.chars().all(|c| c.is_ascii_alphabetic())
            && !GENERIC_TOKENS.contains(&t.as_str())
            && !VARIANT_TOKENS.contains(&t.as_str())
    }) || tokens.windows(2).any(|w| {
        w[0].len() == 1
            && w[0] != "v"
            && w[0].chars().all(|c| c.is_ascii_alphabetic())
            && w[1].chars().all(|c| c.is_ascii_digit())
    })
}

/// True when a model part with no distinguishing token may still be
/// rescued through its vendor prefix: it carries a variant word
/// (`flash`, `chat-v2`, `instruct-7b`), or a version/size figure
/// next to a generic word (`model-v2`, `unknown-v2`, `auto-v1`), or
/// it is a bare version/size tail (`v3.1`, `3-mini` via `mini`,
/// `4o` under `gpt.`). Pure deal/generic words (`free`, `model`,
/// `unknown`) and a bare size (`32b`) are not rescuable.
fn rescue_eligible(tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if tokens.iter().any(|t| VARIANT_TOKENS.contains(&t.as_str())) {
        return true;
    }
    let has_digit = tokens.iter().any(|t| t.chars().all(|c| c.is_ascii_digit()));
    if !has_digit {
        return false;
    }
    let has_generic = tokens.iter().any(|t| GENERIC_TOKENS.contains(&t.as_str()));
    let has_version = tokens
        .windows(2)
        .any(|w| w[0] == "v" && w[1].chars().all(|c| c.is_ascii_digit()));
    // A digit+variant-letter tail (`4o` under `gpt.`) is rescuable;
    // a digit+`b` tail is a parameter size (`7b`, `32b`) and is not.
    let has_variant_letter = tokens.windows(2).any(|w| {
        w[0].chars().all(|c| c.is_ascii_digit())
            && w[1].len() == 1
            && w[1] != "b"
            && w[1].chars().all(|c| c.is_ascii_alphabetic())
    });
    // A bare version figure tail (`phi.3`, `llama.3.3`) is rescuable.
    let all_digits = tokens.iter().all(|t| t.chars().all(|c| c.is_ascii_digit()));
    has_generic || has_version || has_variant_letter || all_digits
}

/// Render tokens as a canonical key, or `None` when they carry no
/// distinguishing named token (see [`has_distinguishing_token`]):
/// bare variant words, generic+variant compounds, versions, and
/// sizes never form a key on their own.
fn key_from_tokens(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() || !has_distinguishing_token(tokens) {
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

    #[test]
    fn bare_variant_words_rescue_by_vendor_not_merge() {
        // H1: a bare variant word names no family; under different
        // vendors these are different models, under an aggregator
        // they name nobody.
        for word in [
            "chat", "instruct", "base", "reasoner", "coder", "vision", "turbo", "mini", "flash",
            "pro", "max", "plus", "large", "small", "lite", "omni",
        ] {
            let google = id("openrouter", &format!("google/{word}"));
            let deepseek = id("openrouter", &format!("deepseek/{word}"));
            assert_eq!(
                google.as_deref(),
                Some(format!("google-{word}").as_str()),
                "{word}"
            );
            assert_eq!(
                deepseek.as_deref(),
                Some(format!("deepseek-{word}").as_str()),
                "{word}"
            );
            assert_ne!(
                google, deepseek,
                "bare {word} must not merge across vendors"
            );
            assert_eq!(
                id("openrouter", &format!("openrouter/{word}")),
                None,
                "{word}"
            );
            assert_eq!(id("google", word), google, "provider rescue for {word}");
            assert_eq!(id("openrouter", word), None, "aggregator bare {word}");
        }
    }

    #[test]
    fn generic_variant_compounds_do_not_merge_across_vendors() {
        for compound in [
            "chat-v2",
            "instruct-7b",
            "base-70b",
            "chat-pro",
            "model-v2",
            "unknown-v2",
            "auto-v1",
        ] {
            let a = id("openrouter", &format!("vendor-a/{compound}"));
            let b = id("openrouter", &format!("vendor-b/{compound}"));
            assert!(a.is_some() && b.is_some(), "{compound}: {a:?} {b:?}");
            assert_ne!(a, b, "{compound} must not merge across vendors");
            assert_eq!(
                id("openrouter", &format!("openrouter/{compound}")),
                None,
                "aggregator {compound} names nobody"
            );
        }
    }

    #[test]
    fn quant_packaging_suffixes_strip() {
        // M1: tokenize splits fp8 -> [fp, 8]; the strip must still fire.
        assert_eq!(id("p", "qwen3-32b-fp8"), id("p", "qwen-3-32b"));
        assert_eq!(id("p", "qwen3-32b-int4"), id("p", "qwen3-32b"));
        assert_eq!(id("p", "qwen3-32b-int8"), id("p", "qwen3-32b"));
        assert_eq!(id("p", "qwen3-32b-awq"), id("p", "qwen3-32b"));
        for bare in [
            "gguf", "awq", "gptq", "fp8", "int4", "int8", "nitro", "floor",
        ] {
            assert_eq!(
                id("vendor", bare),
                None,
                "bare {bare} is packaging, not a model"
            );
            assert_eq!(
                id("openrouter", &format!("vendor/{bare}")),
                None,
                "vendor/{bare} is packaging, not a model"
            );
        }
    }

    #[test]
    fn dot_vendor_family_less_tails_rescue() {
        // M2: the tail alone names no family; the head is the vendor.
        assert_eq!(id("p", "deepseek.v3.1").as_deref(), Some("deepseek-v3-1"));
        assert_ne!(id("p", "deepseek.v3.1"), id("p", "qwen.v3.1"));
        assert_eq!(id("p", "phi.3-mini").as_deref(), Some("phi-3-mini"));
        assert_eq!(id("p", "gpt.4o-mini").as_deref(), Some("gpt-4o-mini"));
        assert_eq!(id("p", "command.r-plus").as_deref(), Some("command-r-plus"));
        // A tail that names its family still drops the vendor head.
        assert_eq!(
            id("bedrock", "anthropic.claude-sonnet-4").as_deref(),
            Some("claude-sonnet-4")
        );
    }

    #[test]
    fn name_parentheticals_distinguish() {
        let name = |n: &str| canonical_model_identity("openrouter", "free", Some(n));
        assert_ne!(name("DeepSeek V3 (0324)"), name("DeepSeek V3 (0528)"));
        assert!(name("DeepSeek V3 (0324)").is_some());
        assert_ne!(name("Llama 3.1 8B (Instruct)"), name("Llama 3.1 8B"));
        assert_ne!(name("Qwen3 32B (Thinking)"), name("Qwen3 32B"));
        // Deal parentheticals still drop.
        assert_eq!(name("DeepSeek Chat (free)"), name("DeepSeek Chat"));
    }

    #[test]
    fn name_colon_handling_is_conservative() {
        let name = |n: &str| canonical_model_identity("openrouter", "free", Some(n));
        assert_eq!(name("GPT-4o: Mini").as_deref(), Some("gpt-4o-mini"));
        assert_eq!(
            name("Llama: 3.3 70B Instruct").as_deref(),
            Some("llama-3-3-70b-instruct")
        );
        assert_eq!(
            name("DeepSeek: DeepSeek V3").as_deref(),
            Some("deepseek-v3")
        );
        assert_eq!(
            name("Google: Gemini 2.0 Flash"),
            id("x", "gemini-2.0-flash")
        );
    }
}
