//! Model identity and static metadata.

/// Ceiling for one side of a stated price, micro-dollars per
/// 1M tokens ($1,000,000 per 1M tokens — orders above any
/// real price). One shared constant so config validation,
/// the runtime-provider API, and storage charging all refuse
/// or clamp at the same bound: an over-ceiling config price
/// used to be advertised raw on `/v1/models` while charging
/// clamped, so stated and charged prices disagreed.
pub const MAX_PRICE_MICROS: u64 = 1_000_000_000_000;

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

/// Stated per-unit price of a side operation, in
/// micro-dollars (wave 86 batch B): per returned image,
/// per 1M speech input characters, per transcription
/// second, per rerank search unit. Persisted operator
/// rates are the only source (declared `price_micros`
/// never states unit sides); a `None` side is unstated,
/// never free, and an explicit `0` states that side
/// free. Advertised beside `price_micros` so a
/// unit-priced model never reads as a bare zero token
/// price.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitPriceMicros {
    /// Micro-dollars per returned image, when stated.
    pub image: Option<u64>,
    /// Micro-dollars per 1M speech input characters,
    /// when stated.
    pub speech_char: Option<u64>,
    /// Micro-dollars per transcription second, when
    /// stated.
    pub transcription_second: Option<u64>,
    /// Micro-dollars per rerank search unit, when
    /// stated.
    pub search_unit: Option<u64>,
}

impl UnitPriceMicros {
    /// True when any stated side prices above zero: the
    /// model meter-bills by unit whatever its token
    /// price says.
    pub fn is_nonzero(&self) -> bool {
        [
            self.image,
            self.speech_char,
            self.transcription_second,
            self.search_unit,
        ]
        .iter()
        .any(|side| side.is_some_and(|rate| rate > 0))
    }

    /// True when no side is stated at all.
    pub fn is_unstated(&self) -> bool {
        self.image.is_none()
            && self.speech_char.is_none()
            && self.transcription_second.is_none()
            && self.search_unit.is_none()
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
    /// Build from stated parts, fail-closed like
    /// [`StatedLatency::stated`]: an out-of-range or non-finite
    /// score is dropped, never clamped — clamping turned a bogus
    /// `1.5` into a perfect 1000 and a negative into 0.
    /// Returns `None` when nothing was actually stated.
    pub fn stated(
        tier: Option<QualityTier>,
        score: Option<f64>,
        source: Option<String>,
    ) -> Option<Self> {
        let score_milli = score
            .filter(|s| s.is_finite() && (0.0..=1.0).contains(s))
            .map(|s| (s * 1000.0).round() as u32);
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
    /// perfection claim), a stated sample count of zero means the
    /// figures rest on no evidence so nothing is stated, and a
    /// `p50_ms` of zero is a placeholder, not a measurement, so
    /// that figure drops. Samples alone state no figure.
    /// Returns `None` when nothing usable was stated.
    pub fn stated(
        p50_ms: Option<u64>,
        success_rate: Option<f64>,
        samples: Option<u64>,
    ) -> Option<Self> {
        if samples == Some(0) {
            return None;
        }
        let p50_ms = p50_ms.filter(|&ms| ms > 0);
        let success_rate_milli = success_rate
            .filter(|r| r.is_finite() && (0.0..=1.0).contains(r))
            .map(|r| (r * 1000.0).round() as u32);
        if p50_ms.is_none() && success_rate_milli.is_none() {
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

/// Free-tier quota limits stated by a catalog source (Vibe
/// Radar's `limits` object), as opposed to limits the router
/// observes from rate-limit headers at runtime or caps the
/// operator configures. Every field is optional and
/// independently absent: `None` means the source did not state
/// that dimension, never "unlimited" and never zero.
///
/// The feed states these per model, but in practice repeats one
/// identical set across a provider's models, and it does not
/// say whether the quota is shared per account or granted per
/// model. Consumers must therefore never multiply a stated set
/// by a model count (see the free-tiers aggregation in the
/// server): identical sets are one stated quota, shown once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatedLimits {
    /// Requests per minute, when stated.
    pub rpm: Option<u64>,
    /// Requests per day, when stated.
    pub rpd: Option<u64>,
    /// Requests per week, when stated.
    pub rpw: Option<u64>,
    /// Requests per month, when stated.
    pub rpmo: Option<u64>,
    /// Tokens per minute, when stated.
    pub tpm: Option<u64>,
    /// Tokens per day, when stated.
    pub tpd: Option<u64>,
    /// Tokens per week, when stated.
    pub tpw: Option<u64>,
    /// Tokens per month, when stated.
    pub tpmo: Option<u64>,
    /// Concurrent requests, when stated.
    pub concurrency: Option<u64>,
    /// What the limit counts (`requests` / `tokens` / `both` /
    /// `credits` / `unknown`, verbatim from the source).
    pub basis: Option<String>,
    /// When the window resets (`daily 00:00 UTC`, `rolling`, …,
    /// verbatim from the source).
    pub reset_window: Option<String>,
    /// Where the statement came from (`docs` / `reported` /
    /// `measured`, verbatim from the source).
    pub source: Option<String>,
    /// One-time credit grant in tokens, when stated
    /// (wave 94 batch E). A finite grant is not recurring
    /// quota: it never counts in [`Self::has_quota`], a
    /// monthly estimate, or a free-tier headline total.
    pub grant_tokens_total: Option<u64>,
    /// The source's limit note, verbatim, when stated.
    pub note: Option<String>,
}

/// How a monthly estimate was derived from stated limits. The
/// estimate is arithmetic on stated figures only; the basis
/// travels with it so no surface presents it as a stated
/// monthly quota when it is not one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonthlyEstimateBasis {
    /// The source stated a monthly limit; the estimate is it.
    StatedMonthly,
    /// No monthly limit stated: stated daily limit × 30 days.
    StatedDailyTimes30,
    /// Both stated and they disagree: the smaller of
    /// daily × 30 and the stated monthly limit, since the
    /// effective monthly cap cannot exceed either.
    MinOfDailyTimes30AndStatedMonthly,
}

impl MonthlyEstimateBasis {
    /// Wire name for API/dashboard consumers.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::StatedMonthly => "stated_monthly",
            Self::StatedDailyTimes30 => "stated_daily_x30",
            Self::MinOfDailyTimes30AndStatedMonthly => "min(stated_daily_x30, stated_monthly)",
        }
    }
}

/// A monthly quota estimate derived only from stated daily
/// and/or monthly limits (see [`MonthlyEstimateBasis`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonthlyEstimate {
    pub value: u64,
    pub basis: MonthlyEstimateBasis,
}

