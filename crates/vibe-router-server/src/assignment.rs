//! Role assignment endpoint: GET /v1/assignment
//!
//! Tailored for orchestration tools (specifically Vibe Assembly). Returns live
//! role assignments (`boss`, `code`, `debug`, `chat`), their capability class,
//! context window, ticket size, and real-time availability/health status.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use vibe_router_core::{ModelInfo, ModelRegistry, QualityTier};
use vibe_router_health::Usability;
use vibe_router_storage::ModelUsageAggregate;

use crate::routes::check_auth_readonly;
use crate::state::AppState;

/// Format a [`SystemTime`] as an ISO-8601 UTC string (e.g. `2026-10-05T12:00:00Z`)
/// with zero external dependencies.
pub fn format_iso8601(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs();

    let sec = (total_secs % 60) as u32;
    let total_mins = total_secs / 60;
    let min = (total_mins % 60) as u32;
    let total_hours = total_mins / 60;
    let hour = (total_hours % 24) as u32;
    let mut days = (total_hours / 24) as i64;

    let mut year = 1970;
    loop {
        let leap = is_leap_year(year);
        let days_in_year = if leap { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }
    let leap = is_leap_year(year);
    let days_in_months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1;
    for &dim in &days_in_months {
        if days < dim {
            break;
        }
        days -= dim;
        month += 1;
    }
    let day = days + 1;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Query the live health status of a model (either a combo or a single model)
/// without consuming rate-limit tokens (uses `health.peek`).
///
/// Existence is checked before health: `health.peek` reports `Ready`
/// for a model it has never seen, so an unresolvable name (empty
/// registry placeholder, configured role pointing nowhere, combo
/// member whose provider is gone) would otherwise fabricate a
/// "ready" assignment. Combo members that do not resolve are
/// ignored; a combo with no resolvable member is unavailable.
pub fn get_model_status(model_str: &str, state: &AppState) -> String {
    // An alias has no health of its own; report its target's.
    let resolved = state.registry.resolve_alias(model_str);
    let model_str = resolved.as_str();
    if let Some(combo) = state.registry.combo(model_str) {
        let mut any_ready = false;
        let mut any_rate_limited = false;
        let mut any_cooling = false;
        for m in &combo.models {
            if state.registry.resolve(m).is_err() {
                continue;
            }
            match state.health.peek(m) {
                Usability::Ready => {
                    any_ready = true;
                    break;
                }
                Usability::RateLimited(_) => {
                    any_rate_limited = true;
                }
                Usability::Cooldown(_) => {
                    any_cooling = true;
                }
            }
        }
        if any_ready {
            "ready".to_string()
        } else if any_rate_limited {
            "rate_limited".to_string()
        } else if any_cooling {
            "cooling".to_string()
        } else {
            "unavailable".to_string()
        }
    } else if state.registry.resolve(model_str).is_err() {
        "unavailable".to_string()
    } else {
        match state.health.peek(model_str) {
            Usability::Ready => "ready".to_string(),
            Usability::Cooldown(_) => "cooling".to_string(),
            Usability::RateLimited(_) => "rate_limited".to_string(),
        }
    }
}

/// Resolve context window for a model or combo. A combo's
/// context is the minimum over members with a known context
/// (min-known): failover may land on any member, so the first
/// member's window overstates what the combo can guarantee —
/// the old first-known rule did exactly that. Members with
/// unknown context do not lower the figure (unknown is not
/// zero), so this is a lower bound over known members, not a
/// guarantee over all of them; `None` when no member is known.
pub fn resolve_context_window(model_str: &str, state: &AppState) -> Option<u32> {
    if let Some(combo) = state.registry.combo(model_str) {
        combo_context_min(combo.models.iter().map(|m| resolve_model_context(m, state)))
    } else {
        resolve_model_context(model_str, state)
    }
}

/// Minimum of the known values, `None` when none are known.
fn combo_context_min(values: impl Iterator<Item = Option<u32>>) -> Option<u32> {
    values.flatten().min()
}

fn resolve_model_context(model_str: &str, state: &AppState) -> Option<u32> {
    let (provider_id, model_id) = model_str.split_once('/')?;
    let provider = state.registry.provider(provider_id)?;
    let spec = provider.models.iter().find(|m| m.id == model_id)?;
    spec.context
}

/// `GET /v1/assignment` handler
pub async fn get_assignment(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    // Read-only: an admin key may read assignments (dashboard), an
    // inference key may too (orchestrators). See check_auth_readonly.
    if let Some(err) = check_auth_readonly(&state, &headers) {
        return err;
    }

    let roles_cfg = state.roles.read().clone();
    let models_list = state.registry.list();
    let all_ids: Vec<&str> = models_list.iter().map(|m| m.id.as_str()).collect();

    // Measured aggregates feed the ranked picks below. Fetched only
    // when some role is unconfigured — a fully configured assignment
    // keeps its exact previous behaviour and cost.
    let any_unconfigured = roles_cfg.as_ref().is_none_or(|r| {
        r.boss.is_none() || r.code.is_none() || r.debug.is_none() || r.chat.is_none()
    });
    let mut fetched_aggregates: Option<Arc<HashMap<String, ModelUsageAggregate>>> = None;
    let aggregates: HashMap<String, ModelUsageAggregate> = if any_unconfigured {
        // TTL-cached + single-flight in AppState: this scan is
        // O(24h rows) and assignment is polled by orchestrators.
        match state.model_aggregates_cached().await {
            Ok(aggregates) => {
                fetched_aggregates = Some(aggregates.clone());
                (*aggregates).clone()
            }
            // Ranking falls back to the heuristic, but the empty
            // map must not be fed to the registry below: an
            // error-shaped empty feed would wipe measured stats.
            Err(e) => {
                tracing::warn!("assignment aggregates unavailable, using heuristic picks: {e}");
                HashMap::new()
            }
        }
    } else {
        HashMap::new()
    };
    // The aggregates just fetched are also the registry's measured
    // stats feed (auto-combo member ordering + combo latency
    // ordering): an assignment read must not leave ordering
    // starved until someone lists /v1/models. Throttled inside
    // the registry, so this is cheap on repeat reads. Only fed
    // when actually fetched — a fully configured assignment did
    // not query storage and must not clear the stats with an
    // empty map.
    if let Some(aggregates) = fetched_aggregates {
        // Off the request path: the remerge is O(models) CPU.
        state.feed_measured_stats_deferred(aggregates);
    }
    // Snapshot health once per assignment call: the ranked-pick
    // comparator used to re-read live health on every comparison,
    // so a model cooling mid-scan compared as ready against one
    // neighbour and cooling against another — the pick depended
    // on comparison order, not on a consistent state. First read
    // per id wins for the whole call, role statuses included.
    let status_snapshot: std::cell::RefCell<HashMap<String, String>> =
        std::cell::RefCell::new(HashMap::new());
    let status_of = |id: &str| -> String {
        if let Some(cached) = status_snapshot.borrow().get(id) {
            return cached.clone();
        }
        let status = get_model_status(id, &state);
        status_snapshot
            .borrow_mut()
            .insert(id.to_string(), status.clone());
        status
    };
    let ready = |id: &str| status_of(id) == "ready";

    // 1. Boss role (flagship)
    let boss_cfg = roles_cfg.as_ref().and_then(|r| r.boss.clone());
    let boss_model = boss_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            let heuristic = pick_boss_model(&all_ids, &state);
            ranked_pick(Role::Boss, &models_list, &aggregates, &ready, &heuristic)
                .unwrap_or(heuristic)
        });
    let boss_class = boss_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "flagship".to_string());
    // `context_window` is numeric in the assignment contract
    // (Assembly sizes tickets from it), so an unknown context
    // falls back to a documented default rather than null:
    // 131072 for boss, 65536 for code. These are defaults, not
    // measurements — a stated context always wins.
    let boss_context_known = boss_cfg
        .as_ref()
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window(&boss_model, &state));
    let boss_context = boss_context_known.unwrap_or(131072);
    let boss_status = status_of(&boss_model);

    // 2. Code role (coder)
    let code_cfg = roles_cfg.as_ref().and_then(|r| r.code.clone());
    let code_model = code_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            let heuristic = pick_code_model(&all_ids, &boss_model, &state);
            ranked_pick(Role::Code, &models_list, &aggregates, &ready, &heuristic)
                .unwrap_or(heuristic)
        });
    let code_class = code_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "coder".to_string());
    let code_context_known = code_cfg
        .as_ref()
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window(&code_model, &state));
    let code_context = code_context_known.unwrap_or(65536);
    let code_ticket = code_cfg
        .as_ref()
        .and_then(|c| c.recommended_ticket_size.clone())
        .unwrap_or_else(|| if code_context >= 128000 { "M" } else { "S" }.to_string());
    let code_status = status_of(&code_model);

    // 3. Debug role (reasoner)
    let debug_cfg = roles_cfg.as_ref().and_then(|r| r.debug.clone());
    let debug_model = debug_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            let heuristic = pick_debug_model(&all_ids, &boss_model, &state);
            ranked_pick(Role::Debug, &models_list, &aggregates, &ready, &heuristic)
                .unwrap_or(heuristic)
        });
    let debug_class = debug_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "reasoner".to_string());
    let debug_status = status_of(&debug_model);

    // 4. Chat role (fast)
    let chat_cfg = roles_cfg.as_ref().and_then(|r| r.chat.clone());
    let chat_model = chat_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            let heuristic = pick_chat_model(&all_ids, &boss_model, &state);
            ranked_pick(Role::Chat, &models_list, &aggregates, &ready, &heuristic)
                .unwrap_or(heuristic)
        });
    let chat_class = chat_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "fast".to_string());
    let chat_status = status_of(&chat_model);

    // Offline fallback recommended if both core roles (boss and code) are down,
    // or if every single role is non-ready.
    let offline_fallback = (boss_status != "ready" && code_status != "ready")
        || (boss_status != "ready"
            && code_status != "ready"
            && debug_status != "ready"
            && chat_status != "ready");

    // Empty registry + unconfigured role: there is no model to
    // assign. The heuristic used to invent the literal name
    // "default" for every role — a model that does not exist,
    // presented as an assignment. Report null + unavailable
    // instead. A *configured* role keeps its configured name
    // (operator-authored, status says unavailable).
    let registry_empty = models_list.is_empty();
    let present = |configured: bool, model: &str| -> Option<String> {
        if registry_empty && !configured {
            None
        } else {
            Some(model.to_string())
        }
    };
    let boss_present = present(boss_cfg.is_some(), &boss_model);
    let code_present = present(code_cfg.is_some(), &code_model);
    let debug_present = present(debug_cfg.is_some(), &debug_model);
    let chat_present = present(chat_cfg.is_some(), &chat_model);
    // Stated display name for a role's model, when known.
    let display_name = |model: &Option<String>| -> Option<String> {
        let model = model.as_ref()?;
        let target = state.registry.resolve_alias(model);
        models_list
            .iter()
            .find(|m| &m.id == model || m.id == target)
            .and_then(|m| m.name.clone())
    };

    let refreshed_at = format_iso8601(SystemTime::now());

    // `context_window_defaulted` marks the boss/code fallback
    // figures as defaults, not stated facts: a consumer sizing
    // tickets must be able to tell 131072-the-default from
    // 131072-the-model's-actual-window.
    let boss_obj = json!({
        "model": boss_present,
        "name": display_name(&boss_present),
        "class": boss_class,
        "context_window": boss_present.as_ref().map(|_| boss_context),
        "context_window_defaulted": boss_present.is_some() && boss_context_known.is_none(),
        "status": if boss_present.is_some() { boss_status.as_str() } else { "unavailable" }
    });
    let code_obj = json!({
        "model": code_present,
        "name": display_name(&code_present),
        "class": code_class,
        "context_window": code_present.as_ref().map(|_| code_context),
        "context_window_defaulted": code_present.is_some() && code_context_known.is_none(),
        "recommended_ticket_size": code_present.as_ref().map(|_| code_ticket.as_str()),
        "status": if code_present.is_some() { code_status.as_str() } else { "unavailable" }
    });
    let debug_context = debug_cfg
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window(&debug_model, &state));
    let debug_obj = json!({
        "model": debug_present,
        "name": display_name(&debug_present),
        "class": debug_class,
        "context_window": debug_present.as_ref().and(debug_context),
        "context_window_defaulted": false,
        "status": if debug_present.is_some() { debug_status.as_str() } else { "unavailable" }
    });
    let chat_context = chat_cfg
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window(&chat_model, &state));
    let chat_obj = json!({
        "model": chat_present,
        "name": display_name(&chat_present),
        "class": chat_class,
        "context_window": chat_present.as_ref().and(chat_context),
        "context_window_defaulted": false,
        "status": if chat_present.is_some() { chat_status.as_str() } else { "unavailable" }
    });

    let payload = json!({
        "roles": {
            "boss": boss_obj,
            "code": code_obj,
            "debug": debug_obj,
            "chat": chat_obj
        },
        "refreshed_at": refreshed_at,
        "offline_fallback_recommended": offline_fallback
    });

    (StatusCode::OK, Json(payload)).into_response()
}

