//! Model identity and static metadata.

/// A model as declared by a provider in configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    /// Model id as sent to the upstream (`anthropic/claude-sonnet-4`).
    pub id: String,
    /// Human-readable name for the UI.
    pub name: Option<String>,
    /// Maximum context window in tokens, if known.
    pub context: Option<u32>,
    /// Maximum output tokens, if known.
    pub max_output: Option<u32>,
    /// Input modalities the model accepts. Absent means "unknown" — the
    /// request is allowed through and the upstream decides.
    pub capabilities: Vec<Capability>,
    /// Reasoning-effort levels the model accepts as an explicit
    /// `reasoning_effort` request field, drawn from [`EFFORT_LADDER`].
    /// `None` means "unknown" — the router passes `reasoning_effort`
    /// through untouched. `Some(vec![])` means "known to accept none" —
    /// the router strips the field before forwarding. Any other `Some`
    /// is the supported subset, in ladder order.
    pub effort_levels: Option<Vec<String>>,
}

/// The reasoning-effort ladder, lowest to highest. These are the only
/// values a capability declaration may name; anything else is not a
/// level the router understands and is dropped fail-closed by
/// [`sanitize_effort_levels`].
pub const EFFORT_LADDER: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// Position of `level` on [`EFFORT_LADDER`], or `None` when it is not a
/// known level.
pub fn effort_rank(level: &str) -> Option<usize> {
    EFFORT_LADDER.iter().position(|&l| l == level)
}

/// Normalize a declared effort-level list: drop unknown values
/// (fail-closed — never claim a level the router cannot order), dedupe,
/// and sort into ladder order.
pub fn sanitize_effort_levels(levels: &[String]) -> Vec<String> {
    let mut ranks: Vec<usize> = levels
        .iter()
        .filter_map(|l| effort_rank(l))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    ranks.sort_unstable();
    ranks
        .iter()
        .map(|&r| EFFORT_LADDER[r].to_string())
        .collect()
}

/// A capability a model may advertise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    Vision,
    AudioInput,
    VideoInput,
    Pdf,
}

/// A resolved model: a [`ModelSpec`] bound to the provider that serves it.
///
/// This is the "fully-qualified name" of something a request can target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub provider: String,
    pub id: String,
    pub spec: ModelSpec,
}

impl Model {
    pub fn new(provider: &str, spec: &ModelSpec) -> Self {
        Self {
            provider: provider.to_string(),
            id: spec.id.clone(),
            spec: spec.clone(),
        }
    }

    /// The `provider/model` string a client uses to address this model.
    pub fn qualified(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

impl std::fmt::Display for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.qualified())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sanitize_sorts_into_ladder_order_and_dedupes() {
        assert_eq!(
            sanitize_effort_levels(&levels(&["high", "low", "high", "minimal"])),
            levels(&["minimal", "low", "high"])
        );
    }

    #[test]
    fn sanitize_drops_unknown_levels_fail_closed() {
        assert_eq!(
            sanitize_effort_levels(&levels(&["turbo", "medium", "ultra"])),
            levels(&["medium"])
        );
        assert!(sanitize_effort_levels(&levels(&["turbo"])).is_empty());
        assert!(sanitize_effort_levels(&[]).is_empty());
    }

    #[test]
    fn rank_follows_the_ladder() {
        assert_eq!(effort_rank("minimal"), Some(0));
        assert_eq!(effort_rank("xhigh"), Some(4));
        assert_eq!(effort_rank("auto"), None);
    }
}