/// Days in the nominal month a daily limit is scaled by.
/// Stated as an assumption wherever the estimate is shown.
pub const MONTHLY_ESTIMATE_DAYS: u64 = 30;

impl StatedLimits {
    /// Build from stated parts, fail-closed like
    /// [`StatedLatency::stated`]: a stated zero is a placeholder
    /// for "unknown", never a real quota of nothing, so it
    /// drops. Returns `None` when nothing at all was stated
    /// (no figure and no basis/reset/source note).
    #[allow(clippy::too_many_arguments)]
    pub fn stated(
        rpm: Option<u64>,
        rpd: Option<u64>,
        rpw: Option<u64>,
        rpmo: Option<u64>,
        tpm: Option<u64>,
        tpd: Option<u64>,
        tpw: Option<u64>,
        tpmo: Option<u64>,
        concurrency: Option<u64>,
        basis: Option<String>,
        reset_window: Option<String>,
        source: Option<String>,
        grant_tokens_total: Option<u64>,
        note: Option<String>,
    ) -> Option<Self> {
        fn nonzero(value: Option<u64>) -> Option<u64> {
            value.filter(|&v| v > 0)
        }
        fn nonempty(value: Option<String>) -> Option<String> {
            value.filter(|s| !s.trim().is_empty())
        }
        let limits = Self {
            rpm: nonzero(rpm),
            rpd: nonzero(rpd),
            rpw: nonzero(rpw),
            rpmo: nonzero(rpmo),
            tpm: nonzero(tpm),
            tpd: nonzero(tpd),
            tpw: nonzero(tpw),
            tpmo: nonzero(tpmo),
            concurrency: nonzero(concurrency),
            basis: nonempty(basis),
            reset_window: nonempty(reset_window),
            source: nonempty(source),
            grant_tokens_total: nonzero(grant_tokens_total),
            note: nonempty(note),
        };
        (limits.has_quota()
            || limits.basis.is_some()
            || limits.reset_window.is_some()
            || limits.source.is_some()
            || limits.grant_tokens_total.is_some()
            || limits.note.is_some())
        .then_some(limits)
    }

    /// True when at least one numeric quota dimension was
    /// stated. A basis/reset/source note alone states no quota.
    pub fn has_quota(&self) -> bool {
        [
            self.rpm,
            self.rpd,
            self.rpw,
            self.rpmo,
            self.tpm,
            self.tpd,
            self.tpw,
            self.tpmo,
            self.concurrency,
        ]
        .iter()
        .any(Option::is_some)
    }

    /// Monthly requests estimate from the stated daily and/or
    /// monthly request limits only. Minute/weekly limits never
    /// scale into a monthly figure (a weekly cap does not state
    /// how many weeks of it a month grants), and overflow is
    /// unknown, never a wrapped or clamped number.
    pub fn monthly_requests_estimate(&self) -> Option<MonthlyEstimate> {
        monthly_estimate(self.rpd, self.rpmo)
    }

    /// Monthly tokens estimate; [`Self::monthly_requests_estimate`]
    /// for the token dimensions.
    pub fn monthly_tokens_estimate(&self) -> Option<MonthlyEstimate> {
        monthly_estimate(self.tpd, self.tpmo)
    }
}

fn monthly_estimate(daily: Option<u64>, monthly: Option<u64>) -> Option<MonthlyEstimate> {
    match (daily, monthly) {
        (None, None) => None,
        (None, Some(value)) => Some(MonthlyEstimate {
            value,
            basis: MonthlyEstimateBasis::StatedMonthly,
        }),
        (Some(daily), None) => {
            daily
                .checked_mul(MONTHLY_ESTIMATE_DAYS)
                .map(|value| MonthlyEstimate {
                    value,
                    basis: MonthlyEstimateBasis::StatedDailyTimes30,
                })
        }
        (Some(daily), Some(monthly)) => {
            // Overflow on the daily side means daily × 30 exceeds
            // any representable monthly cap, so the stated
            // monthly limit is the binding one.
            let scaled = daily.checked_mul(MONTHLY_ESTIMATE_DAYS);
            Some(match scaled {
                Some(scaled) if scaled < monthly => MonthlyEstimate {
                    value: scaled,
                    basis: MonthlyEstimateBasis::MinOfDailyTimes30AndStatedMonthly,
                },
                _ => MonthlyEstimate {
                    value: monthly,
                    basis: MonthlyEstimateBasis::MinOfDailyTimes30AndStatedMonthly,
                },
            })
        }
    }
}

