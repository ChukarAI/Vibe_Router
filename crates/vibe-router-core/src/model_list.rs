//! Client `models[]` fallback list (wave 48 batch B) and
//! the Anthropic-surface `fallbacks` spelling (wave 67
//! batch B).
//!
//! OpenRouter-style ordered fallback across *different*
//! models: `models: ["a/model", "b/model"]` beside (or
//! instead of) `model`. Provider preference
//! ([`crate::ProviderPreference`]) reorders providers of one
//! resolved chain; this chains the resolutions of several
//! client-ranked model strings. Design and the owner
//! decisions taken as conservative defaults:
//! `docs/design/models-fallback-list.md`.
//!
//! Semantics implemented here (parsing only; resolution and
//! gates live in the routing driver):
//! - `models` must be a non-empty array of non-empty strings,
//!   at most [`MAX_MODEL_LIST_ENTRIES`] entries; anything
//!   else is a loud error naming the problem, never silently
//!   ignored or forwarded. `null` is absent (the
//!   `provider.allow_fallbacks: null` discipline: generated
//!   clients spell "unset" that way).
//! - Entries are trimmed; duplicates collapse to first
//!   occurrence (the client's ranking of a model it named
//!   twice is its first position).
//! - When both `model` and `models` are present, `model`
//!   must equal `models[0]` exactly: two different primaries
//!   is a client bug, not a merge rule. When only `models`
//!   is present, `models[0]` is the requested model.
//!
//! The list grants no new reach — any authenticated client
//! can already address any entry directly, and every
//! operator gate (data policy, price ceiling, daily budget,
//! capability, provider preference) applies per candidate
//! after concatenation — but it changes spend shape (a
//! client chain can fall through to a paid model an
//! operator-curated combo would never have included), so
//! honouring it is an operator opt-in
//! (`strategy.allow_client_model_lists`, default off: the
//! conservative default from the design doc, pending the
//! owner's call). A list sent while the opt-in is off is a
//! loud 400, never forwarded for an upstream to reinterpret
//! and never silently dropped.

use serde_json::Value;

use crate::capped_echo;

/// Cap on `models[]` entries. 16 matches the design doc's
/// proposal (the dropped-fields cap discipline): a fallback
/// list longer than that is a catalog, not a ranking, and
/// each entry expands a full candidate chain behind the
/// attempt cap.
pub const MAX_MODEL_LIST_ENTRIES: usize = 16;

/// Per-entry byte cap, mirroring the server's `model` cap:
/// an entry is a model string like any other.
pub const MAX_MODEL_LIST_ENTRY_BYTES: usize = 512;

/// Cap on Anthropic-surface `fallbacks` entries (wave 67
/// batch B): the OpenRouter Messages spelling allows at
/// most three fallback models behind the primary `model`.
pub const MAX_FALLBACK_ENTRIES: usize = 3;

/// Validate one fallback-list entry string (trimmed,
/// non-empty, byte-capped, no control characters), naming
/// it by `label` (`models[1]`, `fallbacks[0].model`, …).
fn validate_entry(raw: &str, label: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("`{label}` must be a non-empty string"));
    }
    if name.len() > MAX_MODEL_LIST_ENTRY_BYTES {
        return Err(format!(
            "`{label}` exceeds {MAX_MODEL_LIST_ENTRY_BYTES} bytes"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("`{label}` is not a model string"));
    }
    Ok(name.to_string())
}

/// A parsed, validated client fallback list. Non-empty by
/// construction; `entries[0]` is the primary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelList {
    entries: Vec<String>,
}

