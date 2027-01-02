//! Remote model-catalog synchronization (the `Vibe_Radar` feed).
//!
//! Both the legacy `providers` + `daily_free_chain` document and Vibe Radar's
//! `generated_at` + `provider_models` + `keyless_endpoints` document are
//! accepted. [`sync_remote_catalog`] fetches either shape on a bounded budget
//! and reconciles it into the [`Registry`]:
//!
//!   * **Credentials are preserved.** A provider id that already exists keeps
//!     its configured `transport` and `auth` (e.g. `env:OPENROUTER_API_KEY`);
//!     advertised models refresh catalog-owned providers or overlay file-backed
//!     and externally authored runtime providers.
//!   * **New catalog-only providers are SSRF-guarded** — only public `http://`
//!     / `https://` hosts are accepted — and registered as anonymous,
//!     passthrough OpenAI providers.
//!   * **Stale entries are removed** when they disappear from a
//!     collection explicitly present in the feed; an absent
//!     collection retains its previous contribution (see
//!     [`CatalogTracked`]). A valid-but-empty feed — every present
//!     collection an empty array — after a non-empty one is
//!     treated as a publish bug, not a delisting of everything:
//!     the last-good registrations, overlays, and chain are kept
//!     and the sync errors so the serve loop fast-retries (a feed
//!     that was always empty still applies as empty). A
//!     collection truncated at its count cap is present for
//!     additions/refresh but absent for deletions: entries in
//!     the truncated tail are retained, not
//!     delisted (retention is capped at twice the feed cap with
//!     least-recently-seen eviction, so a rotating truncated feed
//!     cannot grow the retained sets without bound), and a
//!     provider whose nested model list was cut
//!     by the shared model budget keeps its previous registration
//!     or overlay whole instead of being replaced by the partial
//!     list.
//!   * **Operator takeover ends catalog ownership.** Refresh,
//!     deregistration, and keyless overwrite apply only while a
//!     registration is still in anonymous catalog shape (no auth,
//!     keys, or headers); a credentialed registration is
//!     overlay-only and is never removed by the feed.
//!   * **`providers_catalog[]`** (Radar's discovered-provider list) is
//!     consumed narrowly: an entry auto-registers anonymously only when
//!     it states keyless + `truly_free` + `openai_compat`; every other
//!     entry overlays model metadata onto an already-configured
//!     provider and never registers or shadows credentials.
//!   * **`daily-free`** is upserted as a runtime combo from the resolvable
//!     legacy chain, OpenRouter free models, keyless endpoints, and
//!     auto-registered `providers_catalog` models (stated truly free
//!     under the qualifying condition), with a `free` alias when unset —
//!     but only while the catalog owns the name. An operator
//!     config-file or runtime `daily-free` combo is never clobbered
//!     or removed by a sync (an empty chain included).
//!
//! Config remains the source of truth for auth and endpoints; the catalog only
//! fills in model metadata and free-tier chains. Reads are snapshot reads, so a
//! swap is atomic from the request path's point of view.
//!
//! The applied collections are retained per collection in
//! [`CatalogTracked`] so the caller can persist a replayable
//! snapshot ([`CatalogTracked::snapshot_payload`]) and, after a
//! restart, replay it through the same apply path
//! ([`apply_catalog_snapshot`]) before the first fetch completes.
//!
//! Depends on: vibe-router-core, vibe-router-config (via the registry).

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use vibe_router_core::{
    Auth, Capability, Combo, ModelRegistry, ModelSpec, PriceMicros, StatedLatency, StatedLimits,
    StatedOffer, Transport, WireFormat,
};

use crate::pool::ProviderKeyPool;
use crate::{ConfigProvider, Registry};

/// Hard cap on the catalog response body (2 MB).
pub const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
/// Hard cap on the persisted catalog snapshot payload (8 MiB),
/// enforced on save *and* on replay/load. The retained
/// per-collection snapshot can exceed one feed body (collections
/// retained across partial feeds accumulate), so it gets its own,
/// larger bound: over it, saving is skipped with a warning and
/// the caller deletes any previously saved snapshot, so the
/// next restart simply starts from the first fetch again —
/// never a truncated, half-replayable payload, and never a
/// stale row resurrecting providers the live catalog has since
/// delisted. The storage
/// crate's load-side cap is the same value; a CLI test pins the
/// two together so they cannot drift.
pub const MAX_SNAPSHOT_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Bounded wall-clock budget for fetching the catalog.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Count caps per feed: the 2 MiB body cap bounds bytes, not
/// registry entries (a feed of tiny entries could still register
/// tens of thousands of providers/models). Excess is truncated
/// with a warning, never silently.
const MAX_FEED_PROVIDERS: usize = 2000;
const MAX_FEED_MODELS: usize = 20000;
const MAX_FEED_CHAIN: usize = 2000;
/// Clock-skew tolerance for the `generated_at` monotonic guard.
const GENERATED_AT_SKEW_SECS: i64 = 300;

/// Name of the auto-generated free-tier combo.
pub const DAILY_FREE_COMBO: &str = "daily-free";
/// Alias pointing at [`DAILY_FREE_COMBO`], registered only when unset.
pub const FREE_ALIAS: &str = "free";

/// Provider ids the catalog must never auto-register: the
/// catalog's own combo/alias names, plus the core reserved
/// ids — `auto` (the generated auto models, whose slash
/// variants a provider named `auto` would shadow; see
/// `crate::auto`) and `combo` / `alias` (the `owned_by`
/// values of virtual entries, which a real provider must
/// never be mistaken for). Overlaying an operator/file
/// provider that already owns such an id stays allowed at
/// the call sites.
fn reserved_provider_id(id: &str) -> bool {
    id == DAILY_FREE_COMBO || id == FREE_ALIAS || vibe_router_core::is_reserved_provider_id(id)
}

/// The `Vibe_Radar` catalog feed. Legacy and Radar-native fields coexist so a
/// mixed document remains backwards compatible.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RemoteCatalog {
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub generated_at: Option<serde_json::Value>,
    #[serde(default)]
    pub providers: Vec<CatalogProvider>,
    #[serde(default)]
    pub daily_free_chain: Vec<String>,
    #[serde(default)]
    pub provider_models: Vec<RadarProviderModel>,
    #[serde(default)]
    pub keyless_endpoints: Vec<RadarKeylessEndpoint>,
    /// Radar's multi-provider catalog (Round A): every discovered
    /// provider, free or not. Consumed under the careful policy in
    /// [`sync_remote_catalog`] — most entries overlay metadata only.
    #[serde(default)]
    pub providers_catalog: Vec<RadarCatalogProvider>,
}

/// One `providers_catalog[]` entry: a provider Radar discovered,
/// with its access terms stated. `requires_key == false` alone does
/// NOT mean usable (a card/deposit gate can still apply), which is
/// why `access_section` and `wire_format` gate auto-registration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarCatalogProvider {
    pub provider_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub trust_tier: Option<String>,
    /// `truly_free` | `card_or_deposit` | `credits_only` (stated).
    #[serde(default)]
    pub access_section: Option<String>,
    /// Stated key requirement. Absent = unknown, and unknown never
    /// auto-registers.
    #[serde(default)]
    pub requires_key: Option<bool>,
    #[serde(default)]
    pub claim_url: Option<String>,
    /// `openai_compat` | `cloudflare_workers_ai` | … (stated).
    #[serde(default)]
    pub wire_format: Option<String>,
    #[serde(default)]
    pub verification_status: Option<String>,
    #[serde(default)]
    pub models: Vec<RadarCatalogModel>,
}

impl RadarCatalogProvider {
    /// The only entries safe to register anonymously: stated
    /// keyless, stated truly free (no card/deposit/credits gate),
    /// and speaking the OpenAI wire format the transport serves.
    fn qualifies_anonymous(&self) -> bool {
        self.terms_qualify_anonymous()
            && self
                .base_url
                .as_deref()
                .is_some_and(|u| !u.trim().is_empty())
    }

    /// The access terms alone, without the base_url
    /// presence `qualifies_anonymous` also requires.
    /// Wave 174 batch B: the stated-content judgment
    /// splits the two — non-qualifying terms are a
    /// stated shrink, a qualifying entry whose
    /// base_url is absent or statically SSRF-rejected
    /// states nothing (see `stated_catalog_provider`).
    fn terms_qualify_anonymous(&self) -> bool {
        self.requires_key == Some(false)
            && self
                .access_section
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case("truly_free"))
            && self
                .wire_format
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case("openai_compat"))
    }
}

/// One model inside a `providers_catalog[]` entry. Extra feed fields
/// (`role_hint`, `billing`, …) are ignored tolerantly; `limits`
/// is consumed as the stated free-tier quota (see [`FeedLimits`]).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarCatalogModel {
    pub id: String,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quality_score: Option<f64>,
    #[serde(default)]
    pub quality_source: Option<String>,
    /// Stated price, canonical `{prompt, completion}` or a bare
    /// number (see [`parse_price_micros`]). Carried into the spec
    /// only for the auto-registered anonymous route; see
    /// [`RadarCatalogModel::to_spec`].
    #[serde(default, deserialize_with = "de_price_micros")]
    pub price_micros: Option<PriceMicros>,
    /// Stated probe latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_ms: Option<u64>,
    /// Stated median latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_p50_ms: Option<u64>,
    /// Samples behind the stated latency/success figures.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub samples: Option<u64>,
    /// Stated success fraction, 0.0..=1.0.
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub success_rate: Option<f64>,
    /// Stated free-tier quota limits. Absent = not stated.
    #[serde(default, deserialize_with = "de_limits")]
    pub limits: Option<FeedLimits>,
    /// Stated free claim on the model itself (wave 94 batch
    /// E). Beside a grant / credits offer it does not make
    /// the route recurring-free; see
    /// [`StatedOffer::derive`].
    #[serde(default)]
    pub free: Option<bool>,
    /// Stated billing offer (`offer_type`, card/deposit
    /// gates). Absent/malformed = not stated.
    #[serde(default, deserialize_with = "de_billing")]
    pub billing: Option<FeedBilling>,
    /// Stated capability names (`embeddings`, `rerank`,
    /// `moderations`, `audio_speech`, `audio_transcriptions`,
    /// `images_generations`, …). Positive evidence only: this
    /// is the sole catalog signal that lets a side endpoint
    /// route to the model; absent/malformed = none stated,
    /// never inferred from the id.
    #[serde(default, deserialize_with = "de_capabilities")]
    pub capabilities: Vec<String>,
}

/// True when an id-like name carries a control or
/// bidi/zero-width format character: the config schema's
/// `id_has_control` class (wave 122 batch C), mirrored
/// here so a feed id is judged exactly as an operator id
/// — such a name echoes raw into logs and the dashboard,
/// and a provider id with one silently loses its
/// `x-vibe-router-provider` header.
fn id_has_control(name: &str) -> bool {
    name.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    })
}

/// A catalog model id that can be addressed as
/// `provider/model`: empty ids, and ids carrying
/// whitespace or control/format characters anywhere, are
/// dropped in every feed shape instead of registering a
/// model no request can name (or, when they were a
/// provider's only "models", a model-less passthrough).
/// Wave 169 batch B: only the blank spelling was judged;
/// the config schema rejects whitespace/control model ids
/// because `provider/model` strings that look right
/// resolve nowhere (the request surface rejects control
/// characters and trims the model string), and discovery
/// drops the same class — yet the feed registered padded,
/// internal-whitespace, and control model ids, and a
/// provider_models/chain entry reduced to one counted as
/// stated content and dropped the last-good member.
fn usable_model_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(char::is_whitespace) && !id_has_control(id)
}

/// A catalog provider id that can own a registration: empty,
/// padded, `/`-carrying, or control/format-carrying ids
/// break the provider/model namespace and are skipped at
/// every registration site. Wave 168 batch B: the
/// stated-content judgment below uses this same rule — a
/// collection reduced to entries whose ids this rejects
/// registers and protects nothing, so counting it as
/// stated authorized stale cleanup to delist the last-good
/// contribution (the wave-167 whitespace-id shape, one
/// spelling over). Wave 169 batch B: the control/format
/// class config rejects was missing here, so a
/// control/bidi provider id registered and delisted
/// last-good the same way.
fn usable_provider_id(id: &str) -> bool {
    !id.trim().is_empty() && id == id.trim() && !id.contains('/') && !id_has_control(id)
}

/// A provider id whose entry states content for the
/// keep-last-good judgment: usable and not reserved. Wave
/// 172 batch B: a reserved id (`auto`/`combo`/`alias`,
/// which config and discovery reject outright, plus the
/// catalog's own `daily-free` combo and `free` alias)
/// never auto-registers from the feed, so a collection
/// reduced to only reserved ids registers and protects
/// nothing of its own — yet it counted as stated content
/// and authorized stale cleanup to delist the last-good
/// contribution beside usable collections, the wave-168
/// unusable-id shape one id class over. Registration and
/// overlay paths keep judging `usable_provider_id` plus
/// their own reserved arms, so a reserved entry beside a
/// usable one still overlays an operator provider that
/// already owns the id; only the stated-content judgment
/// excludes it. The deploy mirror/watchdog shape checks
/// judge the same rule before caching or installing a
/// publish, so a reserved-only publish can never displace
/// their last-good bytes either; widening this rule
/// without widening those checks (or the reverse) reopens
/// that poison. Pinned by
/// `reserved_id_collection_keeps_last_good_wave172`.
fn stated_provider_id(id: &str) -> bool {
    usable_provider_id(id) && !reserved_provider_id(id)
}

/// A daily-free chain string stating a concrete member:
/// unpadded, with a stated (usable, non-reserved)
/// provider id before the first `/` and a usable model
/// id after it. A padded, slashless,
/// whitespace/control-model, or reserved-provider string
/// can never resolve as a member, so it states nothing
/// (waves 168-169 and 172 batch B, as above). Whether the named
/// provider exists is not judged here: a stated chain
/// naming an unknown provider is a real shrink.
fn stated_chain_entry(entry: &str) -> bool {
    entry == entry.trim()
        && entry
            .split_once('/')
            .is_some_and(|(provider_id, model_id)| {
                stated_provider_id(provider_id) && usable_model_id(model_id)
            })
}

/// A parsed provider entry stating content for the
/// keep-last-good judgment: a stated id and at least one
/// usable model. Wave 173 batch B: an entry stating no
/// usable model (models absent, empty, or only
/// empty/whitespace/control ids) registers nothing,
/// overlays no specs, states no offer and no daily-free
/// candidate in any of the three provider collections —
/// every registration loop skips it as a model-less
/// passthrough — yet it counted as stated content, so a
/// collection reduced to only model-less entries
/// authorized stale cleanup and delisted its last-good
/// contribution beside usable collections, and a
/// model-less-only feed applied instead of erroring for
/// fast-retry: a publish glitch dropping every model
/// list wiped the catalog registrations exactly like
/// the all-malformed publish of wave 166, one entry
/// shape past the wave-172 reserved id. Registration
/// and overlay paths are unchanged, so a model-less
/// entry beside a usable one is still a real shrink
/// (its own registration deregisters, its overlay
/// empties), an explicitly empty collection still
/// delists, and a malformed entry with a readable id
/// still protects; only the stated-content judgment
/// requires a usable model. The deploy mirror/watchdog
/// shape checks judge the same rule before caching or
/// installing a publish, so a model-less-only publish
/// can never displace their last-good bytes either;
/// widening this rule without widening those checks (or
/// the reverse) reopens that poison. Pinned by
/// `model_less_collection_keeps_last_good_wave173`.
///
/// Wave 174 batch B: the wave-173 residual, judged
/// explicitly. An entry stating id + usable models
/// whose base_url is statically SSRF-rejected
/// ([`statically_safe_catalog_url`]: unparseable,
/// non-http(s), userinfo, hostless, localhost, or a
/// literal blocked IP) can never register, and its
/// own previous registration is already protected at
/// refresh, yet it counted as stated content, so a
/// collection reduced to such entries delisted its
/// last-good contribution beside usable collections
/// and an all-rejected feed applied instead of
/// erroring for fast-retry: a publish glitch
/// rewriting every base_url to an internal address
/// wiped the catalog exactly like the model-less
/// publish of wave 173, one entry shape past it. It
/// states nothing, in all three collections; for
/// providers_catalog only when the terms otherwise
/// qualify anonymously, an absent/blank base_url
/// under qualifying terms being the same shape. A
/// hostname that merely resolves privately is not
/// judged here: this judgment and the deploy
/// mirror/watchdog shape checks judge the bytes,
/// DNS is environment (and resolver-dependent, so
/// the mirror cannot replicate it), and the
/// registration-time check still protects the
/// entry's own id; a collection reduced to
/// DNS-rejected entries remains a stated shrink.
///
/// The other two residual shapes stay stated, by
/// the same own-id logic. Operator-disabled: the
/// feed entry is healthy and registrable, the
/// suppression is a local choice the mirror cannot
/// see, the operator already deregistered the id,
/// and counting the entry absent would keep serving
/// providers the feed removed. Non-qualifying
/// terms: a terms change (or unknown terms) must
/// deregister the anonymous route, including when
/// it is the collection's only entry and whatever
/// its base_url; counting it absent would retain a
/// free route the provider now gates. Registration
/// and overlay paths are unchanged, so a rejected
/// entry beside a usable one still overlays or
/// protects its own id and the shrink delists, an
/// explicitly empty collection still delists, and a
/// malformed entry with a readable id still
/// protects. One stateful exception: a rejected
/// entry naming a registration that already exists
/// states content, because the refresh/protection/
/// overlay for its own id does apply (an unchanged
/// URL refresh applies without an SSRF re-check, a
/// changed one keeps the previous registration
/// whole); only a rejected entry for a new id,
/// which can neither register nor refresh nor
/// overlay anything, states nothing. The deploy
/// mirror/watchdog shape checks judge the same
/// bytes rule before caching or installing a
/// publish; they cannot see the owned-id exception
/// and refuse such a publish, keeping their
/// last-good bytes, the safe direction. Widening
/// this rule without widening those checks (or the
/// reverse) reopens that poison. Pinned by
/// `unregistrable_collection_judged_wave174` and
/// the unchanged-URL refresh tests. Wave 176
/// batch B: the byte judges read an
/// ends-in-a-number host (`93.184.216.10.5`,
/// `example.123`, `example.0x10`, the
/// fullwidth-digit spelling) and a control/DEL/
/// bidi-carrying host as plain domains, while the
/// WHATWG parser here rejects both, so a publish
/// reduced to them overwrote the mirror/watchdog
/// last-good bytes with a feed this judgment states
/// nothing (plant); the byte judges now reject the
/// same spellings (a double trailing dot stays a
/// domain, as it parses here). Pinned by
/// `ends_in_number_and_control_hosts_state_nothing_wave176`.
/// Wave 177 batch B: IDNA mapping was invisible to
/// the byte judges one spelling over - a fullwidth
/// or circled `localhost` (or numeric host) maps
/// onto the blocked name here, and an invalid
/// punycode label, a combining-mark-initial label, a
/// ZWJ/ZWNJ-carrying label, or a private-use label
/// is an IDNA error here, yet all read as plain
/// domains there, so a publish reduced to them
/// overwrote the mirror/watchdog last-good bytes
/// (plant, 17 spellings). Both judges now normalize
/// each label through IDNA and validate punycode
/// round-trips before judging; valid unicode and
/// punycode hosts still pass there (plant). Pinned
/// by `idna_mapped_and_invalid_punycode_hosts_state_nothing_wave177`.
/// Wave 178 batch B: the authority past the host was
/// judged wider than the parser here one part over -
/// a non-ASCII digit port, a bracketed non-IPv6 host,
/// and a percent left after one decode read as stated
/// in the byte judges while this parser rejects all
/// three, and a superscript/5000-digit port or numeric
/// timestamp crashed them outright. Both judges now
/// bound the port as ASCII digits, require a bracketed
/// IPv6 literal as written, reject a leftover percent,
/// and state no watermark for an over-long numeric
/// timestamp. Pinned by
/// `authority_spellings_state_nothing_wave178`.
/// Wave 179 batch B: Python's IDNA2003 codec was
/// wider than the UTS46 parser here in four more
/// spellings - an Arabic-Indic/Hanifi digit label
/// (bidi class AN, raw or punycode-spelled), a
/// dot-lookalike nameprep maps onto a literal dot
/// inside the label, a format/unassigned character
/// the codec punycodes, and an RTL label beside a
/// digit/sign/currency-starting label (the UTS46
/// cross-label bidi rule) - all plain domains to the
/// byte judges, all rejected here, so a publish
/// reduced to them overwrote the mirror/watchdog
/// last-good bytes (plant, 37 spellings). Both judges
/// now screen label and decoded-punycode characters,
/// reject a normalized label carrying a dot, and
/// judge the cross-label rule. The same wave closed
/// the safe-direction residuals the other way: an
/// empty port, an empty userinfo, a numeric
/// double-trailing-dot domain (only a canonical
/// dotted quad still blocks there, as the blocked
/// check here strips the dots and parses it), and
/// ZWJ/ZWNJ in virama/Arabic-letter context now pass
/// the byte judges exactly as they parse here.
/// Pinned by `idna_codec_wider_spellings_wave179`.
/// Wave 180 batch B: the byte judges' codec bidi
/// tables are Unicode 3.2-era, one layer past
/// wave 179 - an RTL letter from a script added
/// since (Syriac Supplement, Cypriot, Adlam,
/// Arabic Extended-B) inside an LTR label, an RTL
/// label ending in a sign, and a character mapped
/// onto a separator or percent (fullwidth/small
/// percent, vertical presentation forms,
/// digit-zero-full-stop, alef symbol in an LTR
/// label) read as plain domains there, raw or
/// punycode-spelled, while this parser rejects
/// every one, so a publish reduced to them
/// overwrote the mirror/watchdog last-good bytes
/// (plant, 46 red checks; a 170,851-spelling
/// differential sweep found 2,026 poison
/// spellings). Both judges now judge the bidi
/// rule on the NFKC-mapped label, screen
/// characters whose iterated NFKC mapping carries
/// a dot or separator, and let the bidi rule
/// subsume the wave-179 blanket AN screen. The
/// digit-ending RTL residual closed the other
/// way: a Hebrew/Arabic label ending in a digit,
/// carrying AN, or mixing old and new RTL scripts
/// registers here and now passes both judges (a
/// bidi-only codec refusal the rule passes is
/// punycoded directly). Pinned by
/// `bidi_table_and_mapped_separator_spellings_wave180`.
fn stated_legacy_provider(provider: &CatalogProvider, registry: &Registry) -> bool {
    stated_provider_id(&provider.id)
        && provider.models.iter().any(|m| usable_model_id(&m.id))
        && (statically_safe_catalog_url(&provider.base_url)
            || registry.provider(&provider.id).is_some())
}

fn stated_catalog_provider(provider: &RadarCatalogProvider, registry: &Registry) -> bool {
    stated_provider_id(&provider.provider_id)
        && provider.models.iter().any(|m| usable_model_id(&m.id))
        && (!provider.terms_qualify_anonymous()
            || statically_safe_catalog_url(&normalize_radar_base_url(
                provider.base_url.as_deref().unwrap_or(""),
            ))
            || registry.provider(&provider.provider_id).is_some())
}

fn stated_keyless_endpoint(
    endpoint: &RadarKeylessEndpoint,
    assigned_id: Option<&str>,
    registry: &Registry,
    tracked: &CatalogTracked,
) -> bool {
    radar_provider_slug(&endpoint.name).is_some()
        && endpoint.models.iter().any(|m| usable_model_id(m.id()))
        && (statically_safe_catalog_url(&normalize_radar_base_url(&endpoint.base_url))
            || assigned_id.is_some_and(|id| {
                tracked.keyless_runtime.contains(id) || registry.provider(id).is_some()
            }))
}

fn any_stated_keyless_endpoint(
    endpoints: &[RadarKeylessEndpoint],
    registry: &Registry,
    tracked: &CatalogTracked,
) -> bool {
    let assigned = assign_keyless_ids(endpoints, &HashSet::new(), &tracked.keyless_id_assignments);
    endpoints
        .iter()
        .zip(&assigned)
        .any(|(endpoint, id)| stated_keyless_endpoint(endpoint, id.as_deref(), registry, tracked))
}

