//! Same-model auto-combos: grouping one model served by many providers.
//!
//! Generation is a pure function over the registry's served entries so
//! it can be tested without a registry and re-run on every registry
//! change (config reload, catalog sync, discovery, runtime edit).
//!
//! Rules:
//!   * One combo per canonical identity (see
//!     [`vibe_router_core::canonical_model_identity`]) served by **≥2
//!     distinct providers**. Singletons and same-provider duplicates
//!     stay plain models — a combo exists to fail over *across*
//!     providers, whose limits are what actually differ.
//!   * One `others` combo for identity-unclear **free** entries
//!     (id is just `free`, generic, …) when any exist. Identity-unclear
//!     paid/unknown entries are not grouped: guessing wrong about a
//!     paid model costs money, and an ungrouped model stays directly
//!     addressable either way.
//!   * The combo name is the canonical identity itself
//!     (`deepseek-chat`, `qwen-3-32b`). A name that collides with a
//!     config/runtime combo, an alias, a provider id, or a reserved
//!     name (`daily-free`, `free`) is **skipped, never shadowed** —
//!     config wins, and the skip is returned for logging.
//!   * Member ordering, best first: known-free, then unknown-free,
//!     then known-paid; stated tier (strong → weak, unknown last);
//!     stated quality score (higher first, unknown last); measured
//!     success rate (higher first, ≥5 total samples) and p50 latency
//!     (lower first, ≥5 success samples — the same evidence floors
//!     the latency ordering and assignment ranking use; below them
//!     the figures are anecdote and the member ranks as unmeasured);
//!     finally the qualified id, so the order is fully deterministic.

use std::collections::{BTreeMap, HashMap, HashSet};

use vibe_router_core::{Combo, MeasuredStats, ModelSpec, QualityTier};

/// Name of the identity-unclear free-entries combo.
pub const OTHERS_COMBO: &str = "others";

/// One served entry considered for grouping.
#[derive(Debug, Clone)]
pub struct AutoMember {
    /// `provider/model` id a client sends.
    pub qualified: String,
    pub provider: String,
    /// Canonical identity, `None` when unclear.
    pub identity: Option<String>,
    /// Effective free state (stated price wins over the free flag).
    pub free: Option<bool>,
    pub tier: Option<QualityTier>,
    pub score_milli: Option<u32>,
}

impl AutoMember {
    pub fn from_spec(provider: &str, spec: &ModelSpec) -> Self {
        Self {
            qualified: format!("{provider}/{}", spec.id),
            provider: provider.to_string(),
            identity: vibe_router_core::canonical_model_identity(
                provider,
                &spec.id,
                spec.name.as_deref(),
            ),
            free: spec.effective_free(),
            tier: spec.quality.as_ref().and_then(|q| q.tier),
            score_milli: spec.quality.as_ref().and_then(|q| q.score_milli),
        }
    }
}

/// Generate auto-combos from served entries. `reserved` holds every
/// name generation must not take (config/runtime combos, aliases,
/// provider ids, reserved names). Returns the combos (sorted by name)
/// and the names skipped on collision (sorted).
pub fn generate_auto_combos(
    members: &[AutoMember],
    reserved: &HashSet<String>,
    measured: &HashMap<String, MeasuredStats>,
) -> (Vec<Combo>, Vec<String>) {
    let mut groups: BTreeMap<&str, Vec<&AutoMember>> = BTreeMap::new();
    let mut others: Vec<&AutoMember> = Vec::new();
    for member in members {
        match &member.identity {
            Some(identity) => groups.entry(identity.as_str()).or_default().push(member),
            None if member.free == Some(true) => others.push(member),
            None => {}
        }
    }

    let mut combos = Vec::new();
    let mut skipped = Vec::new();
    for (identity, group) in groups {
        let providers: HashSet<&str> = group.iter().map(|m| m.provider.as_str()).collect();
        if providers.len() < 2 {
            continue;
        }
        if reserved.contains(identity) {
            skipped.push(identity.to_string());
            continue;
        }
        combos.push(Combo {
            name: identity.to_string(),
            description: Some(format!(
                "Auto-generated same-model combo: {identity} across {} providers",
                providers.len()
            )),
            models: ordered_ids(group, measured),
            strategy: Default::default(),
        });
    }
    if !others.is_empty() {
        if reserved.contains(OTHERS_COMBO) {
            skipped.push(OTHERS_COMBO.to_string());
        } else {
            combos.push(Combo {
                name: OTHERS_COMBO.to_string(),
                description: Some(
                    "Auto-generated combo: free entries whose model identity is unclear"
                        .to_string(),
                ),
                models: ordered_ids(others, measured),
                strategy: Default::default(),
            });
        }
    }
    combos.sort_by(|a, b| a.name.cmp(&b.name));
    skipped.sort();
    (combos, skipped)
}

