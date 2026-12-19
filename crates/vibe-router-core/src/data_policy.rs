//! Operator-declared data-policy routing (wave 39 batch B).
//!
//! A provider may carry an operator declaration of how the
//! upstream handles request data: whether it trains on it, how
//! long it retains it, and in which regions it processes it.
//! The declaration is *operator-declared, not verified*: the
//! router never infers it from a provider id, URL, model name,
//! free/paid state, trust tier, or loopback-ness, and the
//! catalog/discovery feeds carry no policy metadata at all, so
//! catalog/discovery providers are always unknown. Absent (or
//! a needed field absent) is unknown, and unknown is
//! ineligible under any requirement that needs that field —
//! fail-closed, like the daily-budget gate's known-free rule.
//!
//! A [`DataPolicyRequirement`] comes from the operator
//! (`[strategy.data_policy]`) and may only be *tightened* per
//! request by the `x-vibe-data-policy` header (`no-train`,
//! `zdr`); a client can never loosen the operator's floor.

use serde::{Deserialize, Serialize};

/// How long an upstream retains request data, as declared.
/// Ordered least-retaining first: `zero` < `safety_only` <
/// `retained`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    /// Zero data retention: nothing is stored.
    Zero,
    /// Retained only for safety/abuse review, not product use.
    SafetyOnly,
    /// Retained (see `retention_days` when stated).
    Retained,
}

impl Retention {
    pub fn as_str(self) -> &'static str {
        match self {
            Retention::Zero => "zero",
            Retention::SafetyOnly => "safety_only",
            Retention::Retained => "retained",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zero" => Some(Retention::Zero),
            "safety_only" => Some(Retention::SafetyOnly),
            "retained" => Some(Retention::Retained),
            _ => None,
        }
    }

    /// Least-retaining (strictest) of two caps.
    fn stricter(self, other: Retention) -> Retention {
        self.min(other)
    }

    /// Most-retaining (worst) of two declarations, for combo
    /// guarantee aggregation.
    pub fn worst(self, other: Retention) -> Retention {
        self.max(other)
    }
}

/// One provider's operator-declared data policy
/// (`[providers.data_policy]` in TOML, `data_policy` object
/// on the provider API). Every field is optional: a partial
/// declaration states only what it states, and a requirement
/// needing an unstated field treats the provider as unknown
/// for that field. Unknown keys / enum spellings are parse
/// errors (`deny_unknown_fields`), never a silent default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DataPolicy {
    /// Whether the upstream trains on request data.
    /// `Some(false)` is the only no-training statement;
    /// absent is unknown, never "probably not".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training: Option<bool>,
    /// Declared retention class. Absent is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<Retention>,
    /// Retention period in days. Only meaningful (and only
    /// valid) with `retention = "retained"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// Declared processing regions (operator-chosen labels,
    /// e.g. `eu`, `us-east`; normalized to trimmed lowercase).
    /// Absent/empty is unknown regions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regions: Option<Vec<String>>,
    /// Where the operator read this (a URL, a contract, a
    /// DPA), advertised verbatim. Provenance, not proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Date the declaration was checked (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
}

/// Normalize region labels: trimmed, lowercased, deduplicated,
/// sorted — so declaration and requirement compare as sets.
fn normalize_regions(regions: &mut Vec<String>) {
    for region in regions.iter_mut() {
        *region = region.trim().to_ascii_lowercase();
    }
    regions.sort();
    regions.dedup();
}