impl ModelList {
    /// Parse the `models` field of a request body, checking
    /// it against the body's `model` field. `Ok(None)` when
    /// `models` is absent or `null`. Errors name the
    /// offending field; the caller answers its surface's 400
    /// envelope. The requested model string is *not*
    /// returned: the caller derives it as `model` when
    /// present, else [`Self::primary`].
    pub fn parse_body_field(body: &Value) -> Result<Option<Self>, String> {
        let Some(models) = body.get("models") else {
            return Ok(None);
        };
        if models.is_null() {
            return Ok(None);
        }
        let Some(array) = models.as_array() else {
            return Err("`models` must be an array of model strings".to_string());
        };
        if array.is_empty() {
            return Err("`models` must list at least one model".to_string());
        }
        if array.len() > MAX_MODEL_LIST_ENTRIES {
            return Err(format!(
                "`models` lists more than {MAX_MODEL_LIST_ENTRIES} models"
            ));
        }
        let mut entries: Vec<String> = Vec::new();
        for (i, entry) in array.iter().enumerate() {
            let Some(raw) = entry.as_str() else {
                return Err(format!("`models[{i}]` must be a string"));
            };
            let name = validate_entry(raw, &format!("models[{i}]"))?;
            if !entries.iter().any(|seen| seen == &name) {
                entries.push(name);
            }
        }
        // Relation to `model`: a present, non-empty `model`
        // must be the list's primary, exactly. A wrong-typed
        // `model` beside a list is loud too — silently
        // preferring the list would hide which primary the
        // client meant. (Absent/null/empty `model` defers to
        // the list; the surface's missing-model check still
        // runs on the derived requested string.)
        match body.get("model") {
            None | Some(Value::Null) => {}
            Some(Value::String(model)) => {
                // Entries are trimmed; the primary comparison
                // trims too (wave 49 audit: `" a/m "` beside
                // `["a/m"]` read as a different primary).
                if !model.trim().is_empty() && model.trim() != entries[0] {
                    return Err(format!(
                        "`model` must equal `models[0]` when both are sent \
                         (`model` is `{}`, `models[0]` is `{}`)",
                        capped_echo(model),
                        capped_echo(&entries[0])
                    ));
                }
            }
            Some(_) => {
                return Err("`model` must be a string".to_string());
            }
        }
        Ok(Some(Self { entries }))
    }

    /// Parse the Anthropic-surface `fallbacks` field (wave
    /// 67 batch B), the OpenRouter Messages spelling of the
    /// same client fallback list: `fallbacks: [{"model":
    /// "b/n"}]` behind the primary `model`. Exactly that
    /// list — entries are `[model, ...fallbacks]`, resolved,
    /// gated, cached, and explained as a `models[]` list is,
    /// including the operator opt-in
    /// (`strategy.allow_client_model_lists`): the spelling
    /// widens spend exactly as `models[]` does, so it is
    /// honoured under exactly the same switch, never by
    /// default. Before this, `fallbacks` rode the preserved
    /// unknown-Anthropic-fields carrier: it restricted the
    /// request to Anthropic-format candidates and was
    /// forwarded verbatim toward them, where no Anthropic
    /// upstream defines it — the client's fallback ask was
    /// neither honoured nor refused.
    ///
    /// Semantics (the documented OpenRouter subset):
    /// - At most [`MAX_FALLBACK_ENTRIES`] entries, each an
    ///   object carrying only a `model` string; any other
    ///   key, a non-object entry, or a malformed model
    ///   string is a loud error naming it, never silently
    ///   dropped.
    /// - `model` is required beside a non-empty
    ///   `fallbacks`: the fallbacks rank behind a primary,
    ///   they do not name one.
    /// - A non-empty `fallbacks` cannot combine with a
    ///   non-null `models`: two rankings is a client bug,
    ///   not a merge rule (the OpenRouter rule).
    /// - `null` and `[]` spell unset (they ask for no
    ///   fallback, so honouring them as absent drops
    ///   nothing), beside `models` included.
    /// - Entries trim and duplicates collapse to first
    ///   occurrence, the primary included, like `models[]`.
    ///
    /// `Ok(None)` when unset; the caller then parses
    /// `models[]` as before.
    pub fn parse_anthropic_fallbacks(body: &Value) -> Result<Option<Self>, String> {
        let Some(fallbacks) = body.get("fallbacks") else {
            return Ok(None);
        };
        if fallbacks.is_null() {
            return Ok(None);
        }
        let Some(array) = fallbacks.as_array() else {
            return Err(
                "`fallbacks` must be an array of `{\"model\": \"...\"}` objects".to_string(),
            );
        };
        if array.is_empty() {
            return Ok(None);
        }
        if array.len() > MAX_FALLBACK_ENTRIES {
            return Err(format!(
                "`fallbacks` lists more than {MAX_FALLBACK_ENTRIES} models"
            ));
        }
        let mut names: Vec<String> = Vec::new();
        for (i, entry) in array.iter().enumerate() {
            let Some(obj) = entry.as_object() else {
                return Err(format!(
                    "`fallbacks[{i}]` must be an object like `{{\"model\": \"...\"}}`"
                ));
            };
            for key in obj.keys() {
                if key != "model" {
                    return Err(format!(
                        "`fallbacks[{i}]` key `{}` is not supported: a fallback \
                         entry carries only `model`",
                        capped_echo(key)
                    ));
                }
            }
            let Some(raw) = obj.get("model").and_then(Value::as_str) else {
                return Err(format!("`fallbacks[{i}].model` must be a string"));
            };
            names.push(validate_entry(raw, &format!("fallbacks[{i}].model"))?);
        }
        if body.get("models").is_some_and(|models| !models.is_null()) {
            return Err(
                "`fallbacks` cannot be combined with `models`: send one fallback \
                 ranking (`model` + `fallbacks`, or `models`)"
                    .to_string(),
            );
        }
        let primary = match body.get("model") {
            Some(Value::String(model)) if !model.trim().is_empty() => {
                validate_entry(model, "model")?
            }
            Some(Value::String(_)) | None | Some(Value::Null) => {
                return Err(
                    "`fallbacks` requires `model`: the fallbacks rank behind the \
                     primary model, they do not name one"
                        .to_string(),
                );
            }
            Some(_) => return Err("`model` must be a string".to_string()),
        };
        let mut entries = vec![primary];
        for name in names {
            if !entries.iter().any(|seen| seen == &name) {
                entries.push(name);
            }
        }
        Ok(Some(Self { entries }))
    }

