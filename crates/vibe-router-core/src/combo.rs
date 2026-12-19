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

/// How a combo orders its candidates per request.
///
/// v0.1 ships [`ComboStrategy::Fallback`] only. Others are reserved extension
/// points: the enum is exhaustive on purpose so adding one is a compile-driven
/// audit of every selection site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComboStrategy {
    /// Try in order, move on on a fallback-eligible error. The default.
    #[default]
    Fallback,
    // Reserved, deliberately unimplemented in v0.1:
    //   RoundRobin { sticky: u32 }
    //   Fusion { judge: Option<String> }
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
    pub fn candidates(&self) -> Vec<Candidate> {
        self.models
            .iter()
            .map(|m| Candidate::combo(&self.name, m))
            .collect()
    }
}

impl std::fmt::Display for Combo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} -> [{}]", self.name, self.models.join(", "))
    }
}
