//! Model identity and static metadata.

/// Stated per-million-token price, in micro-dollars.
///
/// This is an advertised fact, not an estimate: it is present only when a
/// config/catalog/storage declaration or an explicitly persisted rate says
/// so. `None` at the use site means "price unknown", never "free".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceMicros {
    /// Micro-dollars per 1M prompt tokens.
    pub prompt: u64,
    /// Micro-dollars per 1M completion tokens.
    pub completion: u64,
}

impl PriceMicros {
    /// True only when both sides are explicitly priced at zero.
    pub fn is_zero(&self) -> bool {
        self.prompt == 0 && self.completion == 0
    }
}

/// Stated quality tier of a model, as declared by a catalog/config
/// source (Vibe Radar benchmark/coding signals, operator declaration).
///
/// This is evidence, not inference: the router never derives a tier
/// from parameter counts or name heuristics. Absence (`None` at the
/// use site) means "no source has stated a tier", and ordering treats
/// unknown as after every known tier.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum QualityTier {
    Weak,
    Standard,
    Strong,
}

impl QualityTier {
    /// Parse a stated tier string, case-insensitively. Unknown values
    /// are `None` (fail-closed: never advertise a tier the router
    /// cannot order).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "weak" => Some(Self::Weak),
            "standard" => Some(Self::Standard),
            "strong" => Some(Self::Strong),
            _ => None,
        }
    }

    /// Wire name (`weak` / `standard` / `strong`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Weak => "weak",
            Self::Standard => "standard",
            Self::Strong => "strong",
        }
    }

    /// Ordering rank: higher is stronger.
    pub fn rank(&self) -> u8 {
        match self {
            Self::Weak => 0,
            Self::Standard => 1,
            Self::Strong => 2,
        }
    }
}

/// A stated quality signal: tier and/or numeric score, with the source
/// that stated it. Every field is optional and independently absent;
/// a signal with all fields absent is not constructed (callers store
/// `None` instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualitySignal {
    pub tier: Option<QualityTier>,
    /// Numeric score in thousandths, 0..=1000 (wire: `quality_score`
    /// as a 0.0..=1.0 float). Integer storage keeps `ModelSpec: Eq`
    /// and ordering exact.
    pub score_milli: Option<u32>,
    /// Who stated this (`benchmark:<name>`, `radar`, `config`, …),
    /// verbatim from the feed when present.
    pub source: Option<String>,
}

impl QualitySignal {
    /// Build from stated parts, clamping the score into range.
    /// Returns `None` when nothing was actually stated.
    pub fn stated(
        tier: Option<QualityTier>,
        score: Option<f64>,
        source: Option<String>,
    ) -> Option<Self> {
        let score_milli = score
            .filter(|s| s.is_finite())
            .map(|s| (s.clamp(0.0, 1.0) * 1000.0).round() as u32);
        if tier.is_none() && score_milli.is_none() {
            return None;
        }
        Some(Self {
            tier,
            score_milli,
            source: source.filter(|s| !s.trim().is_empty()),
        })
    }

    /// Score as the wire float (0.0..=1.0), when stated.
    pub fn score(&self) -> Option<f64> {
        self.score_milli.map(|m| f64::from(m) / 1000.0)
    }
}

/// Latency/reliability figures stated by a catalog source (Vibe
/// Radar probe measurements), as opposed to the router's own
/// measured trailing-24h aggregates.
///
/// This is reported evidence, not a local measurement: it is
/// advertised only when the router has no measured samples of its
/// own, and local measurement always wins. Every field is optional
/// and independently absent; a value with all fields absent is not
/// constructed (callers store `None` instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatedLatency {
    /// Stated median latency in milliseconds. A feed that states
    /// only a single probe latency (`latency_ms`) is carried here
    /// as its stated latency estimate.
    pub p50_ms: Option<u64>,
    /// Stated success fraction in thousandths, 0..=1000 (wire:
    /// `success_rate` as a 0.0..=1.0 float). Integer storage keeps
    /// `ModelSpec: Eq` exact, mirroring [`QualitySignal`].
    pub success_rate_milli: Option<u32>,
    /// Samples behind the stated figures, when the source says.
    pub samples: Option<u64>,
}

impl StatedLatency {
    /// Build from stated parts, fail-closed: an out-of-range or
    /// non-finite success rate is dropped (never clamped into a
    /// perfection claim), and a stated sample count of zero means
    /// the figures rest on no evidence, so nothing is stated.
    /// Returns `None` when nothing usable was stated.
    pub fn stated(
        p50_ms: Option<u64>,
        success_rate: Option<f64>,
        samples: Option<u64>,
    ) -> Option<Self> {
        if samples == Some(0) {
            return None;
        }
        let success_rate_milli = success_rate
            .filter(|r| r.is_finite() && (0.0..=1.0).contains(r))
            .map(|r| (r * 1000.0).round() as u32);
        if p50_ms.is_none() && success_rate_milli.is_none() && samples.is_none() {
            return None;
        }
        Some(Self {
            p50_ms,
            success_rate_milli,
            samples,
        })
    }