/// Whether a legacy/providers_catalog collection
/// states any entry, judging a duplicate id by its
/// first entry exactly as registration keeps the
/// first (wave 174 batch B): a model-less or
/// SSRF-rejected first entry shadowed a usable twin
/// that counted as stated while registering
/// nothing, delisting last-good beside usable
/// collections. Keyless endpoints need no such
/// rule: duplicate names are assigned distinct ids
/// and each can register. The deploy
/// mirror/watchdog checks judge duplicates the
/// same way.
fn any_stated_legacy_provider(providers: &[CatalogProvider], registry: &Registry) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    providers
        .iter()
        .filter(|p| usable_provider_id(&p.id) && seen.insert(p.id.as_str()))
        .any(|p| stated_legacy_provider(p, registry))
}

fn any_stated_catalog_provider(providers: &[RadarCatalogProvider], registry: &Registry) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    providers
        .iter()
        .filter(|p| usable_provider_id(&p.provider_id) && seen.insert(p.provider_id.as_str()))
        .any(|p| stated_catalog_provider(p, registry))
}

impl RadarCatalogModel {
    /// `free` is stated by the caller only for the auto-registered
    /// anonymous registration under the qualifying truly-free
    /// condition; overlay specs always pass `None` (the qualifying
    /// terms describe Radar's anonymous route, not an operator's
    /// configured one).
    fn to_spec(
        &self,
        free: Option<bool>,
        access_section: Option<&str>,
        claim_url: Option<&str>,
    ) -> Option<ModelSpec> {
        if !usable_model_id(&self.id) {
            return None;
        }
        Some(ModelSpec {
            id: self.id.clone(),
            name: None,
            context: nonzero_context_length(self.context_length),
            max_output: nonzero_limit(self.max_output),
            capabilities: stated_capabilities(
                self.supports_tools,
                self.supports_vision,
                &self.capabilities,
            ),
            effort_levels: None,
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            free,
            // Price rides along only on the auto-registered
            // anonymous route, where `free` is already stated under
            // the qualifying condition. On an overlay spec a stated
            // zero price would mark the operator's configured route
            // known-free (and budget-exempt) on the strength of
            // Radar's anonymous-route terms, which describe a
            // different route — the same reason overlay `free`
            // stays `None`.
            price_micros: if free == Some(true) {
                self.price_micros
            } else {
                None
            },
            quality: stated_quality(&self.tier, self.quality_score, &self.quality_source),
            stated_latency: stated_latency(
                self.latency_ms,
                self.latency_p50_ms,
                self.samples,
                self.success_rate,
            ),
            stated_limits: self.limits.as_ref().and_then(FeedLimits::to_stated),
            stated_offer: stated_offer(
                access_section,
                self.billing.as_ref(),
                self.free.or(free),
                self.limits.as_ref(),
                claim_url,
            ),
        })
    }
}

/// A provider advertised by the catalog.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogProvider {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<CatalogModel>,
}

/// A model advertised by the catalog.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogModel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Reasoning-effort levels the model accepts (see
    /// [`ModelSpec::effort_levels`] for the semantics). Absent in older
    /// feeds, which keeps them parsing unchanged as "unknown".
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    /// Explicit free statement from the feed. Absent = unknown; the id
    /// suffix is never promoted to a pricing claim.
    #[serde(default)]
    pub free: Option<bool>,
    /// Stated billing offer (wave 94 batch E).
    #[serde(default, deserialize_with = "de_billing")]
    pub billing: Option<FeedBilling>,
    /// Stated price, canonical `{prompt, completion}` or a bare
    /// number (see [`parse_price_micros`]).
    #[serde(default, deserialize_with = "de_price_micros")]
    pub price_micros: Option<PriceMicros>,
    /// Stated quality tier (`weak`/`standard`/`strong`) from Radar's
    /// benchmark/coding signals. Absent/unrecognized = unknown; the
    /// router never derives a tier from the id or parameter count.
    #[serde(default)]
    pub tier: Option<String>,
    /// Stated quality score, 0.0..=1.0 (out-of-range drops on ingest).
    #[serde(default)]
    pub quality_score: Option<f64>,
    /// Source of the tier/score statement, advertised verbatim.
    #[serde(default)]
    pub quality_source: Option<String>,
    /// Stated probe latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_ms: Option<u64>,
    /// Stated median latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_p50_ms: Option<u64>,
    /// Samples behind the stated latency/success figures.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub samples: Option<u64>,
    /// Stated success fraction, 0.0..=1.0.
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub success_rate: Option<f64>,
    /// Stated free-tier quota limits. Absent = not stated.
    #[serde(default, deserialize_with = "de_limits")]
    pub limits: Option<FeedLimits>,
    /// Stated capability names (`embeddings`, `rerank`,
    /// `moderations`, `audio_speech`, `audio_transcriptions`,
    /// `images_generations`, …). Positive evidence only: this
    /// is the sole catalog signal that lets a side endpoint
    /// route to the model; absent/malformed = none stated,
    /// never inferred from the id.
    #[serde(default, deserialize_with = "de_capabilities")]
    pub capabilities: Vec<String>,
}

impl CatalogModel {
    fn to_spec(&self) -> Option<ModelSpec> {
        if !usable_model_id(&self.id) {
            return None;
        }
        Some(ModelSpec {
            id: self.id.clone(),
            name: self.name.clone(),
            context: nonzero_limit(self.context),
            max_output: nonzero_limit(self.max_output),
            capabilities: stated_capabilities(
                self.supports_tools,
                self.supports_vision,
                &self.capabilities,
            ),
            // Unknown level strings are dropped fail-closed: the router
            // never advertises a level it cannot order on the ladder.
            effort_levels: self
                .effort_levels
                .as_ref()
                .and_then(|l| vibe_router_core::sanitize_effort_levels(l)),
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            free: self.free,
            price_micros: self.price_micros,
            quality: stated_quality(&self.tier, self.quality_score, &self.quality_source),
            stated_latency: stated_latency(
                self.latency_ms,
                self.latency_p50_ms,
                self.samples,
                self.success_rate,
            ),
            stated_limits: self.limits.as_ref().and_then(FeedLimits::to_stated),
            stated_offer: stated_offer(
                None,
                self.billing.as_ref(),
                self.free,
                self.limits.as_ref(),
                None,
            ),
        })
    }
}

/// A stated token limit, or `None` when the feed states 0: zero is
/// a placeholder for "unknown", never a real context/output window,
/// and `Some(0)` downstream reads as a known-empty window.
fn nonzero_limit(value: Option<u32>) -> Option<u32> {
    value.filter(|&v| v > 0)
}

/// [`nonzero_limit`] for the feed's `context_length` (u64 on the
/// wire, u32 in the spec; overflow also stays unknown).
fn nonzero_context_length(value: Option<u64>) -> Option<u32> {
    value.filter(|&v| v > 0).and_then(|v| u32::try_from(v).ok())
}

/// Build a quality signal from stated feed fields. Tolerant: an
/// unrecognized tier string is unknown, an out-of-range score drops
/// (never clamps into a perfection claim), and nothing stated means
/// `None` — never a guess.
fn stated_quality(
    tier: &Option<String>,
    score: Option<f64>,
    source: &Option<String>,
) -> Option<vibe_router_core::QualitySignal> {
    vibe_router_core::QualitySignal::stated(
        tier.as_deref()
            .and_then(vibe_router_core::QualityTier::parse),
        score,
        source.clone(),
    )
}

/// Tolerant `price_micros` parsing. The canonical shape is
/// `{prompt, completion}` (micro-dollars per million tokens), but
/// Radar also states a bare number. A bare `0` is a stated zero
/// price and maps to `{0, 0}`. A bare positive number is a stated
/// total with no prompt/completion split; inventing a split
/// (`prompt = completion = N`) would fabricate two prices the feed
/// never stated and double-count cost, so it is treated as price
/// unknown. Anything malformed (negative, string, partial object)
/// is likewise unknown — a price shape must never skip the whole
/// catalog entry.
pub(crate) fn parse_price_micros(value: &serde_json::Value) -> Option<PriceMicros> {
    match value {
        serde_json::Value::Object(map) => Some(PriceMicros {
            prompt: map.get("prompt")?.as_u64()?,
            completion: map.get("completion")?.as_u64()?,
        }),
        serde_json::Value::Number(n) if n.as_f64() == Some(0.0) => Some(PriceMicros {
            prompt: 0,
            completion: 0,
        }),
        _ => None,
    }
}

/// Serde adapter for [`parse_price_micros`]: never errors, so a
/// price shape the router does not understand degrades to unknown
/// instead of skipping the entry.
fn de_price_micros<'de, D>(deserializer: D) -> Result<Option<PriceMicros>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_price_micros))
}

/// Tolerant non-negative integer: JSON integers and integral floats
/// pass, anything else (negative, fractional, string, null) is
/// unknown. Never errors — a malformed latency/sample figure must
/// not skip the catalog entry carrying it.
fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_opt_u64))
}

pub(crate) fn parse_opt_u64(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0)
            .map(|f| f as u64)
    })
}

/// Tolerant float: numbers pass, anything else is unknown. Range
/// validation happens in [`StatedLatency::stated`].
fn de_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(|v| v.as_f64()))
}

/// Build stated latency from feed fields. `latency_p50_ms` (a real
/// median) wins over `latency_ms` (a single probe figure, carried
/// as the stated latency estimate when no median is stated).
fn stated_latency(
    latency_ms: Option<u64>,
    latency_p50_ms: Option<u64>,
    samples: Option<u64>,
    success_rate: Option<f64>,
) -> Option<StatedLatency> {
    StatedLatency::stated(latency_p50_ms.or(latency_ms), success_rate, samples)
}

/// The feed's stated free-tier `limits` object, retained as
/// stated so a snapshot replay re-derives the same
/// [`StatedLimits`]. Every dimension is independently optional;
/// absent/null/malformed is "not stated", never unlimited.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct FeedLimits {
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub rpm: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub rpd: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub rpw: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub rpmo: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub tpm: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub tpd: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub tpw: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub tpmo: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub concurrency: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub limit_basis: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub reset_window: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub limit_source: Option<String>,
    /// One-time credit grant in tokens (wave 94 batch E),
    /// retained as stated so snapshot replay re-derives the
    /// same offer. Absent/null = grant size not stated.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub grant_tokens_total: Option<u64>,
    /// The source's limit note, verbatim.
    #[serde(default, deserialize_with = "de_opt_string")]
    pub limit_note: Option<String>,
}

/// The feed's stated billing offer on a model (wave 94
/// batch E), retained as stated for snapshot replay.
/// Every field independently optional; absent/malformed
/// is "not stated".
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct FeedBilling {
    /// `free_credits` / `free_tier` / `card_or_deposit` / …
    /// (stated, verbatim; spaced spellings normalize and
    /// unknown vocabulary derives an unknown offer,
    /// fail-closed, in [`StatedOffer::derive`]).
    #[serde(default, deserialize_with = "de_opt_string")]
    pub offer_type: Option<String>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub requires_card: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub requires_deposit: Option<bool>,
}

/// Tolerant bool: booleans pass, anything else is unknown.
fn de_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(|v| v.as_bool()))
}

/// Tolerant `billing` parsing, like [`de_limits`]: an
/// object parses field-by-field, anything else is unknown.
fn de_billing<'de, D>(deserializer: D) -> Result<Option<FeedBilling>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_feed_billing))
}

pub(crate) fn parse_feed_billing(value: &serde_json::Value) -> Option<FeedBilling> {
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

/// Derive the stated offer for one feed model from its
/// access section, billing object, stated free claim,
/// limits (grant + note), and claim URL (wave 94 batch E).
fn stated_offer(
    access_section: Option<&str>,
    billing: Option<&FeedBilling>,
    stated_free: Option<bool>,
    limits: Option<&FeedLimits>,
    claim_url: Option<&str>,
) -> Option<StatedOffer> {
    StatedOffer::derive(
        access_section,
        billing.and_then(|b| b.offer_type.as_deref()),
        stated_free,
        limits.and_then(|l| l.grant_tokens_total),
        limits.and_then(|l| l.limit_note.clone()),
        billing.and_then(|b| b.requires_card),
        billing.and_then(|b| b.requires_deposit),
        claim_url.map(str::to_string),
    )
}

/// Stated offer from raw feed values (discovery entries
/// carry the same shapes as catalog models).
pub(crate) fn parse_stated_offer(
    access_section: Option<&str>,
    billing: Option<&serde_json::Value>,
    stated_free: Option<bool>,
    limits: Option<&serde_json::Value>,
    claim_url: Option<&str>,
) -> Option<StatedOffer> {
    let billing = billing.and_then(parse_feed_billing);
    let limits = limits.and_then(parse_feed_limits);
    stated_offer(
        access_section,
        billing.as_ref(),
        stated_free,
        limits.as_ref(),
        claim_url,
    )
}

/// Tolerant string: strings pass, anything else is unknown.
/// Never errors — one malformed note must not drop the stated
/// figures beside it.
fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(|v| v.as_str()).map(str::to_string))
}

impl FeedLimits {
    fn to_stated(&self) -> Option<StatedLimits> {
        StatedLimits::stated(
            self.rpm,
            self.rpd,
            self.rpw,
            self.rpmo,
            self.tpm,
            self.tpd,
            self.tpw,
            self.tpmo,
            self.concurrency,
            self.limit_basis.clone(),
            self.reset_window.clone(),
            self.limit_source.clone(),
            self.grant_tokens_total,
            self.limit_note.clone(),
        )
    }
}

/// Tolerant `limits` parsing: an object parses field-by-field
/// (each dimension independently tolerant, see [`de_opt_u64`]),
/// anything else — string, number, array — is unknown. Never
/// errors, so a limits shape the router does not understand
/// degrades to "not stated" instead of skipping the entry.
fn de_limits<'de, D>(deserializer: D) -> Result<Option<FeedLimits>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_feed_limits))
}

pub(crate) fn parse_feed_limits(value: &serde_json::Value) -> Option<FeedLimits> {
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

/// Stated limits from a raw feed `limits` value (discovery
/// entries carry the same shape as catalog models).
pub(crate) fn parse_stated_limits(value: &serde_json::Value) -> Option<StatedLimits> {
    parse_feed_limits(value).and_then(|limits| limits.to_stated())
}

/// Tolerant `capabilities` parsing: an array's string entries
/// are kept (bounded), anything else — a bare string, an object,
/// non-string entries — states nothing. Never errors, so a
/// capability shape the router does not understand degrades to
/// "none stated" instead of skipping the entry; unknown names
/// drop later in `sanitize_capabilities`, fail-closed.
fn de_capabilities<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .take(64)
                .collect()
        })
        .unwrap_or_default())
}

/// Positive capability evidence from stated tri-states plus the
/// stated capability-name list. A stated `false` also strips a
/// contradicted positive from the name list (wave 44 audit
/// B6), so the advertised list never claims what the
/// tri-state denies.
fn stated_capabilities(
    supports_tools: Option<bool>,
    supports_vision: Option<bool>,
    names: &[String],
) -> Vec<Capability> {
    let mut caps = vibe_router_core::sanitize_capabilities(names);
    if supports_tools == Some(true) && !caps.contains(&Capability::Tools) {
        caps.push(Capability::Tools);
    }
    if supports_vision == Some(true) && !caps.contains(&Capability::Vision) {
        caps.push(Capability::Vision);
    }
    // Wave 44 audit B6: an explicit stated false strips a
    // contradicted positive from the name list at ingest.
    if supports_tools == Some(false) {
        caps.retain(|c| *c != Capability::Tools);
    }
    if supports_vision == Some(false) {
        caps.retain(|c| *c != Capability::Vision);
    }
    caps
}

/// An OpenRouter `:free` model advertised by Vibe Radar.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarProviderModel {
    pub id: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub deal_type: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub claim_url: Option<String>,
    /// Reasoning-effort levels the model accepts (see
    /// [`ModelSpec::effort_levels`] for the semantics).
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Explicit free statement. `deal_type: "free"` is also a stated
    /// free claim; a `:free` id suffix by itself is not.
    #[serde(default)]
    pub free: Option<bool>,
    /// Stated billing offer (wave 94 batch E).
    #[serde(default, deserialize_with = "de_billing")]
    pub billing: Option<FeedBilling>,
    /// Stated price, canonical `{prompt, completion}` or a bare
    /// number (see [`parse_price_micros`]).
    #[serde(default, deserialize_with = "de_price_micros")]
    pub price_micros: Option<PriceMicros>,
    /// Stated quality tier (`weak`/`standard`/`strong`). See
    /// [`CatalogModel::tier`].
    #[serde(default)]
    pub tier: Option<String>,
    /// Stated quality score, 0.0..=1.0 (out-of-range drops on ingest).
    #[serde(default)]
    pub quality_score: Option<f64>,
    /// Source of the tier/score statement, advertised verbatim.
    #[serde(default)]
    pub quality_source: Option<String>,
    /// Stated probe latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_ms: Option<u64>,
    /// Stated median latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_p50_ms: Option<u64>,
    /// Samples behind the stated latency/success figures.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub samples: Option<u64>,
    /// Stated success fraction, 0.0..=1.0.
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub success_rate: Option<f64>,
    /// Stated free-tier quota limits. Absent = not stated.
    #[serde(default, deserialize_with = "de_limits")]
    pub limits: Option<FeedLimits>,
    /// Stated capability names (`embeddings`, `rerank`,
    /// `moderations`, `audio_speech`, `audio_transcriptions`,
    /// `images_generations`, …). Positive evidence only: this
    /// is the sole catalog signal that lets a side endpoint
    /// route to the model; absent/malformed = none stated,
    /// never inferred from the id.
    #[serde(default, deserialize_with = "de_capabilities")]
    pub capabilities: Vec<String>,
}

impl RadarProviderModel {
    /// Whether this entry may join `daily-free`. The collection is
    /// Radar's free-models list, so an entry with no free/price
    /// statement joins on the collection's claim — but an entry
    /// that itself states `free: false` or a positive price
    /// contradicts that claim and must not join, whatever the
    /// collection says. (A stated zero price with `free: false`
    /// still does not join: the explicit flag is the route claim.)
    fn daily_free_eligible(&self) -> bool {
        usable_model_id(&self.id)
            && self.free != Some(false)
            && !self.price_micros.is_some_and(|p| !p.is_zero())
            // Wave 94 batch E: a one-time credit entry never
            // joins daily-free, whatever free claim it states.
            && !stated_offer(
                None,
                self.billing.as_ref(),
                self.free,
                self.limits.as_ref(),
                self.claim_url.as_deref(),
            )
            .is_some_and(|offer| offer.blocks_known_free())
    }

    fn to_spec(&self) -> Option<ModelSpec> {
        if !usable_model_id(&self.id) {
            return None;
        }
        Some(ModelSpec {
            id: self.id.clone(),
            name: None,
            context: nonzero_context_length(self.context_length),
            max_output: nonzero_limit(self.max_output),
            capabilities: stated_capabilities(
                self.supports_tools,
                self.supports_vision,
                &self.capabilities,
            ),
            effort_levels: self
                .effort_levels
                .as_ref()
                .and_then(|l| vibe_router_core::sanitize_effort_levels(l)),
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            free: self.free.or_else(|| {
                self.deal_type
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case("free"))
                    .then_some(true)
            }),
            price_micros: self.price_micros,
            quality: stated_quality(&self.tier, self.quality_score, &self.quality_source),
            stated_latency: stated_latency(
                self.latency_ms,
                self.latency_p50_ms,
                self.samples,
                self.success_rate,
            ),
            stated_limits: self.limits.as_ref().and_then(FeedLimits::to_stated),
            stated_offer: stated_offer(
                None,
                self.billing.as_ref(),
                self.free.or_else(|| {
                    self.deal_type
                        .as_deref()
                        .is_some_and(|d| d.eq_ignore_ascii_case("free"))
                        .then_some(true)
                }),
                self.limits.as_ref(),
                self.claim_url.as_deref(),
            ),
        })
    }
}

/// A public keyless OpenAI-compatible endpoint advertised by Vibe Radar.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarKeylessEndpoint {
    pub name: String,
    pub base_url: String,
    pub models: Vec<KeylessModel>,
}

/// One keyless-endpoint model: a bare id string (the original feed
/// shape), or an object carrying stated metadata. Both parse; the
/// object form is how Radar states a tier for a keyless model.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum KeylessModel {
    Id(String),
    /// Boxed: the detailed shape is large beside the bare-id
    /// variant (clippy::large_enum_variant).
    Detailed(Box<KeylessModelDetailed>),
}

/// The object form of a keyless-endpoint model (see
/// [`KeylessModel`]).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct KeylessModelDetailed {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quality_score: Option<f64>,
    #[serde(default)]
    pub quality_source: Option<String>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Stated price, canonical `{prompt, completion}` or a bare
    /// number (see [`parse_price_micros`]).
    #[serde(default, deserialize_with = "de_price_micros")]
    pub price_micros: Option<PriceMicros>,
    /// Stated probe latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub latency_ms: Option<u64>,
    /// Stated median latency in milliseconds.
    #[serde(default, deserialize_with = "de_opt_u64")]
    latency_p50_ms: Option<u64>,
    /// Samples behind the stated latency/success figures.
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub samples: Option<u64>,
    /// Stated success fraction, 0.0..=1.0.
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub success_rate: Option<f64>,
    /// Stated free-tier quota limits. Absent = not stated.
    #[serde(default, deserialize_with = "de_limits")]
    pub limits: Option<FeedLimits>,
    /// Stated billing offer (wave 94 batch E): a grant
    /// beside the keyless free claim still reads one-time.
    #[serde(default, deserialize_with = "de_billing")]
    pub billing: Option<FeedBilling>,
    /// Stated capability names (`embeddings`, `rerank`,
    /// `moderations`, `audio_speech`, `audio_transcriptions`,
    /// `images_generations`, …). Positive evidence only: this
    /// is the sole catalog signal that lets a side endpoint
    /// route to the model; absent/malformed = none stated,
    /// never inferred from the id.
    #[serde(default, deserialize_with = "de_capabilities")]
    pub capabilities: Vec<String>,
}
impl KeylessModel {
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Detailed(detailed) => &detailed.id,
        }
    }

    fn to_spec(&self) -> Option<ModelSpec> {
        if !usable_model_id(self.id()) {
            return None;
        }
        // The feed explicitly classifies these endpoints as keyless;
        // that is a stated free claim, unlike an id suffix. Price
        // stays unknown unless the detailed shape states one.
        Some(match self {
            Self::Id(id) => ModelSpec {
                id: id.clone(),
                name: None,
                context: None,
                max_output: None,
                capabilities: Vec::new(),
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: Some(true),
                price_micros: None,
                quality: None,
                stated_latency: None,
                stated_limits: None,
                stated_offer: None,
            },
            Self::Detailed(detailed) => ModelSpec {
                id: detailed.id.clone(),
                name: detailed.name.clone(),
                context: nonzero_limit(detailed.context),
                max_output: nonzero_limit(detailed.max_output),
                capabilities: stated_capabilities(
                    detailed.supports_tools,
                    detailed.supports_vision,
                    &detailed.capabilities,
                ),
                effort_levels: None,
                supports_tools: detailed.supports_tools,
                supports_vision: detailed.supports_vision,
                free: Some(true),
                price_micros: detailed.price_micros,
                quality: stated_quality(
                    &detailed.tier,
                    detailed.quality_score,
                    &detailed.quality_source,
                ),
                stated_latency: stated_latency(
                    detailed.latency_ms,
                    detailed.latency_p50_ms,
                    detailed.samples,
                    detailed.success_rate,
                ),
                stated_limits: detailed.limits.as_ref().and_then(FeedLimits::to_stated),
                stated_offer: stated_offer(
                    None,
                    detailed.billing.as_ref(),
                    Some(true),
                    detailed.limits.as_ref(),
                    None,
                ),
            },
        })
    }
}

/// One catalog provider carrying a stated one-time credit
/// offer (wave 94 batch E), retained from the tracked
/// `providers_catalog` collection whether or not the
/// provider is registered: the free-tiers surface lists
/// the unregistered ones under `catalog_offers` so a
/// credits-only provider the router has no route to is
/// still told, clearly labelled one-time credit, with the
/// grant size only where the feed states one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogOffer {
    pub provider_id: String,
    pub name: String,
    /// Stated access section, verbatim when stated.
    pub access_section: Option<String>,
    pub claim_url: Option<String>,
    /// Per-model stated offers (one-time credit models
    /// only), feed order, deduped by model id.
    pub models: Vec<CatalogOfferModel>,
}

/// One model's stated one-time credit offer inside a
/// [`CatalogOffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogOfferModel {
    pub id: String,
    pub offer: StatedOffer,
}