/// The four assignment roles, for ranked picking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Boss,
    Code,
    Debug,
    Chat,
}

/// Rank candidates for an unconfigured role from stated metadata and
/// measured aggregates, instead of name heuristics.
///
/// Evidence discipline mirrors the rest of the router: tier/score are
/// stated only, unknown ranks after every known value, and nothing
/// is derived from the model id. The name heuristic survives only as
/// the final tiebreak, and when a role has no usable metadata at all
/// this returns `None` so the caller keeps the heuristic pick —
/// metadata-free setups behave exactly as before.
///
/// Ranking (best first; ready candidates preferred within a rank
/// class, i.e. after the tier/tool class keys):
/// * Boss/Debug: tier, ready, quality score, measured success rate.
/// * Code: tool support class (stated-true, unknown, stated-false),
///   then as Boss.
/// * Chat: standard tier first (then weak, strong, unknown), ready,
///   decent measured success, lowest measured p50 latency.
///
/// Measured evidence needs a sample floor
/// ([`MIN_EVIDENCE_SAMPLES`], the same 5 the latency ordering
/// uses): below it an aggregate is anecdote, treated as unknown
/// — one lucky success must not outrank a flagship, and one
/// failure must not activate ranking on its own. Success-rate
/// evidence counts total samples; *latency* evidence counts
/// success samples (the p50 is computed over successes only), so
/// four failures plus one fast success is not a fast model.
///
/// Roles are ranked independently with no exclusion, so boss and
/// debug (identical keys) normally pick the same model, and code
/// or chat can collide with them too. That is known and
/// currently intended-or-parked as a product decision: a shared
/// strong model is a defensible assignment, and de-duplicating
/// would force a weaker pick for one role. Do not "fix" the
/// collision without that decision.
/// Minimum aggregate samples before success rate counts as
/// evidence in ranking, and minimum *success* samples before
/// latency does (matches the driver's latency-ordering floor).
const MIN_EVIDENCE_SAMPLES: u64 = 5;