    /// The ordered entries, duplicates collapsed.
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// `models[0]` — the requested model when `model` is
    /// absent, and the identity echo/usage/affinity use.
    pub fn primary(&self) -> &str {
        &self.entries[0]
    }

    /// The same list with its primary replaced (wave 66
    /// batch B): a `:nitro` / `:floor` suffix on
    /// `models[0]` is a sort instruction on the primary,
    /// not part of the model to resolve, so ingress swaps
    /// in the base model before the marker is injected —
    /// the driver resolves list entries verbatim and must
    /// never be handed the suffixed spelling. Fallback
    /// entries are untouched (a suffix there is a loud
    /// ingress error, not a per-entry sort). Duplicates
    /// the replacement creates against a fallback entry
    /// collapse to the primary, like parse-time duplicates.
    pub fn with_primary(&self, primary: &str) -> Self {
        let mut entries = vec![primary.to_string()];
        for entry in &self.entries[1..] {
            if !entries.iter().any(|seen| seen == entry) {
                entries.push(entry.clone());
            }
        }
        Self { entries }
    }

    /// Canonical marker form (JSON array) carried in the
    /// internal `_vibe_models` body field: part of the cache
    /// key (a different fallback list is a different routing
    /// request), stripped before any upstream send.
    pub fn canonical(&self) -> String {
        serde_json::Value::Array(
            self.entries
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
        )
        .to_string()
    }