impl CatalogOffer {
    /// The grant size when every model states the identical
    /// one; differing or unstated sizes have no honest
    /// provider-level value (`None` = size not stated as a
    /// single figure; per-model figures ride `models`).
    pub fn grant_tokens_total(&self) -> Option<u64> {
        let mut grants = self.models.iter().map(|m| m.offer.grant_tokens_total);
        match grants.next() {
            Some(Some(first)) if grants.all(|g| g == Some(first)) => Some(first),
            _ => None,
        }
    }

    /// The note when every model states the identical one.
    pub fn note(&self) -> Option<&str> {
        let mut notes = self.models.iter().map(|m| m.offer.note.as_deref());
        match notes.next() {
            Some(Some(first)) if notes.all(|n| n == Some(first)) => Some(first),
            _ => None,
        }
    }
}

/// Derive the retained catalog offer for one
/// `providers_catalog` entry: present only when at least
/// one model derives a one-time credit offer (a
/// `credits_only` section, a `free_credits` billing offer,
/// or a stated grant — grant presence wins over a
/// truly-free label). Nothing is invented: an unstated
/// grant size stays `None`.
fn catalog_offer(entry: &RadarCatalogProvider) -> Option<CatalogOffer> {
    let mut seen: HashSet<&str> = HashSet::new();
    let models: Vec<CatalogOfferModel> = entry
        .models
        .iter()
        .filter(|m| usable_model_id(&m.id) && seen.insert(m.id.as_str()))
        .filter_map(|m| {
            let offer = stated_offer(
                entry.access_section.as_deref(),
                m.billing.as_ref(),
                m.free,
                m.limits.as_ref(),
                entry.claim_url.as_deref(),
            )?;
            offer.is_one_time_credit().then(|| CatalogOfferModel {
                id: m.id.clone(),
                offer,
            })
        })
        .collect();
    (!models.is_empty()).then(|| CatalogOffer {
        provider_id: entry.provider_id.clone(),
        name: entry
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| entry.provider_id.clone()),
        access_section: entry.access_section.clone(),
        claim_url: entry.claim_url.clone().filter(|u| !u.trim().is_empty()),
        models,
    })
}

/// Catalog-sync ownership state carried between passes.
///
/// Provenance is per collection because stale cleanup is authorized
/// per collection: a feed that drops `providers_catalog` (rollback,
/// partial publish) must not deregister catalog registrations, and
/// an explicitly empty `providers_catalog: []` must not deregister
/// legacy/keyless ones. A single union set cannot tell those apart,
/// so runtime registrations, model overlays, and daily-free
/// candidates are each remembered under the collection that
/// contributed them; an absent collection retains its contribution
/// verbatim until it reappears.
#[derive(Debug, Default)]
pub struct CatalogTracked {
    legacy_runtime: HashSet<String>,
    catalog_runtime: HashSet<String>,
    keyless_runtime: HashSet<String>,
    legacy_overlays: HashMap<String, Vec<ModelSpec>>,
    provider_model_overlays: HashMap<String, Vec<ModelSpec>>,
    catalog_overlays: HashMap<String, Vec<ModelSpec>>,
    /// Monotonic count of applied syncs, and per-collection
    /// last-seen stamps (the sync counter at which an id last
    /// appeared in that collection's feed head) for the runtime
    /// and overlay ids above; `provider_model_seen` stamps model
    /// ids inside the provider_models overlay. Truncation
    /// retention is capped (see `cap_retention`): when a rotating
    /// truncated feed would grow a retained set past twice its
    /// feed cap, the least-recently-seen ids are evicted. The
    /// stamp maps are pruned to ids still tracked after every
    /// sync, so they cannot grow unboundedly themselves.
    sync_counter: u64,
    legacy_seen: HashMap<String, u64>,
    catalog_seen: HashMap<String, u64>,
    keyless_seen: HashMap<String, u64>,
    provider_model_seen: HashMap<String, u64>,
    daily_chain: Vec<String>,
    daily_provider_models: Vec<String>,
    daily_keyless: Vec<String>,
    /// Keyless id assignments from applied syncs, keyed by
    /// `(name, base_url)` exactly as the feed stated them.
    /// Sorted assignment alone renumbered a survivor when its
    /// bare-id sibling left the feed (`radar-foo-bar-2` became
    /// `radar-foo-bar`, retargeting combos/aliases); consulting
    /// this map first keeps an endpoint on its previous id
    /// while that id is still free. In-memory only — a restart
    /// re-derives from the retained snapshot feed, which lists
    /// the same endpoints, so ids are stable across restarts
    /// too unless the snapshot itself shrank. Merged (never
    /// replaced) on applied syncs, so absent/truncated/
    /// malformed collections retain their assignments; capped
    /// at twice the feed cap.
    keyless_id_assignments: HashMap<(String, String), String>,
    daily_catalog: Vec<String>,
    /// Retained one-time credit catalog offers (wave 94
    /// batch E), per the same provenance rule as the
    /// overlays: present collection replaces (truncated
    /// retains the tail), absent retains verbatim.
    catalog_offers: Vec<CatalogOffer>,
    /// True while the runtime `daily-free` combo is this sync's
    /// own writing. The combo is not persisted, so a restart
    /// starts unowned and any runtime combo found then is the
    /// operator's (restored from storage) — never clobbered.
    daily_free_owned: bool,
    /// The exact combo this sync last wrote, so an operator
    /// overwrite of a catalog-created `daily-free` is detected
    /// (existing combo differs) and ownership ends instead of
    /// the next sync clobbering the operator's chain.
    daily_free_written: Option<Combo>,
    /// Newest feed `generated_at` (epoch seconds) applied so far:
    /// a mirror serving an older snapshot must not roll the
    /// registry back. Persisted alongside the snapshot (see
    /// [`CatalogTracked::snapshot_payload`]) and re-seeded on
    /// restart, so the guard survives the process.
    last_feed_generated_at: Option<i64>,
    /// Retained raw snapshot collections, one per feed collection,
    /// updated only when that collection is present in an applied
    /// feed — the same provenance rule as the ownership state
    /// above. Replaying the assembled snapshot document through
    /// the ordinary apply path rebuilds exactly the registrations,
    /// overlays, and daily-free chain the live syncs built,
    /// including partial-feed retention: an absent collection in
    /// the last feed still contributes its retained snapshot here.
    /// Stored serialized (not as `serde_json::Value` trees): the
    /// retained snapshot lives for the process lifetime and is
    /// re-assembled on every sync, so it is kept in the compact
    /// form it is persisted in — no deep clone + re-serialize of
    /// every collection per sync.
    snapshot_providers: Option<Box<str>>,
    snapshot_daily_free_chain: Option<Box<str>>,
    snapshot_provider_models: Option<Box<str>>,
    snapshot_keyless_endpoints: Option<Box<str>>,
    snapshot_providers_catalog: Option<Box<str>>,
    /// Raw `generated_at` / `updated_at` from the newest applied
    /// feed that stated either, retained so a replay derives the
    /// same watermark the live sync did.
    snapshot_generated_at: Option<Box<str>>,
    snapshot_updated_at: Option<Box<str>>,
}

/// Which collections were present in the applied feed, for
/// [`CatalogTracked::cap_retention`]: only a present collection's
/// retained set can have grown, and only it is capped.
#[derive(Debug, Clone, Copy, Default)]
struct RetentionPresent {
    legacy: bool,
    catalog: bool,
    keyless: bool,
    provider_models: bool,
}

impl CatalogTracked {
    /// True when `id` is a runtime registration this sync state owns
    /// (under any collection).
    pub fn contains(&self, id: &str) -> bool {
        self.legacy_runtime.contains(id)
            || self.catalog_runtime.contains(id)
            || self.keyless_runtime.contains(id)
    }

    /// Number of owned runtime registrations.
    pub fn len(&self) -> usize {
        self.legacy_runtime
            .union(&self.catalog_runtime)
            .chain(self.keyless_runtime.iter())
            .collect::<HashSet<_>>()
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True when an earlier applied feed contributed anything —
    /// a registration, an overlay, a daily-free candidate, or
    /// ownership of the `daily-free` combo. The empty-feed guard
    /// keys off this: with no previous contribution there is no
    /// last-good state to keep, so an empty feed applies as
    /// empty instead of erroring.
    fn has_contribution(&self) -> bool {
        !self.is_empty()
            || !self.legacy_overlays.is_empty()
            || !self.provider_model_overlays.is_empty()
            || !self.catalog_overlays.is_empty()
            || !self.daily_chain.is_empty()
            || !self.daily_provider_models.is_empty()
            || !self.daily_keyless.is_empty()
            || !self.daily_catalog.is_empty()
            || !self.catalog_offers.is_empty()
            || !self.keyless_id_assignments.is_empty()
            || self.daily_free_owned
    }

    /// Bound truncation retention. A truncated collection retains
    /// its unseen tail, so a rotating truncated feed (a fresh
    /// head every sync, the previous head retained) grew the
    /// runtime ownership sets, the overlay maps, and the
    /// provider_models overlay without bound for the life of the
    /// process — the daily-free candidate lists were already
    /// capped (`cap_retained`), these were not. Each present
    /// collection's retained set is capped at twice its feed cap
    /// (a full head plus a full retained tail); excess evicts
    /// least-recently-seen first (per-id last-seen sync stamps),
    /// logging when the cap bites. Evicted anonymous runtime
    /// registrations are deregistered (a registration another
    /// collection still owns, or one the operator took over with
    /// credentials, is only untracked, never removed), their
    /// daily-free candidates are pruned, and evicted overlays are
    /// removed from the registry (recomputed from any remaining
    /// overlay source). Absent collections are not capped: their
    /// contribution is retained verbatim and cannot grow while
    /// absent. A non-truncated present collection has already
    /// cleaned up fully, so the cap does not bite there.
    fn cap_retention(
        &mut self,
        registry: &Registry,
        present: RetentionPresent,
        provider_cap: usize,
        model_cap: usize,
    ) {
        // One atomic publish for every eviction below (nests
        // inside the reconcile batch when called from it).
        let _batch = registry.batch();

        // Runtime ownership sets.
        let evict_legacy = if present.legacy {
            lru_evictions(
                self.legacy_runtime.iter(),
                &self.legacy_seen,
                provider_cap,
                "legacy runtime",
            )
        } else {
            Vec::new()
        };
        let evict_catalog = if present.catalog {
            lru_evictions(
                self.catalog_runtime.iter(),
                &self.catalog_seen,
                provider_cap,
                "providers_catalog runtime",
            )
        } else {
            Vec::new()
        };
        let evict_keyless = if present.keyless {
            lru_evictions(
                self.keyless_runtime.iter(),
                &self.keyless_seen,
                provider_cap,
                "keyless runtime",
            )
        } else {
            Vec::new()
        };
        for id in &evict_legacy {
            self.legacy_runtime.remove(id);
        }
        for id in &evict_catalog {
            self.catalog_runtime.remove(id);
        }
        for id in &evict_keyless {
            self.keyless_runtime.remove(id);
        }
        let mut deregistered: Vec<String> = Vec::new();
        for id in evict_legacy
            .into_iter()
            .chain(evict_catalog)
            .chain(evict_keyless)
        {
            if self.contains(&id) {
                // Another collection still owns this registration.
                continue;
            }
            // Conditional removal, as in stale cleanup: only a
            // still-anonymous catalog registration is removed; a
            // credentialed takeover is merely untracked (above).
            if registry.remove_runtime_provider_if(&id, |current| {
                current.is_some_and(is_anonymous_catalog_shape)
            }) {
                deregistered.push(id);
            }
        }
        if !deregistered.is_empty() {
            // Candidates naming a deregistered provider can never
            // resolve again; prune them so they do not crowd the
            // retained daily-free lists.
            let gone: HashSet<&str> = deregistered.iter().map(String::as_str).collect();
            for list in [
                &mut self.daily_chain,
                &mut self.daily_provider_models,
                &mut self.daily_keyless,
                &mut self.daily_catalog,
            ] {
                list.retain(|candidate| {
                    candidate
                        .split_once('/')
                        .is_none_or(|(provider, _)| !gone.contains(provider))
                });
            }
        }

        // Overlay maps. provider_model_overlays is keyed by the
        // single openrouter id by construction, so its growth is
        // the spec list, capped per model id.
        let mut affected_overlays: HashSet<String> = HashSet::new();
        if present.legacy {
            for id in lru_evictions(
                self.legacy_overlays.keys(),
                &self.legacy_seen,
                provider_cap,
                "legacy overlays",
            ) {
                self.legacy_overlays.remove(&id);
                affected_overlays.insert(id);
            }
        }
        if present.catalog {
            for id in lru_evictions(
                self.catalog_overlays.keys(),
                &self.catalog_seen,
                provider_cap,
                "providers_catalog overlays",
            ) {
                self.catalog_overlays.remove(&id);
                affected_overlays.insert(id);
            }
        }
        if present.provider_models {
            for (id, specs) in self.provider_model_overlays.iter_mut() {
                let evicted: HashSet<String> = lru_evictions(
                    specs.iter().map(|m| &m.id),
                    &self.provider_model_seen,
                    model_cap,
                    "provider_models overlay models",
                )
                .into_iter()
                .collect();
                if !evicted.is_empty() {
                    specs.retain(|m| !evicted.contains(&m.id));
                    affected_overlays.insert(id.clone());
                }
            }
        }
        // The merged overlays were already applied to the
        // registry this sync, and truncation suppresses the
        // ordinary overlay-removal pass — so an eviction must
        // explicitly recompute (or drop) the registry overlay
        // from the sources that remain.
        for id in affected_overlays {
            let mut merged: Vec<ModelSpec> = Vec::new();
            for source in [
                &self.legacy_overlays,
                &self.provider_model_overlays,
                &self.catalog_overlays,
            ] {
                if let Some(specs) = source.get(&id) {
                    merged.extend(specs.iter().cloned());
                }
            }
            if merged.is_empty() {
                registry.remove_catalog_models(&id);
            } else {
                registry.set_catalog_models(&id, merged);
            }
        }

        // Retained catalog offers (wave 94 batch E) bound
        // the same way when the catalog collection is
        // present: a rotating truncated feed cannot grow
        // the retained offers without bound.
        if present.catalog {
            let evicted: HashSet<String> = lru_evictions(
                self.catalog_offers.iter().map(|o| &o.provider_id),
                &self.catalog_seen,
                provider_cap,
                "providers_catalog offers",
            )
            .into_iter()
            .collect();
            if !evicted.is_empty() {
                self.catalog_offers
                    .retain(|offer| !evicted.contains(&offer.provider_id));
            }
        }

        // Prune the last-seen stamps to ids still tracked, so
        // the stamp maps stay bounded by the sets they describe
        // (ids seen in a head but never retained drop out here).
        let keep_legacy: HashSet<&str> = self
            .legacy_runtime
            .iter()
            .map(String::as_str)
            .chain(self.legacy_overlays.keys().map(String::as_str))
            .collect();
        self.legacy_seen
            .retain(|id, _| keep_legacy.contains(id.as_str()));
        let keep_catalog: HashSet<&str> = self
            .catalog_runtime
            .iter()
            .map(String::as_str)
            .chain(self.catalog_overlays.keys().map(String::as_str))
            .chain(
                self.catalog_offers
                    .iter()
                    .map(|offer| offer.provider_id.as_str()),
            )
            .collect();
        self.catalog_seen
            .retain(|id, _| keep_catalog.contains(id.as_str()));
        let keep_keyless: HashSet<&str> = self.keyless_runtime.iter().map(String::as_str).collect();
        self.keyless_seen
            .retain(|id, _| keep_keyless.contains(id.as_str()));
        let keep_models: HashSet<&str> = self
            .provider_model_overlays
            .values()
            .flat_map(|specs| specs.iter().map(|m| m.id.as_str()))
            .collect();
        self.provider_model_seen
            .retain(|id, _| keep_models.contains(id.as_str()));
    }

    /// Newest feed `generated_at` applied so far (epoch seconds),
    /// for persisting alongside the snapshot.
    pub fn feed_generated_at(&self) -> Option<i64> {
        self.last_feed_generated_at
    }

    /// Seed the stale-feed watermark from a persisted value (the
    /// stored snapshot's `generated_at`, after replay): the
    /// watermark only ever moves forward, so this takes the max
    /// of the replayed and stored values. A stale feed arriving
    /// after a restart is then rejected exactly as it would have
    /// been before the restart.
    ///
    /// The stored value is clamped exactly like a live feed's
    /// timestamp (now + skew): it comes from a database row, and
    /// a far-future value — poisoned, hand-edited, or written by
    /// a clock-skewed process — must not freeze catalog sync
    /// forever by making every real feed look stale.
    pub fn seed_feed_generated_at(&mut self, stored: Option<i64>) {
        if let Some(stored) = stored {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(stored);
            let clamped = stored.min(now.saturating_add(GENERATED_AT_SKEW_SECS));
            self.last_feed_generated_at = Some(
                self.last_feed_generated_at
                    .map_or(clamped, |last| last.max(clamped)),
            );
        }
    }

    /// Assemble the retained collections into a replayable
    /// snapshot payload for `url`, or `None` when nothing has
    /// been applied yet — or when the payload exceeds
    /// [`MAX_SNAPSHOT_PAYLOAD_BYTES`], in which case saving is
    /// skipped (with a warning) rather than persisting a
    /// truncated document that would replay as a partial feed
    /// and deregister the rest. Callers persisting the snapshot
    /// should use [`CatalogTracked::snapshot_payload_checked`]:
    /// the over-cap case must delete any previously saved
    /// snapshot, or a restart would replay the stale row and
    /// resurrect providers delisted since it was saved.
    pub fn snapshot_payload(&self, url: &str) -> Option<String> {
        match self.snapshot_payload_checked(url) {
            CatalogSnapshotPayload::Payload(payload) => Some(payload),
            CatalogSnapshotPayload::NothingApplied | CatalogSnapshotPayload::OverCap => None,
        }
    }

    /// [`CatalogTracked::snapshot_payload`] with the two `None`
    /// cases distinguished: nothing applied yet (leave any saved
    /// snapshot alone) versus over the payload cap (the caller
    /// must delete the saved snapshot — see
    /// [`CatalogSnapshotPayload::OverCap`]).
    pub fn snapshot_payload_checked(&self, url: &str) -> CatalogSnapshotPayload {
        // Assembled by concatenation from the serialized retained
        // collections, in the sorted key order the previous
        // `serde_json::Map` assembly produced, so payload bytes
        // are unchanged (the CLI hash check relies on the
        // replay/re-snapshot fixed point).
        let fields: [(&str, Option<&str>); 7] = [
            (
                "daily_free_chain",
                self.snapshot_daily_free_chain.as_deref(),
            ),
            ("generated_at", self.snapshot_generated_at.as_deref()),
            (
                "keyless_endpoints",
                self.snapshot_keyless_endpoints.as_deref(),
            ),
            ("provider_models", self.snapshot_provider_models.as_deref()),
            ("providers", self.snapshot_providers.as_deref()),
            (
                "providers_catalog",
                self.snapshot_providers_catalog.as_deref(),
            ),
            ("updated_at", self.snapshot_updated_at.as_deref()),
        ];
        if self.snapshot_providers.is_none()
            && self.snapshot_daily_free_chain.is_none()
            && self.snapshot_provider_models.is_none()
            && self.snapshot_keyless_endpoints.is_none()
            && self.snapshot_providers_catalog.is_none()
        {
            return CatalogSnapshotPayload::NothingApplied;
        }
        let url_json = serde_json::Value::String(url.to_string()).to_string();
        let mut payload = String::from("{");
        let mut first = true;
        for (key, value) in fields {
            if let Some(value) = value {
                if !first {
                    payload.push(',');
                }
                first = false;
                payload.push('"');
                payload.push_str(key);
                payload.push_str("\":");
                payload.push_str(value);
            }
        }
        if !first {
            payload.push(',');
        }
        payload.push_str("\"url\":");
        payload.push_str(&url_json);
        payload.push('}');
        if payload.len() > MAX_SNAPSHOT_PAYLOAD_BYTES {
            tracing::warn!(
                bytes = payload.len(),
                cap = MAX_SNAPSHOT_PAYLOAD_BYTES,
                "catalog snapshot exceeds payload cap; skipping save"
            );
            return CatalogSnapshotPayload::OverCap;
        }
        CatalogSnapshotPayload::Payload(payload)
    }
}

/// Outcome of assembling a replayable catalog snapshot payload
/// (see [`CatalogTracked::snapshot_payload_checked`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogSnapshotPayload {
    /// No collection has been applied yet: nothing to save, and
    /// any previously saved snapshot is left alone.
    NothingApplied,
    /// A replayable payload within the cap: save it.
    Payload(String),
    /// The assembled payload exceeds
    /// [`MAX_SNAPSHOT_PAYLOAD_BYTES`]: saving is skipped, and
    /// the caller must delete any previously saved snapshot so a
    /// restart starts from the first fetch instead of replaying
    /// a stale row that resurrects delisted providers.
    OverCap,
}

/// The shape of a catalog-owned anonymous registration: no auth, no
/// keys, no custom headers (headers can carry credentials too).
/// Refresh/deregister/overwrite branches apply ONLY while the
/// existing registration is still in this shape. Once the operator
/// overwrites a catalog-registered id with their own credentials
/// (dashboard/API), the entry becomes overlay-only: the feed must
/// never redirect operator credentials to a feed-stated base_url,
/// replace the operator's model list, or deregister their provider
/// when terms change or the entry disappears.
fn is_anonymous_catalog_shape(p: &ConfigProvider) -> bool {
    // A billing declaration is operator authorship too: an
    // anonymous registration never carries one, so a provider
    // the operator marked `billing = "subscription"` (even with
    // no auth/headers) is not catalog-owned shape to clobber.
    // A data-policy declaration is the same: the catalog feed
    // carries no policy metadata, so a declared
    // `[providers.data_policy]` can only be the operator's,
    // and sync must never overwrite or deregister it.
    matches!(p.auth, Auth::None)
        && p.key_pool.is_empty()
        && p.transport.headers.is_empty()
        && p.billing.is_none()
        && p.data_policy.is_none()
}

/// Run one catalog sync/replay future, converting a panic into
/// the `Err` the serve loop already handles (log + backoff +
/// retry). Delegates to [`crate::contain_panic`], which carries
/// the `AssertUnwindSafe` justification; the catalog-specific
/// part is only the error suffix — the previous snapshot stands
/// and the next sync reconciles from the tracked state.
pub(crate) async fn contain_sync_panic<F>(fut: F) -> Result<usize, String>
where
    F: std::future::Future<Output = Result<usize, String>>,
{
    match crate::contain_panic("catalog sync", fut).await {
        Ok(result) => result,
        Err(e) => Err(format!("{e}; keeping previous snapshot")),
    }
}