fn ranked_pick(
    role: Role,
    infos: &[ModelInfo],
    aggregates: &HashMap<String, ModelUsageAggregate>,
    ready: &dyn Fn(&str) -> bool,
    heuristic: &str,
) -> Option<String> {
    // Aliases carry no metadata of their own in the registry list;
    // ranking them would be ranking a name. Combos stay: their
    // advertised metadata is the members' guarantee.
    let candidates: Vec<&ModelInfo> = infos.iter().filter(|m| m.owned_by != "alias").collect();
    if candidates.is_empty() {
        return None;
    }

    let evidence = |m: &ModelInfo| {
        aggregates
            .get(&m.id)
            .filter(|a| a.samples >= MIN_EVIDENCE_SAMPLES)
    };
    // Latency evidence is stricter: the p50 rests on successes
    // only, so it needs the floor in success samples. An
    // aggregate can be success-rate evidence (≥5 total) without
    // being latency evidence (e.g. 4 failures + 1 fast success).
    let latency_evidence = |m: &ModelInfo| {
        aggregates
            .get(&m.id)
            .filter(|a| a.success_samples >= MIN_EVIDENCE_SAMPLES)
            .and_then(|a| a.latency_p50_ms)
    };
    let has_quality_evidence = candidates
        .iter()
        .any(|m| m.tier.is_some() || m.quality_score_milli.is_some() || evidence(m).is_some());
    let usable = match role {
        Role::Boss | Role::Debug => has_quality_evidence,
        Role::Code => {
            has_quality_evidence || candidates.iter().any(|m| m.supports_tools == Some(true))
        }
        Role::Chat => candidates
            .iter()
            .any(|m| m.tier.is_some() || latency_evidence(m).is_some()),
    };
    if !usable {
        return None;
    }

    let key = |m: &ModelInfo| -> Vec<i64> {
        // Below the sample floor the aggregate is unknown, not
        // evidence: success/latency keys fall back to unknown.
        let agg = evidence(m);
        // Higher tier first; unknown after every known tier.
        let tier_desc = match m.tier {
            Some(t) => -(i64::from(t.rank())),
            None => 1,
        };
        let ready_key = i64::from(!ready(&m.id));
        let score_desc = match m.quality_score_milli {
            Some(s) => -(i64::from(s)),
            None => 1,
        };
        let success_desc = match agg {
            Some(a) => -((a.success_rate.clamp(0.0, 1.0) * 1000.0).round() as i64),
            None => 1,
        };
        let heuristic_key = i64::from(m.id != heuristic);
        match role {
            Role::Boss | Role::Debug => {
                vec![
                    tier_desc,
                    ready_key,
                    score_desc,
                    success_desc,
                    heuristic_key,
                ]
            }
            Role::Code => {
                let tools_class = match m.supports_tools {
                    Some(true) => 0,
                    None => 1,
                    Some(false) => 2,
                };
                vec![
                    tools_class,
                    tier_desc,
                    ready_key,
                    score_desc,
                    success_desc,
                    heuristic_key,
                ]
            }
            Role::Chat => {
                let tier_pref = match m.tier {
                    Some(QualityTier::Standard) => 0,
                    Some(QualityTier::Weak) => 1,
                    Some(QualityTier::Strong) => 2,
                    None => 3,
                };
                // Known-bad success demotes; unknown is not bad.
                let success_ok = match agg {
                    Some(a) if a.success_rate < 0.5 => 1,
                    _ => 0,
                };
                let latency_asc = match latency_evidence(m) {
                    Some(p50) => p50 as i64,
                    None => i64::MAX / 2,
                };
                vec![tier_pref, ready_key, success_ok, latency_asc, heuristic_key]
            }
        }
    };

    candidates
        .into_iter()
        .min_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.id.cmp(&b.id)))
        .map(|m| m.id.clone())
}