    /// Success rate as the wire float (0.0..=1.0), when stated.
    pub fn success_rate(&self) -> Option<f64> {
        self.success_rate_milli.map(|m| f64::from(m) / 1000.0)
    }
}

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
    /// Whether the model accepts tool/function calls, when a source states
    /// it. `None` is unknown; absence from [`Self::capabilities`] alone is
    /// also unknown, because older declarations never recorded a negative.
    pub supports_tools: Option<bool>,
    /// Whether the model accepts image input, when a source states it.
    /// Same tri-state discipline as [`Self::supports_tools`]: `None` is
    /// unknown, and only an explicit `Some(false)` is positive evidence
    /// of absence — the capability filter never skips an unknown.
    pub supports_vision: Option<bool>,
    /// Whether a source explicitly states the model is free/keyless.
    /// `None` is unknown. A `:free` id suffix is deliberately not promoted
    /// to this field: identity text is not a pricing statement.
    pub free: Option<bool>,
    /// Stated per-million-token price, when known.
    pub price_micros: Option<PriceMicros>,
    /// Stated quality signal (tier/score/source), when a catalog or
    /// config declaration provides one. Never derived from the id.
    pub quality: Option<QualitySignal>,
    /// Latency/reliability figures stated by a catalog source.
    /// Advertised only until the router measures its own samples;
    /// never merged field-by-field with measured aggregates.
    pub stated_latency: Option<StatedLatency>,
}

impl ModelSpec {
    /// Effective tool support: an explicit tri-state declaration wins;
    /// otherwise a recorded [`Capability::Tools`] is positive evidence.
    /// No evidence remains `None`, not `Some(false)`.
    pub fn effective_supports_tools(&self) -> Option<bool> {
        self.supports_tools.or_else(|| {
            self.capabilities
                .contains(&Capability::Tools)
                .then_some(true)
        })
    }

    /// Effective vision support: an explicit tri-state declaration wins;
    /// otherwise a recorded [`Capability::Vision`] is positive evidence.
    /// No evidence remains `None`, not `Some(false)`.
    pub fn effective_supports_vision(&self) -> Option<bool> {
        self.supports_vision.or_else(|| {
            self.capabilities
                .contains(&Capability::Vision)
                .then_some(true)
        })
    }

    /// Effective free/paid state. A known price is the most concrete
    /// statement and therefore wins over a separate free flag if sources
    /// conflict; with no known price, only an explicit free statement is
    /// advertised.
    pub fn effective_free(&self) -> Option<bool> {
        self.price_micros.map(|p| p.is_zero()).or(self.free)
    }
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
    Tools,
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
    fn price_micros_denies_unknown_fields() {
        // A typo'd key used to be silently dropped, pricing the
        // model from the remaining field alone.
        assert!(serde_json::from_value::<PriceMicros>(serde_json::json!({
            "prompt": 1, "completion": 2, "promt": 3
        }))
        .is_err());
        assert!(serde_json::from_value::<PriceMicros>(serde_json::json!({
            "prompt": 1, "completion": 2
        }))
        .is_ok());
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
    fn effective_metadata_never_guesses() {
        let mut spec = ModelSpec {
            id: "vendor/model:free".into(),
            name: None,
            context: None,
            max_output: None,
            capabilities: Vec::new(),
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free: None,
            price_micros: None,
            quality: None,
            stated_latency: None,
        };
        // A `:free` suffix and missing capability are not evidence.
        assert_eq!(spec.effective_supports_tools(), None);
        assert_eq!(spec.effective_supports_vision(), None);
        assert_eq!(spec.effective_free(), None);

        spec.capabilities.push(Capability::Vision);
        assert_eq!(spec.effective_supports_vision(), Some(true));
        spec.supports_vision = Some(false);
        assert_eq!(
            spec.effective_supports_vision(),
            Some(false),
            "explicit stated negative wins over the capability list"
        );
        spec.supports_vision = None;
        spec.capabilities.clear();

        spec.capabilities.push(Capability::Tools);
        assert_eq!(spec.effective_supports_tools(), Some(true));
        spec.supports_tools = Some(false);
        assert_eq!(spec.effective_supports_tools(), Some(false));

        spec.free = Some(true);
        spec.price_micros = Some(PriceMicros {
            prompt: 1,
            completion: 0,
        });
        assert_eq!(spec.effective_free(), Some(false), "known price wins");
        spec.price_micros = Some(PriceMicros {
            prompt: 0,
            completion: 0,
        });
        assert_eq!(spec.effective_free(), Some(true));
    }

    #[test]
    fn stated_latency_is_fail_closed() {
        assert_eq!(StatedLatency::stated(None, None, None), None);
        // Zero samples: figures rest on no evidence, nothing stated.
        assert_eq!(StatedLatency::stated(Some(120), Some(0.9), Some(0)), None);
        // Out-of-range success rate is dropped, never clamped to 1.0.
        let s = StatedLatency::stated(Some(120), Some(1.5), Some(40)).unwrap();
        assert_eq!(s.p50_ms, Some(120));
        assert_eq!(s.success_rate(), None);
        assert_eq!(s.samples, Some(40));
        let s = StatedLatency::stated(None, Some(0.975), None).unwrap();
        assert_eq!(s.success_rate(), Some(0.975));
    }

    #[test]
    fn rank_follows_the_ladder() {
        assert_eq!(effort_rank("minimal"), Some(0));
        assert_eq!(effort_rank("xhigh"), Some(4));
        assert_eq!(effort_rank("auto"), None);
    }
}
