//! Per-request provider preference (wave 45 batch B).
//!
//! OpenRouter-compatible `provider: {order, only, ignore,
//! allow_fallbacks}`: clients already send this object, and a
//! gateway that silently ignores it routes where the client
//! explicitly said not to. The preference can only narrow or
//! reorder the candidate chain the router already resolved —
//! it never widens past the data-policy gate, the price
//! ceiling, guardrails, or client-key model access, because
//! the driver applies it after those hard gates.
//!
//! Semantics (the documented OpenRouter subset):
//! - `order`: try these providers first, in this order;
//!   unlisted providers follow in chain order.
//! - `only`: allowlist — no other provider may serve.
//! - `ignore`: denylist — these providers never serve.
//! - `allow_fallbacks: false`: never leave the `order` list
//!   (or the `only` list when no order is given).
//!
//! Fail-loud discipline: malformed shapes, contradictory
//! lists, unsupported `provider.*` keys, and `only`/`order`
//! slugs matching no eligible candidate are errors naming
//! the problem — never silently dropped. `ignore` of an
//! unknown slug is harmless (it never serves anyway).
//! `provider.max_price` is the price ceiling's field, parsed
//! separately; it is the one other supported key.

use serde_json::Value;

/// Bounds on client-supplied preference lists.
pub const MAX_PREFERENCE_SLUGS: usize = 64;
pub const MAX_PREFERENCE_SLUG_BYTES: usize = 128;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderPreference {
    pub order: Vec<String>,
    pub only: Vec<String>,
    pub ignore: Vec<String>,
    pub allow_fallbacks: Option<bool>,
}

