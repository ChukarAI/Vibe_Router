//! Named fallback chains.

use crate::Candidate;

/// The generated `auto` model: every declared concrete model,
/// ordered free-first (see `vibe-router-providers::auto`). The name
/// is reserved — no new provider, combo, or alias may take it, and
/// generation yields to a pre-existing owner of the name.
pub const AUTO_MODEL: &str = "auto";

/// The five generated auto models, in documentation order:
/// `auto` (free-first), `auto/coding` (tool-capable, strong
/// first), `auto/fast` (lowest latency first), `auto/cheap`
/// (known-free / lowest stated price first), and `auto/tiered`
/// (subscription providers first, then priced, then
/// unknown/unpriced-paid, known-free last — a cost ladder that
/// spends the already-paid subscription before metered money
/// and keeps free models as the last resort). All five are
/// reserved combo-member names: a combo member must be a
/// concrete `provider/model`, never one of these generated
/// chains.
pub const AUTO_MODELS: [&str; 5] = [
    "auto",
    "auto/coding",
    "auto/fast",
    "auto/cheap",
    "auto/tiered",
];

/// True when `name` is one of the five generated auto models.
pub fn is_auto_model(name: &str) -> bool {
    AUTO_MODELS.contains(&name)
}

/// Provider ids no registration path may mint: `auto` (the
/// generated auto models' namespace) and `combo` / `alias`,
/// the `owned_by` values virtual combo/alias entries carry in
/// the model list. A real provider with either id would be
/// indistinguishable from a virtual entry wherever surfaces
/// filter on `owned_by` (metrics, assignment, connect-model
/// choice), hiding its models. Combo and alias *names* are
/// unaffected — only provider ids are reserved.
pub const RESERVED_PROVIDER_IDS: [&str; 3] = [AUTO_MODEL, "combo", "alias"];

/// True when `id` is a [`RESERVED_PROVIDER_IDS`] entry.
pub fn is_reserved_provider_id(id: &str) -> bool {
    RESERVED_PROVIDER_IDS.contains(&id)
}

/// A user-defined ordered list of models.
///
/// Requesting the combo name walks the list: try each candidate, move to the
/// next on any fallback-eligible error. This is the whole value proposition —
/// a cost ladder such as `subscription -> cheap -> free` expressed as data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Combo {
    /// Name a client sends as the `model` field.
    pub name: String,
    /// Human-readable description.
    pub description: Option<String>,
    /// Candidates in priority order; first is preferred.
    pub models: Vec<String>,
    /// Which selection strategy this combo uses.
    pub strategy: ComboStrategy,
}

/// Default sticky batch for a round-robin combo that does not
/// state `sticky_limit`: three consecutive successes on one
/// member before rotation advances to the next.
pub const DEFAULT_STICKY_LIMIT: u32 = 3;

/// How a combo orders its candidates per request.
///
/// The enum is exhaustive on purpose so adding a strategy is a
/// compile-driven audit of every selection site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComboStrategy {
    /// Try in declared order, move on on a fallback-eligible
    /// error. The default; the declared order is a priority
    /// ladder (first is preferred).
    #[default]
    Fallback,
    /// Rotate the starting member across requests so load
    /// spreads over the members instead of always landing on
    /// the first. `sticky_limit` is the batch size: the
    /// current member keeps serving until it has recorded
    /// that many consecutive successes, then rotation
    /// advances to the next member (wrapping). `1` rotates
    /// per successful request. Failures never consume the
    /// batch: a failed member fails over to the next eligible
    /// member exactly as in fallback, and the member that
    /// actually serves becomes the current one. Rotation
    /// state is in-memory only (see the routing crate's
    /// rotation store); a restart starts again at the first
    /// declared member.
    RoundRobin { sticky_limit: u32 },
    // Reserved, deliberately unimplemented:
    //   Fusion { judge: Option<String> }
}