    /// Parse a canonical marker back. `None` on anything the
    /// ingress parser would not have produced (the marker is
    /// server-set; a malformed one is inert, like the other
    /// internal markers).
    pub fn parse_canonical(marker: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(marker).ok()?;
        let body = serde_json::json!({ "models": value });
        Self::parse_body_field(&body).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(body: Value) -> Result<Option<ModelList>, String> {
        ModelList::parse_body_field(&body)
    }

    #[test]
    fn absent_and_null_are_none() {
        assert_eq!(parse(json!({"model": "a/m"})).unwrap(), None);
        assert_eq!(
            parse(json!({"model": "a/m", "models": null})).unwrap(),
            None
        );
    }

    #[test]
    fn parses_trims_and_collapses_duplicates_to_first() {
        let list = parse(json!({"models": [" a/m ", "b/n", "a/m", "c/o", "b/n"]}))
            .unwrap()
            .unwrap();
        assert_eq!(list.entries(), ["a/m", "b/n", "c/o"]);
        assert_eq!(list.primary(), "a/m");
    }

    #[test]
    fn model_must_equal_primary_when_both_sent() {
        assert!(parse(json!({"model": "a/m", "models": ["a/m", "b/n"]}))
            .unwrap()
            .is_some());
        // Only `models`: primary is the requested model.
        assert!(parse(json!({"models": ["a/m"]})).unwrap().is_some());
        // Empty/null `model` defers to the list.
        assert!(parse(json!({"model": "", "models": ["a/m"]}))
            .unwrap()
            .is_some());
        assert!(parse(json!({"model": null, "models": ["a/m"]}))
            .unwrap()
            .is_some());
        let err = parse(json!({"model": "b/n", "models": ["a/m", "b/n"]})).unwrap_err();
        assert!(err.contains("models[0]"), "{err}");
        // Wrong-typed `model` beside a list is loud, not
        // silently overridden by the list.
        assert!(parse(json!({"model": 3, "models": ["a/m"]})).is_err());
    }

    #[test]
    fn model_whitespace_matches_trimmed_primary() {
        // Wave 49 audit: entries are trimmed, so a `model`
        // spelling the same primary with surrounding
        // whitespace must not read as a different primary.
        assert!(parse(json!({"model": " a/m ", "models": ["a/m", "b/n"]}))
            .unwrap()
            .is_some());
        assert!(parse(json!({"model": " b/n ", "models": ["a/m", "b/n"]})).is_err());
    }

    #[test]
    fn malformed_lists_are_loud() {
        for bad in [
            json!({"models": "a/m"}),
            json!({"models": []}),
            json!({"models": [3]}),
            json!({"models": [""]}),
            json!({"models": ["  "]}),
            json!({"models": ["a/m", null]}),
            json!({"models": ["a\u{7}/m"]}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        let over: Vec<String> = (0..=MAX_MODEL_LIST_ENTRIES)
            .map(|i| format!("p{i}/m"))
            .collect();
        assert!(parse(json!({"models": over})).is_err());
        let at_cap: Vec<String> = (0..MAX_MODEL_LIST_ENTRIES)
            .map(|i| format!("p{i}/m"))
            .collect();
        assert!(parse(json!({"models": at_cap})).unwrap().is_some());
        let long = "x".repeat(MAX_MODEL_LIST_ENTRY_BYTES + 1);
        assert!(parse(json!({"models": [long]})).is_err());
    }

    #[test]
    fn anthropic_fallbacks_parse_behind_primary() {
        // Wave 67 batch B: `model` + `fallbacks` is exactly
        // the `models[]` list [model, ...fallbacks], trimmed
        // and deduplicated to first occurrence.
        let list = ModelList::parse_anthropic_fallbacks(&json!({
            "model": " a/m ",
            "fallbacks": [{"model": "b/n"}, {"model": " a/m "}, {"model": "c/o"}, {"model": "b/n"}],
        }));
        // Four entries exceed the OpenRouter cap of three,
        // duplicates included: the cap judges what was sent.
        assert!(list.is_err(), "{list:?}");
        let list = ModelList::parse_anthropic_fallbacks(&json!({
            "model": " a/m ",
            "fallbacks": [{"model": "b/n"}, {"model": " a/m "}, {"model": "c/o"}],
        }))
        .unwrap()
        .unwrap();
        assert_eq!(list.entries(), ["a/m", "b/n", "c/o"]);
        assert_eq!(list.primary(), "a/m");
        // The same ranking spelled `models[]` is the same
        // list (same canonical cache marker).
        let spelled = parse(json!({"models": ["a/m", "b/n", "c/o"]}))
            .unwrap()
            .unwrap();
        assert_eq!(list.canonical(), spelled.canonical());
    }

    #[test]
    fn anthropic_fallbacks_unset_spellings_are_none() {
        for body in [
            json!({"model": "a/m"}),
            json!({"model": "a/m", "fallbacks": null}),
            json!({"model": "a/m", "fallbacks": []}),
            // Unset beside `models` is no conflict; the
            // caller parses `models[]` as before.
            json!({"models": ["a/m"], "fallbacks": []}),
            json!({"models": ["a/m"], "fallbacks": null}),
        ] {
            assert_eq!(
                ModelList::parse_anthropic_fallbacks(&body).unwrap(),
                None,
                "{body}"
            );
        }
    }

    #[test]
    fn anthropic_fallbacks_malformed_are_loud() {
        for bad in [
            json!({"model": "a/m", "fallbacks": "b/n"}),
            json!({"model": "a/m", "fallbacks": ["b/n"]}),
            json!({"model": "a/m", "fallbacks": [{}]}),
            json!({"model": "a/m", "fallbacks": [{"model": 3}]}),
            json!({"model": "a/m", "fallbacks": [{"model": "  "}]}),
            json!({"model": "a/m", "fallbacks": [{"model": "b\u{7}/n"}]}),
            // Only `model` may ride a fallback entry.
            json!({"model": "a/m", "fallbacks": [{"model": "b/n", "provider": {}}]}),
            // Two rankings never merge.
            json!({"model": "a/m", "models": ["a/m"], "fallbacks": [{"model": "b/n"}]}),
            // Fallbacks rank behind a primary; they do not
            // name one.
            json!({"fallbacks": [{"model": "b/n"}]}),
            json!({"model": "", "fallbacks": [{"model": "b/n"}]}),
            json!({"model": null, "fallbacks": [{"model": "b/n"}]}),
            json!({"model": 3, "fallbacks": [{"model": "b/n"}]}),
        ] {
            assert!(ModelList::parse_anthropic_fallbacks(&bad).is_err(), "{bad}");
        }
        let long = "x".repeat(MAX_MODEL_LIST_ENTRY_BYTES + 1);
        assert!(ModelList::parse_anthropic_fallbacks(
            &json!({"model": "a/m", "fallbacks": [{"model": long}]})
        )
        .is_err());
        // At the cap parses.
        assert!(ModelList::parse_anthropic_fallbacks(&json!({
            "model": "a/m",
            "fallbacks": [{"model": "b/n"}, {"model": "c/o"}, {"model": "d/p"}],
        }))
        .unwrap()
        .is_some());
    }

    #[test]
    fn with_primary_swaps_suffixed_primary_for_base() {
        // Wave 66 batch B: ingress replaces a `:nitro` /
        // `:floor` primary with its base before the marker
        // is injected; fallbacks ride untouched, and a
        // fallback duplicating the base collapses into the
        // primary like a parse-time duplicate.
        let list = parse(json!({"models": ["combo:nitro", "b/n", "c/o"]}))
            .unwrap()
            .unwrap();
        assert_eq!(
            list.with_primary("combo").entries(),
            ["combo", "b/n", "c/o"]
        );
        let dup = parse(json!({"models": ["combo:floor", "combo", "b/n"]}))
            .unwrap()
            .unwrap();
        assert_eq!(dup.with_primary("combo").entries(), ["combo", "b/n"]);
    }

    #[test]
    fn canonical_round_trip_and_distinct_lists_distinct_markers() {
        let list = parse(json!({"models": ["a/m", "b/n"]})).unwrap().unwrap();
        assert_eq!(
            ModelList::parse_canonical(&list.canonical()),
            Some(list.clone())
        );
        let reordered = parse(json!({"models": ["b/n", "a/m"]})).unwrap().unwrap();
        assert_ne!(list.canonical(), reordered.canonical());
        // A marker the ingress parser would not produce is
        // inert.
        assert_eq!(ModelList::parse_canonical("[]"), None);
        assert_eq!(ModelList::parse_canonical("not json"), None);
        assert_eq!(ModelList::parse_canonical("\"a/m\""), None);
    }

    #[test]
    fn fallbacks_unknown_key_and_mismatch_echoes_are_capped() {
        // Wave 77 batch B: a `fallbacks[i]` unknown key and
        // the `model` / `models[0]` mismatch pair were
        // echoed whole into the error body.
        let long_key = "k".repeat(500);
        let mut entry = json!({"model": "b/n"});
        entry[&long_key] = json!(1);
        let err =
            ModelList::parse_anthropic_fallbacks(&json!({"model": "a/m", "fallbacks": [entry]}))
                .unwrap_err();
        assert!(err.contains("fallbacks[0]"), "{err}");
        assert!(err.contains('…'), "ellipsis marker: {err}");
        assert!(
            err.chars().count() < 300,
            "bounded: {} chars",
            err.chars().count()
        );

        let long_model = "m".repeat(500);
        let err = parse(json!({"model": long_model, "models": ["a/m"]})).unwrap_err();
        assert!(err.contains("models[0]"), "{err}");
        assert!(err.contains('…'), "ellipsis marker: {err}");
        assert!(
            err.chars().count() < 300,
            "bounded: {} chars",
            err.chars().count()
        );
    }
}