fn valid_region(region: &str) -> bool {
    !region.is_empty()
        && region.len() <= 64
        && region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_date(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| raw.get(range).and_then(|s| s.parse::<u32>().ok());
    match (digits(0..4), digits(5..7), digits(8..10)) {
        (Some(year), Some(month), Some(day)) => {
            // Real calendar dates only (wave 40 audit A2:
            // 2026-02-31 used to validate): month lengths and
            // the Gregorian leap rule.
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            let days_in_month = match month {
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                4 | 6 | 9 | 11 => 30,
                2 if leap => 29,
                2 => 28,
                _ => return false,
            };
            (1970..=9999).contains(&year) && (1..=days_in_month).contains(&day)
        }
        _ => false,
    }
}

impl DataPolicy {
    /// Canonicalize in place (region labels; trimmed
    /// source/as_of, empty reading as absent). Called at
    /// every write boundary before [`Self::validate`].
    pub fn normalize(&mut self) {
        if let Some(regions) = &mut self.regions {
            // An empty list stays empty here: validate() rejects
            // it loudly instead of normalize silently reading it
            // as unknown regions.
            normalize_regions(regions);
        }
        for field in [&mut self.source, &mut self.as_of] {
            if let Some(value) = field {
                *value = value.trim().to_string();
                if value.is_empty() {
                    *field = None;
                }
            }
        }
    }

    /// Structural validation shared by the TOML loader and
    /// the provider API, so both reject the same declarations.
    /// True when the declaration states at least one
    /// routing-relevant field (training / retention /
    /// regions). Provenance (`source` / `as_of`) alone states
    /// nothing routing can use.
    fn has_routing_field(&self) -> bool {
        self.training.is_some()
            || self.retention.is_some()
            || self.regions.as_ref().is_some_and(|r| !r.is_empty())
    }

    pub fn validate(&self) -> Result<(), String> {
        // An empty or provenance-only declaration is not a
        // declaration (wave 40 audit A2): it counted as
        // declared (providers_declared, `declared_by:
        // operator`) while stating nothing. Rejecting here
        // covers TOML, the provider API, and stored-restore
        // (which reads an invalid stored payload as unknown).
        if !self.has_routing_field() {
            return Err(
                "data_policy must state at least one of training, retention, or regions \
                 (source/as_of alone is provenance, not a declaration; omit data_policy \
                 entirely for unknown)"
                    .into(),
            );
        }
        if self.retention_days.is_some() && self.retention != Some(Retention::Retained) {
            return Err(
                "data_policy.retention_days is only valid with retention = \"retained\"".into(),
            );
        }
        if self.retention_days == Some(0) {
            return Err(
                "data_policy.retention_days must be > 0 when set (use retention = \"zero\" \
                 for zero retention)"
                    .into(),
            );
        }
        if let Some(regions) = &self.regions {
            if regions.is_empty() {
                return Err(
                    "data_policy.regions must not be empty when set (omit it for unknown \
                     regions)"
                        .into(),
                );
            }
            if regions.len() > 64 {
                return Err(format!(
                    "data_policy.regions has {} entries, maximum 64",
                    regions.len()
                ));
            }
            for region in regions {
                if !valid_region(region) {
                    return Err(format!(
                        "data_policy.regions entry `{region}` is not a valid region label \
                         (letters, digits, `-`, `_`, `.`; no whitespace)"
                    ));
                }
            }
        }
        if let Some(source) = &self.source {
            if source.len() > 512 {
                return Err("data_policy.source exceeds 512 bytes".into());
            }
        }
        if let Some(as_of) = &self.as_of {
            if !valid_date(as_of) {
                return Err(format!(
                    "data_policy.as_of `{as_of}` is not a YYYY-MM-DD date"
                ));
            }
        }
        Ok(())
    }

    /// The wire shape advertised on `/v1/models`, `/api/status`
    /// and the provider API: the declaration verbatim plus the
    /// honesty label. `None` fields stay null — unknown is
    /// stated as unknown, never filled in.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "training": self.training,
            "retention": self.retention.map(Retention::as_str),
            "retention_days": self.retention_days,
            "regions": self.regions,
            "source": self.source,
            "as_of": self.as_of,
            "declared_by": "operator",
        })
    }
}

/// Why a candidate was excluded by a requirement. Counts by
/// reason ride the terminal `data_policy` error detail, so an
/// operator can tell "declare more policies" (unknown) from
/// "your providers train/retain" (trains/retention/region).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataPolicyExclusion {
    /// No declaration, or the needed field unstated.
    Unknown,
    /// Declared to train on request data.
    Trains,
    /// Declared retention above the requirement's cap.
    Retention,
    /// Declared regions not a subset of the allowed set
    /// (or an unsatisfiable region intersection).
    Region,
}

impl DataPolicyExclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            DataPolicyExclusion::Unknown => "unknown",
            DataPolicyExclusion::Trains => "trains",
            DataPolicyExclusion::Retention => "retention",
            DataPolicyExclusion::Region => "region",
        }
    }
}