fn pick_boss_model(all_ids: &[&str], state: &AppState) -> String {
    // 1. Dedicated combo
    for &candidate in &["boss", "flagship", "main", "primary"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    // 2. High capability flagship models
    let patterns = [
        "claude-3.5-sonnet",
        "claude-sonnet",
        "claude-opus",
        "gpt-5",
        "gpt-6",
        "gpt-4o",
        "llama-3.3-70b",
        "glm-4",
        "glm-5",
    ];
    for pat in patterns {
        if let Some(&m) = all_ids
            .iter()
            .find(|id| id.to_ascii_lowercase().contains(pat))
        {
            return m.to_string();
        }
    }
    // 3. Fallback to any combo or first available model
    if let Some(first_combo) = state
        .registry
        .list()
        .into_iter()
        .find(|m| m.owned_by == "combo")
    {
        return first_combo.id;
    }
    all_ids.first().copied().unwrap_or("default").to_string()
}

fn pick_code_model(all_ids: &[&str], boss_model: &str, state: &AppState) -> String {
    for &candidate in &["coder", "code", "dev", "coding"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    let patterns = [
        "coder",
        "code",
        "deepseek-chat",
        "qwen2.5-coder",
        "qwen3-coder",
        "claude-3.5-sonnet",
        "claude-sonnet",
    ];
    for pat in patterns {
        if let Some(&m) = all_ids
            .iter()
            .find(|id| id.to_ascii_lowercase().contains(pat))
        {
            return m.to_string();
        }
    }
    boss_model.to_string()
}

fn pick_debug_model(all_ids: &[&str], boss_model: &str, state: &AppState) -> String {
    for &candidate in &["debug", "reasoner", "reasoning", "r1", "think"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    let patterns = ["reasoner", "r1", "reasoning", "think", "deepseek-r"];
    for pat in patterns {
        if let Some(&m) = all_ids
            .iter()
            .find(|id| id.to_ascii_lowercase().contains(pat))
        {
            return m.to_string();
        }
    }
    boss_model.to_string()
}

fn pick_chat_model(all_ids: &[&str], fallback: &str, state: &AppState) -> String {
    for &candidate in &["chat", "fast-cheap", "fast", "cheap", "quick"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    let patterns = [
        "flash", "mini", "nano", "haiku", "turbo", "fast", "llama3.2", "mixtral",
    ];
    for pat in patterns {
        if let Some(&m) = all_ids
            .iter()
            .find(|id| id.to_ascii_lowercase().contains(pat))
        {
            return m.to_string();
        }
    }
    fallback.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_formatting() {
        // Unix epoch: 1970-01-01T00:00:00Z
        assert_eq!(format_iso8601(UNIX_EPOCH), "1970-01-01T00:00:00Z");

        // Specific timestamp: 2026-10-05T12:34:56Z
        // 2026 is not a leap year.
        let now = SystemTime::now();
        let formatted = format_iso8601(now);
        assert!(formatted.ends_with('Z'));
        assert_eq!(formatted.len(), 20); // YYYY-MM-DDTHH:MM:SSZ
        assert_eq!(&formatted[10..11], "T");
    }

    fn info(id: &str) -> ModelInfo {
        ModelInfo::unknown(id, "provider")
    }

    fn agg(p50: Option<u64>, success_rate: f64) -> ModelUsageAggregate {
        ModelUsageAggregate {
            model: String::new(),
            latency_p50_ms: p50,
            success_rate,
            samples: 10,
            success_samples: 10,
        }
    }

    #[test]
    fn ranked_boss_prefers_stated_tier_over_name_heuristic() {
        // The heuristic would pick the flagship-named model; the
        // stated strong tier on the plainly-named one must win.
        let mut flagship = info("openai/gpt-4o");
        flagship.tier = Some(QualityTier::Standard);
        let mut plain = info("vendor/plain-model");
        plain.tier = Some(QualityTier::Strong);
        plain.quality_score_milli = Some(900);
        let infos = vec![flagship, plain];
        let pick = ranked_pick(
            Role::Boss,
            &infos,
            &HashMap::new(),
            &|_| true,
            "openai/gpt-4o",
        );
        assert_eq!(pick.as_deref(), Some("vendor/plain-model"));
    }

    #[test]
    fn ranked_pick_without_metadata_falls_back_to_heuristic() {
        let infos = vec![info("a/x"), info("b/y")];
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(role, &infos, &HashMap::new(), &|_| true, "a/x"),
                None,
                "{role:?} with no metadata must not rank"
            );
        }
    }

    #[test]
    fn ranked_code_prefers_stated_tool_support() {
        let mut strong_no_tools = info("vendor/strong");
        strong_no_tools.tier = Some(QualityTier::Strong);
        strong_no_tools.supports_tools = Some(false);
        let mut standard_tools = info("vendor/coder");
        standard_tools.tier = Some(QualityTier::Standard);
        standard_tools.supports_tools = Some(true);
        let infos = vec![strong_no_tools, standard_tools];
        let pick = ranked_pick(
            Role::Code,
            &infos,
            &HashMap::new(),
            &|_| true,
            "vendor/strong",
        );
        assert_eq!(pick.as_deref(), Some("vendor/coder"));
    }

    #[test]
    fn ranked_pick_prefers_ready_within_the_same_tier() {
        let mut cooling = info("vendor/cooling");
        cooling.tier = Some(QualityTier::Strong);
        cooling.quality_score_milli = Some(950);
        let mut ready_model = info("vendor/ready");
        ready_model.tier = Some(QualityTier::Strong);
        ready_model.quality_score_milli = Some(800);
        let infos = vec![cooling, ready_model];
        let pick = ranked_pick(
            Role::Boss,
            &infos,
            &HashMap::new(),
            &|id| id == "vendor/ready",
            "vendor/cooling",
        );
        assert_eq!(
            pick.as_deref(),
            Some("vendor/ready"),
            "ready beats a higher score inside the same tier class"
        );
    }

    #[test]
    fn ranked_chat_prefers_standard_tier_then_lowest_latency() {
        let mut strong_fast = info("vendor/strong-fast");
        strong_fast.tier = Some(QualityTier::Strong);
        let mut standard_slow = info("vendor/standard-slow");
        standard_slow.tier = Some(QualityTier::Standard);
        let mut standard_fast = info("vendor/standard-fast");
        standard_fast.tier = Some(QualityTier::Standard);
        let infos = vec![strong_fast, standard_slow, standard_fast];
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/strong-fast".to_string(), agg(Some(50), 1.0));
        aggregates.insert("vendor/standard-slow".to_string(), agg(Some(900), 1.0));
        aggregates.insert("vendor/standard-fast".to_string(), agg(Some(200), 1.0));
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            "vendor/strong-fast",
        );
        assert_eq!(pick.as_deref(), Some("vendor/standard-fast"));
    }

    #[test]
    fn one_sample_model_does_not_outrank_heuristic_flagship() {
        // A single lucky success (1/1) is anecdote, not evidence:
        // it must neither activate ranking nor beat the heuristic
        // flagship pick. 999/1000 would be evidence; 1/1 is not.
        let infos = vec![info("openai/gpt-4o"), info("vendor/lucky")];
        let mut aggregates = HashMap::new();
        aggregates.insert(
            "vendor/lucky".to_string(),
            ModelUsageAggregate {
                model: "vendor/lucky".into(),
                latency_p50_ms: Some(10),
                success_rate: 1.0,
                samples: 1,
                success_samples: 1,
            },
        );
        for role in [Role::Boss, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(role, &infos, &aggregates, &|_| true, "openai/gpt-4o"),
                None,
                "{role:?}: 1 sample must not activate ranking"
            );
        }
        // With a stated tier activating ranking, the 1-sample
        // success still ranks as unknown, so the flagship
        // (heuristic tiebreak) keeps the pick at equal tier.
        let mut flagship = info("openai/gpt-4o");
        flagship.tier = Some(QualityTier::Strong);
        let mut lucky = info("vendor/lucky");
        lucky.tier = Some(QualityTier::Strong);
        let infos = vec![flagship, lucky];
        assert_eq!(
            ranked_pick(Role::Boss, &infos, &aggregates, &|_| true, "openai/gpt-4o").as_deref(),
            Some("openai/gpt-4o")
        );
        // At the floor, the same success rate is evidence and wins.
        aggregates.get_mut("vendor/lucky").unwrap().samples = MIN_EVIDENCE_SAMPLES;
        aggregates.get_mut("vendor/lucky").unwrap().success_samples = MIN_EVIDENCE_SAMPLES;
        assert_eq!(
            ranked_pick(Role::Boss, &infos, &aggregates, &|_| true, "openai/gpt-4o").as_deref(),
            Some("vendor/lucky")
        );
    }

    #[test]
    fn chat_latency_evidence_counts_success_samples_not_total() {
        // vendor/lucky-fast: 5 samples, 1 success at 10ms. The
        // p50 rests on that single success, so Chat must not rank
        // it as the fast model ahead of a candidate whose p50
        // rests on 5 successes — the old total-samples floor did.
        let infos = vec![info("vendor/steady"), info("vendor/lucky-fast")];
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/steady".to_string(), agg(Some(200), 1.0));
        aggregates.insert(
            "vendor/lucky-fast".to_string(),
            ModelUsageAggregate {
                model: "vendor/lucky-fast".into(),
                latency_p50_ms: Some(10),
                success_rate: 0.2,
                samples: 5,
                success_samples: 1,
            },
        );
        // Tier evidence activates ranking for both equally; only
        // latency separates them. (success_rate 0.2 also demotes
        // lucky-fast via success_ok — set it aside by checking
        // the pure-latency case below too.)
        let pick = ranked_pick(Role::Chat, &infos, &aggregates, &|_| true, "vendor/steady");
        assert_eq!(pick.as_deref(), Some("vendor/steady"));

        // Pure latency: success rate decent (3/5) but only 3
        // success samples behind a 10ms p50 — still not latency
        // evidence, so steady (5 successes, 200ms) wins.
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_rate = 0.6;
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_samples = 3;
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            "vendor/lucky-fast",
        );
        assert_eq!(
            pick.as_deref(),
            Some("vendor/steady"),
            "3 success samples is not latency evidence"
        );

        // At 5 success samples the fast p50 is evidence and wins.
        aggregates.get_mut("vendor/lucky-fast").unwrap().samples = 5;
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_samples = 5;
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_rate = 1.0;
        let pick = ranked_pick(Role::Chat, &infos, &aggregates, &|_| true, "vendor/steady");
        assert_eq!(pick.as_deref(), Some("vendor/lucky-fast"));
    }

    #[test]
    fn combo_context_is_min_over_known_members() {
        assert_eq!(
            combo_context_min([Some(200_000), Some(64_000), Some(128_000)].into_iter()),
            Some(64_000),
            "min, not first member"
        );
        assert_eq!(
            combo_context_min([None, Some(64_000)].into_iter()),
            Some(64_000),
            "unknown members do not zero the figure"
        );
        assert_eq!(combo_context_min([None, None].into_iter()), None);
        assert_eq!(combo_context_min([].into_iter()), None);
    }

    #[test]
    fn leap_year_calculation() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2025));
        assert!(!is_leap_year(2026));
    }
}