/// What kind of stated offer a catalog source attaches to a
/// model (wave 94 batch E). The distinction that matters:
/// a one-time credit grant is finite and exhausts, so it is
/// never daily/recurring free quota, however the source
/// labels the route (`free: true`, `truly_free`, a zero
/// stated price). Wave 95 batch C: vocabulary the router
/// does not recognize is `Unknown`, fail-closed the same
/// way, never a guessed free tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatedOfferKind {
    /// Finite one-time credit grant (stated grant size, a
    /// `free_credits` / `signup_credits` billing offer, or
    /// a `credits_only` access section). Grant presence
    /// wins over every free/truly-free label beside it.
    OneTimeCredit,
    /// Recurring free tier (stated truly-free access or a
    /// free-tier billing offer, with no grant stated and
    /// no unrecognized vocabulary beside it).
    FreeTier,
    /// Access gated on a card or deposit.
    CardOrDeposit,
    /// A non-empty offer/access vocabulary the router does
    /// not recognize (`trial_credits`, a mystery section).
    /// It states something the router cannot classify, so
    /// it blocks every known-free reading beside it
    /// (daily-free, budget, free-only) without claiming
    /// the route is paid or one-time credit.
    Unknown,
}

impl StatedOfferKind {
    /// Wire name (`one_time_credit` / `free_tier` /
    /// `card_or_deposit` / `unknown`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OneTimeCredit => "one_time_credit",
            Self::FreeTier => "free_tier",
            Self::CardOrDeposit => "card_or_deposit",
            Self::Unknown => "unknown",
        }
    }
}

/// A stated offer attached to a model by a catalog source:
/// its kind, the one-time grant size when the source states
/// one (`None` = size not stated, never invented), the
/// source's note verbatim, stated card/deposit gates, and
/// the claim URL when stated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatedOffer {
    pub kind: StatedOfferKind,
    pub grant_tokens_total: Option<u64>,
    pub note: Option<String>,
    pub requires_card: Option<bool>,
    pub requires_deposit: Option<bool>,
    pub claim_url: Option<String>,
}

impl StatedOffer {
    pub fn is_one_time_credit(&self) -> bool {
        self.kind == StatedOfferKind::OneTimeCredit
    }

    /// True when this offer must never read as known-free /
    /// unmetered: a finite one-time grant, or vocabulary
    /// the router cannot classify (wave 95 batch C). The
    /// daily-free, budget, free-only, price-ceiling, and
    /// subscription-bypass guards all key on this, so an
    /// unrecognized offer beside `free: true`, a zero
    /// price, a zero persisted rate, or a subscription
    /// declaration cannot slip through any of them.
    pub fn blocks_known_free(&self) -> bool {
        matches!(
            self.kind,
            StatedOfferKind::OneTimeCredit | StatedOfferKind::Unknown
        )
    }

    /// Worst-case combo aggregation (wave 95 batch C): a
    /// combo may land on any member, so any one-time
    /// credit member makes the combo one-time credit,
    /// card/deposit sits below one-time (and below an
    /// unrecognized offer, which blocks known-free), and
    /// a free tier is claimed only when every member
    /// states one. The grant size and note survive only
    /// when every member states them identically; the
    /// card/deposit gates and claim URL likewise. An
    /// empty member list, or members stating nothing at
    /// all, aggregates to `None`.
    pub fn aggregate_combo(members: &[Option<&StatedOffer>]) -> Option<Self> {
        if members.is_empty() || members.iter().all(Option::is_none) {
            return None;
        }
        let any = |kind: StatedOfferKind| {
            members
                .iter()
                .any(|offer| offer.is_some_and(|offer| offer.kind == kind))
        };
        let kind = if any(StatedOfferKind::OneTimeCredit) {
            StatedOfferKind::OneTimeCredit
        } else if any(StatedOfferKind::Unknown) {
            StatedOfferKind::Unknown
        } else if any(StatedOfferKind::CardOrDeposit) {
            StatedOfferKind::CardOrDeposit
        } else if members
            .iter()
            .all(|offer| offer.is_some_and(|offer| offer.kind == StatedOfferKind::FreeTier))
        {
            StatedOfferKind::FreeTier
        } else {
            // Some members state a free tier, others state
            // nothing: no honest single label.
            return None;
        };
        // A field survives only when every member states
        // it identically (a member stating nothing breaks
        // identity, so a mixed combo drops grant/note).
        fn identical<T: PartialEq + Clone>(
            members: &[Option<&StatedOffer>],
            field: impl Fn(&StatedOffer) -> T,
        ) -> Option<T> {
            let first = field(members.first().copied()??);
            members
                .iter()
                .all(|offer| offer.is_some_and(|offer| field(offer) == first))
                .then_some(first)
        }
        Some(Self {
            kind,
            grant_tokens_total: if kind == StatedOfferKind::OneTimeCredit {
                identical(members, |offer| offer.grant_tokens_total).flatten()
            } else {
                None
            },
            note: identical(members, |offer| offer.note.clone()).flatten(),
            requires_card: identical(members, |offer| offer.requires_card).flatten(),
            requires_deposit: identical(members, |offer| offer.requires_deposit).flatten(),
            claim_url: identical(members, |offer| offer.claim_url.clone()).flatten(),
        })
    }