impl ProviderPreference {
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
            && self.only.is_empty()
            && self.ignore.is_empty()
            && self.allow_fallbacks.is_none()
    }

    /// Parse the `provider` object of a request body. `Ok(None)`
    /// when absent or carrying only `max_price`. Errors name
    /// the offending field.
    pub fn parse_body_field(body: &Value) -> Result<Option<Self>, String> {
        let Some(provider) = body.get("provider") else {
            return Ok(None);
        };
        let Some(obj) = provider.as_object() else {
            return Err("`provider` must be an object".to_string());
        };
        let mut pref = Self::default();
        for (key, value) in obj {
            match key.as_str() {
                "max_price" => {}
                "order" => pref.order = parse_slugs("provider.order", value)?,
                "only" => pref.only = parse_slugs("provider.only", value)?,
                "ignore" => pref.ignore = parse_slugs("provider.ignore", value)?,
                "allow_fallbacks" => {
                    if !value.is_null() {
                        pref.allow_fallbacks = Some(value.as_bool().ok_or_else(|| {
                            "`provider.allow_fallbacks` must be a boolean".to_string()
                        })?);
                    }
                }
                other => {
                    return Err(format!(
                        "`provider.{other}` is not supported (supported: order, only, \
                         ignore, allow_fallbacks, max_price)"
                    ));
                }
            }
        }
        pref.validate()?;
        Ok((!pref.is_empty()).then_some(pref))
    }

    fn validate(&self) -> Result<(), String> {
        for slug in &self.ignore {
            if self.only.contains(slug) || self.order.contains(slug) {
                return Err(format!(
                    "`provider.ignore` contradicts `provider.only`/`provider.order` \
                     for provider `{slug}`"
                ));
            }
        }
        if self.allow_fallbacks == Some(false) && self.order.is_empty() && self.only.is_empty() {
            return Err(
                "`provider.allow_fallbacks: false` requires `provider.order` or \
                 `provider.only`"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Canonical marker form (JSON) carried in the internal
    /// `_vibe_provider_pref` body field: part of the cache key,
    /// stripped before any upstream send.
    pub fn canonical(&self) -> String {
        serde_json::json!({
            "order": self.order,
            "only": self.only,
            "ignore": self.ignore,
            "allow_fallbacks": self.allow_fallbacks,
        })
        .to_string()
    }

    pub fn parse_canonical(marker: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(marker).ok()?;
        let body = serde_json::json!({ "provider": value });
        Self::parse_body_field(&body).ok().flatten()
    }

    /// Apply to a candidate list, judging each item by its
    /// provider slug. Returns `(kept, skipped)`; kept is
    /// reordered per `order`. Errors when an `only`/`order`
    /// slug matches no candidate, or nothing remains.
    pub fn apply<T>(
        &self,
        items: Vec<T>,
        slug_of: impl for<'a> Fn(&'a T) -> &'a str,
    ) -> Result<(Vec<T>, Vec<T>), String> {
        for slug in self.only.iter().chain(&self.order) {
            if !items.iter().any(|item| slug_of(item) == slug) {
                return Err(format!(
                    "no eligible candidate from provider `{slug}` named in \
                     `provider.only`/`provider.order`"
                ));
            }
        }
        let restrict: Option<&[String]> = if !self.only.is_empty() {
            Some(&self.only)
        } else if self.allow_fallbacks == Some(false) {
            Some(&self.order)
        } else {
            None
        };
        let mut kept: Vec<T> = Vec::new();
        let mut skipped: Vec<T> = Vec::new();
        for item in items {
            let slug = slug_of(&item);
            let allowed = !self.ignore.iter().any(|s| s == slug)
                && restrict.is_none_or(|list| list.iter().any(|s| s == slug));
            if allowed {
                kept.push(item);
            } else {
                skipped.push(item);
            }
        }
        if kept.is_empty() {
            return Err("provider preference excludes every eligible candidate".to_string());
        }
        if !self.order.is_empty() {
            // Stable: listed providers first by order index,
            // unlisted after in chain order.
            kept.sort_by_key(|item| {
                self.order
                    .iter()
                    .position(|s| s == slug_of(item))
                    .unwrap_or(usize::MAX)
            });
        }
        Ok((kept, skipped))
    }
}

fn parse_slugs(field: &str, value: &Value) -> Result<Vec<String>, String> {
    let Some(array) = value.as_array() else {
        return Err(format!("`{field}` must be an array of provider slugs"));
    };
    if array.len() > MAX_PREFERENCE_SLUGS {
        return Err(format!(
            "`{field}` lists more than {MAX_PREFERENCE_SLUGS} providers"
        ));
    }
    let mut slugs: Vec<String> = Vec::new();
    for entry in array {
        let Some(raw) = entry.as_str() else {
            return Err(format!("`{field}` entries must be strings"));
        };
        let slug = raw.trim();
        if slug.is_empty()
            || slug.len() > MAX_PREFERENCE_SLUG_BYTES
            || slug
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '/')
        {
            return Err(format!("`{field}` entry `{raw}` is not a provider slug"));
        }
        if !slugs.iter().any(|s| s == slug) {
            slugs.push(slug.to_string());
        }
    }
    Ok(slugs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pref(body: Value) -> ProviderPreference {
        ProviderPreference::parse_body_field(&body)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn parse_subset_and_reject_unsupported() {
        let p = pref(
            json!({"provider": {"order": ["b", "a"], "allow_fallbacks": false,
            "max_price": {"prompt": 1}}}),
        );
        assert_eq!(p.order, ["b", "a"]);
        assert_eq!(p.allow_fallbacks, Some(false));
        assert!(ProviderPreference::parse_body_field(&json!({}))
            .unwrap()
            .is_none());
        assert!(ProviderPreference::parse_body_field(
            &json!({"provider": {"max_price": {"prompt": 1}}})
        )
        .unwrap()
        .is_none());
        for bad in [
            json!({"provider": {"sort": "price"}}),
            json!({"provider": {"order": "a"}}),
            json!({"provider": {"only": ["a"], "ignore": ["a"]}}),
            json!({"provider": {"allow_fallbacks": false}}),
            json!({"provider": {"only": ["a/b"]}}),
            json!({"provider": "a"}),
        ] {
            assert!(ProviderPreference::parse_body_field(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn canonical_round_trip() {
        let p = pref(json!({"provider": {"only": ["a"], "ignore": ["x"]}}));
        assert_eq!(ProviderPreference::parse_canonical(&p.canonical()), Some(p));
    }

    #[test]
    fn apply_order_only_ignore_and_no_fallbacks() {
        let items: Vec<String> = ["a/m", "b/m", "c/m", "b/n"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        #[allow(clippy::ptr_arg)]
        fn slug(s: &String) -> &str {
            s.split('/').next().unwrap()
        }
        let p = pref(json!({"provider": {"order": ["c", "b"]}}));
        let (kept, skipped) = p.apply(items.clone(), slug).unwrap();
        assert_eq!(kept, ["c/m", "b/m", "b/n", "a/m"].map(String::from));
        assert!(skipped.is_empty());

        let p = pref(json!({"provider": {"only": ["b"], "ignore": ["zz"]}}));
        let (kept, skipped) = p.apply(items.clone(), slug).unwrap();
        assert_eq!(kept, ["b/m", "b/n"].map(String::from));
        assert_eq!(skipped, ["a/m", "c/m"].map(String::from));

        let p = pref(json!({"provider": {"order": ["c"], "allow_fallbacks": false}}));
        let (kept, _) = p.apply(items.clone(), slug).unwrap();
        assert_eq!(kept, ["c/m"].map(String::from));

        let p = pref(json!({"provider": {"only": ["nope"]}}));
        assert!(p.apply(items.clone(), slug).unwrap_err().contains("nope"));
        let p = pref(json!({"provider": {"ignore": ["a", "b", "c"]}}));
        assert!(p.apply(items, slug).is_err());
    }
}