/// Fetch the catalog at `url` and reconcile it into `registry`. Returns the
/// number of providers registered or merged. `tracked` carries the
/// catalog-owned registrations/overlays/candidates from earlier passes,
/// per collection, so stale ones can be removed — but only for a
/// collection explicitly present in this feed. Collection absence
/// (rollback, partial publish) retains that collection's previous
/// contribution untouched; an explicitly present empty collection
/// authorizes its cleanup — unless every present collection is
/// empty while an earlier feed contributed state, which is a
/// valid-but-empty publish bug: last-good is kept whole and the
/// sync errors for fast retry instead of zeroing the catalog
/// providers while absent collections' overlays linger. A
/// malformed entry with a readable id
/// counts as present for cleanup purposes: its previous registration
/// is kept rather than deregistered for a parse error. A collection
/// truncated at its count cap is present for additions/refresh but
/// absent for deletions: tail entries are retained, not delisted,
/// and a provider whose nested model list was cut by the shared
/// model budget keeps its previous registration or overlay whole.
///
/// The reconcile body runs as one registry batch: readers keep the
/// pre-sync snapshot until the whole sync publishes atomically (one
/// rebuild), instead of observing each provider as it is processed.
/// The batch is synchronous only — every SSRF/DNS check runs before
/// it opens (`prevalidate_catalog_urls`), so operator mutations
/// publish immediately throughout the DNS window instead of being
/// deferred behind a batch held across sequential DNS awaits.
///
/// Non-fatal by contract: any fetch/parse failure returns `Err` and leaves the
/// registry untouched, so the serve loop keeps the previous snapshot.
/// A panic anywhere in the fetch/reconcile is contained the same
/// way (see [`contain_sync_panic`]): the serve loop runs this in a
/// spawned task with no in-flight flag to reset, so an unwinding
/// panic would kill that task and catalog sync would silently
/// stop for the life of the process.
/// Final daily-free judgement against the member's current
/// spec (wave 89 batch B): the candidate lists are claims
/// from their source collections (legacy feed chain,
/// provider_models, keyless, providers_catalog, retained
/// tails), and a member whose current spec states paid —
/// `free: false`, a positive stated price, or a nonzero
/// persisted operator rate — must not join daily-free
/// whatever source listed it. That leak let stated-paid
/// tail members burn the daily-free attempt cap (and bill).
/// Known-free and unknown-price members keep joining on the
/// collection's claim, except under `server.auto_free_only`,
/// which also drops unknown-price members (known-free or
/// operator-declared subscription only, mirroring auto
/// generation's unmetered rule). A subscription member's
/// list price does not disqualify it: its marginal cost is
/// zero. An unresolvable or non-single member is not
/// eligible (the concrete-member check already ran).
fn daily_free_member_eligible(registry: &Registry, entry: &str, free_only: bool) -> bool {
    let Ok(vibe_router_core::Resolution::Single(cand)) = registry.resolve(entry) else {
        return false;
    };
    // Wave 94 batch E: a one-time credit member never joins
    // daily-free, whatever source listed it (a legacy chain
    // naming a credits-only provider included) and whatever
    // free/subscription claim sits beside the grant. Normal
    // direct/combo/auto routing is untouched.
    if cand.offer_blocks_known_free() {
        return false;
    }
    if cand.persisted_rate().is_some_and(|rate| rate.is_nonzero()) {
        return false;
    }
    // The spec's own statements, not only the candidate's
    // effective free state: a zero price wins over
    // `free: false` in effective-free, but the explicit
    // paid flag is still a stated-paid route claim.
    let spec_paid = entry
        .split_once('/')
        .and_then(|(provider_id, model_id)| {
            registry
                .provider(provider_id)?
                .models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| {
                    m.free == Some(false) || m.price_micros.is_some_and(|price| !price.is_zero())
                })
        })
        .unwrap_or(false);
    let stated_paid = spec_paid
        || cand.free == Some(false)
        || cand.price_micros.is_some_and(|price| !price.is_zero());
    if stated_paid && !cand.subscription {
        return false;
    }
    if free_only {
        return cand.free == Some(true) || cand.subscription;
    }
    true
}

pub async fn sync_remote_catalog(
    client: &reqwest::Client,
    registry: &Registry,
    url: &str,
    tracked: &mut CatalogTracked,
) -> Result<usize, String> {
    contain_sync_panic(sync_remote_catalog_inner(client, registry, url, tracked)).await
}

async fn sync_remote_catalog_inner(
    client: &reqwest::Client,
    registry: &Registry,
    url: &str,
    tracked: &mut CatalogTracked,
) -> Result<usize, String> {
    // Feed URLs can carry credentials (userinfo, `?api_key=…`):
    // reqwest errors embed the full URL, so strip it from the
    // error and name only the redacted form. These strings are
    // logged by the serve loop.
    let redacted_url = crate::proxy::redact_url_for_log(url);
    let resp = client
        .get(url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            format!(
                "catalog fetch failed for {redacted_url}: {}",
                e.without_url()
            )
        })?;
    if !resp.status().is_success() {
        return Err(format!(
            "catalog at {redacted_url} returned HTTP {}",
            resp.status()
        ));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_CATALOG_BYTES {
            return Err(format!("catalog body exceeds {MAX_CATALOG_BYTES} byte cap"));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            format!(
                "catalog read failed for {redacted_url}: {}",
                e.without_url()
            )
        })?;
        if buf.len() + chunk.len() > MAX_CATALOG_BYTES {
            return Err(format!("catalog body exceeds {MAX_CATALOG_BYTES} byte cap"));
        }
        buf.extend_from_slice(&chunk);
    }
    // Parse leniently, per entry: one malformed provider/endpoint must not
    // poison the whole sync (the old all-or-nothing parse stalled *every*
    // update until the feed was fixed). Bad entries are skipped with a
    // warning; the good ones still register. A bad entry whose id is
    // still readable is reported back so its previous registration is
    // protected from stale cleanup below.
    // The document parse itself is strict serde_json dialect (wave 170
    // batch B): NaN/Infinity constants, lone surrogate escapes, float or
    // integer overflow past f64, nesting past the recursion limit, a
    // UTF-8 BOM, and UTF-16/32 encodings all fail here and keep the
    // last-good registry. The deploy mirror/watchdog shape checks judge
    // the same dialect before caching or installing a publish, so bytes
    // this parse would reject can never displace their last-good copy;
    // widening this parse without widening those checks (or the reverse)
    // reopens that poison. Pinned by
    // `strict_json_dialect_feed_keeps_last_good_wave170`.
    let doc: serde_json::Value =
        serde_json::from_slice(&buf).map_err(|e| format!("catalog parse failed: {e}"))?;
    apply_catalog_doc(&doc, registry, tracked).await
}

/// Replay a persisted catalog snapshot payload (see
/// [`CatalogTracked::snapshot_payload`]) into `registry` through
/// the exact apply path a live fetch uses, so operator takeover,
/// disabled ids, file-provider shadowing, and the daily-free
/// ownership gate all behave identically after a restart. A
/// corrupt payload is an `Err` and leaves the registry untouched;
/// the caller logs it and starts empty, then the first live sync
/// repopulates (and re-saves) the snapshot.
///
/// Load-side bounds, checked before anything applies: the
/// payload must fit [`MAX_SNAPSHOT_PAYLOAD_BYTES`] (the cap used
/// to be save-side only, so a row written by anything else was
/// parsed and replayed whole), and the `url` embedded in the
/// payload must match `expected_url` — the row's/configured feed
/// URL the caller already checked. A payload whose embedded URL
/// disagrees (or is absent) is not the snapshot it claims to be
/// and is ignored whole. URLs in the error are redacted: feed
/// URLs can carry credentials.
pub async fn apply_catalog_snapshot(
    registry: &Registry,
    tracked: &mut CatalogTracked,
    payload: &str,
    expected_url: &str,
) -> Result<usize, String> {
    // Same panic containment as the live sync: a replay panic
    // must surface as the documented corrupt-payload `Err`, not
    // unwind into the caller's startup task.
    contain_sync_panic(apply_catalog_snapshot_inner(
        registry,
        tracked,
        payload,
        expected_url,
    ))
    .await
}

async fn apply_catalog_snapshot_inner(
    registry: &Registry,
    tracked: &mut CatalogTracked,
    payload: &str,
    expected_url: &str,
) -> Result<usize, String> {
    if payload.len() > MAX_SNAPSHOT_PAYLOAD_BYTES {
        return Err(format!(
            "catalog snapshot payload is {} bytes, over the {MAX_SNAPSHOT_PAYLOAD_BYTES}-byte cap; ignoring it",
            payload.len()
        ));
    }
    let doc: serde_json::Value =
        serde_json::from_str(payload).map_err(|e| format!("catalog snapshot parse failed: {e}"))?;
    let embedded_url = doc.get("url").and_then(|v| v.as_str());
    if embedded_url != Some(expected_url) {
        return Err(format!(
            "catalog snapshot embedded url ({}) does not match the configured feed url ({}); ignoring it",
            embedded_url.map_or_else(
                || "<absent>".to_string(),
                crate::proxy::redact_url_for_log
            ),
            crate::proxy::redact_url_for_log(expected_url),
        ));
    }
    apply_catalog_doc(&doc, registry, tracked).await
}

/// Per-entry SSRF verdicts from [`prevalidate_catalog_urls`],
/// parallel to each collection in the parsed feed. `None` means
/// no check was needed when the pre-pass looked (unchanged owned
/// URL, overlay-only entry, disabled/file/reserved id, cut or
/// model-less entry); `Some(safe)` is the check's verdict.
struct CatalogUrlSafety {
    legacy: Vec<Option<bool>>,
    catalog: Vec<Option<bool>>,
    keyless: Vec<Option<bool>>,
}

/// Assign keyless endpoint ids in (slug, base_url, name) order —
/// never feed order. Two endpoint names can slug to the same id
/// ("Foo Bar" and "Foo-Bar" both become `radar-foo-bar`);
/// suffixing in feed order renumbered the pair whenever the feed
/// reordered, or an endpoint was skipped one sync and valid the
/// next, silently retargeting combos/aliases naming
/// radar-{slug} vs radar-{slug}-2. Every seen endpoint reserves
/// its assigned id here, skipped or not (file-provider, disabled,
/// operator-owned, model-less, unsafe URL), so a skip cannot
/// renumber its colliding siblings either. `avoid` carries ids
/// this sync already registered from another collection, which a
/// keyless endpoint must not reuse. Registration still runs in
/// feed order, so daily-free candidate order is unchanged.
///
/// `previous` (the tracked assignments from earlier applied
/// syncs) is consulted first: an endpoint keeps its previous
/// id while that id is still free and not in `avoid`, so a
/// survivor is not renumbered when its bare-id sibling leaves
/// the feed. Only endpoints with no usable previous id take a
/// fresh sorted-order suffix.
fn assign_keyless_ids(
    endpoints: &[RadarKeylessEndpoint],
    avoid: &HashSet<String>,
    previous: &HashMap<(String, String), String>,
) -> Vec<Option<String>> {
    let mut assigned: Vec<Option<String>> = vec![None; endpoints.len()];
    let slugs: Vec<Option<String>> = endpoints
        .iter()
        .map(|endpoint| radar_provider_slug(&endpoint.name))
        .collect();
    let mut order: Vec<usize> = (0..endpoints.len())
        .filter(|&i| slugs[i].is_some())
        .collect();
    order.sort_by(|&a, &b| {
        let (ea, eb) = (&endpoints[a], &endpoints[b]);
        slugs[a]
            .cmp(&slugs[b])
            .then_with(|| ea.base_url.cmp(&eb.base_url))
            .then_with(|| ea.name.cmp(&eb.name))
    });
    let mut used_radar_ids: HashSet<String> = HashSet::new();
    // Previous assignments first, in the same sorted order, so
    // a returning endpoint reclaims its id before a newcomer
    // can take it as a fresh suffix.
    for &index in &order {
        let endpoint = &endpoints[index];
        let Some(previous_id) = previous.get(&(endpoint.name.clone(), endpoint.base_url.clone()))
        else {
            continue;
        };
        let slug = slugs[index].as_deref().unwrap_or_default();
        if keyless_id_matches_slug(previous_id, slug)
            && !used_radar_ids.contains(previous_id)
            && !avoid.contains(previous_id)
        {
            used_radar_ids.insert(previous_id.clone());
            assigned[index] = Some(previous_id.clone());
        }
    }
    for index in order {
        if assigned[index].is_some() {
            continue;
        }
        let base_id = format!("radar-{}", slugs[index].as_deref().unwrap_or_default());
        let mut id = base_id.clone();
        let mut n = 2;
        while used_radar_ids.contains(&id) || avoid.contains(&id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }
        used_radar_ids.insert(id.clone());
        assigned[index] = Some(id);
    }
    assigned
}

/// Merge one applied sync's keyless assignments into the
/// tracked map. Merge, never replace: assignments for
/// endpoints absent from this feed (delisted, in a truncated
/// tail, or malformed this sync) are retained so a returning
/// endpoint reclaims its id. Bounded at twice the feed cap —
/// a full head plus a full retained tail — evicting
/// not-in-this-feed keys first (deterministic order); the
/// current feed alone can never exceed the cap, so eviction
/// always reaches it.
fn merge_keyless_id_assignments(
    tracked: &mut CatalogTracked,
    endpoints: &[RadarKeylessEndpoint],
    assigned: &[Option<String>],
) {
    let mut current_keys: HashSet<(String, String)> = HashSet::new();
    for (endpoint, id) in endpoints.iter().zip(assigned) {
        let Some(id) = id else { continue };
        let key = (endpoint.name.clone(), endpoint.base_url.clone());
        // Duplicate (name, base_url) entries in one feed get
        // distinct ids but share a key; the first (sorted-order
        // winner) is the one a later sync should reclaim.
        if current_keys.insert(key.clone()) {
            tracked.keyless_id_assignments.insert(key, id.clone());
        }
    }
    let cap = 2 * MAX_FEED_PROVIDERS;
    if tracked.keyless_id_assignments.len() > cap {
        let mut evictable: Vec<(String, String)> = tracked
            .keyless_id_assignments
            .keys()
            .filter(|key| !current_keys.contains(*key))
            .cloned()
            .collect();
        evictable.sort();
        let excess = tracked.keyless_id_assignments.len() - cap;
        for key in evictable.into_iter().take(excess) {
            tracked.keyless_id_assignments.remove(&key);
        }
        tracing::warn!(
            retained = tracked.keyless_id_assignments.len(),
            cap,
            "keyless id assignments capped; oldest retained assignments evicted"
        );
    }
}

/// Run every SSRF/DNS check the reconcile batch will need
/// *before* the batch opens, so the batch itself is synchronous
/// CPU work only. The batch defers every other registry
/// mutation's publish (batch depth is global) while config
/// reload ignores it, so holding it across sequential DNS
/// awaits (3s timeout each) left admin deletes/disables
/// returning success while the merged view kept routing to the
/// deleted provider, and let a reload publish a
/// half-reconciled catalog. Pre-validating first (as discovery
/// already does) keeps operator mutations visible throughout
/// the DNS window; the conditional installs inside the batch
/// still guard against a registration changing hands meanwhile.
///
/// The need decision mirrors each reconcile loop's own gates —
/// usable/first id, reserved, file, disabled, model-budget cut,
/// usable models, qualifying terms, overlay-only existing
/// registrations, and the steady-state unchanged-URL skip for
/// catalog-owned registrations — so the same entries are
/// checked (and accepted/rejected) as when the checks ran
/// inline. Two bounded divergences, both fail-closed and
/// self-healing next sync: an entry whose need appears only
/// because the registry changed during pre-validation (e.g. an
/// operator provider deleted mid-check, turning an overlay into
/// a fresh registration) has no verdict and the batch defers
/// it, protecting any previous registration; and a duplicate id
/// handled by an earlier collection may pay a check the batch
/// ends up not needing. Keyless ids here are assigned without
/// the batch's cross-collection collision set, which only
/// matters when a legacy/catalog registration this sync creates
/// takes a `radar-…` id — the same deferral covers it.
///
/// Wave 94 batch B: the checks themselves run with bounded
/// concurrency ([`CATALOG_PREVALIDATE_CONCURRENCY`]) and
/// same-host URLs share one check. Awaiting each provider's
/// DNS serially (3s timeout each) made a cold replay/sync
/// over hundreds of providers take minutes to register
/// anything, however healthy the feed; the need decision
/// above is unchanged, verdicts land per entry in feed
/// order, and registration order in the batch is untouched.
/// The dedupe key is exactly what the SSRF verdict depends
/// on — scheme, userinfo presence, host — never path/query,
/// so sharing a verdict cannot change an accept/reject.
///
/// Wave 115 batch B: one total deadline for the whole
/// prevalidation ([`CATALOG_PREVALIDATE_TOTAL`]). Each
/// check is bounded (3s DNS) and concurrency is bounded
/// (16), but the group count is feed-sized (up to the
/// 2,000-per-collection caps), so a wedged resolver
/// stretched one replay/sync's prevalidation toward
/// twenty minutes: the catalog loop claimed nothing
/// new, the replay-pending label stood, and no later
/// sync could start. Groups the deadline leaves
/// unchecked read unsafe — fail-closed, never the
/// unresolvable-reads-safe verdict, because their
/// synchronous literal checks (scheme, userinfo,
/// blocked host) never ran either. The deferral
/// self-heals: checked entries register and take the
/// steady-state skip next sync, so the unchecked tail
/// gets the next window.
async fn prevalidate_catalog_urls<F, Fut>(
    catalog: &RemoteCatalog,
    registry: &Registry,
    tracked: &CatalogTracked,
    providers_models_cut: &[bool],
    catalog_models_cut: &[bool],
    keyless_models_cut: &[bool],
    check: F,
) -> CatalogUrlSafety
where
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    prevalidate_catalog_urls_bounded(
        catalog,
        registry,
        tracked,
        providers_models_cut,
        catalog_models_cut,
        keyless_models_cut,
        CATALOG_PREVALIDATE_TOTAL,
        check,
    )
    .await
}

/// [`prevalidate_catalog_urls`] with the total bound
/// explicit, so the deadline path is testable without
/// waiting out the production total.
#[allow(clippy::too_many_arguments)]
async fn prevalidate_catalog_urls_bounded<F, Fut>(
    catalog: &RemoteCatalog,
    registry: &Registry,
    tracked: &CatalogTracked,
    providers_models_cut: &[bool],
    catalog_models_cut: &[bool],
    keyless_models_cut: &[bool],
    total: Duration,
    check: F,
) -> CatalogUrlSafety
where
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    // (collection, index, url) for every entry the need
    // decision below selects; checks run after the scan.
    #[derive(Clone, Copy)]
    enum Collection {
        Legacy,
        Catalog,
        Keyless,
    }
    let mut jobs: Vec<(Collection, usize, String)> = Vec::new();
    let mut safety = CatalogUrlSafety {
        legacy: vec![None; catalog.providers.len()],
        catalog: vec![None; catalog.providers_catalog.len()],
        keyless: vec![None; catalog.keyless_endpoints.len()],
    };

    let mut seen: HashSet<&str> = HashSet::new();
    for (index, cp) in catalog.providers.iter().enumerate() {
        if !usable_provider_id(&cp.id) {
            continue;
        }
        if !seen.insert(cp.id.as_str()) {
            continue;
        }
        // Reserved ids never register from the feed; file and
        // disabled ids never reach a check (overlay / skip).
        if reserved_provider_id(&cp.id) {
            continue;
        }
        if registry.is_file_provider(&cp.id) || registry.is_provider_disabled(&cp.id) {
            continue;
        }
        if providers_models_cut[index] && registry.provider(&cp.id).is_some() {
            continue;
        }
        if !cp.models.iter().any(|m| usable_model_id(&m.id)) {
            continue;
        }
        let runtime_existing = registry.runtime_provider(&cp.id);
        if let Some(previous) = &runtime_existing {
            let owned_anonymous =
                tracked.legacy_runtime.contains(&cp.id) && is_anonymous_catalog_shape(previous);
            // Overlay-only (operator's registration) and the
            // unchanged-URL steady-state skip both need no check.
            if !owned_anonymous || cp.base_url == previous.transport.base_url {
                continue;
            }
        }
        jobs.push((Collection::Legacy, index, cp.base_url.clone()));
    }

    let mut seen: HashSet<&str> = HashSet::new();
    for (index, entry) in catalog.providers_catalog.iter().enumerate() {
        let id = entry.provider_id.as_str();
        if !usable_provider_id(id) {
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        let reserved = reserved_provider_id(id);
        let qualifies = entry.qualifies_anonymous()
            && !reserved
            && entry.models.iter().any(|m| usable_model_id(&m.id));
        if !qualifies {
            continue;
        }
        if registry.is_file_provider(id) || registry.is_provider_disabled(id) {
            continue;
        }
        if catalog_models_cut[index] && registry.provider(id).is_some() {
            continue;
        }
        let base_url = normalize_radar_base_url(entry.base_url.as_deref().unwrap_or(""));
        if let Some(previous) = registry.runtime_provider(id) {
            let owned_anonymous =
                tracked.catalog_runtime.contains(id) && is_anonymous_catalog_shape(&previous);
            if !owned_anonymous
                || normalize_radar_base_url(&previous.transport.base_url) == base_url
            {
                continue;
            }
        }
        jobs.push((Collection::Catalog, index, base_url));
    }

    let assigned = assign_keyless_ids(
        &catalog.keyless_endpoints,
        &HashSet::new(),
        &tracked.keyless_id_assignments,
    );
    for (index, endpoint) in catalog.keyless_endpoints.iter().enumerate() {
        let Some(id) = &assigned[index] else {
            continue;
        };
        if registry.is_file_provider(id) || registry.is_provider_disabled(id) {
            continue;
        }
        let runtime_existing = registry.runtime_provider(id);
        if let Some(previous) = &runtime_existing {
            let owned_anonymous =
                tracked.keyless_runtime.contains(id) && is_anonymous_catalog_shape(previous);
            if !owned_anonymous {
                continue;
            }
        }
        if keyless_models_cut[index] && runtime_existing.is_some() {
            continue;
        }
        if !endpoint.models.iter().any(|m| usable_model_id(m.id())) {
            continue;
        }
        let base_url = normalize_radar_base_url(&endpoint.base_url);
        if runtime_existing.as_deref().is_some_and(|previous| {
            normalize_radar_base_url(&previous.transport.base_url) == base_url
        }) {
            continue;
        }
        jobs.push((Collection::Keyless, index, base_url));
    }

    // Group by dedupe key (first-seen order), then run
    // the group checks with bounded concurrency. A
    // panicked check task reads unsafe (fail-closed, the
    // same verdict a rejected URL gets); the batch's
    // conditional installs still guard registration.
    let mut groups: Vec<(String, Vec<(Collection, usize)>)> = Vec::new();
    let mut group_of: HashMap<String, usize> = HashMap::new();
    for (collection, index, url) in jobs {
        let key = catalog_url_check_key(&url);
        match group_of.get(&key) {
            Some(&group) => groups[group].1.push((collection, index)),
            None => {
                group_of.insert(key, groups.len());
                groups.push((url, vec![(collection, index)]));
            }
        }
    }
    let mut verdicts: Vec<Option<bool>> = vec![None; groups.len()];
    let mut in_flight = tokio::task::JoinSet::new();
    let mut next_group = 0usize;
    // Total deadline from the first check spawn (wave
    // 115 batch B, see the fn docs): queueing behind
    // the concurrency bound counts against it, exactly
    // as the per-check DNS budget counts its gate wait.
    let deadline = tokio::time::Instant::now() + total;
    while next_group < groups.len() || !in_flight.is_empty() {
        while next_group < groups.len()
            && in_flight.len() < CATALOG_PREVALIDATE_CONCURRENCY
            && tokio::time::Instant::now() < deadline
        {
            let group = next_group;
            next_group += 1;
            let check = check.clone();
            let url = groups[group].0.clone();
            in_flight.spawn(async move { (group, check(url).await) });
        }
        if in_flight.is_empty() {
            break;
        }
        match tokio::time::timeout_at(deadline, in_flight.join_next()).await {
            Ok(Some(Ok((group, safe)))) => verdicts[group] = Some(safe),
            // A panicked check task carries no group id;
            // its group stays `None` and reads unsafe
            // below. Other groups are unaffected.
            Ok(Some(Err(_))) => {}
            Ok(None) => break,
            Err(_) => {
                // Past the total: abort the checks still
                // running (their DNS gate permits free
                // when the blocking lookups answer or
                // skip at their own deadlines) and leave
                // every unchecked group `None`, reading
                // unsafe below.
                let unchecked = verdicts.iter().filter(|v| v.is_none()).count();
                tracing::warn!(
                    unchecked,
                    groups = groups.len(),
                    "catalog URL prevalidation exceeded its {total:?} total; \
                     unchecked entries defer to the next sync"
                );
                in_flight.abort_all();
                break;
            }
        }
    }
    for ((_, entries), verdict) in groups.into_iter().zip(verdicts) {
        let safe = verdict.unwrap_or(false);
        for (collection, index) in entries {
            match collection {
                Collection::Legacy => safety.legacy[index] = Some(safe),
                Collection::Catalog => safety.catalog[index] = Some(safe),
                Collection::Keyless => safety.keyless[index] = Some(safe),
            }
        }
    }

    safety
}

/// Bounded concurrency for catalog SSRF/DNS prevalidation
/// (wave 94 batch B): enough to collapse a cold replay's
/// serial DNS window, small enough not to stampede the
/// resolver with a whole feed at once.
const CATALOG_PREVALIDATE_CONCURRENCY: usize = 16;

/// Total wall-clock budget for one catalog
/// prevalidation (wave 115 batch B, see
/// `prevalidate_catalog_urls`): generous beside the
/// real feed (tens of hosts, one 3s DNS wave), finite
/// beside a wedged resolver over a cap-sized feed.
const CATALOG_PREVALIDATE_TOTAL: Duration = Duration::from_secs(60);

/// Dedupe key for one prevalidation check: exactly the
/// inputs [`catalog_url_is_safe`]'s verdict depends on
/// (scheme, userinfo presence, host), so URLs sharing a
/// key always share a verdict. Unparseable/hostless URLs
/// key on themselves (their verdict is unsafe regardless).
fn catalog_url_check_key(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) => format!(
                "{}|{}|{}",
                parsed.scheme(),
                !parsed.username().is_empty() || parsed.password().is_some(),
                host.trim_end_matches('.').to_ascii_lowercase()
            ),
            None => raw.to_string(),
        },
        Err(_) => raw.to_string(),
    }
}