impl ComboStrategy {
    /// Stable wire/config name (`"fallback"` / `"round_robin"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "fallback",
            Self::RoundRobin { .. } => "round_robin",
        }
    }

    /// The sticky batch size when this is a round-robin combo.
    pub fn sticky_limit(self) -> Option<u32> {
        match self {
            Self::Fallback => None,
            Self::RoundRobin { sticky_limit } => Some(sticky_limit),
        }
    }

    /// Parse the operator-stated strategy fields (config
    /// `strategy` / `sticky_limit`, runtime-combo API fields of
    /// the same names). Absent strategy is fallback; absent
    /// `sticky_limit` under round-robin is
    /// [`DEFAULT_STICKY_LIMIT`]. Everything else is loud: an
    /// unknown strategy name, a `sticky_limit` of 0, and a
    /// `sticky_limit` stated without round-robin (a typo'd
    /// strategy must not silently drop the batch size, and a
    /// batch size on a fallback combo states an intent the
    /// router would silently ignore) are all errors naming
    /// the fix. Both `round_robin` and `round-robin`
    /// spellings parse, matching `key_strategy`.
    pub fn parse(strategy: Option<&str>, sticky_limit: Option<u32>) -> Result<Self, String> {
        match strategy {
            None | Some("fallback") => {
                if sticky_limit.is_some() {
                    return Err(
                        "`sticky_limit` only applies with `strategy = \"round_robin\"`; \
                         set the strategy or drop `sticky_limit`"
                            .to_string(),
                    );
                }
                Ok(Self::Fallback)
            }
            Some("round_robin" | "round-robin") => {
                let sticky_limit = sticky_limit.unwrap_or(DEFAULT_STICKY_LIMIT);
                if sticky_limit == 0 {
                    return Err(
                        "`sticky_limit` must be at least 1 (1 rotates per successful \
                         request)"
                            .to_string(),
                    );
                }
                Ok(Self::RoundRobin { sticky_limit })
            }
            Some(other) => Err(format!(
                "unknown combo strategy `{other}` (expected `fallback` or `round_robin`)"
            )),
        }
    }
}

impl Combo {
    pub fn new(name: impl Into<String>, models: Vec<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            models,
            strategy: ComboStrategy::Fallback,
        }
    }

    /// Expand the combo into candidates, preserving order.
    /// Every candidate carries the combo's strategy, so the
    /// routing core can recognise a round-robin chain from
    /// the candidates alone.
    pub fn candidates(&self) -> Vec<Candidate> {
        self.models
            .iter()
            .enumerate()
            .map(|(i, m)| {
                Candidate::combo(&self.name, m)
                    .with_index(i)
                    .with_strategy(self.strategy)
            })
            .collect()
    }
}

impl std::fmt::Display for Combo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} -> [{}]", self.name, self.models.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategy_parse_defaults_and_spellings() {
        assert_eq!(
            ComboStrategy::parse(None, None),
            Ok(ComboStrategy::Fallback)
        );
        assert_eq!(
            ComboStrategy::parse(Some("fallback"), None),
            Ok(ComboStrategy::Fallback)
        );
        // Absent sticky_limit under round-robin is the
        // documented default batch of 3; both spellings parse.
        assert_eq!(
            ComboStrategy::parse(Some("round_robin"), None),
            Ok(ComboStrategy::RoundRobin { sticky_limit: 3 })
        );
        assert_eq!(
            ComboStrategy::parse(Some("round-robin"), Some(1)),
            Ok(ComboStrategy::RoundRobin { sticky_limit: 1 })
        );
        assert_eq!(ComboStrategy::Fallback.as_str(), "fallback");
        assert_eq!(
            ComboStrategy::RoundRobin { sticky_limit: 2 }.as_str(),
            "round_robin"
        );
        assert_eq!(ComboStrategy::Fallback.sticky_limit(), None);
        assert_eq!(
            ComboStrategy::RoundRobin { sticky_limit: 2 }.sticky_limit(),
            Some(2)
        );
    }

    #[test]
    fn strategy_parse_rejects_loudly() {
        // Unknown name, zero batch, and a batch size without
        // round-robin are all errors — none may silently
        // become fallback.
        let err = ComboStrategy::parse(Some("weighted"), None).unwrap_err();
        assert!(err.contains("unknown combo strategy `weighted`"), "{err}");
        let err = ComboStrategy::parse(Some("round_robin"), Some(0)).unwrap_err();
        assert!(err.contains("at least 1"), "{err}");
        for strategy in [None, Some("fallback")] {
            let err = ComboStrategy::parse(strategy, Some(3)).unwrap_err();
            assert!(err.contains("only applies"), "{err}");
        }
    }

    #[test]
    fn candidates_carry_strategy_and_index() {
        let combo = Combo {
            name: "spread".into(),
            description: None,
            models: vec!["a/x".into(), "b/y".into()],
            strategy: ComboStrategy::RoundRobin { sticky_limit: 2 },
        };
        let cands = combo.candidates();
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].index, 0);
        assert_eq!(cands[1].index, 1);
        assert!(cands
            .iter()
            .all(|c| c.strategy == ComboStrategy::RoundRobin { sticky_limit: 2 }));
        assert!(cands.iter().all(|c| c.combo.as_deref() == Some("spread")));
    }
}
