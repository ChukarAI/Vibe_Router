//! Generated combos: same-model grouping plus the five `auto`
//! models.
//!
//! Generation is a pure function over the registry's served entries so
//! it can be tested without a registry and re-run on every registry
//! change (config reload, catalog sync, discovery, runtime edit).
//!
//! Same-model rules:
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
//!     name (`daily-free`, `free`, the five auto models) is
//!     **skipped, never shadowed** — config wins, and the skip is
//!     returned for logging.
//!   * Member ordering, best first: known-free, then unknown-free,
//!     then known-paid; stated tier (strong → weak, unknown last);
//!     stated quality score (higher first, unknown last); measured
//!     success rate (higher first, ≥5 total samples) and p50 latency
//!     (lower first, ≥5 success samples — the same evidence floors
//!     the latency ordering and assignment ranking use; below them
//!     the figures are anecdote and the member ranks as unmeasured);
//!     finally the qualified id, so the order is fully deterministic.
//!
//! The five auto models ([`vibe_router_core::AUTO_MODELS`]) are
//! generated alongside, gated by the same `server.auto_combos`
//! switch and stored in the same lowest-precedence layer:
//!   * Members are **every declared concrete `provider/model`**
//!     that can serve chat — a model whose stated capabilities
//!     are non-empty and side-only (embeddings/TTS/…) is
//!     excluded, unknown capabilities stay — deduplicated by
//!     qualified id, capped at
//!     [`AUTO_MODEL_MEMBER_CAP`] after ordering. Passthrough /
//!     model-list-less providers contribute nothing — there is no
//!     declared model to name. With no declared models at all, the
//!     four are omitted entirely rather than advertised empty.
//!   * `auto` reuses the same-model member ordering above
//!     (free-first, then tier/score/measured).
//!   * `auto/coding`: tool support class (known-capable, unknown,
//!     known-incapable), stated tier (strong → weak, unknown last),
//!     stated score, measured success rate, measured p50.
//!   * `auto/fast`: known-bad members last (measured success rate
//!     below 0.5 on ≥5 total samples — the driver's latency-ordering
//!     definition), then measured p50, then stated p50, then
//!     unknown latency; stated tier breaks latency-class ties in
//!     standard → weak → strong order (unknown last): a fast model
//!     for chat-shaped work should not be the weakest thing served,
//!     and strong models are the slow ones by construction.
//!   * `auto/cheap`: known-free (including an explicitly zero
//!     stated price) first, then stated price ascending, then
//!     unknown price, then known-paid-but-unpriced last — unknown
//!     after known, but a model *known* to cost money with no
//!     stated price cannot claim to be cheap.
//!   * `auto/tiered`: a cost ladder in four classes —
//!     subscription providers first (operator-declared
//!     `billing = "subscription"` only, never inferred; their
//!     stated price is ignored for ordering because the
//!     subscription is already paid), then known-priced models
//!     by stated price ascending, then known-paid-unpriced and
//!     unknown together, then known-free last, best first.
//!     Free models are the last resort here, not the first:
//!     the ladder spends sunk subscription, then metered
//!     money, and only then falls back to free tiers. The cap
//!     is class-aware: up to [`TIERED_FREE_RESERVE`] slots are
//!     reserved for the best known-free members so a long
//!     priced/unknown list cannot cap the free fallback out
//!     of the chain entirely.
//!   * `server.auto_free_only` (default off) is the one
//!     deliberate exception to demote-never-drop: every
//!     generated chain (same-model, `others`, the five) keeps
//!     only members that cannot meter-bill — known-free plus
//!     operator-declared subscription providers. Known-paid
//!     and unknown-price members are dropped (unknown is not
//!     free), groups left under two providers and an
//!     all-ineligible auto set are omitted, and each generated
//!     description states the filter and the excluded count.
//!     Direct `provider/model` requests and config/runtime
//!     combos are untouched.
//!   * An operator price ceiling
//!     (`strategy.max_price_*_per_mtok`, default absent)
//!     filters generated chains the same way: members over
//!     the ceiling and members with unknown price are
//!     excluded (known-free and subscription members are
//!     unmetered and stay), and each description states the
//!     excluded count. A per-request ceiling tightening is
//!     not generation's business; the driver gate handles it
//!     per request.
//!   * An operator data-policy requirement
//!     (`[strategy.data_policy]`, default absent) filters
//!     generated chains the same way: members whose provider
//!     declaration does not satisfy it — unknown included —
//!     are excluded, and each description states the excluded
//!     count. A per-request `x-vibe-data-policy` tightening
//!     is not generation's business; the driver gate handles
//!     it per request.
//!   * Every ordering **demotes, never drops** (the cap aside):
//!     unknown metadata ranks after known metadata, evidence floors
//!     are ≥5 samples (measured success/total, measured p50/success,
//!     stated p50 when a sample count is stated), and the qualified
//!     id is the final tiebreak, so each order is deterministic.
//!   * Generation yields to an existing owner of each name: a
//!     file/runtime combo or alias named `auto` (or a stored
//!     `auto/coding` etc.) suppresses that one generated model, and
//!     a provider whose id is `auto` suppresses all five — the
//!     slash variants would otherwise shadow that provider's own
//!     `coding`/`fast`/`cheap`/`tiered` models in resolution. New
//!     providers/combos/aliases named `auto` are rejected at their
//!     write boundaries, so an owner can only be pre-existing data.

use std::collections::{BTreeMap, HashMap, HashSet};

use vibe_router_core::{
    Capability, Combo, MeasuredStats, ModelSpec, PriceMicros, QualityTier, StatedLatency,
    StatedOffer, AUTO_MODEL, AUTO_MODELS,
};

/// Member cap for each generated auto model. The chain is a
/// failover list, not a catalog: past 64 candidates a request has
/// long since exhausted its budget, and every extra member is
/// advertised on `/v1/models` and walked on total failure. The cap
/// is stated in each generated combo's description.
pub const AUTO_MODEL_MEMBER_CAP: usize = 64;

/// Slots `auto/tiered` reserves for the best known-free members
/// inside [`AUTO_MODEL_MEMBER_CAP`]: the free class sorts last,
/// so a plain truncate would cap it out whenever 64+
/// subscription/priced/unknown members exist, deleting the
/// ladder's last resort. 56 + 8 stays within the cap.
pub const TIERED_FREE_RESERVE: usize = 8;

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
    /// Effective tool support (explicit declaration, else a recorded
    /// tools capability; `None` is unknown, never guessed).
    pub supports_tools: Option<bool>,
    /// Stated per-million-token price, when known.
    pub price_micros: Option<PriceMicros>,
    /// Explicitly persisted operator rate for this member,
    /// filled by the registry at generation time (not by
    /// `from_spec`, which knows no storage): the operator
    /// price-ceiling floor judges declared + persisted.
    pub persisted_rate: Option<vibe_router_core::PersistedRate>,
    /// Catalog-stated latency figures, when known.
    pub stated_latency: Option<StatedLatency>,
    /// The provider is operator-declared `billing =
    /// "subscription"` (flat, already paid). Only `auto/tiered`
    /// reads this; every other ordering ignores it.
    pub subscription: bool,
    /// Stated capabilities (positive evidence only; empty =
    /// unknown). A member whose stated capabilities are
    /// non-empty and side-only (embeddings/rerank/TTS/…)
    /// cannot serve chat and is excluded from every
    /// generated chain (wave 31 M3).
    pub capabilities: Vec<Capability>,
    /// Operator-declared data policy of the member's provider
    /// (`None` = unknown). Only generation under an operator
    /// `[strategy.data_policy]` requirement reads this.
    pub data_policy: Option<std::sync::Arc<vibe_router_core::DataPolicy>>,
    /// Stated offer (wave 94 batch E). A one-time credit
    /// member is never unmetered for `auto_free_only`,
    /// whatever free/subscription claim sits beside the
    /// grant; normal auto routing still includes it.
    pub stated_offer: Option<StatedOffer>,
}

impl AutoMember {
    pub fn from_spec(provider: &str, subscription: bool, spec: &ModelSpec) -> Self {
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
            supports_tools: spec.effective_supports_tools(),
            price_micros: spec.effective_price_micros(),
            persisted_rate: None,
            stated_latency: spec.stated_latency,
            subscription,
            capabilities: spec.capabilities.clone(),
            data_policy: None,
            stated_offer: spec.stated_offer.clone(),
        }
    }

    /// Can this member serve chat, as far as stated evidence
    /// goes? Unknown (no stated capabilities) stays — absence
    /// is not a negative. Stated capabilities that are all
    /// side-endpoint variants (embeddings, rerank,
    /// moderations, audio speech/transcriptions, image
    /// generations) with no chat-adjacent capability (tools,
    /// vision, audio/video input, pdf) mark a side-only
    /// model: routing chat to it can only fail or bill a
    /// wrong-shaped call.
    fn is_one_time_credit(&self) -> bool {
        self.stated_offer
            .as_ref()
            .is_some_and(StatedOffer::is_one_time_credit)
    }

    fn offer_blocks_known_free(&self) -> bool {
        self.stated_offer
            .as_ref()
            .is_some_and(StatedOffer::blocks_known_free)
    }

    fn chat_capable(&self) -> bool {
        self.capabilities.is_empty()
            || self.capabilities.iter().any(|cap| {
                matches!(
                    cap,
                    Capability::Tools
                        | Capability::Vision
                        | Capability::AudioInput
                        | Capability::VideoInput
                        | Capability::Pdf
                )
            })
    }
}