/// Reconcile one parsed catalog document into `registry` — the
/// shared body of a live sync and a snapshot replay. See
/// [`sync_remote_catalog`] for the reconciliation contract.
async fn apply_catalog_doc(
    doc: &serde_json::Value,
    registry: &Registry,
    tracked: &mut CatalogTracked,
) -> Result<usize, String> {
    // A document with no collections at all (`{}`, or a truncated feed that
    // happens to be valid JSON) carries no information — it must not wipe
    // the previous snapshot. Only an explicitly present (possibly empty)
    // collection authorizes stale cleanup for that collection. A feed that
    // carries at least one collection syncs as before.
    // A known collection key present but not an array (a publish
    // shape error) counts as absent — previous state retained —
    // but never silently: the feed is malformed and the log
    // should say so instead of looking like a partial publish.
    for key in [
        "providers",
        "daily_free_chain",
        "provider_models",
        "keyless_endpoints",
        "providers_catalog",
    ] {
        if let Some(value) = doc.get(key) {
            if !value.is_array() {
                tracing::warn!(
                    collection = key,
                    "catalog collection present but not an array; treating as absent"
                );
            }
        }
    }
    let present = |key: &str| doc.get(key).is_some_and(|v| v.is_array());
    let mut providers_present = present("providers");
    let mut daily_chain_present = present("daily_free_chain");
    let mut provider_models_present = present("provider_models");
    let mut keyless_present = present("keyless_endpoints");
    let mut providers_catalog_present = present("providers_catalog");
    if !providers_present
        && !daily_chain_present
        && !provider_models_present
        && !keyless_present
        && !providers_catalog_present
    {
        // Err, not Ok(0): a no-collection document is a truncated
        // or rolled-back publish, and the serve loop must
        // fast-retry it instead of waiting the full interval on a
        // stale snapshot. The registry stays untouched either way.
        return Err(
            "catalog feed carried no collections; leaving previous snapshot untouched".to_string(),
        );
    }
    // Monotonic guard: reject a feed generated before the last
    // applied one (beyond skew tolerance) so a lagging mirror
    // cannot deregister providers a fresher feed registered.
    // Absent/unparseable timestamps are accepted (legacy feeds)
    // and simply do not move the watermark. The deploy
    // mirror/watchdog shape checks judge the same watermark
    // against their standing last-good copy before caching or
    // installing a publish (wave 171 batch B), so a stale
    // stated publish this guard would reject can never
    // displace their last-good bytes either; widening this
    // guard without widening those checks (or the reverse)
    // reopens that poison. Pinned by
    // `stale_stated_feed_keeps_last_good_wave171`.
    let feed_generated_at = doc
        .get("generated_at")
        .and_then(parse_feed_timestamp)
        .or_else(|| doc.get("updated_at").and_then(parse_feed_timestamp));
    if let (Some(feed_ts), Some(last_ts)) = (feed_generated_at, tracked.last_feed_generated_at) {
        if feed_ts < last_ts - GENERATED_AT_SKEW_SECS {
            return Err(format!(
                "catalog feed is stale: generated_at {feed_ts} is older than last applied {last_ts}"
            ));
        }
    }
    // Keep-last-good on a valid-but-empty feed: every present
    // collection is an empty array, yet an earlier feed
    // contributed registrations/overlays/candidates. That is a
    // publish bug (or a truncated-to-empty mirror), not an
    // intentional delisting of everything — applying it zeroed
    // the catalog providers while absent collections' model
    // overlays lingered, an inconsistent half-wipe. Reject like
    // the no-collections document above (Err, so the serve loop
    // fast-retries; registry, tracked state, watermark, and the
    // retained snapshot all stay at last-good). A feed that was
    // always empty has no last-good to keep and applies as
    // empty; a shrink to a non-empty set still delists normally.
    // Wave 166 batch B: emptiness is judged after parsing,
    // not on the raw arrays. A publish whose every entry
    // was malformed with no readable id (providers
    // [null, 42, {}], a chain of non-strings, an empty-id
    // entry) is non-empty raw yet carries nothing usable,
    // and applying it stale-cleanup delisted every
    // last-good registration and the chain exactly like
    // the all-empty feed above. One usable entry in any
    // present collection (a named entry, a chain string)
    // makes the feed a real shrink and it applies.
    let (mut providers, mut malformed_legacy): (Vec<CatalogProvider>, _) =
        parse_entries(doc, "providers", &["id"]);
    let (mut provider_models, mut malformed_provider_models): (Vec<RadarProviderModel>, _) =
        parse_entries(doc, "provider_models", &["id"]);
    let (mut keyless_endpoints, mut malformed_keyless): (Vec<RadarKeylessEndpoint>, _) =
        parse_entries(doc, "keyless_endpoints", &["name"]);
    let (mut providers_catalog, mut malformed_catalog): (Vec<RadarCatalogProvider>, _) =
        parse_entries(doc, "providers_catalog", &["provider_id"]);
    // Wave 168 batch B: a malformed entry whose readable id
    // the id rule itself rejects (padded/slash provider id,
    // slugless keyless name) protects no registration, so
    // it reads as nothing exactly like a whitespace id.
    malformed_legacy.retain(|id| stated_provider_id(id));
    malformed_catalog.retain(|id| stated_provider_id(id));
    malformed_keyless.retain(|name| radar_provider_slug(name).is_some());
    // Wave 169 batch B: same for a malformed provider_models
    // entry whose readable model id carries whitespace or
    // control/format characters.
    malformed_provider_models.retain(|id| usable_model_id(id));
    let mut daily_free_chain: Vec<String> = doc
        .get("daily_free_chain")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // A malformed entry with a readable id still states
    // that provider (its registration is protected below,
    // a parse error is not a delisting), so it counts as
    // stated content; only a feed stating nothing at all
    // is effectively empty.
    let any_usable = !malformed_legacy.is_empty()
        || !malformed_provider_models.is_empty()
        || !malformed_keyless.is_empty()
        || !malformed_catalog.is_empty()
        || any_stated_legacy_provider(&providers, registry)
        || provider_models.iter().any(|m| usable_model_id(&m.id))
        || any_stated_keyless_endpoint(&keyless_endpoints, registry, tracked)
        || any_stated_catalog_provider(&providers_catalog, registry)
        || daily_free_chain.iter().any(|id| stated_chain_entry(id));
    if !any_usable && tracked.has_contribution() {
        tracing::warn!(
            "catalog feed is valid but empty after a non-empty feed; \
             keeping last-good catalog state"
        );
        return Err(
            "catalog feed carried only empty collections after a non-empty feed; \
             keeping last-good catalog state"
                .to_string(),
        );
    }
    // Wave 167 batch B: the same rule per collection. In a
    // mixed feed, one collection turning all-malformed (raw
    // entries present, none parse to a named entry, none
    // carry a readable id) states nothing about that
    // collection — exactly like an absent or non-array
    // collection — yet present-but-parsed-empty authorized
    // stale cleanup and delisted its last-good contribution
    // while the usable collections applied. Such a
    // collection counts as absent: its registrations,
    // overlays, candidates, and retained snapshot carry
    // over verbatim. An explicitly empty array is a stated
    // delisting and stays present; a collection with one
    // named or readable-id entry is a real shrink.
    let raw_nonempty = |key: &str| {
        doc.get(key)
            .and_then(|v| v.as_array())
            .is_some_and(|arr| !arr.is_empty())
    };
    let demote = |present_flag: &mut bool, key: &str, stated: bool| {
        if *present_flag && raw_nonempty(key) && !stated {
            tracing::warn!(
                collection = key,
                "catalog collection states no usable entry; \
                 keeping last-good contribution"
            );
            *present_flag = false;
        }
    };
    demote(
        &mut providers_present,
        "providers",
        !malformed_legacy.is_empty() || any_stated_legacy_provider(&providers, registry),
    );
    demote(
        &mut provider_models_present,
        "provider_models",
        !malformed_provider_models.is_empty()
            || provider_models.iter().any(|m| usable_model_id(&m.id)),
    );
    demote(
        &mut keyless_present,
        "keyless_endpoints",
        !malformed_keyless.is_empty()
            || any_stated_keyless_endpoint(&keyless_endpoints, registry, tracked),
    );
    demote(
        &mut providers_catalog_present,
        "providers_catalog",
        !malformed_catalog.is_empty() || any_stated_catalog_provider(&providers_catalog, registry),
    );
    demote(
        &mut daily_chain_present,
        "daily_free_chain",
        daily_free_chain.iter().any(|id| stated_chain_entry(id)),
    );
    // This feed will be applied: advance the sync counter the
    // retention last-seen stamps are taken from.
    tracked.sync_counter = tracked.sync_counter.wrapping_add(1);
    // Truncation is recorded per collection: a truncated
    // collection is present for additions/refresh but absent
    // for deletions, so its tail entries are retained rather
    // than delisted (stale cleanup, overlay removal, and
    // daily-free candidates all key off these flags below).
    let providers_truncated = truncate_logged(&mut providers, MAX_FEED_PROVIDERS, "providers");
    let providers_catalog_truncated = truncate_logged(
        &mut providers_catalog,
        MAX_FEED_PROVIDERS,
        "providers_catalog",
    );
    let keyless_truncated = truncate_logged(
        &mut keyless_endpoints,
        MAX_FEED_PROVIDERS,
        "keyless_endpoints",
    );
    let provider_models_truncated =
        truncate_logged(&mut provider_models, MAX_FEED_MODELS, "provider_models");
    // One shared model budget across every collection. The cut
    // flags are parallel to each collection: a provider whose
    // nested model list was cut keeps its previous registration
    // or overlay whole (the partial list never replaces it).
    let mut model_budget = MAX_FEED_MODELS;
    let providers_models_cut = cap_nested_models(
        &mut providers,
        &mut model_budget,
        "providers",
        |p: &mut CatalogProvider| &mut p.models,
    );
    let catalog_models_cut = cap_nested_models(
        &mut providers_catalog,
        &mut model_budget,
        "providers_catalog",
        |p: &mut RadarCatalogProvider| &mut p.models,
    );
    let keyless_models_cut = cap_nested_models(
        &mut keyless_endpoints,
        &mut model_budget,
        "keyless_endpoints",
        |e: &mut RadarKeylessEndpoint| &mut e.models,
    );
    let chain_truncated =
        truncate_logged(&mut daily_free_chain, MAX_FEED_CHAIN, "daily_free_chain");
    let catalog = RemoteCatalog {
        updated_at: doc
            .get("updated_at")
            .and_then(|v| v.as_str().map(str::to_string)),
        generated_at: doc.get("generated_at").cloned(),
        providers,
        provider_models,
        keyless_endpoints,
        providers_catalog,
        daily_free_chain,
    };

    // Per-source contributions: fresh for present collections,
    // retained verbatim for absent ones.
    let mut legacy_overlays: HashMap<String, Vec<ModelSpec>> = if providers_present {
        HashMap::new()
    } else {
        tracked.legacy_overlays.clone()
    };
    // Truncated provider_models retains the previous overlay
    // until the fresh (merged-with-tail) specs replace it below;
    // if OpenRouter turns out not to persist, the retained
    // overlay survives this sync instead of being delisted.
    let mut provider_model_overlays: HashMap<String, Vec<ModelSpec>> =
        if provider_models_present && !provider_models_truncated {
            HashMap::new()
        } else {
            tracked.provider_model_overlays.clone()
        };
    let mut catalog_overlays: HashMap<String, Vec<ModelSpec>> = if providers_catalog_present {
        HashMap::new()
    } else {
        tracked.catalog_overlays.clone()
    };
    let mut daily_chain: Vec<String> = if daily_chain_present {
        catalog.daily_free_chain.clone()
    } else {
        tracked.daily_chain.clone()
    };
    if chain_truncated {
        // Tail members were stated, just past the cap: retain
        // previous members the truncated head does not list
        // instead of dropping them from daily-free.
        let fresh: HashSet<&str> = daily_chain.iter().map(String::as_str).collect();
        let retained: Vec<String> = tracked
            .daily_chain
            .iter()
            .filter(|entry| !fresh.contains(entry.as_str()))
            .cloned()
            .collect();
        daily_chain.extend(retained);
    }
    let mut daily_provider_models: Vec<String> = if provider_models_present {
        Vec::new()
    } else {
        tracked.daily_provider_models.clone()
    };
    let mut daily_keyless: Vec<String> = if keyless_present {
        Vec::new()
    } else {
        tracked.daily_keyless.clone()
    };
    let mut daily_catalog: Vec<String> = if providers_catalog_present {
        Vec::new()
    } else {
        tracked.daily_catalog.clone()
    };

    // Every SSRF/DNS check the reconcile needs, run before the
    // batch opens so the batch is synchronous only and operator
    // mutations stay visible throughout the DNS window (see
    // `prevalidate_catalog_urls`).
    let url_safety = prevalidate_catalog_urls(
        &catalog,
        registry,
        tracked,
        &providers_models_cut,
        &catalog_models_cut,
        &keyless_models_cut,
        |url: String| async move { catalog_url_is_safe(&url).await },
    )
    .await;

    let previous_registry_overlays: HashSet<String> =
        registry.catalog_overlay_ids().into_iter().collect();
    let previous_state_overlays: HashSet<String> = tracked
        .legacy_overlays
        .keys()
        .chain(tracked.provider_model_overlays.keys())
        .chain(tracked.catalog_overlays.keys())
        .cloned()
        .collect();
    let mut current: HashSet<String> = HashSet::new();
    let mut current_legacy_runtime = HashSet::new();
    let mut current_catalog_runtime = HashSet::new();
    let mut current_keyless_runtime = HashSet::new();
    // Previous registrations that must survive this sync's cleanup,
    // per owning collection: malformed-but-readable entries and
    // SSRF-rejected refreshes protect only their own collection's
    // registrations. An overlay mention in one collection must
    // not block another collection's present-empty cleanup —
    // a shared set let a stale anonymous provider keep serving
    // because a different collection still mentioned its id.
    let mut protected_legacy: HashSet<String> = HashSet::new();
    let mut protected_catalog: HashSet<String> = HashSet::new();
    let mut protected_keyless: HashSet<String> = HashSet::new();
    // Registrations the operator has taken over with credentials:
    // catalog ownership ends, cleanup must never remove them.
    let mut untracked: HashSet<String> = HashSet::new();

    // One atomic publish for the whole reconcile (see fn docs). The
    // guard is dropped before the daily-free section, which must
    // read the final merged state. No `.await` runs under this
    // guard: the DNS checks already happened above.
    let batch = registry.batch();

    let mut seen_providers: HashSet<String> = HashSet::new();
    for (cp_index, cp) in catalog.providers.iter().enumerate() {
        // Same id rule as providers_catalog: empty, padded, or
        // `/`-carrying ids break the provider/model namespace.
        if !usable_provider_id(&cp.id) {
            tracing::warn!(
                provider = %cp.id,
                "catalog provider skipped: unusable provider id"
            );
            continue;
        }
        // A feed listing the same provider twice must not let the second
        // entry silently overwrite (or duplicate into) the first.
        if !seen_providers.insert(cp.id.clone()) {
            tracing::warn!(
                provider = %cp.id,
                "catalog provider listed twice; keeping the first entry"
            );
            continue;
        }
        let existing = registry.provider(&cp.id);
        let runtime_existing = registry.runtime_provider(&cp.id);
        let is_file = registry.is_file_provider(&cp.id);
        // Refresh only a registration this collection still owns in
        // anonymous catalog shape. A credentialed registration is
        // the operator's now: overlay-only, never refreshed away.
        let owned_anonymous = tracked.legacy_runtime.contains(&cp.id)
            && !is_file
            && runtime_existing
                .as_deref()
                .is_some_and(is_anonymous_catalog_shape);
        if reserved_provider_id(&cp.id) && (existing.is_none() || owned_anonymous) {
            // Reserved names belong to the generated combo/alias; a
            // feed entry must not auto-register a provider under
            // them. (Overlaying an operator/file provider that
            // already owns the id stays allowed below.)
            tracing::warn!(
                provider = %cp.id,
                "catalog provider skipped: reserved provider id"
            );
            continue;
        }
        if registry.is_provider_disabled(&cp.id) && !is_file {
            // Operator disabled this id: the feed must not
            // re-register it anonymously. (A file provider of the
            // same id still reaches the overlay arm below — the
            // file declaration serves regardless.)
            tracing::info!(
                provider = %cp.id,
                "catalog provider skipped: disabled by operator"
            );
            continue;
        }
        if providers_models_cut[cp_index] {
            // The shared model budget cut this provider's model
            // list: the partial list must not replace the
            // previous registration or overlay (that delisted
            // the cut models). An existing provider keeps its
            // previous state whole; a new provider cut to no
            // models does not register as a model-less
            // passthrough. A new provider with a partial list
            // still registers — an addition delists nothing.
            if existing.is_some() {
                protected_legacy.insert(cp.id.clone());
                if let Some(specs) = tracked.legacy_overlays.get(&cp.id) {
                    legacy_overlays
                        .entry(cp.id.clone())
                        .or_default()
                        .extend(specs.iter().cloned());
                }
                if !is_file
                    && runtime_existing
                        .as_deref()
                        .is_some_and(|p| !is_anonymous_catalog_shape(p))
                {
                    untracked.insert(cp.id.clone());
                }
                current.insert(cp.id.clone());
                continue;
            }
            if cp.models.is_empty() {
                continue;
            }
        }
        if !cp.models.iter().any(|m| usable_model_id(&m.id))
            && (existing.is_none() || owned_anonymous)
        {
            // No usable models stated (empty list, or only
            // empty/whitespace ids): registering would create a
            // model-less passthrough resolving any `id/anything`
            // with unknown metadata. A new entry is skipped; a
            // catalog-owned registration is left unprotected so
            // stale cleanup deregisters it, like a
            // providers_catalog entry that stops qualifying.
            // (Overlaying an operator/file provider with an empty
            // list stays allowed below — it delists the overlay.)
            tracing::warn!(
                provider = %cp.id,
                "catalog provider skipped: no usable models stated"
            );
            continue;
        }
        match existing {
            Some(_) if owned_anonymous => {
                // A moved base_url refreshes like providers_catalog:
                // SSRF-guarded, and a rejected move keeps the
                // previous registration whole (protected) instead
                // of redirecting it or deregistering it. An
                // unchanged URL was vetted at registration and the
                // transport re-checks per request, so only a move
                // pays the DNS check.
                let previous = runtime_existing.as_ref().expect("owned implies present");
                // `!= Some(true)` also covers no verdict: the
                // registration changed during pre-validation, so
                // defer the move to the next sync and keep the
                // previous registration whole (protected below).
                if cp.base_url != previous.transport.base_url
                    && url_safety.legacy[cp_index] != Some(true)
                {
                    tracing::warn!(
                        provider = %cp.id,
                        "catalog refresh rejected: base_url is not a public http(s) host; keeping previous registration"
                    );
                    protected_legacy.insert(cp.id.clone());
                    continue;
                }
                let mut refreshed = (**previous).clone();
                refreshed.transport.base_url = cp.base_url.clone();
                // A catalog refresh is not discovery: never carry
                // a discovery claim mark onto a feed endpoint.
                refreshed.discovery_claim_base = None;
                if let Some(name) = &cp.display_name {
                    refreshed.display_name = name.clone();
                }
                refreshed.models =
                    dedupe_models(cp.models.iter().filter_map(CatalogModel::to_spec).collect());
                // Conditional install: the registration checked
                // above must still be the live one (same Arc, not
                // disabled, not file-shadowed) at set time, or an
                // operator write racing this sync is clobbered.
                let expected = runtime_existing.clone();
                let installed = registry.set_runtime_provider_if(
                    refreshed,
                    |current_registration, is_file, disabled| {
                        !is_file
                            && !disabled
                            && match (current_registration, expected.as_deref()) {
                                (Some(cur), Some(exp)) => std::ptr::eq(cur, exp),
                                _ => false,
                            }
                    },
                );
                if installed {
                    current_legacy_runtime.insert(cp.id.clone());
                } else {
                    tracing::info!(
                        provider = %cp.id,
                        "catalog refresh refused: registration changed hands during sync; overlay only"
                    );
                    legacy_overlays
                        .entry(cp.id.clone())
                        .or_default()
                        .extend(cp.models.iter().filter_map(CatalogModel::to_spec));
                    protected_legacy.insert(cp.id.clone());
                    untracked.insert(cp.id.clone());
                }
            }
            Some(_) => {
                // Existing file or externally authored runtime provider: overlay
                // only the advertised models. Configured transport, auth, and key
                // pool stay authoritative across catalog syncs and hot reloads.
                legacy_overlays
                    .entry(cp.id.clone())
                    .or_default()
                    .extend(cp.models.iter().filter_map(CatalogModel::to_spec));
                protected_legacy.insert(cp.id.clone());
                if !is_file
                    && runtime_existing
                        .as_deref()
                        .is_some_and(|p| !is_anonymous_catalog_shape(p))
                {
                    untracked.insert(cp.id.clone());
                }
            }
            None => {
                if url_safety.legacy[cp_index] != Some(true) {
                    tracing::warn!(
                        provider = %cp.id,
                        "catalog provider rejected: base_url is not a public http(s) host"
                    );
                    continue;
                }
                // Recheck after pre-validation, atomically with
                // the install: an operator provider created (or
                // the id disabled / file-declared) while DNS
                // resolved must not be clobbered by this
                // anonymous registration.
                let installed = registry.set_runtime_provider_if(
                    ConfigProvider {
                        id: cp.id.clone(),
                        display_name: cp.display_name.clone().unwrap_or_else(|| cp.id.clone()),
                        transport: Transport {
                            base_url: cp.base_url.clone(),
                            format: WireFormat::OpenAi,
                            headers: Vec::new(),
                        },
                        auth: Auth::None,
                        models: dedupe_models(
                            cp.models.iter().filter_map(CatalogModel::to_spec).collect(),
                        ),
                        passthrough: true,
                        billing: None,
                        data_policy: None,
                        allow_ollama_client_options: false,
                        key_pool: Arc::new(ProviderKeyPool::empty()),
                        discovery_claim_base: None,
                    },
                    |current_registration, is_file, disabled| {
                        current_registration.is_none() && !is_file && !disabled
                    },
                );
                if installed {
                    current_legacy_runtime.insert(cp.id.clone());
                } else if registry.is_provider_disabled(&cp.id)
                    && !registry.is_file_provider(&cp.id)
                {
                    tracing::info!(
                        provider = %cp.id,
                        "catalog provider skipped: disabled by operator during sync"
                    );
                    continue;
                } else {
                    // Operator/file provider appeared during the
                    // await: overlay only, as if it had existed
                    // at check time.
                    legacy_overlays
                        .entry(cp.id.clone())
                        .or_default()
                        .extend(cp.models.iter().filter_map(CatalogModel::to_spec));
                    protected_legacy.insert(cp.id.clone());
                    if registry
                        .runtime_provider(&cp.id)
                        .as_deref()
                        .is_some_and(|p| !is_anonymous_catalog_shape(p))
                    {
                        untracked.insert(cp.id.clone());
                    }
                }
            }
        }
        current.insert(cp.id.clone());
    }
    for id in &malformed_legacy {
        protected_legacy.insert(id.clone());
        if let Some(specs) = tracked.legacy_overlays.get(id) {
            legacy_overlays
                .entry(id.clone())
                .or_default()
                .extend(specs.iter().cloned());
        }
    }
    if providers_truncated {
        // Overlay entries in the truncated tail retain their
        // previous contribution; only ids the head actually
        // listed get their overlay replaced this sync.
        for (id, specs) in &tracked.legacy_overlays {
            if !seen_providers.contains(id) && !legacy_overlays.contains_key(id) {
                legacy_overlays.insert(id.clone(), specs.clone());
            }
        }
    }

    // `providers_catalog[]`: Radar's full discovered-provider list.
    // Registration policy is deliberately narrow — auto-register
    // anonymously ONLY when the entry states keyless + truly_free +
    // openai_compat (a `requires_key: false` entry behind a
    // card/deposit gate is not usable, and a non-OpenAI wire format
    // is not servable by the generic transport). Every other entry
    // may only overlay model metadata onto a provider that already
    // exists; it never registers and never shadows configured
    // transport/auth.
    let mut seen_catalog_ids: HashSet<String> = HashSet::new();
    for (entry_index, entry) in catalog.providers_catalog.iter().enumerate() {
        let id = entry.provider_id.clone();
        if !usable_provider_id(&id) {
            tracing::warn!(
                provider = %id,
                "providers_catalog entry skipped: unusable provider id"
            );
            continue;
        }
        if !seen_catalog_ids.insert(id.clone()) {
            tracing::warn!(
                provider = %id,
                "providers_catalog provider listed twice; keeping the first entry"
            );
            continue;
        }
        let reserved = reserved_provider_id(&id);
        if reserved && entry.qualifies_anonymous() {
            tracing::warn!(
                provider = %id,
                "providers_catalog entry skipped for auto-registration: reserved provider id"
            );
        }
        // Usable models, not just a non-empty list: a list of only
        // empty/whitespace ids states no model at all.
        let has_usable_models = entry.models.iter().any(|m| usable_model_id(&m.id));
        if entry.qualifies_anonymous() && !has_usable_models {
            // A passthrough provider with no declared models would
            // resolve any `id/anything` with unknown metadata.
            tracing::warn!(
                provider = %id,
                "providers_catalog entry skipped for auto-registration: no usable models stated"
            );
        }
        let qualifies = entry.qualifies_anonymous() && !reserved && has_usable_models;
        // Free is stated only on the auto-registered anonymous
        // registration itself. The qualifying condition describes
        // Radar's anonymous terms, not the operator's configured
        // route: overlaying `free: Some(true)` onto a file/runtime
        // provider would fill its declared `free: None` and make the
        // budget gate treat a possibly-paid configured route as
        // known-free. Overlay specs therefore always carry
        // `free: None` (unknown), whatever the entry states.
        let auto_specs = || {
            dedupe_models(
                entry
                    .models
                    .iter()
                    .filter_map(|m| {
                        m.to_spec(
                            Some(true),
                            entry.access_section.as_deref(),
                            entry.claim_url.as_deref(),
                        )
                    })
                    .collect(),
            )
        };
        let overlay_specs = || {
            dedupe_models(
                entry
                    .models
                    .iter()
                    .filter_map(|m| {
                        m.to_spec(
                            None,
                            entry.access_section.as_deref(),
                            entry.claim_url.as_deref(),
                        )
                    })
                    .collect(),
            )
        };
        let existing = registry.provider(&id);
        let runtime_existing = registry.runtime_provider(&id);
        let is_file = registry.is_file_provider(&id);
        // Catalog-owned only while the registration is still in
        // anonymous catalog shape. An operator who overwrote the id
        // with credentials owns it now: overlay-only below, never
        // refreshed onto a feed base_url, never deregistered.
        let owned_anonymous = tracked.catalog_runtime.contains(&id)
            && !is_file
            && runtime_existing
                .as_deref()
                .is_some_and(is_anonymous_catalog_shape);

        if registry.is_provider_disabled(&id) && !is_file {
            // Operator disabled this id: never auto-register or
            // refresh it from the feed (see legacy loop).
            tracing::info!(
                provider = %id,
                "providers_catalog entry skipped: disabled by operator"
            );
            continue;
        }
        if current.contains(&id) {
            // Already handled this sync (legacy `providers`):
            // metadata overlay only, so the two collections
            // cannot fight over one registration. A
            // model list cut by the shared budget contributes its
            // previous overlay instead of the partial list.
            if catalog_models_cut[entry_index] {
                if let Some(specs) = tracked.catalog_overlays.get(&id) {
                    catalog_overlays
                        .entry(id.clone())
                        .or_default()
                        .extend(specs.iter().cloned());
                }
                daily_catalog.extend(
                    tracked
                        .daily_catalog
                        .iter()
                        .filter(|c| c.starts_with(&format!("{id}/")))
                        .cloned(),
                );
            } else {
                catalog_overlays
                    .entry(id.clone())
                    .or_default()
                    .extend(overlay_specs());
            }
            protected_catalog.insert(id);
            continue;
        }
        if catalog_models_cut[entry_index] && existing.is_some() {
            // The shared model budget cut this entry's model
            // list: skip refresh/replacement and keep the
            // previous registration, overlay, and daily-free
            // candidates whole (the partial list delisted the
            // cut models). A new entry with a partial list
            // still registers below — an addition delists
            // nothing — and one cut to no models does not
            // qualify, as before.
            protected_catalog.insert(id.clone());
            current.insert(id.clone());
            if let Some(specs) = tracked.catalog_overlays.get(&id) {
                catalog_overlays
                    .entry(id.clone())
                    .or_default()
                    .extend(specs.iter().cloned());
            }
            daily_catalog.extend(
                tracked
                    .daily_catalog
                    .iter()
                    .filter(|c| c.starts_with(&format!("{id}/")))
                    .cloned(),
            );
            if !is_file
                && runtime_existing
                    .as_deref()
                    .is_some_and(|p| !is_anonymous_catalog_shape(p))
            {
                untracked.insert(id);
            }
            continue;
        }
        match existing {
            Some(_) if owned_anonymous && qualifies => {
                // Refresh the catalog-owned registration, including a
                // moved base_url — SSRF-guarded like a fresh entry.
                // A rejected refresh keeps the previous registration
                // (protected), it does not deregister a good provider
                // because the feed stated a bad URL once. An
                // unchanged URL was vetted at registration and the
                // transport re-checks per request, so only a move
                // pays the DNS check (mirroring the legacy loop) —
                // steady-state syncs must not re-resolve every
                // owned provider's host.
                let base_url = normalize_radar_base_url(entry.base_url.as_deref().unwrap_or(""));
                let unchanged_url = runtime_existing.as_deref().is_some_and(|previous| {
                    normalize_radar_base_url(&previous.transport.base_url) == base_url
                });
                if !unchanged_url && url_safety.catalog[entry_index] != Some(true) {
                    tracing::warn!(
                        provider = %id,
                        "providers_catalog refresh rejected: base_url is not a public http(s) host; keeping previous registration"
                    );
                    protected_catalog.insert(id.clone());
                    daily_catalog.extend(
                        tracked
                            .daily_catalog
                            .iter()
                            .filter(|c| c.starts_with(&format!("{id}/")))
                            .cloned(),
                    );
                    continue;
                }
                let mut refreshed =
                    (**runtime_existing.as_ref().expect("owned implies present")).clone();
                refreshed.transport.base_url = base_url;
                refreshed.discovery_claim_base = None;
                if let Some(name) = &entry.name {
                    refreshed.display_name = name.clone();
                }
                refreshed.models = auto_specs();
                let refreshed_models: Vec<String> = refreshed
                    .models
                    .iter()
                    .map(|m| format!("{id}/{}", m.id))
                    .collect();
                // Conditional install (see legacy refresh): the
                // owned registration must still be live after
                // pre-validation.
                let expected = runtime_existing.clone();
                let installed = registry.set_runtime_provider_if(
                    refreshed,
                    |current_registration, is_file, disabled| {
                        !is_file
                            && !disabled
                            && match (current_registration, expected.as_deref()) {
                                (Some(cur), Some(exp)) => std::ptr::eq(cur, exp),
                                _ => false,
                            }
                    },
                );
                if installed {
                    daily_catalog.extend(refreshed_models);
                    current.insert(id.clone());
                    current_catalog_runtime.insert(id);
                } else {
                    tracing::info!(
                        provider = %id,
                        "providers_catalog refresh refused: registration changed hands during sync; overlay only"
                    );
                    catalog_overlays
                        .entry(id.clone())
                        .or_default()
                        .extend(overlay_specs());
                    current.insert(id.clone());
                    protected_catalog.insert(id.clone());
                    untracked.insert(id.clone());
                    daily_catalog.extend(
                        tracked
                            .daily_catalog
                            .iter()
                            .filter(|c| c.starts_with(&format!("{id}/")))
                            .cloned(),
                    );
                }
            }
            Some(_) if owned_anonymous => {
                // Was auto-registered when it qualified; it no longer
                // does (terms changed, reserved id, or no models).
                // Do not keep serving it anonymously — leaving it out
                // of the current set lets stale cleanup remove it.
                tracing::info!(
                    provider = %id,
                    "providers_catalog entry no longer qualifies as truly free; deregistering"
                );
            }
            Some(_) => {
                // File or externally authored runtime provider:
                // overlay metadata only (fill-unknown), configured
                // transport/auth stay authoritative.
                catalog_overlays
                    .entry(id.clone())
                    .or_default()
                    .extend(overlay_specs());
                current.insert(id.clone());
                protected_catalog.insert(id.clone());
                if !is_file
                    && runtime_existing
                        .as_deref()
                        .is_some_and(|p| !is_anonymous_catalog_shape(p))
                {
                    untracked.insert(id);
                }
            }
            None if qualifies => {
                let base_url = normalize_radar_base_url(entry.base_url.as_deref().unwrap_or(""));
                if url_safety.catalog[entry_index] != Some(true) {
                    tracing::warn!(
                        provider = %id,
                        "providers_catalog provider rejected: base_url is not a public http(s) host"
                    );
                    continue;
                }
                let models = auto_specs();
                let model_ids: Vec<String> =
                    models.iter().map(|m| format!("{id}/{}", m.id)).collect();
                // Recheck after pre-validation (see legacy None).
                let installed = registry.set_runtime_provider_if(
                    ConfigProvider {
                        id: id.clone(),
                        display_name: entry.name.clone().unwrap_or_else(|| id.clone()),
                        transport: Transport {
                            base_url,
                            format: WireFormat::OpenAi,
                            headers: Vec::new(),
                        },
                        auth: Auth::None,
                        models,
                        passthrough: true,
                        billing: None,
                        data_policy: None,
                        allow_ollama_client_options: false,
                        key_pool: Arc::new(ProviderKeyPool::empty()),
                        discovery_claim_base: None,
                    },
                    |current_registration, is_file, disabled| {
                        current_registration.is_none() && !is_file && !disabled
                    },
                );
                if installed {
                    daily_catalog.extend(model_ids);
                    current.insert(id.clone());
                    current_catalog_runtime.insert(id);
                } else if registry.is_provider_disabled(&id) && !registry.is_file_provider(&id) {
                    tracing::info!(
                        provider = %id,
                        "providers_catalog entry skipped: disabled by operator during sync"
                    );
                    continue;
                } else {
                    catalog_overlays
                        .entry(id.clone())
                        .or_default()
                        .extend(overlay_specs());
                    current.insert(id.clone());
                    protected_catalog.insert(id.clone());
                    if registry
                        .runtime_provider(&id)
                        .as_deref()
                        .is_some_and(|p| !is_anonymous_catalog_shape(p))
                    {
                        untracked.insert(id);
                    }
                }
            }
            None => {
                // Not qualifying and not configured: never register
                // anonymously. The operator can add it to the config
                // file with credentials, after which this entry will
                // overlay its metadata.
            }
        }
    }
    for id in &malformed_catalog {
        protected_catalog.insert(id.clone());
        if let Some(specs) = tracked.catalog_overlays.get(id) {
            catalog_overlays
                .entry(id.clone())
                .or_default()
                .extend(specs.iter().cloned());
        }
        daily_catalog.extend(
            tracked
                .daily_catalog
                .iter()
                .filter(|c| c.starts_with(&format!("{id}/")))
                .cloned(),
        );
    }
    if providers_catalog_truncated {
        // Tail entries retain their previous overlay and
        // daily-free candidates; only ids the head actually
        // listed get theirs replaced this sync.
        for (id, specs) in &tracked.catalog_overlays {
            if !seen_catalog_ids.contains(id) && !catalog_overlays.contains_key(id) {
                catalog_overlays.insert(id.clone(), specs.clone());
            }
        }
        let fresh: HashSet<&str> = daily_catalog.iter().map(String::as_str).collect();
        let retained: Vec<String> = tracked
            .daily_catalog
            .iter()
            .filter(|candidate| {
                let provider_id = candidate.split('/').next().unwrap_or("");
                !seen_catalog_ids.contains(provider_id) && !fresh.contains(candidate.as_str())
            })
            .cloned()
            .collect();
        daily_catalog.extend(retained);
    }

    // Retained one-time credit catalog offers (wave 94
    // batch E), same provenance as the overlays: a present
    // collection replaces them, a truncated one retains
    // the unseen tail, malformed/cut entries keep their
    // previous offer whole, an absent collection retains
    // verbatim. Published to the registry after retention
    // capping below.
    let catalog_offers: Vec<CatalogOffer> = if providers_catalog_present {
        let mut offers: Vec<CatalogOffer> = Vec::new();
        let mut offer_seen: HashSet<String> = HashSet::new();
        for (entry_index, entry) in catalog.providers_catalog.iter().enumerate() {
            let id = &entry.provider_id;
            if !usable_provider_id(id) || reserved_provider_id(id) || !offer_seen.insert(id.clone())
            {
                continue;
            }
            if catalog_models_cut[entry_index] {
                if let Some(previous) = tracked
                    .catalog_offers
                    .iter()
                    .find(|offer| &offer.provider_id == id)
                {
                    offers.push(previous.clone());
                    continue;
                }
            }
            if let Some(offer) = catalog_offer(entry) {
                offers.push(offer);
            }
        }
        for id in &malformed_catalog {
            if offer_seen.insert(id.clone()) {
                if let Some(previous) = tracked
                    .catalog_offers
                    .iter()
                    .find(|offer| &offer.provider_id == id)
                {
                    offers.push(previous.clone());
                }
            }
        }
        if providers_catalog_truncated {
            for previous in &tracked.catalog_offers {
                if !seen_catalog_ids.contains(&previous.provider_id)
                    && offer_seen.insert(previous.provider_id.clone())
                {
                    offers.push(previous.clone());
                }
            }
        }
        offers
    } else {
        tracked.catalog_offers.clone()
    };

    // Assign keyless ids up front (see `assign_keyless_ids`),
    // avoiding ids this sync already registered from the legacy
    // or providers_catalog collections.
    let assigned_keyless_ids = assign_keyless_ids(
        &catalog.keyless_endpoints,
        &current_legacy_runtime
            .union(&current_catalog_runtime)
            .cloned()
            .collect(),
        &tracked.keyless_id_assignments,
    );
    let mut seen_keyless_ids: HashSet<String> = HashSet::new();
    for (endpoint_index, endpoint) in catalog.keyless_endpoints.iter().enumerate() {
        let Some(id) = assigned_keyless_ids[endpoint_index].clone() else {
            continue;
        };
        seen_keyless_ids.insert(id.clone());
        if registry.is_file_provider(&id) {
            tracing::warn!(
                provider = %id,
                "catalog keyless endpoint rejected: provider id is configured in the file"
            );
            protected_keyless.insert(id.clone());
            daily_keyless.extend(
                tracked
                    .daily_keyless
                    .iter()
                    .filter(|c| c.starts_with(&format!("{id}/")))
                    .cloned(),
            );
            continue;
        }
        if registry.is_provider_disabled(&id) {
            // Operator disabled this id: a keyless endpoint must not
            // resurrect it (see legacy loop).
            tracing::info!(
                provider = %id,
                "catalog keyless endpoint skipped: disabled by operator"
            );
            continue;
        }
        // Only manage a registration this collection owns in
        // anonymous shape. Any other existing registration — the
        // operator's, credentialed or not — is never overwritten
        // or deregistered by the feed.
        let keyless_owned = tracked.keyless_runtime.contains(&id);
        // The owned registration's stored base_url, for the
        // unchanged-URL SSRF-check skip below.
        let mut owned_base_url: Option<String> = None;
        if let Some(existing) = registry.runtime_provider(&id) {
            if keyless_owned && is_anonymous_catalog_shape(&existing) {
                owned_base_url = Some(existing.transport.base_url.clone());
            } else {
                tracing::warn!(
                    provider = %id,
                    "catalog keyless endpoint skipped: id is owned by an operator runtime provider"
                );
                protected_keyless.insert(id.clone());
                untracked.insert(id.clone());
                daily_keyless.extend(
                    tracked
                        .daily_keyless
                        .iter()
                        .filter(|c| c.starts_with(&format!("{id}/")))
                        .cloned(),
                );
                continue;
            }
        }
        if keyless_models_cut[endpoint_index] {
            // The shared model budget cut this endpoint's model
            // list: an existing owned registration keeps its
            // previous models and daily-free candidates whole
            // (the partial list delisted the cut models), and a
            // new endpoint cut to no models does not register
            // as a model-less passthrough. A new endpoint with
            // a partial list still registers below.
            if registry.runtime_provider(&id).is_some() {
                protected_keyless.insert(id.clone());
                current.insert(id.clone());
                daily_keyless.extend(
                    tracked
                        .daily_keyless
                        .iter()
                        .filter(|c| c.starts_with(&format!("{id}/")))
                        .cloned(),
                );
                continue;
            }
            if endpoint.models.is_empty() {
                continue;
            }
        }
        if !endpoint.models.iter().any(|m| usable_model_id(m.id())) {
            // No usable models stated: a model-less passthrough
            // would resolve any `id/anything`. Skip a new
            // endpoint; leave a catalog-owned registration
            // unprotected so stale cleanup deregisters it.
            tracing::warn!(
                provider = %id,
                "catalog keyless endpoint skipped: no usable models stated"
            );
            continue;
        }
        let base_url = normalize_radar_base_url(&endpoint.base_url);
        // Unchanged URL on an owned registration: vetted at
        // registration, transport re-checks per request — skip
        // the DNS check, as the legacy loop does. Only a move
        // (or a fresh endpoint) is checked.
        let unchanged_url = owned_base_url
            .as_deref()
            .is_some_and(|stored| normalize_radar_base_url(stored) == base_url);
        if !unchanged_url && url_safety.keyless[endpoint_index] != Some(true) {
            tracing::warn!(
                provider = %id,
                "catalog keyless endpoint rejected: base_url is not a public http(s) host; keeping any previous registration"
            );
            protected_keyless.insert(id.clone());
            daily_keyless.extend(
                tracked
                    .daily_keyless
                    .iter()
                    .filter(|c| c.starts_with(&format!("{id}/")))
                    .cloned(),
            );
            continue;
        }
        let models: Vec<ModelSpec> = dedupe_models(
            endpoint
                .models
                .iter()
                .filter_map(KeylessModel::to_spec)
                .collect(),
        );
        // Daily-free candidates come from the filtered specs, not
        // the raw list: empty/duplicate ids never become members.
        let model_ids: Vec<String> = models.iter().map(|m| format!("{id}/{}", m.id)).collect();
        // Recheck after pre-validation (see legacy None): install
        // only while the id is still absent or still this
        // collection's anonymous registration.
        let installed = registry.set_runtime_provider_if(
            ConfigProvider {
                id: id.clone(),
                display_name: endpoint.name.clone(),
                transport: Transport {
                    base_url,
                    format: WireFormat::OpenAi,
                    headers: Vec::new(),
                },
                auth: Auth::None,
                models,
                passthrough: true,
                billing: None,
                data_policy: None,
                allow_ollama_client_options: false,
                key_pool: Arc::new(ProviderKeyPool::empty()),
                discovery_claim_base: None,
            },
            |current_registration, is_file, disabled| {
                !is_file
                    && !disabled
                    && match current_registration {
                        None => true,
                        Some(p) => keyless_owned && is_anonymous_catalog_shape(p),
                    }
            },
        );
        if installed {
            current.insert(id.clone());
            current_keyless_runtime.insert(id.clone());
            daily_keyless.extend(model_ids);
        } else {
            tracing::info!(
                provider = %id,
                "catalog keyless endpoint refused: id changed hands during sync"
            );
            protected_keyless.insert(id.clone());
            untracked.insert(id.clone());
            daily_keyless.extend(
                tracked
                    .daily_keyless
                    .iter()
                    .filter(|c| c.starts_with(&format!("{id}/")))
                    .cloned(),
            );
        }
    }
    for name in &malformed_keyless {
        if let Some(slug) = radar_provider_slug(name) {
            // Protect every tracked registration this slug could
            // name — bare and collision-suffixed alike. The
            // malformed entry may be the -2 holder; reconstructing
            // only the bare id let stale cleanup deregister it.
            let mut ids: Vec<String> = tracked
                .keyless_runtime
                .iter()
                .filter(|id| keyless_id_matches_slug(id, &slug))
                .cloned()
                .collect();
            let bare_id = format!("radar-{slug}");
            if !ids.contains(&bare_id) {
                ids.push(bare_id);
            }
            for id in ids {
                protected_keyless.insert(id.clone());
                seen_keyless_ids.insert(id.clone());
                daily_keyless.extend(
                    tracked
                        .daily_keyless
                        .iter()
                        .filter(|c| c.starts_with(&format!("{id}/")))
                        .cloned(),
                );
            }
        }
    }
    if keyless_truncated {
        // Tail endpoints retain their previous daily-free
        // candidates; only ids the head actually listed get
        // theirs replaced this sync.
        let fresh: HashSet<&str> = daily_keyless.iter().map(String::as_str).collect();
        let retained: Vec<String> = tracked
            .daily_keyless
            .iter()
            .filter(|candidate| {
                let provider_id = candidate.split('/').next().unwrap_or("");
                !seen_keyless_ids.contains(provider_id) && !fresh.contains(candidate.as_str())
            })
            .cloned()
            .collect();
        daily_keyless.extend(retained);
    }

    // OpenRouter overlay from `provider_models`: only while an
    // openrouter provider will still exist after cleanup — a file
    // provider, an externally authored runtime one, one refreshed
    // this sync, or a catalog registration retained because its
    // owning collection is absent from this feed.
    // Wave 175 batch B: this section runs after the legacy,
    // providers_catalog, and keyless loops, not before them.
    // Judged before the providers_catalog loop, the
    // current-catalog-runtime and protected-catalog arms below
    // were dead, so a catalog-owned openrouter (auto-registered
    // under qualifying terms, then refreshed or
    // malformed-protected) never counted as persistent and the
    // overlay specs never landed on it, while its daily-free
    // candidates resolved only through passthrough with unknown
    // metadata. Pinned by
    // `provider_models_overlay_applies_to_catalog_owned_openrouter_wave175`.
    // A truncated owning collection retains its tail
    // registrations (see stale cleanup), so an openrouter in
    // the tail persists exactly as under an absent collection.
    // A nested-model cut of the openrouter catalog entry also
    // retains it (its refresh was skipped above).
    let openrouter_catalog_cut = catalog
        .providers_catalog
        .iter()
        .zip(&catalog_models_cut)
        .any(|(entry, cut)| *cut && entry.provider_id == "openrouter");
    let openrouter_retained = (tracked.legacy_runtime.contains("openrouter")
        && (!providers_present || providers_truncated))
        || (tracked.catalog_runtime.contains("openrouter")
            && (!providers_catalog_present
                || providers_catalog_truncated
                || openrouter_catalog_cut))
        || (tracked.keyless_runtime.contains("openrouter")
            && (!keyless_present || keyless_truncated));
    // Protection counts only from the collection that owns the
    // registration: a legacy overlay mention must not make a
    // catalog-owned openrouter look persistent while
    // `providers_catalog: []` is about to deregister it (and
    // vice versa).
    let openrouter_protected = (tracked.legacy_runtime.contains("openrouter")
        && protected_legacy.contains("openrouter"))
        || (tracked.catalog_runtime.contains("openrouter")
            && protected_catalog.contains("openrouter"))
        || (tracked.keyless_runtime.contains("openrouter")
            && protected_keyless.contains("openrouter"));
    // Existence reads the runtime layer too: inside the
    // batch the merged view `provider()` serves is still
    // the pre-sync one, so a registration installed this
    // sync (any collection) is invisible there and the
    // overlay waited a whole sync to land.
    let openrouter_is_persistent = (registry.provider("openrouter").is_some()
        || registry.runtime_provider("openrouter").is_some())
        && (registry.is_file_provider("openrouter")
            || !tracked.contains("openrouter")
            || current_legacy_runtime.contains("openrouter")
            || current_catalog_runtime.contains("openrouter")
            || current_keyless_runtime.contains("openrouter")
            || openrouter_protected
            || openrouter_retained);
    if provider_models_present {
        // Ids the head actually listed, eligible or not: retention
        // below must not resurrect a candidate the head stated
        // and disqualified (`free: false` / positive price).
        let head_model_ids: HashSet<&str> = catalog
            .provider_models
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        daily_provider_models = catalog
            .provider_models
            .iter()
            .filter(|entry| entry.daily_free_eligible())
            .map(|entry| format!("openrouter/{}", entry.id))
            .collect();
        // Malformed entries keep their previous candidate: the model
        // was stated before and a parse error is not a delisting.
        for model_id in &malformed_provider_models {
            let candidate = format!("openrouter/{model_id}");
            if !head_model_ids.contains(model_id.as_str())
                && tracked.daily_provider_models.contains(&candidate)
                && !daily_provider_models.contains(&candidate)
            {
                daily_provider_models.push(candidate);
            }
        }
        if provider_models_truncated {
            // Tail models were stated, just past the cap: retain
            // previous candidates the truncated head does not
            // list instead of dropping them from daily-free.
            let fresh: HashSet<&str> = daily_provider_models.iter().map(String::as_str).collect();
            let retained: Vec<String> = tracked
                .daily_provider_models
                .iter()
                .filter(|candidate| {
                    !fresh.contains(candidate.as_str())
                        && !candidate
                            .strip_prefix("openrouter/")
                            .is_some_and(|id| head_model_ids.contains(id))
                })
                .cloned()
                .collect();
            daily_provider_models.extend(retained);
        }
        if !catalog.provider_models.is_empty() && openrouter_is_persistent {
            let mut specs: Vec<ModelSpec> = catalog
                .provider_models
                .iter()
                .filter_map(RadarProviderModel::to_spec)
                .collect();
            if provider_models_truncated || !malformed_provider_models.is_empty() {
                if let Some(previous) = tracked.provider_model_overlays.get("openrouter") {
                    let fresh_ids: HashSet<String> = specs.iter().map(|m| m.id.clone()).collect();
                    // Only the malformed entries' own models are
                    // protected from delisting; retaining every
                    // previous model let one bad entry keep
                    // delisted models serving indefinitely. Under
                    // truncation every previous model the head
                    // does not list may be in the tail, so all of
                    // them are retained.
                    specs.extend(
                        previous
                            .iter()
                            .filter(|m| {
                                !fresh_ids.contains(&m.id)
                                    && (provider_models_truncated
                                        || malformed_provider_models.contains(&m.id))
                            })
                            .cloned(),
                    );
                }
            }
            provider_model_overlays.insert("openrouter".to_string(), specs);
            current.insert("openrouter".to_string());
            // No protected-set insert: provider_models owns no
            // runtime registration, so its overlay mention must
            // not block the owning collection's cleanup.
            if !registry.is_file_provider("openrouter")
                && registry
                    .runtime_provider("openrouter")
                    .as_deref()
                    .is_some_and(|p| !is_anonymous_catalog_shape(p))
            {
                untracked.insert("openrouter".to_string());
            }
        }
    }

    // Apply merged overlays (legacy, then provider_models, then
    // providers_catalog — feed order within each source, as before).
    let mut merged_overlays: HashMap<String, Vec<ModelSpec>> = HashMap::new();
    for source in [
        &legacy_overlays,
        &provider_model_overlays,
        &catalog_overlays,
    ] {
        for (id, specs) in source {
            merged_overlays
                .entry(id.clone())
                .or_default()
                .extend(specs.iter().cloned());
        }
    }
    for (id, models) in &merged_overlays {
        registry.set_catalog_models(id, models.clone());
    }
    // Remove overlays no source contributes any more. An overlay of
    // unknown provenance (not in the tracked state) is only removed
    // when every overlay source was present to authorize it. Any
    // truncation in an overlay source (count cap or nested-model
    // cut) suppresses overlay removal entirely this sync: the
    // missing contribution may be in the truncated tail, and the
    // next complete sync authorizes the removal.
    let overlay_source_truncated = providers_truncated
        || provider_models_truncated
        || providers_catalog_truncated
        || providers_models_cut.iter().any(|cut| *cut)
        || catalog_models_cut.iter().any(|cut| *cut);
    let all_overlay_sources_present = providers_present
        && provider_models_present
        && providers_catalog_present
        && !overlay_source_truncated;
    for id in &previous_registry_overlays {
        if !merged_overlays.contains_key(id)
            && !overlay_source_truncated
            && (previous_state_overlays.contains(id) || all_overlay_sources_present)
        {
            registry.remove_catalog_models(id);
        }
    }
    tracked.legacy_overlays = legacy_overlays;
    tracked.provider_model_overlays = provider_model_overlays;
    tracked.catalog_overlays = catalog_overlays;

    // Stale runtime cleanup, per collection: only a present
    // collection authorizes removing its previous registrations,
    // and a truncated collection authorizes removing only ids
    // its head actually listed (seen but no longer current —
    // disabled, disqualified): ids absent from the head may be
    // in the truncated tail and are retained, mirroring
    // absent-collection semantics for deletions.
    // Ownership transfers to whichever collection registered the id
    // this sync; protected and operator-taken-over ids survive.
    let current_any_runtime: HashSet<String> = current_legacy_runtime
        .union(&current_catalog_runtime)
        .chain(current_keyless_runtime.iter())
        .cloned()
        .collect();
    let cleanup = |present: bool,
                   truncated: bool,
                   seen: &HashSet<String>,
                   previous: &HashSet<String>,
                   current_set: &HashSet<String>,
                   protected: &HashSet<String>|
     -> HashSet<String> {
        let mut final_set: HashSet<String> = if present {
            let mut set: HashSet<String> = current_set
                .union(&previous.intersection(protected).cloned().collect())
                .cloned()
                .collect();
            if truncated {
                set.extend(previous.difference(seen).cloned());
            }
            set
        } else {
            previous.clone()
        };
        final_set.retain(|id| {
            (current_set.contains(id) || !current_any_runtime.contains(id))
                && !untracked.contains(id)
        });
        if present {
            for id in previous.difference(&final_set) {
                if current_any_runtime.contains(id) || protected.contains(id) {
                    continue;
                }
                // Last ownership guard: a registration that gained
                // credentials since the catalog registered it is
                // the operator's, even if this sync never saw an
                // entry for it. Untrack it instead of removing it.
                if registry
                    .runtime_provider(id)
                    .as_deref()
                    .is_some_and(|p| !is_anonymous_catalog_shape(p))
                {
                    tracing::info!(
                        provider = %id,
                        "catalog-tracked provider now carries operator credentials; releasing catalog ownership"
                    );
                    continue;
                }
                // Conditional removal: re-check shape under the
                // removal lock so a takeover racing cleanup is
                // never deleted.
                registry.remove_runtime_provider_if(id, |current_registration| {
                    current_registration.is_some_and(is_anonymous_catalog_shape)
                });
            }
        }
        final_set
    };
    tracked.legacy_runtime = cleanup(
        providers_present,
        providers_truncated,
        &seen_providers,
        &tracked.legacy_runtime.clone(),
        &current_legacy_runtime,
        &protected_legacy,
    );
    tracked.catalog_runtime = cleanup(
        providers_catalog_present,
        providers_catalog_truncated,
        &seen_catalog_ids,
        &tracked.catalog_runtime.clone(),
        &current_catalog_runtime,
        &protected_catalog,
    );
    tracked.keyless_runtime = cleanup(
        keyless_present,
        keyless_truncated,
        &seen_keyless_ids,
        &tracked.keyless_runtime.clone(),
        &current_keyless_runtime,
        &protected_keyless,
    );
    // Bound truncation retention: each truncated sync retains the
    // previous candidates and adds a fresh head, so without a cap
    // the retained lists grow by up to a head per sync for the
    // life of the process. Twice the per-feed cap keeps a full
    // head plus a full retained tail; fresh entries come first in
    // each list, so truncation drops the oldest retained tail.
    cap_retained(&mut daily_chain, 2 * MAX_FEED_CHAIN, "daily_free_chain");
    cap_retained(
        &mut daily_provider_models,
        2 * MAX_FEED_MODELS,
        "daily provider_models",
    );
    cap_retained(&mut daily_keyless, 2 * MAX_FEED_MODELS, "daily keyless");
    cap_retained(&mut daily_catalog, 2 * MAX_FEED_MODELS, "daily catalog");
    tracked.daily_chain = daily_chain;
    tracked.daily_provider_models = daily_provider_models;
    tracked.daily_keyless = daily_keyless;
    tracked.daily_catalog = daily_catalog;
    // Stamp last-seen for every id this feed's heads actually
    // listed (malformed-but-readable entries included: they were
    // stated, and their registrations are protected), then bound
    // truncation retention of the runtime/overlay sets the same
    // way the daily-free lists above are bounded. Ids retained
    // from a truncated tail keep their older stamp and evict
    // first when the cap bites.
    let stamp = tracked.sync_counter;
    for id in seen_providers.iter().chain(&malformed_legacy) {
        tracked.legacy_seen.insert(id.clone(), stamp);
    }
    for id in seen_catalog_ids.iter().chain(&malformed_catalog) {
        tracked.catalog_seen.insert(id.clone(), stamp);
    }
    for id in &seen_keyless_ids {
        tracked.keyless_seen.insert(id.clone(), stamp);
    }
    for name in &malformed_keyless {
        if let Some(slug) = radar_provider_slug(name) {
            // Stamp the suffixed registrations too (see the
            // malformed protection above): they were stated this
            // sync, so retention must not evict them as unseen.
            tracked.keyless_seen.insert(format!("radar-{slug}"), stamp);
            for id in tracked
                .keyless_runtime
                .iter()
                .filter(|id| keyless_id_matches_slug(id, &slug))
                .cloned()
                .collect::<Vec<_>>()
            {
                tracked.keyless_seen.insert(id, stamp);
            }
        }
    }
    for entry in &catalog.provider_models {
        tracked.provider_model_seen.insert(entry.id.clone(), stamp);
    }
    for id in &malformed_provider_models {
        tracked.provider_model_seen.insert(id.clone(), stamp);
    }
    tracked.catalog_offers = catalog_offers;
    tracked.cap_retention(
        registry,
        RetentionPresent {
            legacy: providers_present,
            catalog: providers_catalog_present,
            keyless: keyless_present,
            provider_models: provider_models_present,
        },
        2 * MAX_FEED_PROVIDERS,
        2 * MAX_FEED_MODELS,
    );
    registry.set_catalog_offers(tracked.catalog_offers.clone());
    let registered = current.len();

    // Publish the reconcile atomically, then build daily-free from
    // the final merged state.
    drop(batch);

    // Auto-combo from the resolvable free-tier chain, ranked by stated
    // quality: tier first (strong → weak, unknown after every known
    // tier), then stated score, then tool support, then feed order.
    // With no tier data anywhere (today's feeds) this degenerates to
    // tools-first + feed order, deterministically. Tier/score are
    // stated evidence only — never derived from ids or sizes.
    // Rebuilt only when at least one daily-free input collection was
    // present — `providers` included, since chain members resolve
    // through legacy registrations and a providers-only shrink
    // must drop the removed provider's members; absent inputs
    // contribute their retained candidates, so a partial feed
    // neither empties nor freezes the chain.
    // Candidates: legacy chain, OpenRouter provider_models, keyless
    // endpoints, and auto-registered providers_catalog models (the
    // qualifying condition states them truly free and keyless, the
    // same claim the keyless endpoints make).
    if providers_present
        || daily_chain_present
        || provider_models_present
        || keyless_present
        || providers_catalog_present
    {
        // (tier, score_milli, supports_tools) per advertised model id.
        type AdvertisedQuality = (
            Option<vibe_router_core::QualityTier>,
            Option<u32>,
            Option<bool>,
        );
        let advertised: HashMap<String, AdvertisedQuality> = registry
            .list()
            .into_iter()
            .map(|info| {
                (
                    info.id,
                    (info.tier, info.quality_score_milli, info.supports_tools),
                )
            })
            .collect();
        let mut candidates: Vec<String> = tracked.daily_chain.clone();
        candidates.extend(tracked.daily_provider_models.iter().cloned());
        candidates.extend(tracked.daily_keyless.iter().cloned());
        candidates.extend(tracked.daily_catalog.iter().cloned());
        // Members must be concrete `provider/model` ids.
        // `resolve().is_ok()` alone also accepts combo names
        // (including `daily-free` itself and same-model
        // auto-combos) and alias names (`free`, operator
        // aliases), which would write a combo containing a combo
        // — self-reference included — that the driver then fails
        // as a malformed candidate. The reserved names are
        // rejected explicitly because on the first sync neither
        // the combo nor the alias exists yet to be looked up. The
        // five auto models are rejected by name for the same
        // reason: with `server.auto_combos = false` (or a provider
        // named `auto` suppressing generation) `auto/coding` could
        // otherwise resolve as a concrete member, and the chain
        // must never contain a generated chain either way.
        let is_concrete_member = |entry: &str| {
            if entry == DAILY_FREE_COMBO
                || entry == FREE_ALIAS
                || vibe_router_core::is_auto_model(entry)
            {
                return false;
            }
            let Some((provider_id, model_id)) = entry.split_once('/') else {
                return false;
            };
            if !usable_provider_id(provider_id) || !usable_model_id(model_id) {
                return false;
            }
            registry.combo(entry).is_none()
                && registry.get_alias(entry).is_none()
                && registry.resolve(entry).is_ok()
        };
        let mut seen = HashSet::new();
        // Re-judge every member against its current spec
        // (wave 89 batch B, see `daily_free_member_eligible`):
        // stated-paid members drop from any source, and
        // auto_free_only also drops unknown-price members.
        let free_only = registry.auto_free_only();
        let mut chain: Vec<(usize, String)> = candidates
            .into_iter()
            .enumerate()
            .filter(|(_, entry)| {
                seen.insert(entry.clone())
                    && is_concrete_member(entry)
                    && daily_free_member_eligible(registry, entry, free_only)
            })
            .collect();
        chain.sort_by(|(ia, a), (ib, b)| {
            let key = |entry: &str| {
                let (tier, score, tools) =
                    advertised.get(entry).copied().unwrap_or((None, None, None));
                (
                    // Strong first; unknown tier after every known tier.
                    tier.map_or(3, |t| 2 - t.rank()),
                    // Higher score first; unknown after known.
                    score.map_or((1, 0), |s| (0, u32::MAX - s)),
                    // Tool-capable first, then unknown, then known-not.
                    match tools {
                        Some(true) => 0,
                        None => 1,
                        Some(false) => 2,
                    },
                )
            };
            key(a).cmp(&key(b)).then_with(|| ia.cmp(ib))
        });
        let chain: Vec<String> = chain.into_iter().map(|(_, entry)| entry).collect();
        // Ownership gate: `daily-free` is only this sync's to
        // write while no operator combo owns the name. A
        // config-file combo wins outright; an operator runtime
        // combo (authored via API/dashboard, or an overwrite of
        // a catalog-created combo) ends catalog ownership. The
        // catalog combo is not persisted, so after a restart any
        // runtime `daily-free` present is the operator's.
        let existing_runtime = registry.runtime_combo(DAILY_FREE_COMBO);
        let operator_runtime = match &existing_runtime {
            None => false,
            Some(existing) => {
                !tracked.daily_free_owned || tracked.daily_free_written.as_ref() != Some(existing)
            }
        };
        if operator_runtime {
            // Takeover (or never ours): relinquish and leave the
            // operator's combo exactly as authored, empty chain
            // or not.
            if tracked.daily_free_owned {
                tracing::info!(
                    combo = DAILY_FREE_COMBO,
                    "operator combo took over daily-free; catalog ownership ended"
                );
            } else {
                tracing::info!(
                    combo = DAILY_FREE_COMBO,
                    "operator runtime combo owns daily-free; catalog sync skipping it"
                );
            }
            tracked.daily_free_owned = false;
            tracked.daily_free_written = None;
        } else if registry.is_file_combo(DAILY_FREE_COMBO) {
            tracing::info!(
                combo = DAILY_FREE_COMBO,
                "config-file combo owns daily-free; catalog sync skipping it"
            );
            // Drop a catalog runtime shadow left from before the
            // file combo appeared, or it would keep masking the
            // operator's chain forever.
            if tracked.daily_free_owned && existing_runtime.is_some() {
                let _batch = registry.batch();
                let expected = existing_runtime.clone();
                registry.remove_runtime_combo_if(DAILY_FREE_COMBO, |current_combo, _is_file| {
                    current_combo == expected.as_ref()
                });
            }
            tracked.daily_free_owned = false;
            tracked.daily_free_written = None;
        } else {
            // Combo + alias publish in one rebuild.
            let _batch = registry.batch();
            // Conditional publish: the ownership check above and
            // this set are not atomic against an operator combo
            // created in between, so the install re-checks that
            // the runtime combo is still exactly the one checked
            // (and no file combo appeared). The `free` alias is
            // likewise installed only while still unset.
            let expected = existing_runtime.clone();
            if chain.is_empty() {
                registry.remove_runtime_combo_if(DAILY_FREE_COMBO, |current_combo, _is_file| {
                    current_combo == expected.as_ref()
                });
                tracked.daily_free_owned = false;
                tracked.daily_free_written = None;
            } else {
                let combo = Combo {
                    name: DAILY_FREE_COMBO.to_string(),
                    description: Some("Auto-generated from the remote catalog".to_string()),
                    models: chain,
                    strategy: Default::default(),
                };
                let installed = registry
                    .set_runtime_combo_if(combo.clone(), |current_combo, is_file| {
                        !is_file && current_combo == expected.as_ref()
                    });
                if installed {
                    tracked.daily_free_owned = true;
                    tracked.daily_free_written = Some(combo);
                    registry.set_alias_if_absent(FREE_ALIAS, DAILY_FREE_COMBO);
                } else {
                    tracing::info!(
                        combo = DAILY_FREE_COMBO,
                        "operator combo took over daily-free during sync; catalog ownership ended"
                    );
                    tracked.daily_free_owned = false;
                    tracked.daily_free_written = None;
                }
            }
        }
        // Wave 91 batch A (M5): hand ownership to the
        // registry so rebuilds re-judge membership on
        // free-only / rate / provider-paid changes
        // without waiting for the next sync.
        registry.note_catalog_daily_free(if tracked.daily_free_owned {
            tracked.daily_free_written.clone()
        } else {
            None
        });
    }

    if let Some(feed_ts) = feed_generated_at {
        // Clamp a far-future timestamp to now+skew so one poisoned
        // or clock-skewed feed cannot make every later real feed
        // look stale until wall-clock catches up.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(feed_ts);
        let clamped = feed_ts.min(now.saturating_add(GENERATED_AT_SKEW_SECS));
        tracked.last_feed_generated_at = Some(
            tracked
                .last_feed_generated_at
                .map_or(clamped, |last| last.max(clamped)),
        );
    }
    // This sync applied: record its keyless assignments for
    // the next sync's stability check. Only a present
    // collection merges; an absent one retains the map
    // verbatim, and the merge itself retains assignments for
    // truncated-tail / malformed endpoints it did not see.
    if keyless_present {
        merge_keyless_id_assignments(tracked, &catalog.keyless_endpoints, &assigned_keyless_ids);
    }
    // Retain this feed's present collections for the persisted
    // snapshot, per collection: an absent collection keeps its
    // previously retained snapshot, mirroring the provenance
    // rule for ownership state. A truncated collection (count
    // cap or nested-model cut) likewise keeps its previously
    // retained snapshot: replaying the truncated document on
    // restart would delist the tail entries this sync retained
    // live, so head additions persist on the next complete
    // sync instead. Only reached on a successful apply — a
    // rejected (stale / collection-less) feed never overwrites
    // the snapshot a restart would replay.
    if providers_present && !providers_truncated && !providers_models_cut.iter().any(|c| *c) {
        tracked.snapshot_providers = doc.get("providers").map(|v| v.to_string().into_boxed_str());
    }
    if daily_chain_present && !chain_truncated {
        tracked.snapshot_daily_free_chain = doc
            .get("daily_free_chain")
            .map(|v| v.to_string().into_boxed_str());
    }
    if provider_models_present && !provider_models_truncated {
        tracked.snapshot_provider_models = doc
            .get("provider_models")
            .map(|v| v.to_string().into_boxed_str());
    }
    if keyless_present && !keyless_truncated && !keyless_models_cut.iter().any(|c| *c) {
        tracked.snapshot_keyless_endpoints = doc
            .get("keyless_endpoints")
            .map(|v| v.to_string().into_boxed_str());
    }
    if providers_catalog_present
        && !providers_catalog_truncated
        && !catalog_models_cut.iter().any(|c| *c)
    {
        tracked.snapshot_providers_catalog = doc
            .get("providers_catalog")
            .map(|v| v.to_string().into_boxed_str());
    }
    if doc.get("generated_at").is_some() || doc.get("updated_at").is_some() {
        tracked.snapshot_generated_at = doc
            .get("generated_at")
            .map(|v| v.to_string().into_boxed_str());
        tracked.snapshot_updated_at = doc
            .get("updated_at")
            .map(|v| v.to_string().into_boxed_str());
    }
    Ok(registered)
}