/// Member ids in failover order (see module docs).
fn ordered_ids(
    mut group: Vec<&AutoMember>,
    measured: &HashMap<String, MeasuredStats>,
) -> Vec<String> {
    group.sort_by(|a, b| member_order(a, b, measured));
    group.iter().map(|m| m.qualified.clone()).collect()
}

fn member_order(
    a: &AutoMember,
    b: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn free_rank(free: Option<bool>) -> u8 {
        match free {
            Some(true) => 0,
            None => 1,
            Some(false) => 2,
        }
    }
    fn tier_rank(tier: Option<QualityTier>) -> u8 {
        // Strong first; unknown after every known tier.
        tier.map_or(3, |t| 2 - t.rank())
    }
    free_rank(a.free)
        .cmp(&free_rank(b.free))
        .then_with(|| tier_rank(a.tier).cmp(&tier_rank(b.tier)))
        .then_with(|| match (a.score_milli, b.score_milli) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| {
            let (ma, mb) = (measured.get(&a.qualified), measured.get(&b.qualified));
            // Evidence floors, mirroring the driver/assignment:
            // success rate needs ≥5 total samples, the p50 (over
            // successes only) needs ≥5 success samples. One lucky
            // sample must not outrank a proven member.
            const MIN_SAMPLES: u64 = 5;
            let rate = |m: Option<&MeasuredStats>| {
                m.filter(|s| s.samples >= MIN_SAMPLES)
                    .map(|s| s.success_rate)
            };
            let p50 = |m: Option<&MeasuredStats>| {
                m.filter(|s| s.success_samples >= MIN_SAMPLES)
                    .and_then(|s| s.latency_p50_ms)
            };
            let desc = |x: Option<f64>, y: Option<f64>| match (x, y) {
                (Some(x), Some(y)) => y.total_cmp(&x),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            let asc = |x: Option<u64>, y: Option<u64>| match (x, y) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            desc(rate(ma), rate(mb)).then_with(|| asc(p50(ma), p50(mb)))
        })
        .then_with(|| a.qualified.cmp(&b.qualified))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(provider: &str, model: &str) -> AutoMember {
        let spec = ModelSpec {
            id: model.into(),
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
        AutoMember::from_spec(provider, &spec)
    }

    fn free_member(provider: &str, model: &str) -> AutoMember {
        let mut m = member(provider, model);
        m.free = Some(true);
        m
    }

    #[test]
    fn groups_same_model_across_providers() {
        let members = vec![
            member("openrouter", "deepseek/deepseek-chat"),
            member("deepseek", "deepseek-chat"),
            member("groq", "qwen3-32b"),
            member("openrouter", "qwen/qwen3-32b:free"),
            member("openai", "gpt-4o"), // singleton: no combo
        ];
        let (combos, skipped) = generate_auto_combos(&members, &HashSet::new(), &HashMap::new());
        assert!(skipped.is_empty());
        let names: Vec<_> = combos.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["deepseek-chat", "qwen-3-32b"]);
        let deepseek = &combos[0];
        assert_eq!(
            deepseek.models,
            vec![
                "deepseek/deepseek-chat",
                "openrouter/deepseek/deepseek-chat"
            ],
            "deterministic tiebreak by qualified id"
        );
    }

    #[test]
    fn same_provider_duplicates_do_not_group() {
        let members = vec![
            member("openrouter", "deepseek/deepseek-chat"),
            member("openrouter", "deepseek-chat"),
        ];
        let (combos, _) = generate_auto_combos(&members, &HashSet::new(), &HashMap::new());
        assert!(combos.is_empty(), "failover needs ≥2 providers");
    }

    #[test]
    fn others_bucket_collects_unclear_free_only() {
        let members = vec![
            free_member("openrouter", "free"),
            free_member("radar-x", "model"),
            member("openrouter", "vendor/plain"), // unclear, not known-free
            free_member("groq", "llama-3.1-8b-instant"), // clear identity, singleton
        ];
        let (combos, _) = generate_auto_combos(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(combos.len(), 1);
        assert_eq!(combos[0].name, "others");
        assert_eq!(combos[0].models, vec!["openrouter/free", "radar-x/model"]);
    }

    #[test]
    fn collision_with_reserved_name_skips_and_reports() {
        let members = vec![
            member("openrouter", "deepseek/deepseek-chat"),
            member("deepseek", "deepseek-chat"),
            free_member("openrouter", "free"),
        ];
        let reserved: HashSet<String> = ["deepseek-chat".into(), "others".into()].into();
        let (combos, skipped) = generate_auto_combos(&members, &reserved, &HashMap::new());
        assert!(combos.is_empty(), "config wins; nothing shadowed");
        assert_eq!(skipped, vec!["deepseek-chat", "others"]);
    }

    #[test]
    fn ordering_free_then_tier_then_score_then_measured() {
        let mut paid_strong = member("a", "deepseek-chat");
        paid_strong.free = Some(false);
        paid_strong.tier = Some(QualityTier::Strong);
        let mut free_weak = free_member("b", "deepseek-chat");
        free_weak.tier = Some(QualityTier::Weak);
        let free_unknown = free_member("c", "deepseek-chat");
        let mut free_strong_low_score = free_member("d", "deepseek-chat");
        free_strong_low_score.tier = Some(QualityTier::Strong);
        free_strong_low_score.score_milli = Some(500);
        let mut free_strong_high_score = free_member("e", "deepseek-chat");
        free_strong_high_score.tier = Some(QualityTier::Strong);
        free_strong_high_score.score_milli = Some(900);
        let members = vec![
            paid_strong,
            free_weak,
            free_unknown,
            free_strong_low_score,
            free_strong_high_score,
        ];
        let (combos, _) = generate_auto_combos(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(
            combos[0].models,
            vec![
                "e/deepseek-chat", // free, strong, score 900
                "d/deepseek-chat", // free, strong, score 500
                "b/deepseek-chat", // free, weak
                "c/deepseek-chat", // free, tier unknown (after known)
                "a/deepseek-chat", // known-paid last despite strong
            ]
        );

        // Measured stats break ties among otherwise-equal members:
        // higher success rate first, then lower latency; unsampled
        // members after sampled ones.
        let members = vec![
            free_member("a", "deepseek-chat"),
            free_member("b", "deepseek-chat"),
            free_member("c", "deepseek-chat"),
            free_member("d", "deepseek-chat"),
        ];
        let measured: HashMap<String, MeasuredStats> = [
            (
                "a/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(100),
                    samples: 10,
                    success_samples: 10,
                },
            ),
            (
                "b/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.99,
                    latency_p50_ms: Some(900),
                    samples: 10,
                    success_samples: 10,
                },
            ),
            (
                "c/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(50),
                    samples: 10,
                    success_samples: 10,
                },
            ),
        ]
        .into();
        let (combos, _) = generate_auto_combos(&members, &HashSet::new(), &measured);
        assert_eq!(
            combos[0].models,
            vec![
                "b/deepseek-chat", // best success rate
                "c/deepseek-chat", // same rate as a, faster
                "a/deepseek-chat",
                "d/deepseek-chat", // no samples
            ]
        );
    }

    #[test]
    fn measured_ordering_requires_evidence_floors() {
        // a: one lucky sample (rate 1.0, p50 10) — anecdote.
        // b: proven (10 samples, rate 0.9, p50 500).
        // c: rate proven (10 samples, 0.9) but p50 rests on 1
        //    success — latency is anecdote, rate is evidence.
        // d: no samples.
        // Rate evidence first (b, c tie at 0.9; b's proven p50
        // beats c's unproven one), then unmeasured a, d by id.
        // The old 1-sample floor ordered a first.
        let members = vec![
            free_member("a", "deepseek-chat"),
            free_member("b", "deepseek-chat"),
            free_member("c", "deepseek-chat"),
            free_member("d", "deepseek-chat"),
        ];
        let measured: HashMap<String, MeasuredStats> = [
            (
                "a/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 1.0,
                    latency_p50_ms: Some(10),
                    samples: 1,
                    success_samples: 1,
                },
            ),
            (
                "b/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(500),
                    samples: 10,
                    success_samples: 9,
                },
            ),
            (
                "c/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(10),
                    samples: 10,
                    success_samples: 1,
                },
            ),
        ]
        .into();
        let (combos, _) = generate_auto_combos(&members, &HashSet::new(), &measured);
        assert_eq!(
            combos[0].models,
            vec![
                "b/deepseek-chat",
                "c/deepseek-chat",
                "a/deepseek-chat",
                "d/deepseek-chat",
            ]
        );
    }
}