/// Can this member meter-bill the operator? Known-free members
/// and operator-declared subscription providers (flat, already
/// paid) cannot; known-paid and unknown-price members can —
/// unknown is not free. The `server.auto_free_only` filter
/// keeps only the first kind in generated chains.
fn unmetered(member: &AutoMember) -> bool {
    // A nonzero persisted operator rate meter-bills even a
    // stated-free / subscription member (wave 42 audit).
    // A one-time credit grant is finite (wave 94 batch E):
    // never unmetered, regardless of operator free or
    // subscription claims beside it.
    !member.offer_blocks_known_free()
        && (effective_free(member) == Some(true) || member.subscription)
        && !member.persisted_rate.is_some_and(|rate| rate.is_nonzero())
}

/// The price ordering judges (wave 83 batch B): the judged
/// price of declared + persisted operator rate, exactly as
/// the price ceiling and `provider.sort: "price"` judge it.
/// Ordering by the declared price alone ranked a
/// stated-free member with a nonzero persisted rate as
/// free, and a declared-cheap member with a dear persisted
/// rate as cheap, while charging priced both at the
/// persisted rate.
fn judged_price(member: &AutoMember) -> Option<PriceMicros> {
    // An all-zero persisted rate beside a one-time grant
    // states the grant window, not recurring free.
    let persisted = member
        .persisted_rate
        .filter(|rate| !(member.offer_blocks_known_free() && !rate.is_nonzero()));
    vibe_router_core::judged_price(member.price_micros, persisted)
        .filter(|price| !(member.offer_blocks_known_free() && price.is_zero()))
}

/// Effective free state under the judged price (wave 83
/// batch B), mirroring `Candidate::with_persisted_rate`: a
/// nonzero persisted operator rate is known-paid whatever
/// the free flag says; otherwise a judged price states
/// free/paid by its zero-ness (a persisted zero rate is
/// known-free); with no judged price the declared
/// effective-free state stands.
fn effective_free(member: &AutoMember) -> Option<bool> {
    if member.is_one_time_credit() {
        return Some(false);
    }
    if member.persisted_rate.is_some_and(|rate| rate.is_nonzero()) {
        return Some(false);
    }
    let free = judged_price(member)
        .map(|price| price.is_zero())
        .or(member.free);
    // Unrecognized offer vocabulary (wave 95 batch C)
    // demotes a known-free reading to unknown.
    if free == Some(true) && member.offer_blocks_known_free() {
        return None;
    }
    free
}

/// Description suffix stating the free-only filter, so a chain
/// that silently shrank says why on `/v1/models`.
const FREE_ONLY_NOTE: &str =
    "; free-only filter on (known-free + operator-declared subscription members only)";

/// Description suffix stating the data-policy filter and how
/// many of `total` declared models it excluded, so a chain
/// that silently shrank says why on `/v1/models`. Empty when
/// no requirement is set.
fn data_policy_note(
    requirement: &vibe_router_core::DataPolicyRequirement,
    excluded: usize,
    total: usize,
) -> String {
    if requirement.is_empty() {
        String::new()
    } else {
        format!(
            "; data-policy requirement on (operator-declared declarations only); \
             {excluded} of {total} declared models excluded as ineligible/unknown"
        )
    }
}

/// Description suffix stating the price-ceiling filter and
/// how many of `total` declared models it excluded, so a
/// chain that silently shrank says why on `/v1/models`.
/// Empty when no operator ceiling is set. The count is this
/// filter's own exclusions only — a member also excluded by
/// free-only or the data-policy requirement is counted by
/// each note that excludes it, never charged to a filter
/// that admits it (the wave 40 audit A2 discipline).
fn price_ceiling_note(
    ceiling: &vibe_router_core::PriceCeiling,
    excluded: usize,
    total: usize,
) -> String {
    if ceiling.is_empty() {
        String::new()
    } else {
        format!(
            "; price ceiling on ({}); {excluded} of {total} declared models excluded as over-ceiling/unknown-price",
            ceiling.describe()
        )
    }
}

/// Is this member eligible under the operator price ceiling?
fn ceiling_eligible(ceiling: &vibe_router_core::PriceCeiling, member: &AutoMember) -> bool {
    ceiling
        .check_judged(
            member
                .price_micros
                .filter(|price| !(member.offer_blocks_known_free() && price.is_zero())),
            member
                .persisted_rate
                .filter(|rate| !(member.offer_blocks_known_free() && !rate.is_nonzero())),
            effective_free(member),
            member.subscription && !member.offer_blocks_known_free(),
        )
        .is_ok()
}