/// A data-policy requirement: the operator's floor from
/// `[strategy.data_policy]`, possibly tightened per request.
/// The default (absent section) restricts nothing — today's
/// behaviour.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DataPolicyRequirement {
    /// Only providers declared `training = false` may serve.
    #[serde(default)]
    pub require_no_training: bool,
    /// Only providers whose declared retention is at most
    /// this class may serve (`zero` is zero-data-retention).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retention: Option<Retention>,
    /// Allowed processing regions: a candidate's declared
    /// regions must be a non-empty subset. `None` = no region
    /// restriction; `Some([])` is the unsatisfiable
    /// intersection of two disjoint restrictions (internal
    /// only — config validation rejects an empty list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regions: Option<Vec<String>>,
}

impl DataPolicyRequirement {
    /// True when this requirement restricts nothing.
    pub fn is_empty(&self) -> bool {
        !self.require_no_training && self.max_retention.is_none() && self.regions.is_none()
    }

    pub fn normalize(&mut self) {
        if let Some(regions) = &mut self.regions {
            normalize_regions(regions);
        }
    }

    /// Config-boundary validation. An empty region list in
    /// config is a typo (it would restrict everything or
    /// nothing depending on reading), never a spelling of
    /// either.
    pub fn validate_config(&self) -> Result<(), String> {
        if let Some(regions) = &self.regions {
            if regions.is_empty() {
                return Err(
                    "strategy.data_policy.regions must not be empty when set (omit it for \
                     no region restriction)"
                        .into(),
                );
            }
            if regions.len() > 64 {
                return Err(format!(
                    "strategy.data_policy.regions has {} entries, maximum 64",
                    regions.len()
                ));
            }
            for region in regions {
                if !valid_region(region) {
                    return Err(format!(
                        "strategy.data_policy.regions entry `{region}` is not a valid region \
                         label (letters, digits, `-`, `_`, `.`; no whitespace)"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Tighten with another requirement (the per-request
    /// header over the operator floor): no-training ORs, the
    /// retention cap takes the stricter class, region sets
    /// intersect. Tightening can never loosen either side.
    pub fn tightened(&self, other: &DataPolicyRequirement) -> DataPolicyRequirement {
        let regions = match (&self.regions, &other.regions) {
            (None, None) => None,
            (Some(regions), None) | (None, Some(regions)) => Some(regions.clone()),
            (Some(a), Some(b)) => Some(
                a.iter()
                    .filter(|region| b.contains(region))
                    .cloned()
                    .collect(),
            ),
        };
        DataPolicyRequirement {
            require_no_training: self.require_no_training || other.require_no_training,
            max_retention: match (self.max_retention, other.max_retention) {
                (Some(a), Some(b)) => Some(a.stricter(b)),
                (a, b) => a.or(b),
            },
            regions,
        }
    }

    /// Judge one candidate's declaration. `Ok(())` = eligible;
    /// `Err(reason)` = excluded, with the first failing
    /// dimension in training → retention → region order. An
    /// empty requirement admits everyone, declared or not.
    pub fn check(&self, policy: Option<&DataPolicy>) -> Result<(), DataPolicyExclusion> {
        if self.is_empty() {
            return Ok(());
        }
        let Some(policy) = policy else {
            return Err(DataPolicyExclusion::Unknown);
        };
        if self.require_no_training {
            match policy.training {
                Some(false) => {}
                Some(true) => return Err(DataPolicyExclusion::Trains),
                None => return Err(DataPolicyExclusion::Unknown),
            }
        }
        if let Some(max) = self.max_retention {
            match policy.retention {
                Some(retention) if retention <= max => {}
                Some(_) => return Err(DataPolicyExclusion::Retention),
                None => return Err(DataPolicyExclusion::Unknown),
            }
        }
        if let Some(allowed) = &self.regions {
            match &policy.regions {
                Some(declared) if !declared.is_empty() => {
                    if !declared.iter().all(|region| allowed.contains(region)) {
                        return Err(DataPolicyExclusion::Region);
                    }
                }
                _ => return Err(DataPolicyExclusion::Unknown),
            }
        }
        Ok(())
    }

    /// Canonical string form: the internal transport marker
    /// and the cache-key identity of the effective
    /// requirement. Empty requirement = empty string.
    pub fn canonical(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut parts: Vec<String> = Vec::new();
        if self.require_no_training {
            parts.push("no-train".to_string());
        }
        if let Some(max) = self.max_retention {
            parts.push(format!("retention<={}", max.as_str()));
        }
        if let Some(regions) = &self.regions {
            parts.push(format!("regions={}", regions.join(",")));
        }
        parts.join(";")
    }

    /// Parse [`Self::canonical`] back (the driver reads the
    /// server-injected marker). `None` on any malformed part:
    /// the marker is server-set only, so garbage means it was
    /// not set by the server and must not tighten anything.
    pub fn parse_canonical(raw: &str) -> Option<DataPolicyRequirement> {
        let mut req = DataPolicyRequirement::default();
        if raw.is_empty() {
            return Some(req);
        }
        for part in raw.split(';') {
            if part == "no-train" {
                req.require_no_training = true;
            } else if let Some(retention) = part.strip_prefix("retention<=") {
                req.max_retention = Some(Retention::parse(retention)?);
            } else {
                let regions = part.strip_prefix("regions=")?;
                let mut regions: Vec<String> = if regions.is_empty() {
                    Vec::new()
                } else {
                    regions.split(',').map(str::to_string).collect()
                };
                if regions.iter().any(|region| !valid_region(region)) {
                    return None;
                }
                normalize_regions(&mut regions);
                req.regions = Some(regions);
            }
        }
        Some(req)
    }

    /// Parse the per-request `x-vibe-data-policy` header:
    /// comma-separated tokens, `no-train` (require declared
    /// no-training) and `zdr` (zero data retention). Unknown
    /// tokens are a loud error naming the token — a client
    /// asking for a guarantee the router does not understand
    /// must never be silently served without it.
    pub fn parse_header(raw: &str) -> Result<DataPolicyRequirement, String> {
        let mut req = DataPolicyRequirement::default();
        for token in raw.split(',') {
            match token.trim().to_ascii_lowercase().as_str() {
                "no-train" => req.require_no_training = true,
                "zdr" => req.max_retention = Some(Retention::Zero),
                other => {
                    return Err(format!(
                        "`x-vibe-data-policy` header token `{other}` is not recognized \
                         (expected comma-separated `no-train` and/or `zdr`)"
                    ));
                }
            }
        }
        Ok(req)
    }

    /// Wire shape for `/api/status`: the operator requirement
    /// as configured (null fields = unrestricted there).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "require_no_training": self.require_no_training,
            "max_retention": self.max_retention.map(Retention::as_str),
            "regions": self.regions,
        })
    }
}

/// Combo guarantee aggregation over member declarations:
/// `None` when any member is undeclared (the combo might land
/// there, so it guarantees nothing). Otherwise: no-training
/// only when every member states it (`training = true` when
/// any member trains, unknown when mixed unstated), retention
/// is the worst member (present only when every member states
/// one), regions are the union of declared regions (present
/// only when every member states regions), and provenance
/// (`source`/`as_of`) is dropped — members may cite different
/// sources.
pub fn combo_data_policy(members: &[Option<&DataPolicy>]) -> Option<DataPolicy> {
    if members.is_empty() || members.iter().any(Option::is_none) {
        return None;
    }
    let policies: Vec<&DataPolicy> = members.iter().map(|m| m.expect("checked above")).collect();
    let training = if policies.iter().any(|p| p.training == Some(true)) {
        Some(true)
    } else if policies.iter().all(|p| p.training == Some(false)) {
        Some(false)
    } else {
        None
    };
    let retention = if policies.iter().all(|p| p.retention.is_some()) {
        policies
            .iter()
            .filter_map(|p| p.retention)
            .reduce(Retention::worst)
    } else {
        None
    };
    let retention_days = if retention == Some(Retention::Retained)
        && policies
            .iter()
            .filter(|p| p.retention == Some(Retention::Retained))
            .all(|p| p.retention_days.is_some())
    {
        policies.iter().filter_map(|p| p.retention_days).max()
    } else {
        None
    };
    let regions = if policies
        .iter()
        .all(|p| p.regions.as_ref().is_some_and(|r| !r.is_empty()))
    {
        let mut union: Vec<String> = policies
            .iter()
            .filter_map(|p| p.regions.as_ref())
            .flat_map(|r| r.iter().cloned())
            .collect();
        normalize_regions(&mut union);
        Some(union)
    } else {
        None
    };
    let aggregated = DataPolicy {
        training,
        retention,
        retention_days,
        regions,
        source: None,
        as_of: None,
    };
    // Disjoint partials can aggregate to a policy stating
    // nothing; that is unknown, not an operator declaration
    // with every field null (wave 40 audit A2).
    aggregated.has_routing_field().then_some(aggregated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(training: Option<bool>, retention: Option<Retention>) -> DataPolicy {
        DataPolicy {
            training,
            retention,
            ..DataPolicy::default()
        }
    }

    #[test]
    fn empty_requirement_admits_unknown() {
        let req = DataPolicyRequirement::default();
        assert!(req.is_empty());
        assert_eq!(req.check(None), Ok(()));
        assert_eq!(req.canonical(), "");
    }

    #[test]
    fn unknown_is_ineligible_under_any_requirement() {
        for req in [
            DataPolicyRequirement {
                require_no_training: true,
                ..Default::default()
            },
            DataPolicyRequirement {
                max_retention: Some(Retention::Retained),
                ..Default::default()
            },
            DataPolicyRequirement {
                regions: Some(vec!["eu".into()]),
                ..Default::default()
            },
        ] {
            assert_eq!(req.check(None), Err(DataPolicyExclusion::Unknown));
            // A declaration missing the needed field is unknown too.
            assert_eq!(
                req.check(Some(&DataPolicy::default())),
                Err(DataPolicyExclusion::Unknown)
            );
        }
    }

    #[test]
    fn exclusion_reasons_by_dimension() {
        let req = DataPolicyRequirement {
            require_no_training: true,
            max_retention: Some(Retention::SafetyOnly),
            regions: Some(vec!["eu".into(), "us".into()]),
        };
        assert_eq!(
            req.check(Some(&policy(Some(true), Some(Retention::Zero)))),
            Err(DataPolicyExclusion::Trains)
        );
        assert_eq!(
            req.check(Some(&policy(Some(false), Some(Retention::Retained)))),
            Err(DataPolicyExclusion::Retention)
        );
        let mut wrong_region = policy(Some(false), Some(Retention::Zero));
        wrong_region.regions = Some(vec!["cn".into()]);
        assert_eq!(
            req.check(Some(&wrong_region)),
            Err(DataPolicyExclusion::Region)
        );
        let mut ok = policy(Some(false), Some(Retention::SafetyOnly));
        ok.regions = Some(vec!["eu".into()]);
        assert_eq!(req.check(Some(&ok)), Ok(()));
        // Declared regions must be a subset: one allowed + one
        // not still fails.
        ok.regions = Some(vec!["eu".into(), "cn".into()]);
        assert_eq!(req.check(Some(&ok)), Err(DataPolicyExclusion::Region));
    }

    #[test]
    fn tightening_never_loosens() {
        let operator = DataPolicyRequirement {
            require_no_training: true,
            max_retention: Some(Retention::SafetyOnly),
            regions: Some(vec!["eu".into(), "us".into()]),
        };
        let header = DataPolicyRequirement::parse_header("zdr").unwrap();
        let effective = operator.tightened(&header);
        assert!(effective.require_no_training);
        assert_eq!(effective.max_retention, Some(Retention::Zero));
        assert_eq!(effective.regions, operator.regions);
        // Disjoint region restrictions intersect to unsatisfiable.
        let disjoint = DataPolicyRequirement {
            regions: Some(vec!["cn".into()]),
            ..Default::default()
        };
        let impossible = operator.tightened(&disjoint);
        assert_eq!(impossible.regions, Some(Vec::new()));
        let mut declared = policy(Some(false), Some(Retention::Zero));
        declared.regions = Some(vec!["eu".into()]);
        assert_eq!(
            impossible.check(Some(&declared)),
            Err(DataPolicyExclusion::Region)
        );
    }

    #[test]
    fn header_tokens_parse_and_unknown_is_loud() {
        let req = DataPolicyRequirement::parse_header(" no-train , ZDR ").unwrap();
        assert!(req.require_no_training);
        assert_eq!(req.max_retention, Some(Retention::Zero));
        let err = DataPolicyRequirement::parse_header("no-train,private").unwrap_err();
        assert!(err.contains("`private`"), "{err}");
        assert!(DataPolicyRequirement::parse_header("").is_err());
        assert!(DataPolicyRequirement::parse_header("no-train,").is_err());
    }

    #[test]
    fn canonical_round_trips() {
        for req in [
            DataPolicyRequirement::default(),
            DataPolicyRequirement {
                require_no_training: true,
                max_retention: Some(Retention::Zero),
                regions: Some(vec!["eu".into(), "us-east".into()]),
            },
            DataPolicyRequirement {
                regions: Some(Vec::new()),
                ..Default::default()
            },
        ] {
            assert_eq!(
                DataPolicyRequirement::parse_canonical(&req.canonical()),
                Some(req)
            );
        }
        assert_eq!(DataPolicyRequirement::parse_canonical("bogus"), None);
        assert_eq!(
            DataPolicyRequirement::parse_canonical("retention<=forever"),
            None
        );
    }

    #[test]
    fn declaration_validation() {
        let mut p = policy(Some(false), Some(Retention::Zero));
        p.retention_days = Some(30);
        assert!(p.validate().unwrap_err().contains("retention_days"));
        p.retention = Some(Retention::Retained);
        assert_eq!(p.validate(), Ok(()));
        p.retention_days = Some(0);
        assert!(p.validate().is_err());
        p.retention_days = None;
        p.regions = Some(vec!["EU ".into(), "eu".into()]);
        p.normalize();
        assert_eq!(p.regions, Some(vec!["eu".to_string()]));
        p.as_of = Some("2026-13-40".into());
        assert!(p.validate().is_err());
        p.as_of = Some("2026-12-19".into());
        assert_eq!(p.validate(), Ok(()));
    }

    #[test]
    fn empty_or_provenance_only_declaration_is_rejected() {
        // Wave 40 audit A2: `data_policy = {}` or a source-only
        // declaration counted as "declared" (providers_declared,
        // declared_by: operator) while stating nothing routing
        // can use. A declaration must state at least one
        // routing-relevant field; provenance alone is not a
        // declaration. Rejecting at validate() covers TOML, the
        // provider API, and stored-restore (reads as unknown).
        assert!(DataPolicy::default().validate().is_err());
        let source_only = DataPolicy {
            source: Some("https://example.test/dpa".into()),
            as_of: Some("2026-12-19".into()),
            ..DataPolicy::default()
        };
        let err = source_only.validate().unwrap_err();
        assert!(err.contains("training"), "{err}");
        // Any single routing-relevant field is a declaration.
        assert_eq!(policy(Some(true), None).validate(), Ok(()));
        assert_eq!(policy(None, Some(Retention::Retained)).validate(), Ok(()));
        let regions_only = DataPolicy {
            regions: Some(vec!["eu".into()]),
            ..DataPolicy::default()
        };
        assert_eq!(regions_only.validate(), Ok(()));
    }

    #[test]
    fn as_of_must_be_a_real_calendar_date() {
        // Wave 40 audit A2: 2026-02-31 validated. Month lengths
        // and leap years are real calendar rules.
        let mut p = policy(Some(false), None);
        for bad in [
            "2026-02-31",
            "2026-02-29",
            "2026-04-31",
            "2026-11-31",
            "2100-02-29",
        ] {
            p.as_of = Some(bad.into());
            assert!(p.validate().is_err(), "{bad} is not a real date");
        }
        for good in [
            "2024-02-29",
            "2000-02-29",
            "2026-02-28",
            "2026-04-30",
            "2026-12-31",
        ] {
            p.as_of = Some(good.into());
            assert_eq!(p.validate(), Ok(()), "{good} is a real date");
        }
    }

    #[test]
    fn combo_of_disjoint_partials_guarantees_nothing() {
        // Members each stating a different single field
        // aggregate to a policy stating nothing: that must read
        // as unknown (None), not as an operator declaration
        // with every field null.
        let a = policy(Some(false), None);
        let b = policy(None, Some(Retention::Zero));
        assert_eq!(combo_data_policy(&[Some(&a), Some(&b)]), None);
    }

    #[test]
    fn combo_guarantee_semantics() {
        let mut a = policy(Some(false), Some(Retention::Zero));
        a.regions = Some(vec!["eu".into()]);
        let mut b = policy(Some(false), Some(Retention::Retained));
        b.retention_days = Some(30);
        b.regions = Some(vec!["us".into()]);
        let combo = combo_data_policy(&[Some(&a), Some(&b)]).unwrap();
        assert_eq!(combo.training, Some(false));
        assert_eq!(combo.retention, Some(Retention::Retained));
        assert_eq!(combo.retention_days, Some(30));
        assert_eq!(combo.regions, Some(vec!["eu".to_string(), "us".into()]));
        // One undeclared member: no guarantee at all.
        assert_eq!(combo_data_policy(&[Some(&a), None]), None);
        // Mixed unstated training: unknown, not no-train.
        let c = policy(None, Some(Retention::Zero));
        assert_eq!(
            combo_data_policy(&[Some(&a), Some(&c)]).unwrap().training,
            None
        );
    }
}