/// Ids to evict so `ids` fits `cap`, least-recently-seen first
/// (unstamped ids count as oldest; ties break by id so eviction
/// is deterministic). Logs when the cap bites: eviction delists
/// retained entries and must never be silent.
fn lru_evictions<'a>(
    ids: impl Iterator<Item = &'a String>,
    seen: &HashMap<String, u64>,
    cap: usize,
    what: &str,
) -> Vec<String> {
    let mut ids: Vec<&String> = ids.collect();
    if ids.len() <= cap {
        return Vec::new();
    }
    ids.sort_by(|a, b| {
        seen.get(*a)
            .copied()
            .unwrap_or(0)
            .cmp(&seen.get(*b).copied().unwrap_or(0))
            .then_with(|| a.cmp(b))
    });
    let evicted: Vec<String> = ids[..ids.len() - cap]
        .iter()
        .map(|id| (*id).clone())
        .collect();
    tracing::warn!(
        collection = what,
        entries = ids.len(),
        cap,
        evicted = evicted.len(),
        "retained catalog entries evicted at retention cap (least-recently-seen first)"
    );
    evicted
}

/// Bound a retained candidate list (see the daily-free retention
/// cap at the assignment site), logging when the bound bites.
fn cap_retained(v: &mut Vec<String>, cap: usize, what: &str) {
    if v.len() > cap {
        tracing::warn!(
            collection = what,
            entries = v.len(),
            cap,
            "retained daily-free candidates truncated at retention cap"
        );
        v.truncate(cap);
    }
}