/// Generate auto-combos from served entries: the same-model groups,
/// the `others` bucket, and the five auto models. `reserved` holds
/// every name generation must not take (config/runtime combos,
/// aliases, provider ids, reserved names); `provider_ids` is passed
/// separately because a provider id of `auto` suppresses all five
/// auto models, while a combo/alias named `auto` owns only the bare
/// name. `free_only` (`server.auto_free_only`, default off)
/// restricts every generated chain to [`unmetered`] members:
/// known-paid and unknown-price members are dropped, a same-model
/// group left under two providers is omitted, and the five auto
/// models are omitted when nothing eligible is declared.
/// `price_ceiling` (the operator floor, default empty)
/// likewise restricts every generated chain to members at
/// or under it (unknown price excluded, known-free and
/// subscription members kept). Returns the combos (sorted
/// by name) and the names skipped on collision (sorted).
pub fn generate_auto_combos(
    members: &[AutoMember],
    reserved: &HashSet<String>,
    provider_ids: &HashSet<String>,
    measured: &HashMap<String, MeasuredStats>,
    free_only: bool,
    data_policy_requirement: &vibe_router_core::DataPolicyRequirement,
    price_ceiling: &vibe_router_core::PriceCeiling,
) -> (Vec<Combo>, Vec<String>) {
    let policy_eligible = |m: &AutoMember| {
        data_policy_requirement
            .check(m.data_policy.as_deref())
            .is_ok()
    };
    let mut groups: BTreeMap<&str, Vec<&AutoMember>> = BTreeMap::new();
    let mut others: Vec<&AutoMember> = Vec::new();
    for member in members
        .iter()
        .filter(|m| m.chat_capable())
        .filter(|m| !free_only || unmetered(m))
        .filter(|m| policy_eligible(m))
        .filter(|m| ceiling_eligible(price_ceiling, m))
    {
        match &member.identity {
            Some(identity) => groups.entry(identity.as_str()).or_default().push(member),
            None if effective_free(member) == Some(true) => others.push(member),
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
        // The five auto-model names are reserved against same-model
        // generation too: an identity that canonicalizes to `auto`
        // must not mint a second combo under the generated model's
        // name (the auto model below is the one `auto`).
        if reserved.contains(identity) || AUTO_MODELS.contains(&identity) {
            skipped.push(identity.to_string());
            continue;
        }
        combos.push(Combo {
            name: identity.to_string(),
            description: Some(format!(
                "Auto-generated same-model combo: {identity} across {} providers{}{}{}",
                providers.len(),
                if free_only { FREE_ONLY_NOTE } else { "" },
                data_policy_note(
                    data_policy_requirement,
                    members
                        .iter()
                        .filter(|m| m.chat_capable() && m.identity.as_deref() == Some(identity))
                        .filter(|m| !policy_eligible(m))
                        .count(),
                    members
                        .iter()
                        .filter(|m| m.chat_capable() && m.identity.as_deref() == Some(identity))
                        .count(),
                ),
                price_ceiling_note(
                    price_ceiling,
                    members
                        .iter()
                        .filter(|m| m.chat_capable() && m.identity.as_deref() == Some(identity))
                        .filter(|m| !ceiling_eligible(price_ceiling, m))
                        .count(),
                    members
                        .iter()
                        .filter(|m| m.chat_capable() && m.identity.as_deref() == Some(identity))
                        .count(),
                )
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
                description: Some(format!(
                    "Auto-generated combo: free entries whose model identity is unclear{}{}{}",
                    if free_only { FREE_ONLY_NOTE } else { "" },
                    data_policy_note(
                        data_policy_requirement,
                        members
                            .iter()
                            .filter(|m| {
                                m.chat_capable()
                                    && m.identity.is_none()
                                    && effective_free(m) == Some(true)
                            })
                            .filter(|m| !policy_eligible(m))
                            .count(),
                        members
                            .iter()
                            .filter(|m| {
                                m.chat_capable()
                                    && m.identity.is_none()
                                    && effective_free(m) == Some(true)
                            })
                            .count(),
                    ),
                    price_ceiling_note(
                        price_ceiling,
                        members
                            .iter()
                            .filter(|m| {
                                m.chat_capable()
                                    && m.identity.is_none()
                                    && effective_free(m) == Some(true)
                            })
                            .filter(|m| !ceiling_eligible(price_ceiling, m))
                            .count(),
                        members
                            .iter()
                            .filter(|m| {
                                m.chat_capable()
                                    && m.identity.is_none()
                                    && effective_free(m) == Some(true)
                            })
                            .count(),
                    )
                )),
                models: ordered_ids(others, measured),
                strategy: Default::default(),
            });
        }
    }
    generate_auto_models(
        members,
        reserved,
        provider_ids,
        measured,
        free_only,
        data_policy_requirement,
        price_ceiling,
        &mut combos,
        &mut skipped,
    );
    combos.sort_by(|a, b| a.name.cmp(&b.name));
    skipped.sort();
    skipped.dedup();
    (combos, skipped)
}

/// The five auto models over every declared concrete member (see
/// module docs). Appends to `combos`/`skipped`.
#[allow(clippy::too_many_arguments)]
fn generate_auto_models(
    members: &[AutoMember],
    reserved: &HashSet<String>,
    provider_ids: &HashSet<String>,
    measured: &HashMap<String, MeasuredStats>,
    free_only: bool,
    data_policy_requirement: &vibe_router_core::DataPolicyRequirement,
    price_ceiling: &vibe_router_core::PriceCeiling,
    combos: &mut Vec<Combo>,
    skipped: &mut Vec<String>,
) {
    // Dedupe by qualified id: a provider declaring one model twice
    // (stored data from before duplicate validation, an overlay
    // merge) must not charge/contact the same candidate twice in
    // one failover pass. First occurrence wins.
    let mut seen: HashSet<&str> = HashSet::new();
    let all_declared: Vec<&AutoMember> = members
        .iter()
        .filter(|m| m.chat_capable())
        .filter(|m| seen.insert(m.qualified.as_str()))
        .collect();
    let declared: Vec<&AutoMember> = all_declared
        .iter()
        .copied()
        .filter(|m| !free_only || unmetered(m))
        .filter(|m| {
            data_policy_requirement
                .check(m.data_policy.as_deref())
                .is_ok()
        })
        .filter(|m| ceiling_eligible(price_ceiling, m))
        .collect();
    if declared.is_empty() {
        // Nothing (eligible) declared to route to: omit the five
        // rather than advertise empty chains that resolve to a
        // 404. Under free-only this is the fail-closed outcome —
        // never fall back to the paid/unknown pool.
        return;
    }
    let policy_note = data_policy_note(
        data_policy_requirement,
        all_declared
            .iter()
            .filter(|m| {
                data_policy_requirement
                    .check(m.data_policy.as_deref())
                    .is_err()
            })
            .count(),
        all_declared.len(),
    );
    let ceiling_note = price_ceiling_note(
        price_ceiling,
        all_declared
            .iter()
            .filter(|m| !ceiling_eligible(price_ceiling, m))
            .count(),
        all_declared.len(),
    );
    let free_only_note = if free_only {
        // Count only this filter's own exclusions (wave 40
        // audit A2): `all - declared` also charged the
        // data-policy exclusions to free-only, so the two
        // notes summed past the declared total.
        format!(
            "{FREE_ONLY_NOTE}; {} of {} declared models excluded as paid/unknown",
            all_declared.iter().filter(|m| !unmetered(m)).count(),
            all_declared.len()
        )
    } else {
        String::new()
    };
    // A provider named `auto` owns the `auto/…` namespace: the
    // slash variants would shadow its own models in resolution
    // (combo names win over `provider/model`), and bare `auto` is
    // already in `reserved` via the provider ids. Suppress all
    // four; the provider's models stay directly addressable.
    let auto_provider = provider_ids.contains(AUTO_MODEL);
    type MemberOrder =
        fn(&AutoMember, &AutoMember, &HashMap<String, MeasuredStats>) -> std::cmp::Ordering;
    let orderings: [(&str, &str, MemberOrder); 5] = [
        (
            AUTO_MODELS[0],
            "every declared model, known-free first, then stated tier/score and measured reliability",
            member_order,
        ),
        (
            AUTO_MODELS[1],
            "every declared model, known tool-capable first, then stated tier/score and measured reliability",
            coding_order,
        ),
        (
            AUTO_MODELS[2],
            "every declared model, lowest measured TTFT/total/stated latency first, known-unreliable last",
            fast_order,
        ),
        (
            AUTO_MODELS[3],
            "every declared model, known-free first, then lowest stated price",
            cheap_order,
        ),
        (
            AUTO_MODELS[4],
            "every declared model as a cost ladder: subscription providers first (operator-declared billing), then lowest stated price, then unknown/unpriced-paid, known-free last (best first)",
            tiered_order,
        ),
    ];
    for (name, what, order) in orderings {
        if auto_provider || reserved.contains(name) {
            skipped.push(name.to_string());
            continue;
        }
        let mut group = declared.clone();
        group.sort_by(|a, b| order(a, b, measured));
        // `auto/tiered` caps class-aware (free reserve) and
        // states its class counts; the rest truncate plainly.
        let (group, class_counts) = if name == AUTO_MODELS[4] {
            let counts = tiered_class_counts(&declared);
            let kept = tiered_capped(group);
            let kept_counts = tiered_class_counts(&kept);
            let text = format!(
                "; classes kept/declared: subscription {}/{}, priced {}/{}, unknown-or-unpriced-paid {}/{}, known-free {}/{}",
                kept_counts[0], counts[0],
                kept_counts[1], counts[1],
                kept_counts[2], counts[2],
                kept_counts[3], counts[3],
            );
            (kept, text)
        } else {
            group.truncate(AUTO_MODEL_MEMBER_CAP);
            (group, String::new())
        };
        combos.push(Combo {
            name: name.to_string(),
            description: Some(format!(
                "Auto-generated model `{name}`: {what}{class_counts}; failover chain capped at {AUTO_MODEL_MEMBER_CAP} members ({} of {} declared models){free_only_note}{policy_note}{ceiling_note}",
                group.len(),
                declared.len()
            )),
            models: group.iter().map(|m| m.qualified.clone()).collect(),
            strategy: Default::default(),
        });
    }
}

/// Member ids in failover order (see module docs).
fn ordered_ids(
    mut group: Vec<&AutoMember>,
    measured: &HashMap<String, MeasuredStats>,
) -> Vec<String> {
    group.sort_by(|a, b| member_order(a, b, measured));
    group.iter().map(|m| m.qualified.clone()).collect()
}

/// Evidence floor for measured figures, mirroring the driver and
/// assignment ranking: success rate needs ≥5 total samples, the
/// p50 (over successes only) needs ≥5 success samples. Below the
/// floor the figure is anecdote and the member ranks as unmeasured
/// — one lucky sample must not outrank a proven member.
const MIN_SAMPLES: u64 = 5;

fn measured_success_rate(
    member: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> Option<f64> {
    measured
        .get(&member.qualified)
        .filter(|s| s.samples >= MIN_SAMPLES)
        .map(|s| s.success_rate)
}

fn measured_p50(member: &AutoMember, measured: &HashMap<String, MeasuredStats>) -> Option<u64> {
    measured
        .get(&member.qualified)
        .filter(|s| s.success_samples >= MIN_SAMPLES)
        .and_then(|s| s.latency_p50_ms)
}

/// Measured TTFT p50 as ordering evidence (wave 63 batch
/// B): at least [`MIN_SAMPLES`] TTFT samples, mirroring the
/// driver's combo latency ordering.
fn measured_ttft_p50(
    member: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> Option<u64> {
    measured
        .get(&member.qualified)
        .filter(|s| s.ttft_samples >= MIN_SAMPLES)
        .and_then(|s| s.ttft_p50_ms)
}

/// Stated p50 as ordering evidence: a stated sample count below
/// the floor makes the figure anecdote (unknown latency); no
/// stated count means the source stated the figure without its
/// evidence base, which still counts as stated, after measured.
fn stated_p50(member: &AutoMember) -> Option<u64> {
    let stated = member.stated_latency?;
    if stated.samples.is_some_and(|n| n < MIN_SAMPLES) {
        return None;
    }
    stated.p50_ms
}

/// Descending optional key: higher known first, unknown last.
fn desc_f64(x: Option<f64>, y: Option<f64>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (x, y) {
        (Some(x), Some(y)) => y.total_cmp(&x),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Ascending optional key: lower known first, unknown last.
fn asc_u64(x: Option<u64>, y: Option<u64>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (x, y) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Stated tier, strong first; unknown after every known tier.
fn tier_rank(tier: Option<QualityTier>) -> u8 {
    tier.map_or(3, |t| 2 - t.rank())
}

/// Stated score, higher first; unknown last.
fn score_order(a: &AutoMember, b: &AutoMember) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.score_milli, b.score_milli) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Measured success, then measured p50, each unknown-last.
fn measured_order(
    a: &AutoMember,
    b: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    desc_f64(
        measured_success_rate(a, measured),
        measured_success_rate(b, measured),
    )
    .then_with(|| asc_u64(measured_p50(a, measured), measured_p50(b, measured)))
}

/// The same-model / `auto` ordering: known-free, unknown-free,
/// known-paid; tier; score; measured; qualified id.
fn member_order(
    a: &AutoMember,
    b: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    fn free_rank(free: Option<bool>) -> u8 {
        match free {
            Some(true) => 0,
            None => 1,
            Some(false) => 2,
        }
    }
    free_rank(effective_free(a))
        .cmp(&free_rank(effective_free(b)))
        .then_with(|| tier_rank(a.tier).cmp(&tier_rank(b.tier)))
        .then_with(|| score_order(a, b))
        .then_with(|| measured_order(a, b, measured))
        .then_with(|| a.qualified.cmp(&b.qualified))
}

/// The `auto/coding` ordering: tool-support class (known-capable,
/// unknown, known-incapable — demoted, never dropped, because the
/// chain is also the failover of last resort), tier, score,
/// measured, qualified id.
fn coding_order(
    a: &AutoMember,
    b: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    fn tools_rank(tools: Option<bool>) -> u8 {
        match tools {
            Some(true) => 0,
            None => 1,
            Some(false) => 2,
        }
    }
    tools_rank(a.supports_tools)
        .cmp(&tools_rank(b.supports_tools))
        .then_with(|| tier_rank(a.tier).cmp(&tier_rank(b.tier)))
        .then_with(|| score_order(a, b))
        .then_with(|| measured_order(a, b, measured))
        .then_with(|| a.qualified.cmp(&b.qualified))
}

/// The `auto/fast` ordering: known-bad last (measured success
/// below 0.5 on ≥5 total samples — a fast p50 must not promote a
/// candidate that usually fails); then latency class (measured
/// TTFT p50 ascending, measured total p50 ascending,
/// stated-only p50 ascending, unknown latency — wave 63
/// batch B, so a thinking model's long total duration stops
/// penalising it once first-token speed is measured); then
/// tier standard → weak → strong, unknown last; qualified id.
fn fast_order(
    a: &AutoMember,
    b: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    fn known_bad(member: &AutoMember, measured: &HashMap<String, MeasuredStats>) -> u8 {
        u8::from(measured_success_rate(member, measured).is_some_and(|rate| rate < 0.5))
    }
    /// (latency class, p50): measured TTFT evidence first,
    /// then measured total latency, then stated, then
    /// unknown, whatever the figures say — a stated 100 ms
    /// is a claim, a measured 900 ms is a fact about this
    /// deployment, and a measured first token is the speed
    /// a streaming client actually feels.
    fn latency(member: &AutoMember, measured: &HashMap<String, MeasuredStats>) -> (u8, u64) {
        if let Some(p50) = measured_ttft_p50(member, measured) {
            (0, p50)
        } else if let Some(p50) = measured_p50(member, measured) {
            (1, p50)
        } else if let Some(p50) = stated_p50(member) {
            (2, p50)
        } else {
            (3, u64::MAX)
        }
    }
    fn fast_tier_rank(tier: Option<QualityTier>) -> u8 {
        match tier {
            Some(QualityTier::Standard) => 0,
            Some(QualityTier::Weak) => 1,
            Some(QualityTier::Strong) => 2,
            None => 3,
        }
    }
    known_bad(a, measured)
        .cmp(&known_bad(b, measured))
        .then_with(|| latency(a, measured).cmp(&latency(b, measured)))
        .then_with(|| fast_tier_rank(a.tier).cmp(&fast_tier_rank(b.tier)))
        .then_with(|| a.qualified.cmp(&b.qualified))
}

/// The `auto/cheap` ordering: known-free (including an explicitly
/// zero stated price) first; stated price ascending (prompt +
/// completion micros per million, then prompt, then completion);
/// unknown price; known-paid-but-unpriced last; qualified id.
fn cheap_order(
    a: &AutoMember,
    b: &AutoMember,
    _measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    fn cheap_class(member: &AutoMember) -> u8 {
        // Judged price + effective free (wave 83 batch B):
        // a nonzero persisted rate is priced/paid even on a
        // stated-free member, and a persisted zero rate is
        // known-free even with no declared price.
        match (effective_free(member), judged_price(member)) {
            (Some(true), _) => 0,
            // Judged price stated: orderable by it. A
            // unit-only persisted rate lands here too (its
            // judged token price may be zero; the member is
            // known-paid, never free-class).
            (_, Some(_)) => 1,
            (None, None) => 2,
            (Some(false), None) => 3,
        }
    }
    cheap_class(a)
        .cmp(&cheap_class(b))
        .then_with(|| price_key(a).cmp(&price_key(b)))
        .then_with(|| a.qualified.cmp(&b.qualified))
}

/// Stated-price ordering key: total, then prompt, then
/// completion; unpriced last.
fn price_key(member: &AutoMember) -> (u64, u64, u64) {
    judged_price(member).map_or((u64::MAX, u64::MAX, u64::MAX), |p| {
        (
            p.prompt.saturating_add(p.completion),
            p.prompt,
            p.completion,
        )
    })
}

/// The `auto/tiered` class of a member: 0 subscription
/// (operator-declared), 1 known-priced (non-zero stated price —
/// a stated price wins over a free flag, mirroring
/// `effective_free`), 2 known-paid-unpriced or unknown, 3
/// known-free (explicit statement or zero stated price).
fn tiered_class(member: &AutoMember) -> u8 {
    // Judged price + effective free (wave 83 batch B): a
    // nonzero persisted operator rate meter-bills even a
    // subscription / stated-free member, so it classes as
    // priced (its judged price orders it), never as
    // subscription-sunk or known-free; a persisted zero
    // rate is known-free. A subscription member's merely
    // declared price still does not class it priced: the
    // subscription is already paid.
    if member.persisted_rate.is_some_and(|rate| rate.is_nonzero()) {
        1
    } else if member.subscription && !member.offer_blocks_known_free() {
        0
    } else if judged_price(member).is_some_and(|p| p.prompt.saturating_add(p.completion) > 0) {
        1
    } else if effective_free(member) == Some(true) {
        3
    } else {
        2
    }
}

/// Per-class member counts, indexed by [`tiered_class`].
fn tiered_class_counts(members: &[&AutoMember]) -> [usize; 4] {
    let mut counts = [0usize; 4];
    for member in members {
        counts[tiered_class(member) as usize] += 1;
    }
    counts
}

/// The `auto/tiered` ordering: class first (subscription,
/// priced, unknown/unpriced-paid, known-free); inside the
/// priced class, stated price ascending; then stated tier,
/// score, measured reliability, qualified id — best first in
/// every class. A subscription member's stated price never
/// orders it: the subscription is already paid, so price is
/// not its marginal cost.
fn tiered_order(
    a: &AutoMember,
    b: &AutoMember,
    measured: &HashMap<String, MeasuredStats>,
) -> std::cmp::Ordering {
    let (class_a, class_b) = (tiered_class(a), tiered_class(b));
    class_a
        .cmp(&class_b)
        .then_with(|| {
            if class_a == 1 {
                price_key(a).cmp(&price_key(b))
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| tier_rank(a.tier).cmp(&tier_rank(b.tier)))
        .then_with(|| score_order(a, b))
        .then_with(|| measured_order(a, b, measured))
        .then_with(|| a.qualified.cmp(&b.qualified))
}

/// Cap a tiered-sorted group at [`AUTO_MODEL_MEMBER_CAP`],
/// reserving up to [`TIERED_FREE_RESERVE`] slots for the best
/// known-free members (the free class sorts last, so a plain
/// truncate could delete the ladder's last resort). Leftover
/// slots fill with the next free members rather than going
/// unused when the non-free classes are short.
fn tiered_capped(group: Vec<&AutoMember>) -> Vec<&AutoMember> {
    if group.len() <= AUTO_MODEL_MEMBER_CAP {
        return group;
    }
    let free_total = group.iter().filter(|m| tiered_class(m) == 3).count();
    let reserve = TIERED_FREE_RESERVE.min(free_total);
    let non_free_cap = AUTO_MODEL_MEMBER_CAP - reserve;
    let mut kept: Vec<&AutoMember> = Vec::with_capacity(AUTO_MODEL_MEMBER_CAP);
    let mut deferred_free: Vec<&AutoMember> = Vec::new();
    for member in group {
        if tiered_class(member) == 3 {
            deferred_free.push(member);
        } else if kept.len() < non_free_cap {
            kept.push(member);
        }
    }
    // Free members fill every remaining slot: at least the
    // reserve, more when non-free classes came up short.
    let free_slots = AUTO_MODEL_MEMBER_CAP - kept.len();
    kept.extend(deferred_free.into_iter().take(free_slots));
    kept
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
            stated_limits: None,
            stated_offer: None,
        };
        AutoMember::from_spec(provider, false, &spec)
    }

    fn free_member(provider: &str, model: &str) -> AutoMember {
        let mut m = member(provider, model);
        m.free = Some(true);
        m
    }

    fn gen(
        members: &[AutoMember],
        reserved: &HashSet<String>,
        measured: &HashMap<String, MeasuredStats>,
    ) -> (Vec<Combo>, Vec<String>) {
        generate_auto_combos(
            members,
            reserved,
            &HashSet::new(),
            measured,
            false,
            &vibe_router_core::DataPolicyRequirement::default(),
            &vibe_router_core::PriceCeiling::default(),
        )
    }

    fn gen_free_only(members: &[AutoMember]) -> (Vec<Combo>, Vec<String>) {
        generate_auto_combos(
            members,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            true,
            &vibe_router_core::DataPolicyRequirement::default(),
            &vibe_router_core::PriceCeiling::default(),
        )
    }

    fn combo<'a>(combos: &'a [Combo], name: &str) -> &'a Combo {
        combos
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("combo {name} generated: {combos:?}"))
    }

    fn stats(success_rate: f64, p50: Option<u64>, samples: u64, success: u64) -> MeasuredStats {
        MeasuredStats {
            success_rate,
            latency_p50_ms: p50,
            samples,
            success_samples: success,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        }
    }

    #[test]
    fn side_only_models_are_excluded_from_auto_chains() {
        // Wave 31 M3: a model whose stated capabilities are only
        // side endpoints (embeddings/tts/...) cannot serve chat
        // and must not ride the auto failover chains. Unknown
        // (empty) and chat-adjacent (tools) capabilities stay.
        fn capped(
            provider: &str,
            model: &str,
            caps: Vec<vibe_router_core::Capability>,
        ) -> AutoMember {
            let spec = ModelSpec {
                id: model.into(),
                name: None,
                context: None,
                max_output: None,
                capabilities: caps,
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: None,
                price_micros: None,
                quality: None,
                stated_latency: None,
                stated_limits: None,
                stated_offer: None,
            };
            AutoMember::from_spec(provider, false, &spec)
        }
        use vibe_router_core::Capability::*;
        let members = vec![
            member("openai", "gpt-4o"),
            capped("openai", "text-embedding-3", vec![Embeddings]),
            capped("acme", "voice-1", vec![AudioSpeech, AudioTranscriptions]),
            capped("acme", "chat-tools", vec![Tools, Embeddings]),
            capped("acme", "vision-chat", vec![Vision]),
        ];
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        for name in AUTO_MODELS {
            let models = &combo(&combos, name).models;
            assert!(
                !models
                    .iter()
                    .any(|m| m.contains("embedding") || m.contains("voice")),
                "{name} must exclude side-only models: {models:?}"
            );
            assert!(
                models.iter().any(|m| m == "openai/gpt-4o"),
                "{name}: {models:?}"
            );
            assert!(
                models.iter().any(|m| m == "acme/chat-tools"),
                "{name}: {models:?}"
            );
            assert!(
                models.iter().any(|m| m == "acme/vision-chat"),
                "{name}: {models:?}"
            );
        }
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
        let (combos, skipped) = gen(&members, &HashSet::new(), &HashMap::new());
        assert!(skipped.is_empty());
        let names: Vec<_> = combos.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered",
                "deepseek-chat",
                "qwen-3-32b"
            ],
            "the five auto models generate alongside same-model groups"
        );
        // `auto` carries every declared model, singleton included.
        assert_eq!(combo(&combos, "auto").models.len(), 5);
        let deepseek = combo(&combos, "deepseek-chat");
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
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert!(
            combos
                .iter()
                .all(|c| AUTO_MODELS.contains(&c.name.as_str())),
            "no same-model group (failover needs ≥2 providers); only the auto models: {combos:?}"
        );
        assert_eq!(combo(&combos, "auto").models.len(), 2);
    }

    #[test]
    fn others_bucket_collects_unclear_free_only() {
        let members = vec![
            free_member("openrouter", "free"),
            free_member("radar-x", "model"),
            member("openrouter", "vendor/plain"), // unclear, not known-free
            free_member("groq", "llama-3.1-8b-instant"), // clear identity, singleton
        ];
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(combos.len(), 6, "others plus the five auto models");
        assert_eq!(
            combo(&combos, "others").models,
            vec!["openrouter/free", "radar-x/model"]
        );
    }

    #[test]
    fn collision_with_reserved_name_skips_and_reports() {
        let members = vec![
            member("openrouter", "deepseek/deepseek-chat"),
            member("deepseek", "deepseek-chat"),
            free_member("openrouter", "free"),
        ];
        let reserved: HashSet<String> = ["deepseek-chat".into(), "others".into()].into();
        let (combos, skipped) = gen(&members, &reserved, &HashMap::new());
        assert!(
            combos
                .iter()
                .all(|c| AUTO_MODELS.contains(&c.name.as_str())),
            "config wins; only the auto models generate: {combos:?}"
        );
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
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(
            combo(&combos, "auto").models,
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
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            ),
            (
                "b/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.99,
                    latency_p50_ms: Some(900),
                    samples: 10,
                    success_samples: 10,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            ),
            (
                "c/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(50),
                    samples: 10,
                    success_samples: 10,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            ),
        ]
        .into();
        let (combos, _) = gen(&members, &HashSet::new(), &measured);
        assert_eq!(
            combo(&combos, "auto").models,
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
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            ),
            (
                "b/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(500),
                    samples: 10,
                    success_samples: 9,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            ),
            (
                "c/deepseek-chat".into(),
                MeasuredStats {
                    success_rate: 0.9,
                    latency_p50_ms: Some(10),
                    samples: 10,
                    success_samples: 1,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            ),
        ]
        .into();
        let (combos, _) = gen(&members, &HashSet::new(), &measured);
        assert_eq!(
            combo(&combos, "auto").models,
            vec![
                "b/deepseek-chat",
                "c/deepseek-chat",
                "a/deepseek-chat",
                "d/deepseek-chat",
            ]
        );
    }
    #[test]
    fn auto_models_omitted_without_declared_models_and_deduped() {
        let (combos, skipped) = gen(&[], &HashSet::new(), &HashMap::new());
        assert!(combos.is_empty(), "no declared models: no empty chains");
        assert!(skipped.is_empty());

        // The same qualified id declared twice is one member.
        let members = vec![member("a", "x"), member("a", "x"), member("b", "y")];
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        for name in AUTO_MODELS {
            assert_eq!(
                combo(&combos, name).models,
                vec!["a/x", "b/y"],
                "{name} dedupes by qualified id"
            );
            let description = combo(&combos, name).description.as_deref().unwrap();
            assert!(
                description.contains("capped at 64 members (2 of 2 declared models)"),
                "{name} description states the cap: {description}"
            );
        }
    }

    #[test]
    fn auto_models_capped_at_64_after_ordering() {
        // 70 declared models; the known-free one declared last must
        // survive the cap in `auto` (ordering first, then cap).
        let mut members: Vec<AutoMember> =
            (0..69).map(|i| member(&format!("p{i:02}"), "m")).collect();
        members.push(free_member("zz-free", "m"));
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        let auto = combo(&combos, "auto");
        assert_eq!(auto.models.len(), AUTO_MODEL_MEMBER_CAP);
        assert_eq!(auto.models[0], "zz-free/m", "free-first before the cap");
        assert!(
            auto.description
                .as_deref()
                .unwrap()
                .contains("(64 of 70 declared models)"),
            "description states kept/total: {:?}",
            auto.description
        );
    }

    #[test]
    fn auto_coding_orders_tools_then_tier_score_measured() {
        let mut incapable_strong = member("a", "m");
        incapable_strong.supports_tools = Some(false);
        incapable_strong.tier = Some(QualityTier::Strong);
        incapable_strong.score_milli = Some(990);
        let mut unknown_strong = member("b", "m");
        unknown_strong.tier = Some(QualityTier::Strong);
        let mut capable_weak = member("c", "m");
        capable_weak.supports_tools = Some(true);
        capable_weak.tier = Some(QualityTier::Weak);
        let mut capable_strong_low = member("d", "m");
        capable_strong_low.supports_tools = Some(true);
        capable_strong_low.tier = Some(QualityTier::Strong);
        capable_strong_low.score_milli = Some(500);
        let mut capable_strong_high = member("e", "m");
        capable_strong_high.supports_tools = Some(true);
        capable_strong_high.tier = Some(QualityTier::Strong);
        capable_strong_high.score_milli = Some(500);
        let members = vec![
            incapable_strong,
            unknown_strong,
            capable_weak,
            capable_strong_low,
            capable_strong_high,
        ];
        // d/e tie on stated metadata; measured success separates
        // them, and a 1-sample perfect record for c is anecdote
        // (c stays behind both on tier regardless).
        let measured: HashMap<String, MeasuredStats> = [
            ("d/m".into(), stats(0.80, Some(100), 10, 10)),
            ("e/m".into(), stats(0.95, Some(900), 10, 10)),
            ("c/m".into(), stats(1.0, Some(10), 1, 1)),
        ]
        .into();
        let (combos, _) = gen(&members, &HashSet::new(), &measured);
        assert_eq!(
            combo(&combos, "auto/coding").models,
            vec![
                "e/m", // capable, strong, score 500, best measured success
                "d/m", // capable, strong, score 500
                "c/m", // capable, weak
                "b/m", // tools unknown (after known-capable)
                "a/m", // known-incapable last despite strong/990 (demoted, not dropped)
            ]
        );
    }

    #[test]
    fn auto_fast_ttft_class_beats_measured_total() {
        // Wave 63 batch B: b thinks long (total p50 5000) but
        // TTFT p50 50 on 5 samples orders ahead of a's proven
        // total p50 100. c's TTFT 10 on 4 samples is below
        // the floor: total class. d known-bad with fast TTFT
        // stays last.
        let members = vec![
            member("a", "m"),
            member("b", "m"),
            member("c", "m"),
            member("d", "m"),
        ];
        let ttft = |total: u64, ttft: u64, ttft_samples: u64| MeasuredStats {
            ttft_p50_ms: Some(ttft),
            ttft_samples,
            ..stats(1.0, Some(total), 10, 10)
        };
        let measured: HashMap<String, MeasuredStats> = [
            ("a/m".into(), stats(1.0, Some(100), 10, 10)),
            ("b/m".into(), ttft(5000, 50, 5)),
            ("c/m".into(), ttft(60, 10, 4)),
            (
                "d/m".into(),
                MeasuredStats {
                    success_rate: 0.2,
                    samples: 10,
                    success_samples: 2,
                    ..ttft(5000, 10, 8)
                },
            ),
        ]
        .into();
        let (combos, _) = gen(&members, &HashSet::new(), &measured);
        assert_eq!(
            combo(&combos, "auto/fast").models,
            vec!["b/m", "c/m", "a/m", "d/m"],
            "TTFT class, then total class by p50, known-bad last"
        );
    }

    #[test]
    fn auto_fast_orders_measured_stated_unknown_and_known_bad_last() {
        let mut stated_fast = member("a", "m");
        stated_fast.stated_latency = StatedLatency::stated(Some(50), Some(0.99), Some(40));
        let mut stated_slow = member("b", "m");
        stated_slow.stated_latency = StatedLatency::stated(Some(800), Some(0.9), Some(40));
        // Stated figure on 2 samples: anecdote, ranks as unknown.
        let mut stated_anecdote = member("c", "m");
        stated_anecdote.stated_latency = StatedLatency::stated(Some(10), Some(1.0), Some(2));
        let mut unknown_standard = member("d", "m");
        unknown_standard.tier = Some(QualityTier::Standard);
        let mut unknown_strong = member("e", "m");
        unknown_strong.tier = Some(QualityTier::Strong);
        let unknown_no_tier = member("f", "m");
        let members = vec![
            stated_fast,
            stated_slow,
            stated_anecdote,
            unknown_standard,
            unknown_strong,
            unknown_no_tier,
            member("g", "m"), // measured fast but known-bad
            member("h", "m"), // measured slowest, healthy
            member("i", "m"), // measured fast, healthy
        ];
        let measured: HashMap<String, MeasuredStats> = [
            // Fastest p50 of all, but fails 80% on proven samples.
            ("g/m".into(), stats(0.2, Some(20), 10, 10)),
            ("h/m".into(), stats(0.99, Some(2000), 10, 10)),
            ("i/m".into(), stats(0.9, Some(300), 10, 10)),
            // a's stated 50 ms with 1 measured success: measured
            // p50 is anecdote, the stated figure still counts.
            ("a/m".into(), stats(1.0, Some(5), 1, 1)),
        ]
        .into();
        let (combos, _) = gen(&members, &HashSet::new(), &measured);
        assert_eq!(
            combo(&combos, "auto/fast").models,
            vec![
                "i/m", // measured 300
                "h/m", // measured 2000 (measured class before stated)
                "a/m", // stated 50
                "b/m", // stated 800
                "d/m", // unknown latency, standard tier
                "e/m", // unknown latency, strong tier
                "c/m", // stated anecdote = unknown, no tier, id order
                "f/m", // unknown latency, no tier
                "g/m", // known-bad last despite the fastest p50
            ]
        );
    }

    #[test]
    fn auto_cheap_orders_free_priced_unknown_paid_unpriced() {
        let mut paid_unpriced = member("a", "m");
        paid_unpriced.free = Some(false);
        let unknown = member("b", "m");
        let mut pricey = member("c", "m");
        pricey.free = Some(false);
        pricey.price_micros = Some(PriceMicros {
            prompt: 900,
            completion: 900,
        });
        let mut cheap_priced = member("d", "m");
        cheap_priced.free = Some(false);
        cheap_priced.price_micros = Some(PriceMicros {
            prompt: 100,
            completion: 100,
        });
        let free_flag = free_member("e", "m");
        let mut zero_priced = member("f", "m");
        zero_priced.free = Some(true);
        zero_priced.price_micros = Some(PriceMicros {
            prompt: 0,
            completion: 0,
        });
        // Same total as d, split differently: prompt breaks the tie.
        let mut cheap_tie = member("g", "m");
        cheap_tie.free = Some(false);
        cheap_tie.price_micros = Some(PriceMicros {
            prompt: 50,
            completion: 150,
        });
        let members = vec![
            paid_unpriced,
            unknown,
            pricey,
            cheap_priced,
            free_flag,
            zero_priced,
            cheap_tie,
        ];
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(
            combo(&combos, "auto/cheap").models,
            vec![
                "f/m", // known-free, explicit zero price
                "e/m", // known-free by statement
                "g/m", // priced 200 total, prompt 50
                "d/m", // priced 200 total, prompt 100
                "c/m", // priced 1800 total
                "b/m", // unknown price (after known)
                "a/m", // known-paid, unpriced: last
            ]
        );
    }

    #[test]
    fn auto_models_yield_to_existing_owners() {
        let members = vec![member("a", "x"), member("b", "y")];
        // A combo/alias named `auto` owns only the bare name.
        let reserved: HashSet<String> = ["auto".into()].into();
        let (combos, skipped) = gen(&members, &reserved, &HashMap::new());
        assert!(combos.iter().all(|c| c.name != "auto"));
        for name in ["auto/coding", "auto/fast", "auto/cheap", "auto/tiered"] {
            assert_eq!(
                combo(&combos, name).models.len(),
                2,
                "{name} still generates"
            );
        }
        assert_eq!(skipped, vec!["auto"]);

        // A stored `auto/fast` owner suppresses only that variant.
        let reserved: HashSet<String> = ["auto/fast".into()].into();
        let (combos, skipped) = gen(&members, &reserved, &HashMap::new());
        assert!(combos.iter().all(|c| c.name != "auto/fast"));
        assert_eq!(combo(&combos, "auto").models.len(), 2);
        assert_eq!(skipped, vec!["auto/fast"]);

        // A provider named `auto` suppresses all five: the slash
        // variants would shadow its own models.
        let members = vec![member("auto", "coding"), member("b", "y")];
        let reserved: HashSet<String> = ["auto".into(), "b".into()].into();
        let provider_ids: HashSet<String> = ["auto".into(), "b".into()].into();
        let (combos, skipped) = generate_auto_combos(
            &members,
            &reserved,
            &provider_ids,
            &HashMap::new(),
            false,
            &vibe_router_core::DataPolicyRequirement::default(),
            &vibe_router_core::PriceCeiling::default(),
        );
        assert!(
            combos
                .iter()
                .all(|c| !AUTO_MODELS.contains(&c.name.as_str())),
            "provider `auto` suppresses every auto model: {combos:?}"
        );
        assert_eq!(
            skipped,
            vec![
                "auto",
                "auto/cheap",
                "auto/coding",
                "auto/fast",
                "auto/tiered"
            ]
        );
    }

    fn priced_member(provider: &str, model: &str, prompt: u64, completion: u64) -> AutoMember {
        let mut m = member(provider, model);
        m.free = Some(false);
        m.price_micros = Some(PriceMicros { prompt, completion });
        m
    }

    fn subscription_member(provider: &str, model: &str) -> AutoMember {
        let mut m = member(provider, model);
        m.subscription = true;
        m
    }

    #[test]
    fn auto_tiered_orders_subscription_priced_unknown_free() {
        let mut sub_weak = subscription_member("sub-a", "m");
        sub_weak.tier = Some(QualityTier::Weak);
        // Subscription with a huge stated price: price is ignored,
        // the subscription is already paid.
        let mut sub_pricey = subscription_member("sub-b", "m");
        sub_pricey.tier = Some(QualityTier::Strong);
        sub_pricey.price_micros = Some(PriceMicros {
            prompt: 999_999,
            completion: 999_999,
        });
        sub_pricey.free = Some(false);
        let cheap = priced_member("cheap", "m", 100, 100);
        let pricey = priced_member("pricey", "m", 900, 900);
        // Same price as cheap, stronger tier: price ties break on
        // tier/score/measured, not id alone.
        let mut cheap_strong = priced_member("aaa-cheap", "m", 100, 100);
        cheap_strong.tier = Some(QualityTier::Strong);
        let mut paid_unpriced = member("paid", "m");
        paid_unpriced.free = Some(false);
        paid_unpriced.tier = Some(QualityTier::Strong);
        let unknown = member("unknown", "m");
        let mut free_weak = free_member("free-a", "m");
        free_weak.tier = Some(QualityTier::Weak);
        let mut free_strong = free_member("free-b", "m");
        free_strong.tier = Some(QualityTier::Strong);
        let mut zero_priced = member("free-c", "m");
        zero_priced.free = Some(true);
        zero_priced.price_micros = Some(PriceMicros {
            prompt: 0,
            completion: 0,
        });
        let members = vec![
            free_weak,
            unknown,
            pricey,
            sub_weak,
            zero_priced,
            paid_unpriced,
            cheap,
            free_strong,
            sub_pricey,
            cheap_strong,
        ];
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(
            combo(&combos, "auto/tiered").models,
            vec![
                "sub-b/m",     // subscription, strong (price ignored)
                "sub-a/m",     // subscription, weak
                "aaa-cheap/m", // priced 200, strong
                "cheap/m",     // priced 200
                "pricey/m",    // priced 1800
                "paid/m",      // known-paid-unpriced, strong
                "unknown/m",   // unknown, same class as paid-unpriced
                "free-b/m",    // known-free last, best first
                "free-a/m",
                "free-c/m", // zero-priced = known-free, tier unknown last
            ]
        );
        let description = combo(&combos, "auto/tiered")
            .description
            .as_deref()
            .unwrap();
        assert!(
            description.contains(
                "classes kept/declared: subscription 2/2, priced 3/3, \
                 unknown-or-unpriced-paid 2/2, known-free 3/3"
            ),
            "description states class counts: {description}"
        );
        assert!(
            description.contains("capped at 64 members (10 of 10 declared models)"),
            "description states kept/total: {description}"
        );
    }

    #[test]
    fn auto_tiered_cap_reserves_best_free_slots() {
        // 70 priced + 20 free: a plain truncate would keep 64
        // priced and delete the free fallback. The reserve keeps
        // 56 priced + the 8 best free (strong tier first).
        let mut members: Vec<AutoMember> = (0..70)
            .map(|i| priced_member(&format!("p{i:02}"), "m", 100 + i, 100))
            .collect();
        for i in 0..20 {
            let mut free = free_member(&format!("f{i:02}"), "m");
            if i >= 12 {
                free.tier = Some(QualityTier::Strong);
            }
            members.push(free);
        }
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        let tiered = combo(&combos, "auto/tiered");
        assert_eq!(tiered.models.len(), AUTO_MODEL_MEMBER_CAP);
        assert_eq!(tiered.models[0], "p00/m", "cheapest priced first");
        assert_eq!(tiered.models[55], "p55/m", "56 priced kept");
        assert_eq!(
            &tiered.models[56..],
            &["f12/m", "f13/m", "f14/m", "f15/m", "f16/m", "f17/m", "f18/m", "f19/m"],
            "the 8 reserved slots hold the best (strong) free members"
        );
        let description = tiered.description.as_deref().unwrap();
        assert!(
            description.contains("priced 56/70") && description.contains("known-free 8/20"),
            "kept/declared class counts under the cap: {description}"
        );
        assert!(
            description.contains("(64 of 90 declared models)"),
            "{description}"
        );

        // Short non-free classes: leftover slots fill with free
        // members instead of going unused (10 priced + 70 free
        // keeps 10 + 54, not 10 + 8).
        let mut members: Vec<AutoMember> = (0..10)
            .map(|i| priced_member(&format!("p{i:02}"), "m", 100, 100))
            .collect();
        members.extend((0..70).map(|i| free_member(&format!("f{i:02}"), "m")));
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        let tiered = combo(&combos, "auto/tiered");
        assert_eq!(tiered.models.len(), AUTO_MODEL_MEMBER_CAP);
        assert_eq!(tiered.models[10], "f00/m");
        assert_eq!(tiered.models[63], "f53/m", "54 free fill the chain");
    }

    fn persisted(prompt: u64, completion: u64) -> vibe_router_core::PersistedRate {
        vibe_router_core::PersistedRate {
            prompt_micros: prompt,
            completion_micros: completion,
            ..Default::default()
        }
    }

    #[test]
    fn ordering_judges_persisted_operator_rates() {
        // Wave 83 batch B: auto ordering ranked by the
        // uncorrected declared free/price while charging
        // priced the persisted operator rate. A stated-free
        // member with a dear persisted rate is known-paid
        // priced; a persisted zero rate is known-free; a
        // subscription member with a nonzero persisted rate
        // classes priced, not subscription-sunk — in
        // same-model, others, auto, auto/cheap, and
        // auto/tiered (class counts included).
        let mut stated_free_dear = free_member("a", "deepseek-chat");
        stated_free_dear.persisted_rate = Some(persisted(4000, 4000));
        let mut zero_rate = member("b", "deepseek-chat");
        zero_rate.persisted_rate = Some(persisted(0, 0));
        let mut declared_cheap_dear_rate = priced_member("c", "m2", 100, 100);
        declared_cheap_dear_rate.persisted_rate = Some(persisted(800, 800));
        let mut sub_metered = subscription_member("sub", "m3");
        sub_metered.persisted_rate = Some(persisted(40, 40));
        let free = free_member("free", "m4");
        let mut unclear_metered = free_member("unclear-a", "free");
        unclear_metered.persisted_rate = Some(persisted(40, 40));
        let mut unclear_zero = member("unclear-b", "model");
        unclear_zero.persisted_rate = Some(persisted(0, 0));
        let members = vec![
            stated_free_dear,
            zero_rate,
            declared_cheap_dear_rate,
            sub_metered,
            free,
            unclear_metered,
            unclear_zero,
        ];
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        // Same-model: known-free (zero rate) before
        // known-paid (stated-free but metered).
        assert_eq!(
            combo(&combos, "deepseek-chat").models,
            vec!["b/deepseek-chat", "a/deepseek-chat"]
        );
        // Others: only the effectively-free unclear entry.
        assert_eq!(combo(&combos, "others").models, vec!["unclear-b/model"]);
        // Auto: every effectively-free member before every
        // metered one, whatever the declared flag said.
        let auto = &combo(&combos, "auto").models;
        let pos = |id: &str| auto.iter().position(|m| m == id).unwrap();
        for free_id in ["b/deepseek-chat", "free/m4", "unclear-b/model"] {
            for paid_id in ["a/deepseek-chat", "c/m2", "sub/m3", "unclear-a/free"] {
                assert!(pos(free_id) < pos(paid_id), "auto: {auto:?}");
            }
        }
        // Cheap: judged price orders the priced class
        // (sub 90 judged, unclear-a 90, c 1800 judged over
        // its declared 200, a 9000 judged).
        let cheap = &combo(&combos, "auto/cheap").models;
        let cpos = |id: &str| cheap.iter().position(|m| m == id).unwrap();
        assert!(cpos("free/m4") < cpos("sub/m3"), "cheap: {cheap:?}");
        assert!(cpos("sub/m3") < cpos("c/m2"), "cheap: {cheap:?}");
        assert!(cpos("c/m2") < cpos("a/deepseek-chat"), "cheap: {cheap:?}");
        // Tiered: no subscription class (the only
        // subscription member meter-bills), priced counts
        // every metered member, known-free counts the
        // zero-rate members.
        let tiered = combo(&combos, "auto/tiered");
        let description = tiered.description.as_deref().unwrap();
        assert!(
            description.contains(
                "classes kept/declared: subscription 0/0, priced 4/4, \
                 unknown-or-unpriced-paid 0/0, known-free 3/3"
            ),
            "tiered counts judge persisted rates: {description}"
        );
        assert_eq!(
            tiered.models.last().map(String::as_str),
            Some("unclear-b/model")
        );

        // Tiered free reserve: stated-free-but-metered
        // members must not consume the reserved free slots.
        let mut members: Vec<AutoMember> = (0..70)
            .map(|i| priced_member(&format!("p{i:02}"), "m", 100 + i, 100))
            .collect();
        for i in 0..20 {
            let mut metered = free_member(&format!("x{i:02}"), "m");
            metered.persisted_rate = Some(persisted(40, 40));
            members.push(metered);
        }
        for i in 0..8 {
            members.push(free_member(&format!("f{i:02}"), "m"));
        }
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        let tiered = combo(&combos, "auto/tiered");
        assert_eq!(
            &tiered.models[56..],
            &["f00/m", "f01/m", "f02/m", "f03/m", "f04/m", "f05/m", "f06/m", "f07/m"],
            "reserved slots hold truly-free members: {:?}",
            tiered.models
        );
        let description = tiered.description.as_deref().unwrap();
        assert!(
            description.contains("known-free 8/8"),
            "metered stated-free members are not known-free: {description}"
        );
    }

    #[test]
    fn auto_tiered_yields_to_existing_owner() {
        let members = vec![member("a", "x"), member("b", "y")];
        let reserved: HashSet<String> = ["auto/tiered".into()].into();
        let (combos, skipped) = gen(&members, &reserved, &HashMap::new());
        assert!(combos.iter().all(|c| c.name != "auto/tiered"));
        for name in ["auto", "auto/coding", "auto/fast", "auto/cheap"] {
            assert_eq!(
                combo(&combos, name).models.len(),
                2,
                "{name} still generates"
            );
        }
        assert_eq!(skipped, vec!["auto/tiered"]);
    }

    #[test]
    fn free_only_keeps_known_free_and_subscription_drops_paid_and_unknown() {
        // Wave 35 (`server.auto_free_only`): generated failover
        // must never reach a member that can meter-bill. Known-
        // paid AND unknown-price members drop (unknown is not
        // free); known-free and operator-declared subscription
        // members stay, in every generated chain.
        let mut paid = member("paidco", "deepseek-chat");
        paid.free = Some(false);
        let unknown = member("mystery", "deepseek-chat");
        let mut subscription = member("flatco", "deepseek-chat");
        subscription.free = Some(false);
        subscription.subscription = true;
        let members = vec![
            free_member("freeco", "deepseek-chat"),
            paid,
            unknown,
            subscription,
            free_member("freeco", "qwen3-32b"),
        ];
        let (combos, _) = gen_free_only(&members);
        for name in AUTO_MODELS {
            let models = &combo(&combos, name).models;
            assert_eq!(models.len(), 3, "{name}: {models:?}");
            assert!(
                !models
                    .iter()
                    .any(|m| m.starts_with("paidco/") || m.starts_with("mystery/")),
                "{name} must not carry paid/unknown members: {models:?}"
            );
            let description = combo(&combos, name).description.as_deref().unwrap();
            assert!(
                description.contains("free-only filter on")
                    && description.contains("2 of 5 declared models excluded"),
                "{name} description states the filter: {description}"
            );
        }
        // The same-model group shrinks to the eligible providers
        // and still generates (≥2 remain).
        let group = combo(&combos, "deepseek-chat");
        assert_eq!(
            group.models,
            vec!["freeco/deepseek-chat", "flatco/deepseek-chat"],
            "eligible members only, known-free first"
        );
        assert!(
            group
                .description
                .as_deref()
                .unwrap()
                .contains("free-only filter on"),
            "same-model description states the filter"
        );
        // Default (off) keeps every declared member: the filter
        // is opt-in, existing chains are unchanged.
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(combo(&combos, "auto").models.len(), 5);
        assert_eq!(combo(&combos, "deepseek-chat").models.len(), 4);
    }

    #[test]
    fn data_policy_requirement_excludes_ineligible_from_generated_chains() {
        // Wave 39 batch B: under an operator requirement,
        // generated chains keep only satisfying members
        // (unknown excluded), descriptions state the count,
        // and an all-ineligible set generates nothing.
        let mut declared = member("zdrco", "deepseek-chat");
        declared.data_policy = Some(std::sync::Arc::new(vibe_router_core::DataPolicy {
            training: Some(false),
            retention: Some(vibe_router_core::Retention::Zero),
            ..Default::default()
        }));
        let mut declared2 = member("euco", "deepseek-chat");
        declared2.data_policy = declared.data_policy.clone();
        let unknown = member("mystery", "deepseek-chat");
        let members = vec![declared, declared2, unknown];
        let requirement = vibe_router_core::DataPolicyRequirement {
            require_no_training: true,
            max_retention: Some(vibe_router_core::Retention::Zero),
            regions: None,
        };
        let (combos, _) = generate_auto_combos(
            &members,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            false,
            &requirement,
            &vibe_router_core::PriceCeiling::default(),
        );
        for name in AUTO_MODELS {
            let models = &combo(&combos, name).models;
            assert_eq!(models.len(), 2, "{name}: {models:?}");
            assert!(
                !models.iter().any(|m| m.starts_with("mystery/")),
                "{name} must not carry unknown members: {models:?}"
            );
            let description = combo(&combos, name).description.as_deref().unwrap();
            assert!(
                description.contains("data-policy requirement on")
                    && description.contains("1 of 3 declared models excluded"),
                "{name} description states the filter: {description}"
            );
        }
        let group = combo(&combos, "deepseek-chat");
        assert_eq!(group.models.len(), 2);
        assert!(
            group
                .description
                .as_deref()
                .unwrap()
                .contains("1 of 3 declared models excluded"),
            "same-model description states the count"
        );
        // Nothing eligible: no auto models, no group.
        let (combos, _) = generate_auto_combos(
            &[member("mystery", "deepseek-chat")],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            false,
            &requirement,
            &vibe_router_core::PriceCeiling::default(),
        );
        assert!(combos.is_empty(), "{combos:?}");
        // No requirement: today's chains, unknown included.
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(combo(&combos, "auto").models.len(), 3);
    }

    #[test]
    fn free_only_and_policy_counts_do_not_double_count() {
        // Wave 40 audit A2: with free-only AND a data-policy
        // requirement both on, the free-only note counted every
        // model missing from the chain (all - declared),
        // including policy exclusions — the two notes summed
        // past the declared total. Each note counts only its
        // own filter: paid/unknown for free-only,
        // ineligible/unknown for the policy.
        let declared_policy = Some(std::sync::Arc::new(vibe_router_core::DataPolicy {
            training: Some(false),
            ..Default::default()
        }));
        let mut free_declared = free_member("freeco", "m");
        free_declared.data_policy = declared_policy.clone();
        let free_unknown = free_member("mystery", "m");
        let mut paid_declared = member("paidco", "m");
        paid_declared.free = Some(false);
        paid_declared.data_policy = declared_policy;
        let mut paid_unknown = member("darkco", "m");
        paid_unknown.free = Some(false);
        let members = vec![free_declared, free_unknown, paid_declared, paid_unknown];
        let requirement = vibe_router_core::DataPolicyRequirement {
            require_no_training: true,
            ..Default::default()
        };
        let (combos, _) = generate_auto_combos(
            &members,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            true,
            &requirement,
            &vibe_router_core::PriceCeiling::default(),
        );
        for name in AUTO_MODELS {
            let description = combo(&combos, name).description.as_deref().unwrap();
            assert!(
                description.contains("2 of 4 declared models excluded as paid/unknown"),
                "{name} free-only count is its own filter only: {description}"
            );
            assert!(
                description.contains("2 of 4 declared models excluded as ineligible/unknown"),
                "{name} policy count is its own filter only: {description}"
            );
        }
    }

    #[test]
    fn free_only_omits_chains_with_nothing_eligible() {
        // Fail-closed: an all-paid/unknown registry generates no
        // auto models at all (never a fallback to the paid
        // pool), and a same-model group left with one eligible
        // provider is omitted, not advertised as a 1-member
        // "combo".
        let mut paid = member("paidco", "deepseek-chat");
        paid.free = Some(false);
        let members = vec![paid, member("mystery", "deepseek-chat")];
        let (combos, skipped) = gen_free_only(&members);
        assert!(
            combos.is_empty(),
            "nothing eligible, nothing generated: {combos:?}"
        );
        assert!(skipped.is_empty());

        let mut paid = member("paidco", "deepseek-chat");
        paid.free = Some(false);
        let members = vec![free_member("freeco", "deepseek-chat"), paid];
        let (combos, _) = gen_free_only(&members);
        assert!(
            combos.iter().all(|c| c.name != "deepseek-chat"),
            "one eligible provider is not a combo: {combos:?}"
        );
        assert_eq!(
            combo(&combos, "auto").models,
            vec!["freeco/deepseek-chat"],
            "the auto models still generate over the eligible member"
        );
    }

    #[test]
    fn price_ceiling_excludes_over_and_unknown_from_generated_chains() {
        // Wave 40 batch B: under an operator ceiling,
        // generated chains keep only at-or-under members
        // (unknown price excluded, known-free/subscription
        // kept), descriptions state the count, and an
        // all-ineligible set generates nothing.
        let mut cheap = member("cheapco", "deepseek-chat");
        cheap.price_micros = Some(PriceMicros {
            prompt: 1_000_000,
            completion: 2_000_000,
        });
        cheap.free = Some(false);
        let mut pricey = member("priceyco", "deepseek-chat");
        pricey.price_micros = Some(PriceMicros {
            prompt: 50_000_000,
            completion: 50_000_000,
        });
        pricey.free = Some(false);
        let unknown = member("mystery", "deepseek-chat");
        let mut sub = member("subco", "deepseek-chat");
        sub.subscription = true;
        sub.price_micros = Some(PriceMicros {
            prompt: 99_000_000,
            completion: 99_000_000,
        });
        let members = vec![cheap, pricey, unknown, sub];
        let ceiling = vibe_router_core::PriceCeiling {
            prompt_micros: Some(1_500_000),
            completion_micros: Some(6_000_000),
        };
        let (combos, _) = generate_auto_combos(
            &members,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            false,
            &vibe_router_core::DataPolicyRequirement::default(),
            &ceiling,
        );
        for name in AUTO_MODELS {
            let models = &combo(&combos, name).models;
            assert_eq!(models.len(), 2, "{name}: {models:?}");
            assert!(
                models
                    .iter()
                    .all(|m| !m.starts_with("priceyco/") && !m.starts_with("mystery/")),
                "{name} must not carry over-ceiling/unknown members: {models:?}"
            );
            let description = combo(&combos, name).description.as_deref().unwrap();
            assert!(
                description.contains("price ceiling on")
                    && description
                        .contains("2 of 4 declared models excluded as over-ceiling/unknown-price"),
                "{name} description states the filter: {description}"
            );
        }
        let group = combo(&combos, "deepseek-chat");
        assert_eq!(group.models.len(), 2);
        assert!(
            group
                .description
                .as_deref()
                .unwrap()
                .contains("2 of 4 declared models excluded as over-ceiling/unknown-price"),
            "same-model description states the count"
        );
        // Nothing eligible: no auto models, no group — never
        // a fallback to the over-ceiling pool.
        let (combos, _) = generate_auto_combos(
            &[member("mystery", "deepseek-chat")],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            false,
            &vibe_router_core::DataPolicyRequirement::default(),
            &ceiling,
        );
        assert!(combos.is_empty(), "{combos:?}");
        // No ceiling: today's chains, unknown included.
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert_eq!(combo(&combos, "auto").models.len(), 4);
    }

    #[test]
    fn ceiling_free_only_and_policy_counts_do_not_double_count() {
        // Each note counts only its own filter's exclusions:
        // a member excluded by several filters is counted by
        // each note that excludes it, and by none that admit
        // it — the notes never charge one filter's exclusions
        // to another.
        let declared_policy = Some(std::sync::Arc::new(vibe_router_core::DataPolicy {
            training: Some(false),
            ..Default::default()
        }));
        // Free + declared + unpriced: admitted by all three.
        let mut free_declared = free_member("freeco", "m");
        free_declared.data_policy = declared_policy.clone();
        // Free but undeclared: policy excludes (1), others admit.
        let free_unknown = free_member("mystery", "m");
        // Cheap priced + declared: free-only excludes (1),
        // ceiling and policy admit.
        let mut cheap_declared = member("cheapco", "m");
        cheap_declared.free = Some(false);
        cheap_declared.price_micros = Some(PriceMicros {
            prompt: 1_000_000,
            completion: 1_000_000,
        });
        cheap_declared.data_policy = declared_policy;
        // Expensive + undeclared: all three exclude.
        let mut pricey_unknown = member("darkco", "m");
        pricey_unknown.free = Some(false);
        pricey_unknown.price_micros = Some(PriceMicros {
            prompt: 50_000_000,
            completion: 50_000_000,
        });
        let members = vec![free_declared, free_unknown, cheap_declared, pricey_unknown];
        let requirement = vibe_router_core::DataPolicyRequirement {
            require_no_training: true,
            ..Default::default()
        };
        let ceiling = vibe_router_core::PriceCeiling {
            prompt_micros: Some(2_000_000),
            completion_micros: None,
        };
        let (combos, _) = generate_auto_combos(
            &members,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            true,
            &requirement,
            &ceiling,
        );
        for name in AUTO_MODELS {
            let description = combo(&combos, name).description.as_deref().unwrap();
            assert!(
                description.contains("2 of 4 declared models excluded as paid/unknown"),
                "{name} free-only count: {description}"
            );
            assert!(
                description.contains("2 of 4 declared models excluded as ineligible/unknown"),
                "{name} policy count: {description}"
            );
            assert!(
                description
                    .contains("1 of 4 declared models excluded as over-ceiling/unknown-price"),
                "{name} ceiling count is its own filter only: {description}"
            );
        }
    }
    #[test]
    fn one_time_credit_never_unmetered_in_auto() {
        // Wave 94 batch E: free:true + subscription + grant
        // still excluded free-only and zero ceiling; normal
        // auto keeps it.
        let mut credit = free_member("apmix", "hy4-flash-free");
        credit.subscription = true;
        credit.price_micros = Some(PriceMicros {
            prompt: 0,
            completion: 0,
        });
        credit.stated_offer = vibe_router_core::StatedOffer::derive(
            Some("credits_only"),
            Some("free_credits"),
            Some(true),
            Some(5_000_000),
            None,
            None,
            None,
            None,
        );
        let members = vec![free_member("freeco", "m"), credit];
        let (combos, _) = gen_free_only(&members);
        for name in AUTO_MODELS {
            let models = &combo(&combos, name).models;
            assert_eq!(models, &vec!["freeco/m".to_string()], "{name}: {models:?}");
        }
        let (combos, _) = gen(&members, &HashSet::new(), &HashMap::new());
        assert!(combo(&combos, "auto")
            .models
            .iter()
            .any(|m| m == "apmix/hy4-flash-free"));
        let ceiling = vibe_router_core::PriceCeiling {
            prompt_micros: Some(0),
            completion_micros: Some(0),
        };
        let (combos, _) = generate_auto_combos(
            &members,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            false,
            &vibe_router_core::DataPolicyRequirement::default(),
            &ceiling,
        );
        assert_eq!(combo(&combos, "auto").models, vec!["freeco/m".to_string()]);
    }
}