    /// Derive an offer from the stated parts a feed carries,
    /// fail-closed: unrecognized non-empty vocabulary is
    /// `Unknown` (never a free tier beside `free: true`),
    /// and nothing stated is `None`, never a guessed kind.
    /// Spelling is normalized (trim, lowercase, `-`/space
    /// runs to `_`), so `free credits`, `one time credit`,
    /// `credits only`, and `signup credits` read as their
    /// underscored forms. Precedence, most honest label
    /// first: a stated grant (or a credits offer/access
    /// section) is one-time credit even beside
    /// `free: true` / `truly_free`; unrecognized
    /// vocabulary beats a free-tier label; a stated
    /// card/deposit gate beats a free-tier label; only
    /// then does stated free access read as a recurring
    /// free tier.
    #[allow(clippy::too_many_arguments)]
    pub fn derive(
        access_section: Option<&str>,
        offer_type: Option<&str>,
        stated_free: Option<bool>,
        grant_tokens_total: Option<u64>,
        note: Option<String>,
        requires_card: Option<bool>,
        requires_deposit: Option<bool>,
        claim_url: Option<String>,
    ) -> Option<Self> {
        fn norm(value: Option<&str>) -> Option<String> {
            let value = value?.trim().to_ascii_lowercase();
            let mut out = String::with_capacity(value.len());
            let mut separator = false;
            for ch in value.chars() {
                if ch == '-' || ch.is_whitespace() {
                    separator = !out.is_empty();
                } else {
                    if separator {
                        out.push('_');
                        separator = false;
                    }
                    out.push(ch);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        // The recognized vocabulary, shared by both fields:
        // a word recognized in one field is recognized in
        // the other, so only genuinely new vocabulary
        // reads unknown.
        const ONE_TIME: &[&str] = &[
            "free_credits",
            "free_credit",
            "one_time_credit",
            "one_time_credits",
            "credits",
            "credit",
            "credits_only",
            "signup_credits",
            "signup_credit",
            "sign_up_credits",
        ];
        const CARD: &[&str] = &["card_or_deposit", "card", "deposit"];
        const FREE_TIER: &[&str] = &["free_tier", "truly_free", "free"];
        let access = norm(access_section);
        let offer = norm(offer_type);
        let grant = grant_tokens_total.filter(|&g| g > 0);
        let stated = [access.as_deref(), offer.as_deref()];
        let in_vocab = |vocab: &[&str]| {
            stated
                .iter()
                .any(|word| word.is_some_and(|word| vocab.contains(&word)))
        };
        let unknown_vocab = stated.iter().any(|word| {
            word.is_some_and(|word| {
                !ONE_TIME.contains(&word) && !CARD.contains(&word) && !FREE_TIER.contains(&word)
            })
        });
        let one_time = grant.is_some() || in_vocab(ONE_TIME);
        let card_gate =
            requires_card == Some(true) || requires_deposit == Some(true) || in_vocab(CARD);
        let free_tier = in_vocab(FREE_TIER) || stated_free == Some(true);
        let kind = if one_time {
            StatedOfferKind::OneTimeCredit
        } else if unknown_vocab {
            StatedOfferKind::Unknown
        } else if card_gate {
            StatedOfferKind::CardOrDeposit
        } else if free_tier {
            StatedOfferKind::FreeTier
        } else {
            return None;
        };
        Some(Self {
            kind,
            // A grant size is only ever the stated one; a
            // non-credit kind carries none.
            grant_tokens_total: if kind == StatedOfferKind::OneTimeCredit {
                grant
            } else {
                None
            },
            note: note.filter(|n| !n.trim().is_empty()),
            requires_card,
            requires_deposit,
            claim_url: claim_url.filter(|u| !u.trim().is_empty()),
        })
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
    /// Free-tier quota limits stated by a catalog source, when
    /// it stated any. `None` is "not stated", never unlimited.
    pub stated_limits: Option<StatedLimits>,
    /// Stated offer (one-time credit / free tier / card or
    /// deposit gate) from a catalog source, when it stated
    /// one (wave 94 batch E). `None` is "not stated".
    pub stated_offer: Option<StatedOffer>,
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

    /// Strip positive capabilities contradicted by an explicit
    /// stated `false` (wave 44 audit B6). The effective
    /// tri-state already lets the negative win, but the
    /// positive left in `capabilities` still advertised the
    /// model as capable (model list, auto ordering, combo
    /// intersection). Ingest/merge sites call this so a spec
    /// never carries both statements; unrelated capabilities
    /// stay.
    pub fn strip_contradicted_capabilities(&mut self) {
        if self.supports_tools == Some(false) {
            self.capabilities.retain(|c| *c != Capability::Tools);
        }
        if self.supports_vision == Some(false) {
            self.capabilities.retain(|c| *c != Capability::Vision);
        }
    }

    /// Effective free/paid state. A known price is the most concrete
    /// statement and therefore wins over a separate free flag if sources
    /// conflict; with no known price, only an explicit free statement is
    /// advertised.
    pub fn effective_free(&self) -> Option<bool> {
        // Wave 94 batch E: a one-time credit grant is finite
        // and exhausts, so the route is never known-free for
        // budget/daily-free/free-only purposes, whatever
        // free flag or zero stated price sits beside the
        // grant (the atria shape: truly_free + 100M grant).
        if self.is_one_time_credit() {
            return Some(false);
        }
        let free = self.price_micros.map(|p| p.is_zero()).or(self.free);
        // Wave 95 batch C: unrecognized offer vocabulary
        // beside a free claim / zero price is unknown,
        // never known-free; a concrete paid statement
        // (positive price, free: false) still stands.
        if free == Some(true)
            && self
                .stated_offer
                .as_ref()
                .is_some_and(StatedOffer::blocks_known_free)
        {
            return None;
        }
        free
    }

    /// True when a catalog source states this model rides a
    /// finite one-time credit grant.
    pub fn is_one_time_credit(&self) -> bool {
        self.stated_offer
            .as_ref()
            .is_some_and(StatedOffer::is_one_time_credit)
    }

    /// True when the stated offer blocks every known-free
    /// reading (one-time credit or unrecognized
    /// vocabulary; see [`StatedOffer::blocks_known_free`]).
    pub fn offer_blocks_known_free(&self) -> bool {
        self.stated_offer
            .as_ref()
            .is_some_and(StatedOffer::blocks_known_free)
    }

    /// The stated price consumers may judge/advertise: a
    /// zero stated price beside a one-time credit grant
    /// (or unrecognized offer vocabulary) describes the
    /// grant window, not a recurring zero price, so it
    /// reads unknown rather than free. A positive stated
    /// price (the post-grant price) stands.
    pub fn effective_price_micros(&self) -> Option<PriceMicros> {
        self.price_micros
            .filter(|price| !(self.offer_blocks_known_free() && price.is_zero()))
    }
}

/// The reasoning-effort ladder, lowest to highest. These are the only
/// values a capability declaration may name; anything else is not a
/// level the router understands and is dropped fail-closed by
/// [`sanitize_effort_levels`].
pub const EFFORT_LADDER: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// Position of `level` on [`EFFORT_LADDER`], or `None` when it is not a
/// known level. Spelling is normalized (trim + ASCII-lowercase) and
/// the Anthropic alias `max` ranks as `xhigh`, mirroring the
/// translate crate's effort vocabulary. `none` / `disabled` are not
/// ladder levels: in translate they are an explicit disable,
/// distinct from `minimal`, so they rank nowhere.
pub fn effort_rank(level: &str) -> Option<usize> {
    let normalized = level.trim().to_ascii_lowercase();
    let canonical = if normalized == "max" {
        "xhigh"
    } else {
        normalized.as_str()
    };
    EFFORT_LADDER.iter().position(|&l| l == canonical)
}

/// Normalize a declared effort-level list into ladder order:
/// case/whitespace variants and the `max` alias canonicalize,
/// unknown values drop fail-closed (never claim a level the router
/// cannot order), duplicates collapse.
///
/// Returns `None` when the declaration is non-empty but contains no
/// recognized level and no explicit `none`/`disabled`: unknown
/// vocabulary is not evidence the model accepts no effort, and
/// collapsing it to `Some(vec![])` ("known to accept none") used to
/// strip `reasoning_effort` from every request. An explicitly empty
/// list, or one stating only `none`/`disabled`, is `Some(vec![])`.
pub fn sanitize_effort_levels(levels: &[String]) -> Option<Vec<String>> {
    let mut ranks: Vec<usize> = levels
        .iter()
        .filter_map(|l| effort_rank(l))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if ranks.is_empty()
        && !levels.is_empty()
        && !levels
            .iter()
            .any(|l| matches!(l.trim().to_ascii_lowercase().as_str(), "none" | "disabled"))
    {
        return None;
    }
    ranks.sort_unstable();
    Some(
        ranks
            .iter()
            .map(|&r| EFFORT_LADDER[r].to_string())
            .collect(),
    )
}

/// A capability a model may advertise. Every variant is positive
/// evidence only: a source (config declaration, catalog feed,
/// discovery entry) explicitly stated it. Absence is unknown,
/// never a stated negative, and no variant is ever derived from
/// the model id — an id containing `embed` or `tts` states
/// nothing. The side-endpoint variants (`Embeddings` …
/// `ImagesEdits`) gate the OpenAI-compatible side surfaces:
/// only a candidate whose declaration carries the matching
/// variant may serve that endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    Tools,
    Vision,
    AudioInput,
    VideoInput,
    Pdf,
    /// `POST /v1/embeddings`.
    Embeddings,
    /// `POST /v1/rerank`.
    Rerank,
    /// `POST /v1/moderations`.
    Moderations,
    /// `POST /v1/audio/speech` (text-to-speech).
    AudioSpeech,
    /// `POST /v1/audio/transcriptions` (speech-to-text).
    AudioTranscriptions,
    /// `POST /v1/audio/translations` (speech-to-English-text).
    AudioTranslations,
    /// `POST /v1/images/generations`.
    ImagesGenerations,
    /// `POST /v1/images/edits`.
    ImagesEdits,
}

impl Capability {
    /// Canonical stated spelling (config `capabilities = [...]`,
    /// catalog `capabilities` arrays, `GET /v1/models`).
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Tools => "tools",
            Capability::Vision => "vision",
            Capability::AudioInput => "audio_input",
            Capability::VideoInput => "video_input",
            Capability::Pdf => "pdf",
            Capability::Embeddings => "embeddings",
            Capability::Rerank => "rerank",
            Capability::Moderations => "moderations",
            Capability::AudioSpeech => "audio_speech",
            Capability::AudioTranscriptions => "audio_transcriptions",
            Capability::AudioTranslations => "audio_translations",
            Capability::ImagesGenerations => "images_generations",
            Capability::ImagesEdits => "images_edits",
        }
    }

    /// Parse one stated capability name. Case/whitespace variants
    /// and a small set of unambiguous aliases canonicalize;
    /// anything else is `None` — unknown vocabulary states
    /// nothing and is dropped fail-closed by tolerant ingest
    /// (config validation rejects it instead, so an operator
    /// typo is loud rather than silently ungated).
    pub fn parse_stated(raw: &str) -> Option<Self> {
        let name = raw.trim().to_ascii_lowercase().replace('-', "_");
        Some(match name.as_str() {
            "tools" | "tool_calling" | "function_calling" => Capability::Tools,
            "vision" | "image_input" => Capability::Vision,
            "audio_input" => Capability::AudioInput,
            "video_input" => Capability::VideoInput,
            "pdf" | "pdf_input" => Capability::Pdf,
            "embeddings" | "embedding" => Capability::Embeddings,
            "rerank" | "reranking" => Capability::Rerank,
            "moderations" | "moderation" => Capability::Moderations,
            "audio_speech" | "speech" | "tts" | "text_to_speech" => Capability::AudioSpeech,
            "audio_transcriptions"
            | "transcription"
            | "transcriptions"
            | "stt"
            | "speech_to_text" => Capability::AudioTranscriptions,
            // No bare `translation`/`translations` alias
            // (wave 57 audit): text translation is not this
            // audio operation, and an ambiguous stated name
            // must state nothing rather than gate the wrong
            // surface open.
            "audio_translations" | "speech_translation" | "audio_translation" => {
                Capability::AudioTranslations
            }
            "images_generations" | "image_generation" | "images" | "text_to_image" => {
                Capability::ImagesGenerations
            }
            "images_edits" | "image_edit" | "image_edits" | "image_editing" => {
                Capability::ImagesEdits
            }
            _ => return None,
        })
    }

    /// Every capability, in canonical order (for error messages
    /// and exhaustive tests).
    pub const ALL: [Capability; 13] = [
        Capability::Tools,
        Capability::Vision,
        Capability::AudioInput,
        Capability::VideoInput,
        Capability::Pdf,
        Capability::Embeddings,
        Capability::Rerank,
        Capability::Moderations,
        Capability::AudioSpeech,
        Capability::AudioTranscriptions,
        Capability::AudioTranslations,
        Capability::ImagesGenerations,
        Capability::ImagesEdits,
    ];
}

/// Parse a stated capability list tolerantly: recognized names
/// canonicalize and dedupe (first occurrence wins), unknown
/// names drop. Used by catalog/discovery ingest, where a feed
/// stating vocabulary this build does not know must degrade to
/// "not stated", never skip the entry or guess.
pub fn sanitize_capabilities(names: &[String]) -> Vec<Capability> {
    let mut out: Vec<Capability> = Vec::new();
    for name in names {
        if let Some(cap) = Capability::parse_stated(name) {
            if !out.contains(&cap) {
                out.push(cap);
            }
        }
    }
    out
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
            Some(levels(&["minimal", "low", "high"]))
        );
    }

    #[test]
    fn sanitize_normalizes_case_and_max_alias() {
        // M4: ["High"] used to sanitize to [] — "known to accept
        // none" — and strip effort from every request.
        assert_eq!(
            sanitize_effort_levels(&levels(&["High", " LOW ", "max"])),
            Some(levels(&["low", "high", "xhigh"]))
        );
        assert_eq!(effort_rank("Max"), effort_rank("xhigh"));
        assert_eq!(effort_rank(" high "), effort_rank("high"));
    }

    #[test]
    fn sanitize_unknown_only_is_unknown_not_known_none() {
        assert_eq!(
            sanitize_effort_levels(&levels(&["turbo", "medium", "ultra"])),
            Some(levels(&["medium"]))
        );
        // Unknown vocabulary alone: unknown capability, not none.
        assert_eq!(sanitize_effort_levels(&levels(&["turbo"])), None);
        // Explicitly empty, or stating only the disable spelling
        // (translate treats `none` as explicit disable, not as
        // `minimal`), is known-none.
        assert_eq!(sanitize_effort_levels(&[]), Some(Vec::new()));
        assert_eq!(sanitize_effort_levels(&levels(&["none"])), Some(Vec::new()));
        assert_eq!(
            sanitize_effort_levels(&levels(&["none", "low"])),
            Some(levels(&["low"]))
        );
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
            stated_limits: None,
            stated_offer: None,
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
    fn quality_score_out_of_range_drops_not_clamps() {
        // M5: >1.0 must not become a perfect 1000, negative not 0.
        assert_eq!(QualitySignal::stated(None, Some(1.5), None), None);
        assert_eq!(QualitySignal::stated(None, Some(-0.2), None), None);
        assert_eq!(QualitySignal::stated(None, Some(f64::NAN), None), None);
        let s = QualitySignal::stated(Some(QualityTier::Strong), Some(1.5), None).unwrap();
        assert_eq!(s.score(), None, "tier survives, bogus score drops");
        assert_eq!(
            QualitySignal::stated(None, Some(1.0), None)
                .unwrap()
                .score(),
            Some(1.0)
        );
        assert_eq!(
            QualitySignal::stated(None, Some(0.0), None)
                .unwrap()
                .score(),
            Some(0.0)
        );
    }

    #[test]
    fn stated_latency_zero_p50_and_samples_only_drop() {
        // M5: p50_ms=0 is a placeholder, not a measurement.
        assert_eq!(StatedLatency::stated(Some(0), None, Some(40)), None);
        let s = StatedLatency::stated(Some(0), Some(0.9), Some(40)).unwrap();
        assert_eq!(s.p50_ms, None);
        assert_eq!(s.success_rate(), Some(0.9));
        // Samples alone state no figure.
        assert_eq!(StatedLatency::stated(None, None, Some(40)), None);
    }

    #[allow(clippy::too_many_arguments)]
    fn limits(
        rpm: Option<u64>,
        rpd: Option<u64>,
        rpw: Option<u64>,
        rpmo: Option<u64>,
        tpm: Option<u64>,
        tpd: Option<u64>,
        tpw: Option<u64>,
        tpmo: Option<u64>,
    ) -> Option<StatedLimits> {
        StatedLimits::stated(
            rpm, rpd, rpw, rpmo, tpm, tpd, tpw, tpmo, None, None, None, None, None, None,
        )
    }

    #[test]
    fn stated_limits_fail_closed() {
        // Nothing stated at all: no struct, quota unknown.
        assert_eq!(limits(None, None, None, None, None, None, None, None), None);
        // Zero is a placeholder for unknown, never a quota of 0.
        assert_eq!(
            limits(Some(0), Some(0), None, None, None, None, None, None),
            None
        );
        let s = limits(Some(0), Some(50), None, None, None, None, None, None).unwrap();
        assert_eq!(s.rpm, None);
        assert_eq!(s.rpd, Some(50));
        assert!(s.has_quota());
        // A note alone (basis/reset/source) states no quota.
        let note = StatedLimits::stated(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("credits".into()),
            Some("  ".into()),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(!note.has_quota());
        assert_eq!(note.basis.as_deref(), Some("credits"));
        assert_eq!(note.reset_window, None, "blank note drops");
        assert_eq!(note.monthly_requests_estimate(), None);
    }

    #[test]
    fn monthly_estimate_only_from_daily_or_monthly() {
        // Daily only: ×30, labelled as the daily scaling.
        let s = limits(
            Some(20),
            Some(50),
            None,
            None,
            None,
            Some(1_000_000),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            s.monthly_requests_estimate(),
            Some(MonthlyEstimate {
                value: 1_500,
                basis: MonthlyEstimateBasis::StatedDailyTimes30,
            })
        );
        assert_eq!(s.monthly_tokens_estimate().unwrap().value, 30_000_000);
        // Monthly only: the stated figure itself.
        let s = limits(
            None,
            None,
            None,
            Some(900),
            None,
            None,
            None,
            Some(5_000_000),
        )
        .unwrap();
        assert_eq!(
            s.monthly_requests_estimate(),
            Some(MonthlyEstimate {
                value: 900,
                basis: MonthlyEstimateBasis::StatedMonthly,
            })
        );
        assert_eq!(s.monthly_tokens_estimate().unwrap().value, 5_000_000);
        // Both stated: the binding (smaller) cap wins, either way.
        let s = limits(None, Some(50), None, Some(900), None, None, None, None).unwrap();
        assert_eq!(
            s.monthly_requests_estimate(),
            Some(MonthlyEstimate {
                value: 900,
                basis: MonthlyEstimateBasis::MinOfDailyTimes30AndStatedMonthly,
            }),
            "monthly cap below daily x30 binds"
        );
        let s = limits(None, Some(10), None, Some(900), None, None, None, None).unwrap();
        assert_eq!(s.monthly_requests_estimate().unwrap().value, 300);
        // Minute/weekly/concurrency alone never scale to a month.
        let s = StatedLimits::stated(
            Some(300),
            None,
            Some(700),
            None,
            Some(8_000),
            None,
            Some(9_000_000),
            None,
            Some(2),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(s.has_quota());
        assert_eq!(s.monthly_requests_estimate(), None);
        assert_eq!(s.monthly_tokens_estimate(), None);
        // Overflow is unknown, not a wrapped/clamped figure —
        // unless a stated monthly cap binds below it anyway.
        let s = limits(None, Some(u64::MAX), None, None, None, None, None, None).unwrap();
        assert_eq!(s.monthly_requests_estimate(), None);
        let s = limits(None, Some(u64::MAX), None, Some(42), None, None, None, None).unwrap();
        assert_eq!(s.monthly_requests_estimate().unwrap().value, 42);
    }

    #[test]
    fn one_time_grant_is_not_quota_or_monthly_estimate() {
        // Wave 94 batch E: a finite grant alone states no
        // recurring quota and scales to no monthly figure.
        let s = StatedLimits::stated(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(5_000_000),
            Some("weighted tokens".into()),
        )
        .unwrap();
        assert!(!s.has_quota());
        assert_eq!(s.monthly_requests_estimate(), None);
        assert_eq!(s.monthly_tokens_estimate(), None);
        assert_eq!(s.grant_tokens_total, Some(5_000_000));
        assert_eq!(s.note.as_deref(), Some("weighted tokens"));
    }

    #[test]
    fn stated_offer_grant_wins_over_truly_free() {
        // The atria shape: truly_free + free + a 100M
        // one-time grant reads one-time credit, never a
        // recurring free tier.
        let offer = StatedOffer::derive(
            Some("truly_free"),
            Some("truly_free"),
            Some(true),
            Some(100_000_000),
            Some("one-time".into()),
            Some(false),
            None,
            Some("https://example.test/claim".into()),
        )
        .unwrap();
        assert_eq!(offer.kind, StatedOfferKind::OneTimeCredit);
        assert_eq!(offer.grant_tokens_total, Some(100_000_000));
        assert_eq!(offer.note.as_deref(), Some("one-time"));
        // free_credits with no stated size: one-time, size
        // not stated (never invented).
        let offer = StatedOffer::derive(
            Some("credits_only"),
            Some("free_credits"),
            None,
            None,
            None,
            Some(true),
            None,
            None,
        )
        .unwrap();
        assert_eq!(offer.kind, StatedOfferKind::OneTimeCredit);
        assert_eq!(offer.grant_tokens_total, None);
        assert_eq!(offer.requires_card, Some(true));
        // A card gate beats a free-tier label; unknown
        // vocabulary states unknown (wave 95 batch C).
        let offer = StatedOffer::derive(
            Some("truly_free"),
            Some("free_tier"),
            Some(true),
            None,
            None,
            Some(true),
            None,
            None,
        )
        .unwrap();
        assert_eq!(offer.kind, StatedOfferKind::CardOrDeposit);
        assert_eq!(
            StatedOffer::derive(
                Some("mystery"),
                Some("???"),
                None,
                None,
                None,
                None,
                None,
                None
            )
            .unwrap()
            .kind,
            StatedOfferKind::Unknown
        );
    }

    #[test]
    fn stated_offer_vocabulary_fail_closed_wave95() {
        // Wave 95 batch C: spaced spellings normalize to
        // underscores and the signup/credits-only vocabulary
        // is one-time credit; an unrecognized non-empty
        // offer/access beside `free: true` is unknown, never
        // a recurring free tier (trial_credits is the audit
        // case: a finite trial must not read daily-free).
        let derive = |access: Option<&str>, offer: Option<&str>, free: Option<bool>| {
            StatedOffer::derive(access, offer, free, None, None, None, None, None)
        };
        for (access, offer) in [
            (None, Some("free credits")),
            (None, Some("one time credit")),
            (None, Some("credits only")),
            (None, Some("signup credits")),
            (None, Some("SignUp Credits")),
            (Some("free credits"), None),
            (Some("credits only"), Some("free_tier")),
            (Some("signup credits"), None),
        ] {
            let offer = derive(access, offer, Some(true))
                .unwrap_or_else(|| panic!("{access:?}/{offer:?} states an offer"));
            assert_eq!(
                offer.kind.as_str(),
                "one_time_credit",
                "{access:?}/{offer:?}"
            );
            assert_eq!(offer.grant_tokens_total, None, "size never invented");
        }
        for (access, offer) in [
            (None, Some("trial_credits")),
            (Some("trial"), None),
            (Some("truly_free"), Some("trial_credits")),
            (Some("mystery_section"), Some("free_tier")),
            (None, Some("promotional_balance")),
        ] {
            let offer = derive(access, offer, Some(true))
                .unwrap_or_else(|| panic!("{access:?}/{offer:?} states an unknown offer"));
            assert_eq!(offer.kind.as_str(), "unknown", "{access:?}/{offer:?}");
        }
        // Unknown vocabulary alone states unknown, not
        // nothing; truly nothing stated stays None.
        assert_eq!(
            derive(Some("mystery"), Some("???"), None)
                .unwrap()
                .kind
                .as_str(),
            "unknown"
        );
        assert_eq!(derive(None, None, None), None);
        assert_eq!(derive(Some("  "), Some(""), None), None);
        // Known free vocabulary still reads free tier, in
        // either field, spaced or underscored.
        for (access, offer) in [
            (Some("truly_free"), None),
            (None, Some("free tier")),
            (Some("free tier"), None),
        ] {
            assert_eq!(
                derive(access, offer, Some(true)).unwrap().kind.as_str(),
                "free_tier",
                "{access:?}/{offer:?}"
            );
        }
        // An unknown offer beside free:true / a zero price
        // is not known-free and states no zero price.
        let mut spec = ModelSpec {
            id: "m".into(),
            name: None,
            context: None,
            max_output: None,
            capabilities: Vec::new(),
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free: Some(true),
            price_micros: Some(PriceMicros {
                prompt: 0,
                completion: 0,
            }),
            quality: None,
            stated_latency: None,
            stated_limits: None,
            stated_offer: derive(None, Some("trial_credits"), Some(true)),
        };
        assert_eq!(spec.effective_free(), None);
        assert_eq!(spec.effective_price_micros(), None);
        spec.price_micros = Some(PriceMicros {
            prompt: 100,
            completion: 200,
        });
        assert_eq!(spec.effective_price_micros(), spec.price_micros);
        // A positive stated price still reads known-paid:
        // unknown vocabulary blocks known-free, it does
        // not erase a concrete price.
        assert_eq!(spec.effective_free(), Some(false));
    }

    #[test]
    fn one_time_credit_is_never_effective_free_or_zero_priced() {
        let mut spec = ModelSpec {
            id: "m".into(),
            name: None,
            context: None,
            max_output: None,
            capabilities: Vec::new(),
            effort_levels: None,
            supports_tools: None,
            supports_vision: None,
            free: Some(true),
            price_micros: Some(PriceMicros {
                prompt: 0,
                completion: 0,
            }),
            quality: None,
            stated_latency: None,
            stated_limits: None,
            stated_offer: StatedOffer::derive(
                Some("credits_only"),
                Some("free_credits"),
                Some(true),
                Some(500_000),
                None,
                None,
                None,
                None,
            ),
        };
        assert!(spec.is_one_time_credit());
        assert_eq!(spec.effective_free(), Some(false));
        assert_eq!(spec.effective_price_micros(), None);
        // A positive stated price is the post-grant price
        // and stands.
        spec.price_micros = Some(PriceMicros {
            prompt: 100,
            completion: 200,
        });
        assert_eq!(spec.effective_price_micros(), spec.price_micros);
        assert_eq!(spec.effective_free(), Some(false));
    }

    #[test]
    fn rank_follows_the_ladder() {
        assert_eq!(effort_rank("minimal"), Some(0));
        assert_eq!(effort_rank("xhigh"), Some(4));
        assert_eq!(effort_rank("auto"), None);
    }

    #[test]
    fn capability_vocabulary_is_stated_only() {
        for cap in Capability::ALL {
            assert_eq!(Capability::parse_stated(cap.as_str()), Some(cap));
        }
        assert_eq!(
            Capability::parse_stated(" TTS "),
            Some(Capability::AudioSpeech)
        );
        assert_eq!(
            Capability::parse_stated("speech-to-text"),
            Some(Capability::AudioTranscriptions)
        );
        // Wave 55 batch B media parity vocabulary.
        assert_eq!(
            Capability::parse_stated("audio-translations"),
            Some(Capability::AudioTranslations)
        );
        assert_eq!(
            Capability::parse_stated("image_edit"),
            Some(Capability::ImagesEdits)
        );
        // Wave 57 audit: bare `translation`/`translations`
        // are ambiguous (text translation is not the audio
        // operation) and must state nothing; the audio-
        // qualified spellings keep working.
        assert_eq!(Capability::parse_stated("translation"), None);
        assert_eq!(Capability::parse_stated("translations"), None);
        assert_eq!(Capability::parse_stated(" Translation "), None);
        assert_eq!(
            Capability::parse_stated("audio_translation"),
            Some(Capability::AudioTranslations)
        );
        assert_eq!(
            Capability::parse_stated("speech_translation"),
            Some(Capability::AudioTranslations)
        );
        // Neighbouring capabilities never imply each other:
        // generations is not edits, transcription is not
        // translation.
        assert_ne!(
            Capability::parse_stated("images_generations"),
            Some(Capability::ImagesEdits)
        );
        assert_ne!(
            Capability::parse_stated("audio_transcriptions"),
            Some(Capability::AudioTranslations)
        );
        assert_eq!(Capability::parse_stated("embeding"), None);
        assert_eq!(Capability::parse_stated(""), None);
        assert_eq!(
            sanitize_capabilities(&levels(&["embeddings", "bogus", "embedding", "rerank"])),
            vec![Capability::Embeddings, Capability::Rerank],
            "unknown drops, aliases dedupe"
        );
    }
}