/// Truncate `v` to `cap`, logging the truncation: a capped feed
/// must be visible in the log, never a silent partial sync.
/// Returns whether truncation happened, so the caller can
/// suppress deletions for the collection (its tail entries are
/// retained, not delisted).
fn truncate_logged<T>(v: &mut Vec<T>, cap: usize, what: &str) -> bool {
    if v.len() > cap {
        tracing::warn!(
            collection = what,
            entries = v.len(),
            cap,
            "catalog feed collection truncated at cap"
        );
        v.truncate(cap);
        true
    } else {
        false
    }
}

/// Apply the shared per-feed model budget to one collection's
/// nested model lists, in feed order. Returns per-item cut
/// flags parallel to `items`: a cut provider's partial list
/// must not replace its previous registration or overlay.
fn cap_nested_models<T, M>(
    items: &mut [T],
    budget: &mut usize,
    what: &str,
    models: impl Fn(&mut T) -> &mut Vec<M>,
) -> Vec<bool> {
    let mut cut = Vec::with_capacity(items.len());
    for item in items {
        let list = models(item);
        if list.len() > *budget {
            tracing::warn!(
                collection = what,
                cap = MAX_FEED_MODELS,
                "catalog feed model budget exhausted; truncating model lists"
            );
            list.truncate(*budget);
            cut.push(true);
        } else {
            cut.push(false);
        }
        *budget -= list.len();
    }
    cut
}

/// Parse a feed timestamp to epoch seconds: a number (seconds, or
/// milliseconds when far beyond any plausible seconds value), a
/// numeric string, or an RFC 3339 string. Anything else is
/// `None` — unknown, never guessed.
pub(crate) fn parse_feed_timestamp(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => {
            let v = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            // > ~5138 in seconds means the feed stated millis.
            Some(if v > 100_000_000_000 { v / 1000 } else { v })
        }
        serde_json::Value::String(s) => {
            let s = s.trim();
            s.parse::<i64>()
                .ok()
                .map(|v| if v > 100_000_000_000 { v / 1000 } else { v })
                .or_else(|| parse_rfc3339(s))
        }
        _ => None,
    }
}

/// Minimal RFC 3339 parser (`YYYY-MM-DDTHH:MM:SS[.frac][Z|±HH:MM]`)
/// to epoch seconds — the legacy feed's `updated_at` shape. No
/// date crate for one comparison; invalid fields are `None`.
fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |from: usize, len: usize| -> Option<i64> { s.get(from..from + len)?.parse().ok() };
    let (year, month, day) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (hour, min, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    // Real calendar dates only (wave 86 batch C): Feb 31 used
    // to roll into March and ground a freshness comparison.
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    // Zone: Z, or ±HH:MM after optional fractional seconds.
    let rest = &s[19..];
    let rest = rest.strip_prefix(|c: char| c == '.').map_or(rest, |frac| {
        let digits = frac.bytes().take_while(|c| c.is_ascii_digit()).count();
        &frac[digits..]
    });
    let offset_secs: i64 = if rest.eq_ignore_ascii_case("z") || rest.is_empty() {
        0
    } else {
        let sign: i64 = match rest.as_bytes().first() {
            Some(b'+') => 1,
            Some(b'-') => -1,
            _ => return None,
        };
        let (oh, om) = rest[1..].split_once(':')?;
        // Offset fields are two digits each and in range
        // (wave 86 batch C): `+99:99` used to parse as a
        // ~4-day shift.
        if oh.len() != 2 || om.len() != 2 {
            return None;
        }
        let (oh, om) = (oh.parse::<i64>().ok()?, om.parse::<i64>().ok()?);
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hour * 3600 + min * 60 + sec - offset_secs)
}

/// Parse one catalog collection leniently: each entry is deserialized on
/// its own, so a single malformed entry is skipped (with a warning) instead
/// of failing the whole sync. A missing or non-array collection is empty.
/// Also returns the readable ids (`id_keys`, first string value wins) of
/// malformed entries, so the caller can protect their previous
/// registrations from stale cleanup: a parse error is not a delisting.
/// A malformed entry with no readable id cannot be attributed to a
/// registration and protects nothing.
fn parse_entries<T: for<'de> Deserialize<'de>>(
    doc: &serde_json::Value,
    key: &str,
    id_keys: &[&str],
) -> (Vec<T>, Vec<String>) {
    let Some(arr) = doc.get(key).and_then(|v| v.as_array()) else {
        return (Vec::new(), Vec::new());
    };
    let mut out = Vec::new();
    let mut malformed_ids = Vec::new();
    for item in arr {
        match serde_json::from_value::<T>(item.clone()) {
            Ok(v) => out.push(v),
            Err(e) => {
                tracing::warn!("catalog entry in `{key}` skipped: {e}");
                if let Some(id) = id_keys
                    .iter()
                    .find_map(|k| item.get(k).and_then(|v| v.as_str()))
                    // A whitespace-only id reads as nothing: it
                    // protects no registration, so counting it
                    // as stated content authorized delisting
                    // the whole collection (wave 167 batch B).
                    .filter(|id| !id.trim().is_empty())
                {
                    malformed_ids.push(id.to_string());
                }
            }
        }
    }
    (out, malformed_ids)
}

/// Drop duplicate model ids, keeping the first occurrence in feed order.
fn dedupe_models(models: Vec<ModelSpec>) -> Vec<ModelSpec> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter(|m| seen.insert(m.id.clone()))
        .collect()
}

fn radar_provider_slug(name: &str) -> Option<String> {
    let mut slug = String::new();
    let mut separator = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch.to_ascii_lowercase());
            separator = false;
        } else if !slug.is_empty() {
            separator = true;
        }
    }
    (!slug.is_empty()).then_some(slug)
}

/// True when `id` is a keyless registration id for `slug`: the
/// bare `radar-{slug}` or a collision suffix `radar-{slug}-<n>`.
/// A malformed colliding endpoint's name slugs the same as its
/// siblings', so protection keyed on the bare id alone left the
/// suffixed registration to stale cleanup — malformed must not
/// delist, whichever ordinal the endpoint held.
fn keyless_id_matches_slug(id: &str, slug: &str) -> bool {
    let base_id = format!("radar-{slug}");
    if id == base_id {
        return true;
    }
    id.strip_prefix(&base_id)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn normalize_radar_base_url(base_url: &str) -> String {
    // Wave 107 batch A: judge the percent-normalized
    // path, as endpoint identity and the transport
    // derivation do — a feed stating `/%76%31` is the
    // bare `/v1` base, and the encoded spelling
    // registered as a second provider beside its twin.
    if let Ok(mut url) = url::Url::parse(base_url.trim()) {
        let path = crate::normalize_percent_encoding(url.path().trim_end_matches('/'));
        let path = if path.ends_with("/v1") {
            format!("{path}/chat/completions")
        } else {
            path
        };
        url.set_path(&path);
        // An empty query states nothing, as in
        // identity; a stated query rides along.
        if url.query().is_some_and(|query| query.is_empty()) {
            url.set_query(None);
        }
        return url.to_string().trim_end_matches('/').to_string();
    }
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        trimmed.to_string()
    }
}

/// The synchronous, bytes-only prefix of
/// [`catalog_url_is_safe`]: parseable http(s), no
/// userinfo, a stated host that is neither localhost
/// nor a literal blocked IP. Wave 174 batch B: the
/// stated-content judgment above and the deploy
/// mirror/watchdog shape checks judge exactly this
/// prefix, so an entry whose base_url it rejects
/// states nothing in all three judges; the DNS half
/// stays registration-time only (see
/// `stated_legacy_provider`).
fn statically_safe_catalog_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    // Embedded credentials are never anonymous: a feed URL carrying
    // userinfo would store and send them as-is. Reject outright.
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    u.host_str().is_some_and(|host| !host_is_blocked(host))
}

/// SSRF policy for catalog-only providers: only `http`/`https` URLs whose host
/// is globally routable (see [`crate::ssrf`] for the range policy);
/// local nodes are the job of [`crate::discovery`], not the public catalog.
///
/// Async: the hostname is resolved and every resolved address is checked,
/// because the literal check alone cannot see DNS rebinding (a catalog
/// entry's hostname could later resolve privately). An unresolvable host
/// is retained at registration (a DNS outage must not delist the
/// catalog) but the transport re-check fails closed per request, so
/// it can never actually be dialled while unresolvable or rebound.
async fn catalog_url_is_safe(raw: &str) -> bool {
    if !statically_safe_catalog_url(raw) {
        return false;
    }
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let port = u.port_or_known_default().unwrap_or(443);
    // Wave 106 batch B: ride the shared DNS gate (see
    // `ssrf::resolve_host_bounded`) so catalog
    // prevalidation and per-send checks together cannot
    // queue unbounded blocking-pool lookups behind a
    // wedged resolver. Gate-full past the budget reads
    // unresolvable below, exactly like a lookup timeout.
    let lookup =
        crate::ssrf::resolve_host_bounded(host, port, std::time::Duration::from_secs(3)).await;
    match lookup {
        // One shared range policy with the transport's per-request
        // check (crate::ssrf): the duplicate tables here drifted.
        // Resolved answers use the resolved predicate: fake-IP DNS
        // placeholders (198.18.0.0/15, documentation ranges) are
        // how Clash-style resolvers answer for public hostnames,
        // not routable targets. The literal check above already
        // applied the full table to an IP written in the URL.
        Some(addrs) => !addrs
            .into_iter()
            .any(|a| crate::ssrf::is_blocked_resolved_ip(&a.ip())),
        // Unresolvable here does NOT reject the entry: a transient DNS
        // outage during a refresh must not wipe every catalog provider
        // via stale cleanup. The transport re-checks per request and
        // fails closed there, so an unresolvable or rebound host can
        // never actually be dialled.
        _ => true,
    }
}

fn host_is_blocked(host: &str) -> bool {
    let h = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        // A trailing dot is insignificant in DNS: `localhost.` still
        // resolves to loopback, so strip it before matching.
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    // Literal IPs judged by the shared SSRF policy (crate::ssrf),
    // including embedded-IPv4 IPv6 forms.
    h.parse::<IpAddr>()
        .is_ok_and(|ip| crate::ssrf::is_blocked_ip(&ip))
}

#[cfg(test)]
mod zero_limit_tests {
    use super::*;

    #[test]
    fn zero_context_and_max_output_ingest_as_unknown() {
        // M9: a feed stating 0 states a placeholder, not a window;
        // it must not reach ModelSpec as Some(0) on any shape.
        let radar: RadarCatalogModel = serde_json::from_value(serde_json::json!({
            "id": "m", "context_length": 0, "max_output": 0
        }))
        .unwrap();
        let spec = radar.to_spec(None, None, None).unwrap();
        assert_eq!(spec.context, None);
        assert_eq!(spec.max_output, None);

        let catalog: CatalogModel = serde_json::from_value(serde_json::json!({
            "id": "m", "context": 0, "max_output": 0
        }))
        .unwrap();
        let spec = catalog.to_spec().unwrap();
        assert_eq!(spec.context, None);
        assert_eq!(spec.max_output, None);

        let provider_model: RadarProviderModel = serde_json::from_value(serde_json::json!({
            "id": "m", "context_length": 0, "max_output": 0
        }))
        .unwrap();
        let spec = provider_model.to_spec().unwrap();
        assert_eq!(spec.context, None);
        assert_eq!(spec.max_output, None);

        let keyless: KeylessModel = serde_json::from_value(serde_json::json!({
            "id": "m", "context": 0, "max_output": 0
        }))
        .unwrap();
        let spec = keyless.to_spec().unwrap();
        assert_eq!(spec.context, None);
        assert_eq!(spec.max_output, None);

        // Real figures pass through untouched.
        let real: CatalogModel = serde_json::from_value(serde_json::json!({
            "id": "m", "context": 128000, "max_output": 4096
        }))
        .unwrap();
        let spec = real.to_spec().unwrap();
        assert_eq!(spec.context, Some(128000));
        assert_eq!(spec.max_output, Some(4096));
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;
    use vibe_router_config::AppConfig;
    use vibe_router_core::SecretRef;

    fn spec(id: &str) -> ModelSpec {
        let model: CatalogModel = serde_json::from_value(serde_json::json!({ "id": id })).unwrap();
        model.to_spec().unwrap()
    }

    fn provider(id: &str, credentialed: bool) -> ConfigProvider {
        ConfigProvider {
            id: id.to_string(),
            display_name: id.to_string(),
            transport: Transport {
                base_url: "https://93.184.216.34/v1/chat/completions".to_string(),
                format: WireFormat::OpenAi,
                headers: Vec::new(),
            },
            auth: if credentialed {
                Auth::bearer_single(SecretRef::Literal("operator-key".to_string()))
            } else {
                Auth::None
            },
            models: vec![spec("m0")],
            passthrough: true,
            billing: None,
            data_policy: None,
            allow_ollama_client_options: false,
            key_pool: Arc::new(ProviderKeyPool::empty()),
            discovery_claim_base: None,
        }
    }

    #[test]
    fn cap_retention_evicts_least_recently_seen() {
        // Small caps stand in for 2x the feed caps: every retained
        // set (runtime ownership, overlays, provider_models specs)
        // evicts least-recently-seen first; evicted anonymous
        // registrations deregister, credentialed takeovers and
        // registrations another collection still owns do not, and
        // an absent collection is not capped.
        let registry = Registry::from_config(&AppConfig::minimal());
        for (id, credentialed) in [
            ("cred", true),
            ("old", false),
            ("shared", false),
            ("new", false),
            ("catmid", false),
            ("catnew", false),
        ] {
            registry.set_runtime_provider(provider(id, credentialed));
        }
        for id in [
            "ov-old", "ov-mid", "ov-new", "cov-old", "cov-mid", "cov-new",
        ] {
            registry.set_catalog_models(id, vec![spec("m0")]);
        }
        registry.set_catalog_models(
            "openrouter",
            vec![spec("m-old"), spec("m-mid"), spec("m-new")],
        );

        let mut tracked = CatalogTracked {
            legacy_runtime: ["cred", "old", "shared", "new"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            catalog_runtime: ["shared", "catmid", "catnew"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            keyless_runtime: ["k1", "k2", "k3"].iter().map(|s| s.to_string()).collect(),
            legacy_overlays: ["ov-old", "ov-mid", "ov-new"]
                .iter()
                .map(|s| (s.to_string(), vec![spec("m0")]))
                .collect(),
            catalog_overlays: ["cov-old", "cov-mid", "cov-new"]
                .iter()
                .map(|s| (s.to_string(), vec![spec("m0")]))
                .collect(),
            provider_model_overlays: [(
                "openrouter".to_string(),
                vec![spec("m-old"), spec("m-mid"), spec("m-new")],
            )]
            .into_iter()
            .collect(),
            legacy_seen: [
                ("cred".to_string(), 1),
                ("old".to_string(), 1),
                ("shared".to_string(), 2),
                ("new".to_string(), 3),
                ("ov-old".to_string(), 1),
                ("ov-mid".to_string(), 2),
                ("ov-new".to_string(), 3),
                // Seen in a head but never retained: pruned.
                ("ghost".to_string(), 9),
            ]
            .into_iter()
            .collect(),
            catalog_seen: [
                ("shared".to_string(), 1),
                ("catmid".to_string(), 2),
                ("catnew".to_string(), 3),
                ("cov-old".to_string(), 1),
                ("cov-mid".to_string(), 2),
                ("cov-new".to_string(), 3),
            ]
            .into_iter()
            .collect(),
            provider_model_seen: [
                ("m-old".to_string(), 1),
                ("m-mid".to_string(), 2),
                ("m-new".to_string(), 3),
            ]
            .into_iter()
            .collect(),
            daily_chain: vec!["old/m0".to_string(), "new/m0".to_string()],
            daily_catalog: vec!["old/m0".to_string()],
            ..Default::default()
        };

        tracked.cap_retention(
            &registry,
            RetentionPresent {
                legacy: true,
                catalog: true,
                keyless: false,
                provider_models: true,
            },
            2,
            2,
        );

        // Runtime: oldest evicted; anonymous deregistered,
        // credentialed takeover and cross-collection ownership kept.
        assert_eq!(tracked.legacy_runtime.len(), 2);
        assert!(
            registry.provider("old").is_none(),
            "evicted anon deregistered"
        );
        assert!(
            registry.provider("cred").is_some(),
            "credentialed takeover never deregistered"
        );
        assert!(!tracked.contains("cred"), "takeover untracked");
        assert!(
            registry.provider("shared").is_some(),
            "still owned by legacy, catalog eviction must not deregister"
        );
        assert!(!tracked.catalog_runtime.contains("shared"));
        assert!(tracked.legacy_runtime.contains("shared"));
        assert_eq!(
            tracked.keyless_runtime.len(),
            3,
            "absent collection retained verbatim, not capped"
        );
        // Daily-free candidates of the deregistered provider pruned.
        assert_eq!(tracked.daily_chain, vec!["new/m0".to_string()]);
        assert!(tracked.daily_catalog.is_empty());

        // Overlays: oldest evicted from tracked and registry.
        assert_eq!(tracked.legacy_overlays.len(), 2);
        assert!(!tracked.legacy_overlays.contains_key("ov-old"));
        assert_eq!(tracked.catalog_overlays.len(), 2);
        assert!(!tracked.catalog_overlays.contains_key("cov-old"));
        let overlay_ids = registry.catalog_overlay_ids();
        assert!(!overlay_ids.contains(&"ov-old".to_string()));
        assert!(!overlay_ids.contains(&"cov-old".to_string()));
        assert!(overlay_ids.contains(&"ov-new".to_string()));

        // provider_models specs capped per model id, registry
        // overlay recomputed without the evicted model.
        let specs = &tracked.provider_model_overlays["openrouter"];
        assert_eq!(
            specs.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m-mid", "m-new"]
        );

        // Last-seen stamps pruned to tracked ids.
        assert!(!tracked.legacy_seen.contains_key("ghost"));
        assert!(!tracked.legacy_seen.contains_key("old"));
        assert!(!tracked.provider_model_seen.contains_key("m-old"));
    }
}

#[cfg(test)]
mod prevalidation_tests {
    use super::*;
    use vibe_router_config::AppConfig;

    fn anon_provider(id: &str, base_url: &str) -> ConfigProvider {
        ConfigProvider {
            id: id.to_string(),
            display_name: id.to_string(),
            transport: Transport {
                base_url: base_url.to_string(),
                format: WireFormat::OpenAi,
                headers: Vec::new(),
            },
            auth: Auth::None,
            models: Vec::new(),
            passthrough: true,
            billing: None,
            data_policy: None,
            allow_ollama_client_options: false,
            key_pool: Arc::new(ProviderKeyPool::empty()),
            discovery_claim_base: None,
        }
    }

    fn feed(value: serde_json::Value) -> RemoteCatalog {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn admin_mutation_publishes_while_url_checks_are_pending() {
        // Regression: the reconcile batch used to be held across
        // sequential DNS awaits, so an admin delete returned
        // success while the merged view kept routing to the
        // deleted provider until the sync ended. Checks now run
        // before the batch opens: while a check is still pending,
        // a delete must already be visible in the merged view.
        let registry = Registry::from_config(&AppConfig::minimal());
        registry.set_runtime_provider(anon_provider(
            "victim",
            "https://93.184.216.34/v1/chat/completions",
        ));
        assert!(registry.provider("victim").is_some());

        let catalog = feed(serde_json::json!({
            "providers": [
                {"id": "newcomer", "base_url": "https://93.184.216.35/v1/chat/completions",
                 "models": [{"id": "m1"}]}
            ]
        }));
        let tracked = CatalogTracked::default();
        let gate = Arc::new(tokio::sync::Notify::new());
        let check_gate = gate.clone();
        let task_registry = registry.clone();
        let task = tokio::spawn(async move {
            prevalidate_catalog_urls(
                &catalog,
                &task_registry,
                &tracked,
                &[false],
                &[],
                &[],
                move |_url: String| {
                    let gate = check_gate.clone();
                    async move {
                        gate.notified().await;
                        true
                    }
                },
            )
            .await
        });
        // Let the pre-pass reach the pending check.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!task.is_finished(), "check still pending");

        registry.remove_runtime_provider("victim");
        assert!(
            registry.provider("victim").is_none(),
            "admin delete publishes immediately, not at sync end"
        );

        gate.notify_waiters();
        let safety = task.await.unwrap();
        assert_eq!(safety.legacy, vec![Some(true)]);
    }

    #[tokio::test]
    async fn prevalidation_mirrors_batch_need_and_steady_state_skip() {
        // Same entries checked as the inline checks did: fresh
        // and moved URLs are checked; unchanged catalog-owned
        // URLs (steady state), overlay-only operator
        // registrations, disabled ids, and non-qualifying
        // providers_catalog entries are not.
        let registry = Registry::from_config(&AppConfig::minimal());
        registry.set_runtime_provider(anon_provider(
            "steady",
            "https://93.184.216.34/v1/chat/completions",
        ));
        registry.set_runtime_provider(anon_provider(
            "moved",
            "https://93.184.216.34/v1/chat/completions",
        ));
        registry.set_runtime_provider(anon_provider(
            "operator",
            "https://93.184.216.34/v1/chat/completions",
        ));
        registry.set_provider_disabled("disabled", true);
        let mut tracked = CatalogTracked::default();
        tracked.legacy_runtime.insert("steady".to_string());
        tracked.legacy_runtime.insert("moved".to_string());

        let catalog = feed(serde_json::json!({
            "providers": [
                {"id": "fresh", "base_url": "https://93.184.216.35/v1/chat/completions",
                 "models": [{"id": "m1"}]},
                {"id": "steady", "base_url": "https://93.184.216.34/v1/chat/completions",
                 "models": [{"id": "m1"}]},
                {"id": "moved", "base_url": "https://93.184.216.36/v1/chat/completions",
                 "models": [{"id": "m1"}]},
                {"id": "operator", "base_url": "https://93.184.216.37/v1/chat/completions",
                 "models": [{"id": "m1"}]},
                {"id": "disabled", "base_url": "https://93.184.216.38/v1/chat/completions",
                 "models": [{"id": "m1"}]}
            ],
            "providers_catalog": [
                {"provider_id": "qualifying", "base_url": "https://93.184.216.39/v1",
                 "requires_key": false, "access_section": "truly_free",
                 "wire_format": "openai_compat", "models": [{"id": "m1"}]},
                {"provider_id": "keyed", "base_url": "https://93.184.216.40/v1",
                 "requires_key": true, "access_section": "truly_free",
                 "wire_format": "openai_compat", "models": [{"id": "m1"}]}
            ],
            "keyless_endpoints": [
                {"name": "Fresh End", "base_url": "https://93.184.216.41/v1",
                 "models": ["m1"]}
            ]
        }));
        let checked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let checked_in = checked.clone();
        let safety = prevalidate_catalog_urls(
            &catalog,
            &registry,
            &tracked,
            &[false; 5],
            &[false; 2],
            &[false],
            move |url: String| {
                checked_in.lock().unwrap().push(url.clone());
                let safe = !url.contains("93.184.216.36");
                async move { safe }
            },
        )
        .await;
        assert_eq!(
            safety.legacy,
            vec![Some(true), None, Some(false), None, None]
        );
        assert_eq!(safety.catalog, vec![Some(true), None]);
        assert_eq!(safety.keyless, vec![Some(true)]);
        assert_eq!(
            checked.lock().unwrap().len(),
            4,
            "only fresh/moved/qualifying/keyless URLs pay a check"
        );
    }

    #[tokio::test]
    async fn prevalidation_parallel_bounded_and_host_deduped_wave94() {
        // Wave 94 batch B: replay/sync prevalidation awaited
        // each provider's SSRF/DNS check serially (3s timeout
        // each), so a cold catalog with slow DNS took minutes
        // to register. Checks now run with bounded
        // concurrency and same-host URLs share one check;
        // verdicts still land per entry in feed order.
        let registry = Registry::from_config(&AppConfig::minimal());
        // 32 entries over 16 hosts (two paths per host).
        let providers: Vec<serde_json::Value> = (0..32)
            .map(|i| {
                serde_json::json!({
                    "id": format!("p{i}"),
                    "base_url": format!(
                        "https://93.184.216.{}/v{}/chat/completions",
                        10 + (i % 16),
                        i / 16
                    ),
                    "models": [{"id": "m1"}]
                })
            })
            .collect();
        let catalog = feed(serde_json::json!({ "providers": providers }));
        let tracked = CatalogTracked::default();
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = std::time::Instant::now();
        let safety =
            prevalidate_catalog_urls(&catalog, &registry, &tracked, &[false; 32], &[], &[], {
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                let checks = checks.clone();
                move |_url: String| {
                    let in_flight = in_flight.clone();
                    let max_in_flight = max_in_flight.clone();
                    let checks = checks.clone();
                    async move {
                        checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let now = in_flight.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        max_in_flight.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        in_flight.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        true
                    }
                }
            })
            .await;
        let wall = started.elapsed();
        assert_eq!(safety.legacy, vec![Some(true); 32]);
        assert_eq!(
            checks.load(std::sync::atomic::Ordering::Relaxed),
            16,
            "same-host URLs share one SSRF/DNS check"
        );
        let peak = max_in_flight.load(std::sync::atomic::Ordering::Relaxed);
        assert!(peak > 1, "checks overlap, peak in flight {peak}");
        assert!(peak <= 16, "concurrency bounded, peak in flight {peak}");
        assert!(
            wall < Duration::from_millis(900),
            "32 serial 100ms checks would take 3.2s, took {wall:?}"
        );
    }

    #[tokio::test]
    async fn prevalidation_total_deadline_defers_unchecked_wave115() {
        // Wave 115 batch B: per-check (3s) and
        // concurrency (16) bounds left the total
        // feed-sized, so a wedged resolver stretched
        // one replay/sync's prevalidation toward
        // twenty minutes over a cap-sized feed and no
        // later sync could start. Past the total the
        // unchecked groups defer fail-closed (their
        // literal scheme/userinfo/host checks never
        // ran, so unresolvable-reads-safe must not
        // apply) and the call answers at the bound.
        let registry = Registry::from_config(&AppConfig::minimal());
        let providers: Vec<serde_json::Value> = (0..4)
            .map(|i| {
                serde_json::json!({
                    "id": format!("p{i}"),
                    "base_url": format!("https://93.184.216.{}/v1/chat/completions", 10 + i),
                    "models": [{"id": "m1"}]
                })
            })
            .collect();
        let catalog = feed(serde_json::json!({ "providers": providers }));
        let tracked = CatalogTracked::default();
        let started = std::time::Instant::now();
        let safety = tokio::time::timeout(
            Duration::from_secs(5),
            prevalidate_catalog_urls_bounded(
                &catalog,
                &registry,
                &tracked,
                &[false; 4],
                &[],
                &[],
                Duration::from_millis(200),
                |_url: String| async move {
                    // Wedged resolver: far past the total.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    true
                },
            ),
        )
        .await
        .expect("prevalidation answers at its total deadline");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "total deadline bounds the call, took {:?}",
            started.elapsed()
        );
        assert_eq!(
            safety.legacy,
            vec![Some(false); 4],
            "unchecked entries defer fail-closed, never register unchecked"
        );
    }
}
