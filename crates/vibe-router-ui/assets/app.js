// Vibe Router Web Dashboard — Vanilla JS, zero dependencies.
// Talks directly to /v1/* and /api/* endpoints.
//
// Security: every dynamic value is inserted with textContent / createElement
// (never innerHTML interpolation), and every request carries the session admin
// key as `Authorization: Bearer <key>`. The key lives in sessionStorage only.

const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------- SAFE DOM

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = String(text);
  return n;
}

function badge(text, cls, title) {
  const b = el("span", "badge" + (cls ? " " + cls : ""), text);
  if (title) b.title = title;
  return b;
}

function td(cls, content) {
  const c = el("td", cls);
  if (content == null) return c;
  if (typeof content === "string" || typeof content === "number") {
    c.textContent = String(content);
  } else if (Array.isArray(content)) {
    for (const node of content) if (node) c.appendChild(node);
  } else {
    c.appendChild(content);
  }
  return c;
}

// ---------------------------------------------------------------- STORAGE

// Blocked storage (private mode, disabled cookies/storage, an
// embedded webview policy) must not kill the whole dashboard:
// every access is best-effort and a failure just means "not
// remembered", never a dead page.
function safeStorageGet(area, key) {
  try {
    return (area === "session" ? sessionStorage : localStorage).getItem(key);
  } catch {
    return null;
  }
}

function safeStorageSet(area, key, value) {
  try {
    (area === "session" ? sessionStorage : localStorage).setItem(key, value);
  } catch {
    // Not remembered; the in-memory value still applies.
  }
}

function safeStorageRemove(area, key) {
  try {
    (area === "session" ? sessionStorage : localStorage).removeItem(key);
  } catch {
    // Nothing else to do: the in-memory value is cleared by callers.
  }
}

// ---------------------------------------------------------------- I18N
//
// Persian/English for the whole dashboard. Every user-visible
// string goes through t() (dynamic) or a data-i18n attribute
// (static markup); the English text in index.html is only the
// pre-script fallback. A missing key falls back to English and
// logs — it never renders the key name. The Rust tests assert
// both dictionaries carry identical key sets and that every
// data-i18n / t("…") key exists in both. Server-provided text
// (tool snippets, warnings, ids, URLs) is shown as served and
// bidi-isolated where it sits inside a translated sentence.

const LANG_KEY = "vibe_router_lang";
let lang = "en";

const I18N_EN = {
  nav_status: "Status",
  nav_connect: "Connect",
  nav_roles: "Roles",
  nav_providers: "Providers",
  nav_free_tiers: "Free Tiers",
  nav_combos: "Combos",
  nav_aliases: "Aliases",
  nav_proxies: "Proxies & Relay",
  nav_costs: "Costs & Latency",
  nav_usage: "Usage",
  open_auth_badge: "Open — admin too",
  open_auth_title: "No client or admin key is required. Keep this on loopback or a trusted network, or set server.api_keys / server.admin_keys.",
  admin_key_placeholder: "Admin API key",
  unlock: "Unlock",
  lock: "Lock",
  change_key: "Change key",
  lang_toggle_label: "Switch language",
  theme_toggle_title: "Toggle Light / Dark mode",
  theme_toggle_label: "Toggle theme",
  refresh: "⟳ Refresh",
  refresh_metrics_title: "Refresh metrics",
  refresh_snippets_title: "Refresh snippets",
  refresh_limits_title: "Refresh stated limits",
  loading: "loading…",
  loading_cap: "Loading…",
  status_title: "System Status",
  stat_total_requests: "Total Requests",
  stat_succeeded: "Succeeded",
  stat_failed: "Failed",
  stat_client_auth: "Client Auth",
  cost_latency_card: "USD Cost & Latency (p50/p95/p99)",
  circuits_loading: "Circuits: loading…",
  stat_total_spend: "Total Spend",
  stat_avg_latency: "Average Latency",
  stat_percentiles: "p50 / p95 / p99 Latency",
  stat_avg_ttft: "Avg TTFT (first token)",
  stat_avg_throughput: "Avg Decode Speed",
  samples_n: "{n} samples",
  token_accounting: "Live Token Accounting",
  recorded_tokens: "Recorded Tokens (incl. estimates & cache hits)",
  prompt_label: "Prompt:",
  completion_label: "Completion:",
  prompt_cache_label: "Prompt cache (of prompt): read",
  cache_created_label: "created",
  estimated_tokens: "Router-Estimated Tokens",
  estimated_rows_label: "Requests with ~estimate:",
  estimated_hint: "Estimated rows are included in the recorded totals at left; they are not provider-reported.",
  cache_card: "LRU Prompt & Stream Cache",
  cache_hit_rate: "Cache Hit Rate",
  cached_count: "Cached Prompts & Streams",
  memory_used: "Memory Used",
  guardrails_card: "Guardrails (PII & Injection)",
  guardrails_on: "On",
  guardrails_off: "Off",
  guardrails_actions: "PII action: {pii} · Injection action: {injection}",
  guardrails_scanned: "Requests Scanned",
  guardrails_with_matches: "With Matches",
  guardrails_blocked: "Blocked Locally",
  guardrails_redacted: "Redacted Matches",
  guardrails_kinds: "email {email} · phone {phone} · card {card} · api key {api} · iban {iban} · injection {injection}",
  guardrails_hint: "Optional scanning of outbound request text. Off unless [guardrails] is enabled in the config or a request sends x-vibe-guardrails: on. Counts and kinds only — a matched value is never shown or logged.",
  data_policy_card: "Data Policy (operator-declared)",
  data_policy_unrestricted: "No requirement — unrestricted",
  data_policy_req_no_train: "no training",
  data_policy_req_retention_zero: "zero retention (ZDR)",
  data_policy_req_retention: "retention ≤ {retention}",
  data_policy_req_regions: "regions: {regions}",
  data_policy_retention_zero: "zero",
  data_policy_retention_safety_only: "safety only",
  data_policy_retention_retained: "retained",
  data_policy_retention_days: "retained, {days} days",
  data_policy_detail_unrestricted: "No operator requirement is configured ([strategy.data_policy] absent): every provider may serve, declared or not. That is absence of a restriction, not a privacy guarantee — eligibility is not judged, so those counts read —.",
  data_policy_detail_requirement: "Operator requirement from [strategy.data_policy]: {requirement}. A provider that does not satisfy it — including one whose declaration is unknown — never serves.",
  data_policy_declared: "Providers Declared",
  data_policy_unknown_count: "Providers Unknown",
  data_policy_eligible: "Eligible Under Requirement",
  data_policy_ineligible: "Ineligible Under Requirement",
  data_policy_hint: "Declarations are operator-declared, not verified — the router enforces what the operator wrote and cannot check what an upstream actually does. A per-request x-vibe-data-policy header (no-train, zdr) can only tighten the operator requirement, never loosen it. Unknown means not stated, never no-training or unrestricted.",
  data_policy_badge_declared: "declared (operator)",
  data_policy_badge_eligible: "eligible",
  data_policy_badge_ineligible: "ineligible",
  data_policy_no_declaration: "No declaration — training, retention and regions are unknown / not stated. Unknown is never read as no-training, zero retention, or unrestricted.",
  data_policy_training_no: "Training: declared no training",
  data_policy_training_yes: "Training: declared trains on request data",
  data_policy_training_unknown: "Training: unknown / not stated",
  data_policy_retention_line: "Retention: {retention}",
  data_policy_regions_line: "Regions: {regions}",
  data_policy_regions_unknown: "Regions: unknown / not stated",
  data_policy_declared_by: "Declared by {by}",
  data_policy_declared_by_operator: "operator",
  data_policy_source: "source: {source}",
  data_policy_as_of: "as of {date}",
  data_policy_provenance_note: "provenance, not proof",
  data_policy_no_providers: "No providers registered — nothing declared, nothing to judge.",
  quota_health_title: "Provider Quota & Health",
  quota_basis: "Quota shows the lowest remaining reported by any model of the provider — reported figures are never summed across models or keys, and no headers seen means unknown, not zero. Measured success is trailing-24h recorded outcomes; the configured RPM is the router’s own cap, separate from provider quota.",
  roles_preview_title: "Active Orchestration Roles",
  full_view: "Full View →",
  connect_title: "Connect a Tool",
  connect_desc_before: "Ready-to-paste connection snippets for this Router, rendered by the server (same text as",
  connect_desc_after: "). Keys are referenced by environment-variable name or placeholder — a literal key is never shown.",
  assignment_title: "Vibe Assembly Role Assignments",
  assignment_desc_before: "Live allocation served on",
  assignment_desc_after: ". Matches orchestration tickets to assigned models; a role reads “ready (untested)” until a successful request has actually been observed on its route.",
  providers_title: "Providers",
  th_provider_id: "Provider ID",
  th_base_url: "Base URL",
  th_models: "Models",
  th_origin: "Origin",
  th_health_circuit: "Health & Circuit",
  onboard_title: "No providers yet — pick a path to your first model",
  onboard_intro: "Nothing can answer requests until at least one provider is registered. The fastest paths, in order:",
  onboard_step_catalog: "Free catalog (no key for keyless endpoints): set server.remote_catalog_url to Vibe Radar's catalog (snippet below), restart, then call the daily-free combo (alias: free). Stated free limits apply — free is never unlimited, and free upstreams can rate-limit, shrink, or disappear; daily-free is best-effort failover, not a guarantee.",
  onboard_step_config: "Your own provider: add a [[providers]] block to vibe-router.toml with the key as an env: reference (snippet below), export that variable, and restart. The README quickstart has the full one-provider config.",
  onboard_step_api: "Runtime API: POST /api/providers adds a provider without editing files (admin key required if one is set); it persists in the database.",
  onboard_step_demo: "Just looking? From a repo clone, examples/demo/demo.sh runs the whole failover story against loopback mocks — zero keys, nothing leaves 127.0.0.1.",
  onboard_snippet_label: "Copyable starting config (merge into vibe-router.toml; keep one [server] table):",
  free_tiers_title: "Free Tiers — Stated Quota",
  free_tiers_desc_before: "Documented free quota from catalog-stated limits only. A dimension no source stated is",
  unknown_not_stated: "unknown / not stated",
  free_tiers_desc_after: " — never unlimited and never zero. Identical stated limits across a provider’s models are shown once and never multiplied by model count (the catalog does not say whether quota is shared per account or per model). Monthly estimates come only from stated daily limits (×30 days) and/or stated monthly limits; totals sum stated-only estimates and name how many providers have no stated estimate. Stated limits are what the catalog last said, not a promise the upstream still honors them.",
  combos_title: "Fallback Combos",
  combo_editor_title: "+ Create / Update Combo",
  combo_name_label: "Combo Name",
  combo_name_placeholder: "e.g. fast-coder or VIBE_ROUTER_Sonnet",
  combo_desc_label: "Description (optional)",
  combo_desc_placeholder: "Primary model then cheap fallback",
  combo_chain_label: "Fallback Chain (comma-separated",
  close_paren: ")",
  combo_strategy_label: "Selection Strategy",
  combo_strategy_fallback: "Fallback (declared order)",
  combo_strategy_round_robin: "Round-robin (rotate members)",
  combo_sticky_label: "Sticky batch (successes per member)",
  combo_strategy_badge_rr: "round-robin ×{n}",
  combo_strategy_badge_fallback: "fallback",
  combo_strategy_title_rr: "Round-robin: the starting member rotates after {n} consecutive successes",
  combo_strategy_title_fallback: "Fallback: declared order, first member preferred",
  edit_combo: "Edit",
  combo_shadow_warning: "This combo is declared in the config file: saving creates a runtime combo that shadows the file combo (deleting the runtime combo restores the file one).",
  combo_sticky_invalid: "Sticky batch must be a whole number of at least 1.",
  route_combo_strategy: "strategy {strategy} (sticky {n})",
  save_combo: "Save Combo",
  tester_title: "Interactive Model / Combo Tester",
  tester_target_label: "Target Model, Combo, or Alias",
  tester_inference_key_label: "Inference API key (only if distinct from the admin key)",
  tester_inference_key_placeholder: "server.api_keys key — kept for this session only",
  tester_prompt_label: "Prompt",
  tester_default_prompt: "Say 'Vibe Router active' in 5 words.",
  test_request: "Test Request",
  aliases_title: "Virtual Model Aliases",
  aliases_desc_before: "Transparently map any client model name (e.g.",
  comma_space: ", ",
  aliases_desc_after: ") to underlying combos, fallback chains, or specific models before dispatch.",
  th_virtual_alias: "Virtual Alias",
  th_target: "Target Destination",
  th_action: "Action",
  no_aliases: "No virtual aliases configured yet.",
  alias_editor_title: "+ Register / Update Virtual Alias",
  alias_name_label: "Alias Name",
  alias_name_placeholder: "e.g. gpt-4o or claude-3-7-sonnet",
  alias_target_label: "Target Destination (Combo or Provider/Model)",
  alias_target_placeholder: "e.g. fast-chain or groq/llama-3.3-70b-versatile",
  save_alias: "Save Alias",
  proxies_title: "Smart Proxies & Cloudflare Worker Relay",
  proxies_desc_before: "Reduces account/IP churn via deterministic sticky IP affinity (no guarantee against upstream bans):",
  proxies_desc_after: ". Each key consistently routes through the same proxy instance.",
  relay_title: "Cloudflare Worker Reverse-Proxy Relay",
  copy_worker_script: "📋 Copy Cloudflare Worker Script",
  relay_desc: "Zero-dependency, edge-deployed relay that forwards streaming SSE and custom upstream targets cleanly without leaking server IPs.",
  th_proxy_id: "Proxy ID",
  th_tier_tag: "Tier Tag",
  th_url: "URL",
  th_status: "Status",
  no_proxies: "No tagged proxies registered yet.",
  proxy_editor_title: "+ Register Tagged Proxy",
  proxy_url_label: "Proxy URL",
  proxy_tag_label: "Tier Tag",
  proxy_tag_cf: "cf-worker (Cloudflare Worker Edge)",
  proxy_tag_dc: "datacenter (Dedicated DC Proxy)",
  proxy_tag_res: "residential (High-trust Residential IP)",
  proxy_tag_direct: "direct (Direct Egress)",
  proxy_id_label: "Custom ID (optional)",
  proxy_id_placeholder: "e.g. cf-edge-01",
  add_proxy: "Add Proxy",
  costs_title: "USD Cost & Latency Metrics",
  costs_total_spend: "Total Spend (USD)",
  costs_p50: "p50 Latency",
  costs_p95_p99: "p95 / p99 Latency",
  costs_cache_note: "Cache read/creation tokens are subsets of prompt tokens, priced at cache rates — not additional tokens.",
  daily_usage_title: "Daily Usage — Last 30 UTC Days",
  daily_chart_aria: "Bar chart of recorded requests per UTC day",
  daily_empty: "No recorded requests in the last 30 UTC days.",
  daily_note: "Recorded rows only, grouped by UTC day. The last bar is today (partial, still accumulating); hover a bar for exact numbers.",
  daily_bar_title: "{date}: {requests} requests ({succeeded} succeeded, {failed} failed), {tokens} tokens, cost {cost}",
  daily_unpriced_note: "{n} unpriced rows in this window — daily cost is a floor, not exact.",
  daily_max_label: "peak {n} requests/day",
  could_not_daily: "Could not load daily usage (unavailable): {msg}",
  spend_by_provider: "Spend by Provider",
  spend_by_model: "Spend by Model",
  spend_by_tag: "Spend by Tag",
  th_tag: "Tag",
  th_requests: "Requests",
  th_succeeded: "Succeeded",
  th_failed: "Failed",
  th_total_tokens: "Total Tokens",
  untagged_label: "(untagged)",
  unattributed_label: "(unattributed)",
  tags_label: "Tags",
  tag_overlap_note: "Tags are client-stated labels, not identities. A multi-tag request counts its full cost under each tag, so tag lines overlap and sum past the total: not a partition. A cost with unpriced rows is a floor.",
  tag_retention_note: "Retention-folded history exists: tag figures cover retained raw rows only and understate all-history attribution.",
  th_provider: "Provider",
  th_model: "Model",
  th_successful_requests: "Successful requests",
  th_prompt_tokens: "Prompt Tokens",
  th_cache_read_tokens: "Cache Read Tokens",
  th_cache_creation_tokens: "Cache Creation Tokens",
  th_completion_tokens: "Completion Tokens",
  th_cost_usd: "Cost (USD)",
  usage_title: "Recent Request Log",
  usage_newest: "Newest 50 requests",
  th_time: "Time",
  th_requested_model: "Requested Model",
  th_served_by: "Served By",
  th_tokens_pc: "Tokens (Prompt / Comp)",
  th_latency: "Latency",
  usage_ttft: "TTFT {n} ms",
  no_requests: "No requests recorded yet.",
  failovers_badge: "{n} failovers",
  cached_badge: "cached",
  route_show: "Route",
  route_hide: "Hide route",
  route_chain_len: "chain of {n}",
  route_combo: "combo {name}",
  route_served: "served {model}",
  route_truncated: "trail truncated",
  route_affinity: "affinity {outcome} via {source}",
  route_affinity_from: "promoted from #{n}",
  route_status: "status {n}",
  route_sends: "{n} sends",
  route_blocked_for: "blocked {n} ms",
  route_cooldown: "cooldown {n} ms",
  route_verdict: "verdict {v}",
  route_not_contacted: "not contacted",
  outcome_served: "served",
  outcome_failed: "failed",
  outcome_client_error: "client error",
  outcome_context_overflow: "context overflow (larger window next)",
  outcome_blocked_cooldown: "blocked (cooldown)",
  outcome_blocked_rate_limited: "blocked (rate limited)",
  outcome_demoted_capability: "demoted (capability)",
  outcome_demoted_context: "demoted (context too small)",
  outcome_demoted_modality: "demoted (modality unproven)",
  outcome_skipped_budget: "skipped (budget)",
  outcome_skipped_capability: "skipped (capability)",
  outcome_skipped_data_policy: "skipped (data policy)",
  outcome_skipped_price_ceiling: "skipped (price ceiling)",
  outcome_skipped_provider_preference: "skipped (provider preference)",
  outcome_skipped_require_parameters: "skipped (required parameters unsupported)",
  outcome_malformed: "malformed member",
  outcome_format_mismatch: "format mismatch",
  outcome_budget_blocked: "budget blocked",
  outcome_not_tried_attempt_cap: "not tried (attempt cap)",
  outcome_not_tried_deadline: "not tried (deadline)",
  locked: "Locked",
  unlocked: "Unlocked",
  key_unverified: "Key saved — unverified",
  auth_required_error: "Authentication required — enter the admin API key.",
  api_key_required: "API Key Required",
  open: "Open",
  total_recorded: "{n} total recorded",
  n_requests: "{n} requests",
  pct_estimated: "{n}% estimated",
  unpriced_requests: "{n} unpriced requests — spend understated",
  cost_unknown_unpriced: "unknown (unpriced)",
  unavailable: "unavailable",
  costs_unavailable: "costs unavailable",
  circuits_unavailable: "Circuits unavailable",
  circuits_no_data: "Circuits: no data yet",
  circuits_open: "{n} Circuit(s) OPEN",
  circuits_half_open: "{n} Circuit(s) HALF-OPEN (probing)",
  circuits_degraded: "{n} Circuit(s) degraded (recent failures)",
  circuits_unknown: "Circuits: state unknown",
  circuits_healthy: "Circuits Healthy",
  no_cache_traffic: "no cache traffic yet",
  cache_hits_misses: "{hits} hits / {misses} misses",
  status_unavailable_stale: "Status unavailable (stale)",
  unavailable_stale: "unavailable (stale)",
  dur_s: "{n}s",
  dur_m: "{n}m",
  dur_ms: "{m}m {s}s",
  dur_h: "{n}h",
  dur_hm: "{h}h {m}m",
  due: "due",
  daily_budget: "Daily budget",
  budget_unknown: " · cap {cap} · spend unknown — no cached total yet (not $0)",
  budget_spent: " · {spent} spent of {cap} cap · {remaining} remaining",
  budget_remaining_title: "Daily budget remaining",
  budget_resets: "resets in {when} (UTC midnight)",
  budget_as_of: "spend as of {age} ago",
  budget_unknown_rows: "+{n} unknown-cost rows today — spend is a floor, not exact",
  per_api_key: "Per-key caps",
  per_key_concurrent: "{n} concurrent",
  per_key_body: "{n} MB body in flight",
  per_key_rpm: "{n} req/min",
  per_key_rejected: "{n} rejected",
  client_deadline: "Client deadline",
  deadline_on: "x-vibe-deadline-ms accepted (tighten-only)",
  deadline_off: "x-vibe-deadline-ms refused (strategy.allow_client_deadline off)",
  deadline_set: "{n} set",
  deadline_clamped: "{n} clamped to operator budget",
  deadline_exhausted: "{n} exhausted",
  disabled: "disabled",
  disabled_title: "Stored but not serving",
  circuit_open: "circuit open",
  no_healthy_keys: "no healthy keys",
  circuit_half_open: "circuit half-open",
  cooling_n: "cooling ({n})",
  degraded: "degraded",
  keys_cooling: "keys cooling",
  unknown: "unknown",
  unknown_some_title: "No health evidence for some models",
  unknown_yet_title: "No health evidence yet",
  healthy: "healthy",
  health_healthy: "healthy",
  health_cooling: "cooling",
  health_degraded: "degraded",
  health_unknown: "unknown",
  health_rate_limited: "rate limited",
  disabled_not_serving: "disabled — not serving · {n} keys configured",
  no_keys: "no keys",
  keys_healthy: "keys {healthy}/{total} healthy",
  next_key_back: "next key back in {when}",
  circuit_unknown: "circuit unknown",
  circuit_open_probes: "circuit open · probes in {when}",
  circuit_closed_failures: "circuit closed · {n} recent failures",
  circuit_state: "circuit {state}",
  state_open: "open",
  state_closed: "closed",
  state_half_open: "half-open",
  in_flight: "{n} in flight",
  models_line: "models: {parts}",
  models_none: "models: none declared or tracked",
  reporting_of: "{reporting} of {declared} models reporting quota",
  reporting_passthrough: "{reporting} passthrough models reporting quota · 0 declared",
  reporting_none: "0 models declared",
  quota_unknown_headers: "Quota unknown — no rate-limit headers seen · {reporting}",
  quota_bar_title: "{remaining} of {limit} requests remaining (lowest reported)",
  reset_capped: "reset ≥10m after report (≥10m hint capped)",
  reset_unknown: "reset unknown",
  resets_in: "resets in {when}",
  lowest_reported: "Lowest reported: {model} · {remaining}{of_limit} requests left · {reset} · reported {age} ago · {reporting}",
  of_limit: " of {limit}",
  router_cap: "Router cap (configured RPM): {parts}",
  rpm_used_left: "{model} {used}/{limit} used · {left} left{reset}",
  rpm_reset: " · resets in {when}",
  more_n: "+{n} more",
  measured_unavailable: "Measured unavailable — storage error (not zero traffic)",
  measured_none: "No measured traffic in 24h — unknown",
  measured_line: "Measured 24h: {rate}% success · {samples} samples{extra}",
  p50_unknown: " · p50 unknown (no successes)",
  measured_speed_line: "Speed 24h: {parts}",
  measured_speed_none: "Speed 24h: TTFT / decode n/a — no samples yet",
  n_providers: "{n} providers",
  ready_untested: "ready (untested)",
  ready_unverified: "ready (unverified)",
  rate_limited: "rate limited",
  status_ready: "ready",
  status_cooling: "cooling",
  status_unavailable: "unavailable",
  untested_title: "No successful request has been observed on this route yet",
  untested_member_title: "A success was observed, but not on a currently ready member — the route that would serve now is untested",
  no_model_assigned: "(no model assigned)",
  ctx_default: "{n} ctx (default)",
  ctx_plain: "{n} ctx",
  ctx_default_title: "Default figure — the model's actual context window is unknown",
  ticket_n: "Ticket {n}",
  assignment_refreshed: "Assignment refreshed: {when}",
  catalog_replay_pending_cap: "Catalog replay pending",
  catalog_replay_pending_title: "The persisted catalog snapshot has not replayed yet, so catalog models and their tier/quality figures may still be missing — these assignments are not final",
  offline_fallback: "Offline Fallback Recommended",
  online_ready: "Online Ready",
  ready_untested_cap: "Ready (untested)",
  ready_untested_title: "Every role has an assigned model, but no successful request has been observed on any role route yet",
  roles_not_ready: "Roles not all ready",
  unavailable_stale_cap: "Unavailable (stale)",
  page_stale_banner: "Connection lost — this page may be stale (last successful status update {when})",
  page_stale_banner_never: "Connection lost — this page may be stale (no successful status update yet)",
  page_updated_status: "Updated {when} · Status auto-refreshes every 5 seconds",
  page_opened_static: "Opened {when} · this page refreshes when reopened (Status auto-refreshes)",
  assignment_refresh_failed: "Assignment refresh failed — assignments unavailable",
  could_not_assignments: "Could not load assignments: {msg}",
  roles_unavailable_stale: "Roles unavailable (stale): {msg}",
  roles_locked: "Roles locked: {msg}",
  status_title_word: "status: {word}",
  status_title_reason: "status: {word} — last upstream error HTTP {status}",
  passthrough_all: "(passthrough all)",
  passthrough_badge: "+ passthrough",
  passthrough_title: "Passthrough: undeclared models are also forwarded to this provider",
  no_models_declared: "(no models declared)",
  origin_file: "file",
  origin_runtime: "runtime",
  no_key: "no key",
  keys_fraction: "{healthy}/{total} keys",
  keys_fraction_title: "healthy / total keys",
  not_serving: "not serving",
  provider_disabled_title: "Provider disabled",
  circuit_open_title: "Circuit OPEN (5xx tripped)",
  circuit_half_open_title: "Circuit HALF-OPEN (probing)",
  circuit_closed_failures_title: "Circuit CLOSED but the freshest verdicts are failures (below the trip threshold) — degraded, not healthy",
  circuit_closed: "circuit closed",
  circuit_closed_title: "Circuit CLOSED (no recent failures)",
  no_health_data_title: "No health data",
  could_not_providers: "Could not load providers (unavailable): {msg}",
  n_combos: "{n} combos",
  auto_badge: "AUTO",
  auto_title: "Generated auto-combo",
  origin_file_title: "Declared in vibe-router.toml",
  origin_generated: "generated",
  origin_generated_title: "Generated from same-model providers",
  origin_runtime_title: "Authored in runtime",
  shadows_file: "shadows file",
  shadows_file_title: "Runtime combo shadows the file combo of the same name; deleting it restores the file combo",
  select_test: "Select Test",
  delete: "Delete",
  confirm_delete_combo: "Delete runtime combo \"{name}\"?",
  delete_failed: "Delete failed: {msg}",
  could_not_combos: "Could not load combos (unavailable): {msg}",
  combo_required: "Name and at least one model required.",
  saved: "Saved!",
  save_failed: "Save failed: {msg}",
  n_aliases: "{n} aliases",
  confirm_delete_alias: "Delete alias \"{name}\"?",
  could_not_aliases: "Could not load aliases (unavailable): {msg}",
  alias_required: "Alias and target required.",
  alias_saved: "Alias saved!",
  n_proxies: "{n} proxies",
  active: "active",
  confirm_remove_proxy: "Remove proxy \"{name}\"?",
  could_not_proxies: "Could not load proxies (unavailable): {msg}",
  proxy_url_required: "Proxy URL required.",
  proxy_updated: "Proxy updated!",
  proxy_unchanged: "Proxy already exists (unchanged).",
  proxy_added: "Proxy added!",
  add_failed: "Add failed: {msg}",
  server_returned: "server returned {status}",
  copied_clipboard: "✓ Copied to Clipboard!",
  copy_script_failed: "Could not copy script: {msg}. Open /api/relay/worker.js in your browser.",
  unpriced_warning: "Warning: {n} requests were served without a declared pricing rate — total spend is understated.",
  could_not_costs: "Could not load costs (unavailable): {msg}",
  tester_specify: "Specify a target model, combo, or alias",
  tester_prompt_required: "Enter a prompt first",
  tester_no_text: "Completed in {ms}ms, but no text content was returned",
  tester_no_text_reasoning: "Completed in {ms}ms, but no text content was returned (reasoning only)",
  tester_no_text_tool: "Completed in {ms}ms, but no text content was returned (tool call only)",
  tester_no_text_reasoning_tool: "Completed in {ms}ms, but no text content was returned (reasoning and tool call only)",
  connecting: "Connecting...",
  tester_key_note: " — the playground needs an inference API key (server.api_keys); enter it in the inference-key field above if it differs from the admin key.",
  failed_in: "Failed in {ms}ms",
  streaming: "Streaming response...",
  upstream_finish_error: "upstream reported finish_reason: error",
  failed_in_msg: "Failed in {ms}ms: {msg}",
  truncated_in: "Truncated in {ms}ms (stream ended without [DONE])",
  completed_in: "Completed in {ms}ms",
  error_msg: "Error: {msg}",
  execution_failed: "Execution failed",
  dim_rpm: "requests/min",
  dim_rpd: "requests/day",
  dim_rpw: "requests/week",
  dim_rpmo: "requests/month",
  dim_tpm: "tokens/min",
  dim_tpd: "tokens/day",
  dim_tpw: "tokens/week",
  dim_tpmo: "tokens/month",
  dim_concurrency: "concurrent",
  unit_requests: "requests",
  unit_tokens: "tokens",
  basis_monthly: "stated monthly limit",
  basis_daily_x30: "stated daily limit × 30 days",
  basis_smaller: "smaller of stated daily × 30 and stated monthly limit",
  estimate_line: "≈ {value} {unit}/month ({basis})",
  stated_limits: "stated limits",
  quota_unknown_badge: "quota unknown",
  quota_unknown_badge_title: "No catalog source stated a free-tier limit",
  endpoint_unknown: "endpoint unknown",
  known_free: "{n} known-free",
  known_paid: "{n} known-paid",
  free_paid_unknown: "{n} free/paid unknown",
  free_models_line: "models: {total} · {stated} with stated quota · {unknown} quota unknown / not stated",
  billing_line: "billing: {value} (operator-declared)",
  duplicate_of: "Duplicate registration of {name} (identical endpoint + stated limits) — counted once in totals.",
  free_quota_unknown: "Free quota unknown — no stated limits in the catalog.",
  stated_line: "Stated: {parts}",
  stated_no_numeric: "Stated: no numeric quota (note only) — quota unknown",
  meta_basis: "basis {value}",
  meta_resets: "resets {value}",
  meta_source: "source {value}",
  stated_identically: "stated identically for {n} model(s){names} — shown once, never multiplied (sharing per account vs per model is not stated)",
  monthly_estimate: "Monthly estimate: {parts}",
  monthly_estimate_unknown: "Monthly estimate unknown — no stated daily or monthly limit.",
  multiple_sets: "Multiple distinct stated limit sets — no provider monthly estimate (sets are not summed; sharing is unknown).",
  no_registered_providers: "No registered providers — free quota unknown.",
  total_requests_known: "Sum of stated-only monthly requests estimate: ≈ {value} requests/month from {counted} provider(s); {without} of {total} providers have no stated monthly requests estimate (unknown, not zero).",
  total_requests_unknown: "Monthly requests total unknown — no provider has a stated daily/monthly requests limit on known-free models ({without} of {total} providers without a stated estimate).",
  total_tokens_known: "Sum of stated-only monthly tokens estimate: ≈ {value} tokens/month from {counted} provider(s); {without} of {total} providers have no stated monthly tokens estimate (unknown, not zero).",
  total_tokens_unknown: "Monthly tokens total unknown — no provider has a stated daily/monthly tokens limit on known-free models ({without} of {total} providers without a stated estimate).",
  providers_stated_line: "Providers with stated quota: {stated} · quota unknown / not stated: {unknown}",
  duplicates_counted_once: " · duplicate registrations counted once: {names}",
  could_not_free_tiers: "Could not load free tiers (unavailable): {msg}",
  one_time_credit_line: "One-time credit — {n} tokens, not recurring",
  one_time_credit_unknown: "One-time credit — grant size not stated, not recurring",
  one_time_credit_badge: "one-time credit",
  one_time_credit_excluded: "Finite grant only: not counted in monthly estimates or headline totals, and never treated as daily-free.",
  offer_note_line: "Note: {note}",
  offer_claim_link: "Claim / provider page",
  offer_requires_card: "card required",
  offer_requires_deposit: "deposit required",
  free_tier_offer_line: "Free tier (recurring stated limits)",
  card_or_deposit_offer_line: "Card or deposit required",
  unknown_offer_line: "Offer not recognized — not treated as recurring free",
  catalog_offers_title: "One-time credit in the catalog (not registered)",
  catalog_offers_desc: "These catalog providers state a finite one-time credit grant, not daily or recurring free. They have no route here until the operator registers the provider and its credential. A grant size no source stated is shown as not stated, never invented.",
  catalog_offer_unregistered: "Not registered: no route until the operator configures this provider.",
  catalog_offer_models: "models: {names}",
  copy: "Copy",
  copy_request_id: "Copy request ID",
  copy_trace_id: "Copy trace ID",
  trace_id_label: "trace",
  copied: "✓ Copied",
  copy_failed_manual: "Copy failed — select manually",
  no_snippets: "No snippets returned by the server.",
  could_not_connect: "Could not load connection snippets: {msg}",
  cache_read_n: "cache read {n}",
  cache_creation_n: "cache creation {n}",
  cache_subset_title: "Prompt-cache tokens, already included in the prompt total",
  est_badge: "~est",
  est_badge_title: "Estimated, not reported by provider",
  could_not_usage: "Could not load usage (unavailable): {msg}",
};

const I18N_FA = {
  nav_status: "وضعیت",
  nav_connect: "اتصال",
  nav_roles: "نقش‌ها",
  nav_providers: "ارائه‌دهنده‌ها",
  nav_free_tiers: "سهمیه رایگان",
  nav_combos: "ترکیب‌ها",
  nav_aliases: "نام‌های مستعار",
  nav_proxies: "پروکسی و رله",
  nav_costs: "هزینه و تأخیر",
  nav_usage: "مصرف",
  open_auth_badge: "باز است — بخش مدیریت هم",
  open_auth_title: "هیچ کلیدی برای کاربر یا مدیر لازم نیست. این را فقط روی لوکال‌هاست یا یک شبکه مطمئن نگه دارید، یا server.api_keys / server.admin_keys را تنظیم کنید.",
  admin_key_placeholder: "کلید API مدیر",
  unlock: "باز کن",
  lock: "قفل کن",
  change_key: "تغییر کلید",
  lang_toggle_label: "تغییر زبان",
  theme_toggle_title: "تغییر حالت روشن / تیره",
  theme_toggle_label: "تغییر پوسته",
  refresh: "⟳ تازه‌سازی",
  refresh_metrics_title: "تازه‌سازی آمار",
  refresh_snippets_title: "تازه‌سازی قطعه‌کدها",
  refresh_limits_title: "تازه‌سازی محدودیت‌های اعلام‌شده",
  loading: "در حال بارگذاری…",
  loading_cap: "در حال بارگذاری…",
  status_title: "وضعیت سیستم",
  stat_total_requests: "کل درخواست‌ها",
  stat_succeeded: "موفق",
  stat_failed: "ناموفق",
  stat_client_auth: "احراز هویت کاربر",
  cost_latency_card: "هزینه دلاری و تأخیر (p50/p95/p99)",
  circuits_loading: "مدارها: در حال بارگذاری…",
  stat_total_spend: "کل هزینه",
  stat_avg_latency: "میانگین تأخیر",
  stat_percentiles: "تأخیر p50 / p95 / p99",
  stat_avg_ttft: "میانگین TTFT (اولین توکن)",
  stat_avg_throughput: "میانگین سرعت تولید",
  samples_n: "{n} نمونه",
  token_accounting: "حساب توکن‌ها (زنده)",
  recorded_tokens: "توکن‌های ثبت‌شده (شامل برآوردها و کش)",
  prompt_label: "پرامپت:",
  completion_label: "پاسخ:",
  prompt_cache_label: "کش پرامپت (از پرامپت): خوانده‌شده",
  cache_created_label: "ساخته‌شده",
  estimated_tokens: "توکن‌های برآوردی روتر",
  estimated_rows_label: "درخواست‌های دارای ~برآورد:",
  estimated_hint: "ردیف‌های برآوردی در مجموع ثبت‌شده آمده‌اند؛ ارائه‌دهنده آن‌ها را گزارش نکرده است.",
  cache_card: "کش پرامپت و استریم (LRU)",
  cache_hit_rate: "نرخ برخورد کش",
  cached_count: "پرامپت و استریم کش‌شده",
  memory_used: "حافظه مصرفی",
  guardrails_card: "گاردریل (داده حساس و تزریق پرامپت)",
  guardrails_on: "روشن",
  guardrails_off: "خاموش",
  guardrails_actions: "عمل داده حساس: {pii} · عمل تزریق: {injection}",
  guardrails_scanned: "درخواست‌های اسکن‌شده",
  guardrails_with_matches: "دارای مورد پیدا‌شده",
  guardrails_blocked: "مسدودشده در خود روتر",
  guardrails_redacted: "موردهای پنهان‌شده",
  guardrails_kinds: "ایمیل {email} · تلفن {phone} · کارت {card} · کلید API {api} · IBAN {iban} · تزریق {injection}",
  guardrails_hint: "اسکن اختیاری متن درخواست‌های خروجی. خاموش است مگر اینکه [guardrails] در تنظیمات فعال شود یا درخواست هدر x-vibe-guardrails: on بفرستد. فقط شمارش و نوع نشان داده می‌شود — مقدار پیدا‌شده هرگز نشان داده یا ثبت نمی‌شود.",
  data_policy_card: "سیاست داده (اعلام‌شده توسط اپراتور)",
  data_policy_unrestricted: "الزامی نیست — بدون محدودیت",
  data_policy_req_no_train: "بدون آموزش روی داده",
  data_policy_req_retention_zero: "نگهداری صفر (ZDR)",
  data_policy_req_retention: "نگهداری حداکثر {retention}",
  data_policy_req_regions: "منطقه‌ها: {regions}",
  data_policy_retention_zero: "صفر",
  data_policy_retention_safety_only: "فقط برای بررسی ایمنی",
  data_policy_retention_retained: "نگهداری می‌شود",
  data_policy_retention_days: "نگهداری می‌شود، {days} روز",
  data_policy_detail_unrestricted: "هیچ الزامی از طرف اپراتور تنظیم نشده است ([strategy.data_policy] وجود ندارد): هر ارائه‌دهنده‌ای می‌تواند پاسخ بدهد، چه اعلام کرده باشد چه نه. این نبودِ محدودیت است، نه تضمین حریم خصوصی — واجد شرایط بودن سنجیده نمی‌شود، برای همین آن شمارش‌ها — نشان داده می‌شوند.",
  data_policy_detail_requirement: "الزام اپراتور از [strategy.data_policy]: {requirement}. ارائه‌دهنده‌ای که این الزام را برآورده نکند — از جمله آنکه اعلامش نامعلوم است — هرگز پاسخ نمی‌دهد.",
  data_policy_declared: "ارائه‌دهنده‌های اعلام‌شده",
  data_policy_unknown_count: "ارائه‌دهنده‌های نامعلوم",
  data_policy_eligible: "واجد شرایط طبق الزام",
  data_policy_ineligible: "فاقد شرایط طبق الزام",
  data_policy_hint: "اعلام‌ها را اپراتور اعلام کرده و راستی‌آزمایی نشده‌اند — روتر همان چیزی را اجرا می‌کند که اپراتور نوشته و نمی‌تواند بررسی کند بالادست واقعاً چه می‌کند. هدر x-vibe-data-policy در هر درخواست (no-train، zdr) فقط می‌تواند الزام اپراتور را سخت‌تر کند، هرگز شل‌تر نمی‌کند. نامعلوم یعنی اعلام‌نشده، هرگز به معنای بدون آموزش یا بدون محدودیت نیست.",
  data_policy_badge_declared: "اعلام‌شده (اپراتور)",
  data_policy_badge_eligible: "واجد شرایط",
  data_policy_badge_ineligible: "فاقد شرایط",
  data_policy_no_declaration: "اعلامی نیست — آموزش روی داده، نگهداری و منطقه‌ها نامعلوم / اعلام‌نشده‌اند. نامعلوم هرگز به معنای بدون آموزش، نگهداری صفر یا بدون محدودیت خوانده نمی‌شود.",
  data_policy_training_no: "آموزش روی داده: اعلام شده که آموزش نمی‌دهد",
  data_policy_training_yes: "آموزش روی داده: اعلام شده که روی داده درخواست آموزش می‌دهد",
  data_policy_training_unknown: "آموزش روی داده: نامعلوم / اعلام‌نشده",
  data_policy_retention_line: "نگهداری داده: {retention}",
  data_policy_regions_line: "منطقه‌های پردازش: {regions}",
  data_policy_regions_unknown: "منطقه‌های پردازش: نامعلوم / اعلام‌نشده",
  data_policy_declared_by: "اعلام‌کننده: {by}",
  data_policy_declared_by_operator: "اپراتور",
  data_policy_source: "منبع: {source}",
  data_policy_as_of: "تاریخ بررسی: {date}",
  data_policy_provenance_note: "این منشأ اعلام است، نه اثبات",
  data_policy_no_providers: "ارائه‌دهنده‌ای ثبت نشده است — چیزی اعلام نشده و چیزی برای سنجیدن نیست.",
  quota_health_title: "سهمیه و سلامت ارائه‌دهنده‌ها",
  quota_basis: "سهمیه، کمترین مقدار باقی‌مانده‌ای است که هر یک از مدل‌های ارائه‌دهنده گزارش کرده — ارقام گزارش‌شده هرگز بین مدل‌ها یا کلیدها با هم جمع نمی‌شوند و نبودن هدر یعنی نامعلوم، نه صفر. موفقیت اندازه‌گیری‌شده بر اساس نتایج ثبت‌شده ۲۴ ساعت گذشته است؛ RPM تنظیم‌شده سقف خود روتر است و از سهمیه ارائه‌دهنده جداست.",
  roles_preview_title: "نقش‌های فعال ارکستراسیون",
  full_view: "مشاهده کامل ←",
  connect_title: "اتصال یک ابزار",
  connect_desc_before: "قطعه‌کدهای آماده اتصال به این روتر، ساخته‌شده توسط سرور (همان متنی که دستور",
  connect_desc_after: " می‌دهد). کلیدها فقط با نام متغیر محیطی یا جای‌نگهدار آمده‌اند — خود کلید هرگز نشان داده نمی‌شود.",
  assignment_title: "تخصیص نقش‌های Vibe Assembly",
  assignment_desc_before: "تخصیص زنده‌ای که روی",
  assignment_desc_after: " ارائه می‌شود. تیکت‌های ارکستراسیون را به مدل‌های تخصیص‌یافته وصل می‌کند؛ هر نقش تا وقتی درخواست موفقی واقعاً روی مسیرش دیده نشده باشد «آماده (تست‌نشده)» خوانده می‌شود.",
  providers_title: "ارائه‌دهنده‌ها",
  th_provider_id: "شناسه ارائه‌دهنده",
  th_base_url: "آدرس پایه",
  th_models: "مدل‌ها",
  th_origin: "منشأ",
  th_health_circuit: "سلامت و مدار",
  onboard_title: "هنوز ارائه‌دهنده‌ای نیست — یک مسیر تا اولین مدل انتخاب کنید",
  onboard_intro: "تا وقتی دست‌کم یک ارائه‌دهنده ثبت نشده باشد، هیچ درخواستی پاسخ نمی‌گیرد. سریع‌ترین مسیرها، به ترتیب:",
  onboard_step_catalog: "کاتالوگ رایگان (برای نقاط بدون کلید، کلید لازم نیست): مقدار server.remote_catalog_url را روی کاتالوگ Vibe Radar بگذارید (قطعه‌کد پایین)، روتر را دوباره راه بیندازید و بعد ترکیب daily-free را صدا بزنید (نام مستعار: free). محدودیت‌های اعلام‌شده رایگان اعمال می‌شوند — رایگان هرگز نامحدود نیست و ارائه‌دهنده‌های رایگان می‌توانند محدود، کوچک یا ناپدید شوند؛ daily-free جایگزینیِ بهترین‌تلاش است، نه تضمین.",
  onboard_step_config: "ارائه‌دهنده خودتان: یک بلوک [[providers]] به vibe-router.toml اضافه کنید و کلید را به صورت ارجاع env: بنویسید (قطعه‌کد پایین)، آن متغیر را export کنید و روتر را دوباره راه بیندازید. شروع سریع README تنظیم کامل یک ارائه‌دهنده را دارد.",
  onboard_step_api: "API زمان اجرا: دستور POST /api/providers بدون ویرایش فایل ارائه‌دهنده اضافه می‌کند (اگر کلید مدیر تنظیم شده باشد لازم است) و در پایگاه داده می‌ماند.",
  onboard_step_demo: "فقط می‌خواهید ببینید؟ از یک کلون مخزن، اسکریپت examples/demo/demo.sh کل داستان جایگزینی خودکار را با ماک‌های لوکال‌هاست اجرا می‌کند — بدون کلید و هیچ چیز از 127.0.0.1 بیرون نمی‌رود.",
  onboard_snippet_label: "تنظیم شروع قابل کپی (در vibe-router.toml ادغام کنید؛ فقط یک جدول [server] نگه دارید):",
  free_tiers_title: "سهمیه رایگان — مقادیر اعلام‌شده",
  free_tiers_desc_before: "سهمیه رایگان مستند، فقط بر اساس محدودیت‌هایی که کاتالوگ اعلام کرده است. بُعدی که هیچ منبعی اعلام نکرده باشد",
  unknown_not_stated: "نامعلوم / اعلام‌نشده",
  free_tiers_desc_after: " است — هرگز نامحدود و هرگز صفر نیست. محدودیت‌های یکسانِ اعلام‌شده برای مدل‌های یک ارائه‌دهنده فقط یک بار نشان داده می‌شوند و هرگز در تعداد مدل‌ها ضرب نمی‌شوند (کاتالوگ نمی‌گوید سهمیه بین حساب مشترک است یا برای هر مدل جداست). برآورد ماهانه فقط از محدودیت روزانه اعلام‌شده (×۳۰ روز) و/یا محدودیت ماهانه اعلام‌شده می‌آید؛ مجموع‌ها فقط برآوردهای مبتنی بر مقادیر اعلام‌شده را جمع می‌زنند و می‌گویند چند ارائه‌دهنده برآورد اعلام‌شده‌ای ندارند. محدودیت‌های اعلام‌شده همان چیزی است که کاتالوگ آخرین بار گفته، نه تضمینی که ارائه‌دهنده هنوز به آن پایبند باشد.",
  combos_title: "ترکیب‌های جایگزین",
  combo_editor_title: "+ ساخت / به‌روزرسانی ترکیب",
  combo_name_label: "نام ترکیب",
  combo_name_placeholder: "مثلاً fast-coder یا VIBE_ROUTER_Sonnet",
  combo_desc_label: "توضیح (اختیاری)",
  combo_desc_placeholder: "مدل اصلی، بعد جایگزین ارزان",
  combo_chain_label: "زنجیره جایگزین (با ویرگول جدا شود؛ قالب",
  close_paren: ")",
  combo_strategy_label: "راهبرد انتخاب",
  combo_strategy_fallback: "جایگزین (ترتیب اعلام‌شده)",
  combo_strategy_round_robin: "چرخشی (گردش بین اعضا)",
  combo_sticky_label: "دسته چسبان (موفقیت برای هر عضو)",
  combo_strategy_badge_rr: "چرخشی ×{n}",
  combo_strategy_badge_fallback: "جایگزین",
  combo_strategy_title_rr: "چرخشی: عضو شروع‌کننده پس از {n} موفقیت پیاپی عوض می‌شود",
  combo_strategy_title_fallback: "جایگزین: ترتیب اعلام‌شده، عضو اول در اولویت است",
  edit_combo: "ویرایش",
  combo_shadow_warning: "این ترکیب در فایل تنظیمات اعلام شده است: ذخیره‌کردن یک ترکیب زمان اجرا می‌سازد که روی ترکیب فایل سایه می‌اندازد (حذف ترکیب زمان اجرا، ترکیب فایل را برمی‌گرداند).",
  combo_sticky_invalid: "دسته چسبان باید عدد صحیح دست‌کم ۱ باشد.",
  route_combo_strategy: "راهبرد {strategy} (چسبان {n})",
  save_combo: "ذخیره ترکیب",
  tester_title: "تست تعاملی مدل / ترکیب",
  tester_target_label: "مدل، ترکیب یا نام مستعار مقصد",
  tester_inference_key_label: "کلید API استنتاج (فقط اگر با کلید مدیر فرق دارد)",
  tester_inference_key_placeholder: "کلید server.api_keys — فقط برای همین نشست نگه داشته می‌شود",
  tester_prompt_label: "پرامپت",
  tester_default_prompt: "بگو «وایب روتر فعال است» در ۵ کلمه.",
  test_request: "ارسال تست",
  aliases_title: "نام‌های مستعار مجازی مدل",
  aliases_desc_before: "هر نام مدلی که کاربر می‌فرستد (مثلاً",
  comma_space: "، ",
  aliases_desc_after: ") را پیش از ارسال، بی‌سروصدا به ترکیب‌ها، زنجیره‌های جایگزین یا مدل‌های مشخص وصل می‌کند.",
  th_virtual_alias: "نام مستعار مجازی",
  th_target: "مقصد",
  th_action: "عملیات",
  no_aliases: "هنوز هیچ نام مستعاری تنظیم نشده است.",
  alias_editor_title: "+ ثبت / به‌روزرسانی نام مستعار مجازی",
  alias_name_label: "نام مستعار",
  alias_name_placeholder: "مثلاً gpt-4o یا claude-3-7-sonnet",
  alias_target_label: "مقصد (ترکیب یا ارائه‌دهنده/مدل)",
  alias_target_placeholder: "مثلاً fast-chain یا groq/llama-3.3-70b-versatile",
  save_alias: "ذخیره نام مستعار",
  proxies_title: "پروکسی‌های هوشمند و رله Cloudflare Worker",
  proxies_desc_before: "با چسبندگی قطعی IP، جابه‌جایی حساب/IP را کمتر می‌کند (تضمینی در برابر مسدودشدن از طرف بالادست نیست):",
  proxies_desc_after: ". هر کلید همیشه از همان نمونه پروکسی رد می‌شود.",
  relay_title: "رله پروکسی معکوس Cloudflare Worker",
  copy_worker_script: "📋 کپی اسکریپت Cloudflare Worker",
  relay_desc: "رله‌ای بدون وابستگی روی لبه شبکه که استریم SSE و مقصدهای سفارشی بالادست را تمیز رد می‌کند، بدون اینکه IP سرور لو برود.",
  th_proxy_id: "شناسه پروکسی",
  th_tier_tag: "برچسب سطح",
  th_url: "آدرس",
  th_status: "وضعیت",
  no_proxies: "هنوز هیچ پروکسی برچسب‌داری ثبت نشده است.",
  proxy_editor_title: "+ ثبت پروکسی برچسب‌دار",
  proxy_url_label: "آدرس پروکسی",
  proxy_tag_label: "برچسب سطح",
  proxy_tag_cf: "cf-worker (لبه Cloudflare Worker)",
  proxy_tag_dc: "datacenter (پروکسی اختصاصی دیتاسنتر)",
  proxy_tag_res: "residential (IP مسکونی با اعتماد بالا)",
  proxy_tag_direct: "direct (خروج مستقیم)",
  proxy_id_label: "شناسه سفارشی (اختیاری)",
  proxy_id_placeholder: "مثلاً cf-edge-01",
  add_proxy: "افزودن پروکسی",
  costs_title: "هزینه دلاری و تأخیر",
  costs_total_spend: "کل هزینه (دلار)",
  costs_p50: "تأخیر p50",
  costs_p95_p99: "تأخیر p95 / p99",
  costs_cache_note: "توکن‌های خواندن/ساختن کش زیرمجموعه توکن‌های پرامپت‌اند و با نرخ کش حساب می‌شوند — توکن اضافه نیستند.",
  daily_usage_title: "مصرف روزانه — ۳۰ روز اخیر (UTC)",
  daily_chart_aria: "نمودار میله‌ای درخواست‌های ثبت‌شده در هر روز UTC",
  daily_empty: "در ۳۰ روز اخیر (UTC) درخواستی ثبت نشده است.",
  daily_note: "فقط ردیف‌های ثبت‌شده، گروه‌بندی‌شده بر اساس روز UTC. میله آخر امروز است (ناتمام، هنوز در حال افزایش)؛ برای اعداد دقیق روی میله نگه دارید.",
  daily_bar_title: "{date}: {requests} درخواست ({succeeded} موفق، {failed} ناموفق)، {tokens} توکن، هزینه {cost}",
  daily_unpriced_note: "{n} ردیف بدون قیمت در این بازه — هزینه روزانه کف است، نه دقیق.",
  daily_max_label: "اوج {n} درخواست در روز",
  could_not_daily: "مصرف روزانه بارگذاری نشد (در دسترس نیست): {msg}",
  spend_by_provider: "هزینه به تفکیک ارائه‌دهنده",
  spend_by_model: "هزینه به تفکیک مدل",
  spend_by_tag: "هزینه به تفکیک برچسب",
  th_tag: "برچسب",
  th_requests: "درخواست‌ها",
  th_succeeded: "موفق",
  th_failed: "ناموفق",
  th_total_tokens: "کل توکن",
  untagged_label: "(بدون برچسب)",
  unattributed_label: "(بدون انتساب)",
  tags_label: "برچسب‌ها",
  tag_overlap_note: "برچسب‌ها را خود کلاینت اعلام می‌کند و هویت نیستند. هزینه یک درخواست چندبرچسبی به‌طور کامل زیر هر برچسب شمرده می‌شود، پس ردیف‌های برچسب هم‌پوشانی دارند و جمعشان از مجموع بیشتر است؛ این جدول تقسیم مجموع نیست. هزینه‌ای که ردیف بدون قیمت دارد، کف است.",
  tag_retention_note: "تاریخچه فشرده‌شده نگهداری وجود دارد؛ ارقام برچسب فقط ردیف‌های خام نگه‌داشته‌شده را پوشش می‌دهند و نسبت‌دهی کل تاریخچه را کمتر از واقع نشان می‌دهند.",
  th_provider: "ارائه‌دهنده",
  th_model: "مدل",
  th_successful_requests: "درخواست‌های موفق",
  th_prompt_tokens: "توکن پرامپت",
  th_cache_read_tokens: "توکن خواندن کش",
  th_cache_creation_tokens: "توکن ساختن کش",
  th_completion_tokens: "توکن پاسخ",
  th_cost_usd: "هزینه (دلار)",
  usage_title: "گزارش درخواست‌های اخیر",
  usage_newest: "۵۰ درخواست آخر",
  th_time: "زمان",
  th_requested_model: "مدل درخواستی",
  th_served_by: "ارائه‌شده توسط",
  th_tokens_pc: "توکن (پرامپت / پاسخ)",
  th_latency: "تأخیر",
  usage_ttft: "TTFT ‏{n} میلی‌ثانیه",
  no_requests: "هنوز درخواستی ثبت نشده است.",
  failovers_badge: "{n} جایگزینی",
  cached_badge: "کش",
  route_show: "مسیر",
  route_hide: "بستن مسیر",
  route_chain_len: "زنجیره {n}تایی",
  route_combo: "کومبو {name}",
  route_served: "ارائه‌شده {model}",
  route_truncated: "رد مسیر کوتاه شده",
  route_affinity: "چسبندگی نشست {outcome} با {source}",
  route_affinity_from: "ارتقایافته از #{n}",
  route_status: "وضعیت {n}",
  route_sends: "{n} ارسال",
  route_blocked_for: "مسدود {n} میلی‌ثانیه",
  route_cooldown: "سردشدن {n} میلی‌ثانیه",
  route_verdict: "حکم {v}",
  route_not_contacted: "تماس گرفته نشد",
  outcome_served: "ارائه شد",
  outcome_failed: "ناموفق",
  outcome_client_error: "خطای کلاینت",
  outcome_context_overflow: "سرریز زمینه (پنجره بزرگ‌تر بعدی)",
  outcome_blocked_cooldown: "مسدود (سردشدن)",
  outcome_blocked_rate_limited: "مسدود (محدودیت نرخ)",
  outcome_demoted_capability: "تنزل‌یافته (قابلیت)",
  outcome_demoted_context: "تنزل‌یافته (زمینه کوچک)",
  outcome_demoted_modality: "تنزل‌یافته (وجه اثبات‌نشده)",
  outcome_skipped_budget: "ردشده (بودجه)",
  outcome_skipped_capability: "ردشده (قابلیت)",
  outcome_skipped_data_policy: "ردشده (سیاست داده)",
  outcome_skipped_price_ceiling: "ردشده (سقف قیمت)",
  outcome_skipped_provider_preference: "ردشده (ترجیح ارائه‌دهنده)",
  outcome_skipped_require_parameters: "ردشده (پارامترهای لازم پشتیبانی نمی‌شوند)",
  outcome_malformed: "عضو نامعتبر",
  outcome_format_mismatch: "ناسازگاری قالب",
  outcome_budget_blocked: "مسدود با بودجه",
  outcome_not_tried_attempt_cap: "آزموده نشد (سقف تلاش)",
  outcome_not_tried_deadline: "آزموده نشد (مهلت)",
  locked: "قفل است",
  unlocked: "باز شد",
  key_unverified: "کلید ذخیره شد — تأییدنشده",
  auth_required_error: "احراز هویت لازم است — کلید API مدیر را وارد کنید.",
  api_key_required: "کلید API لازم است",
  open: "باز",
  total_recorded: "{n} توکن ثبت‌شده در مجموع",
  n_requests: "{n} درخواست",
  pct_estimated: "{n}٪ برآوردی",
  unpriced_requests: "{n} درخواست بدون قیمت — هزینه کمتر از واقع نشان داده شده",
  cost_unknown_unpriced: "نامعلوم (بدون قیمت)",
  unavailable: "در دسترس نیست",
  costs_unavailable: "هزینه در دسترس نیست",
  circuits_unavailable: "مدارها در دسترس نیستند",
  circuits_no_data: "مدارها: هنوز داده‌ای نیست",
  circuits_open: "{n} مدار باز (OPEN)",
  circuits_half_open: "{n} مدار نیمه‌باز (در حال آزمودن)",
  circuits_degraded: "{n} مدار افت‌کرده (خطاهای اخیر)",
  circuits_unknown: "مدارها: وضعیت نامعلوم",
  circuits_healthy: "مدارها سالم‌اند",
  no_cache_traffic: "هنوز ترافیک کشی نیست",
  cache_hits_misses: "{hits} برخورد / {misses} عدم برخورد",
  status_unavailable_stale: "وضعیت در دسترس نیست (قدیمی)",
  unavailable_stale: "در دسترس نیست (قدیمی)",
  dur_s: "{n} ثانیه",
  dur_m: "{n} دقیقه",
  dur_ms: "{m} دقیقه و {s} ثانیه",
  dur_h: "{n} ساعت",
  dur_hm: "{h} ساعت و {m} دقیقه",
  due: "رسیده",
  daily_budget: "بودجه روزانه",
  budget_unknown: " · سقف {cap} · هزینه نامعلوم — هنوز مجموع کش‌شده‌ای نیست (نه ۰ دلار)",
  budget_spent: " · {spent} از سقف {cap} خرج شده · {remaining} مانده",
  budget_remaining_title: "باقی‌مانده بودجه روزانه",
  budget_resets: "بازنشانی تا {when} دیگر (نیمه‌شب UTC)",
  budget_as_of: "هزینه تا {age} پیش",
  budget_unknown_rows: "+{n} ردیف با هزینه نامعلوم امروز — هزینه کف است، نه دقیق",
  per_api_key: "سقف هر کلید",
  per_key_concurrent: "{n} هم‌زمان",
  per_key_body: "{n} مگابایت بدنه در حال پردازش",
  per_key_rpm: "{n} درخواست/دقیقه",
  per_key_rejected: "{n} رد شده",
  client_deadline: "مهلت مشتری",
  deadline_on: "x-vibe-deadline-ms پذیرفته می‌شود (فقط محدودکننده)",
  deadline_off: "x-vibe-deadline-ms رد می‌شود (strategy.allow_client_deadline خاموش است)",
  deadline_set: "{n} تنظیم شده",
  deadline_clamped: "{n} به بودجه اپراتور محدود شده",
  deadline_exhausted: "{n} تمام شده",
  disabled: "غیرفعال",
  disabled_title: "ذخیره شده ولی سرویس نمی‌دهد",
  circuit_open: "مدار باز",
  no_healthy_keys: "کلید سالمی نیست",
  circuit_half_open: "مدار نیمه‌باز",
  cooling_n: "در حال خنک‌شدن ({n})",
  degraded: "افت‌کرده",
  keys_cooling: "کلیدها در حال خنک‌شدن",
  unknown: "نامعلوم",
  unknown_some_title: "برای بعضی مدل‌ها شاهدی از سلامت نیست",
  unknown_yet_title: "هنوز شاهدی از سلامت نیست",
  healthy: "سالم",
  health_healthy: "سالم",
  health_cooling: "در حال خنک‌شدن",
  health_degraded: "افت‌کرده",
  health_unknown: "نامعلوم",
  health_rate_limited: "محدودشده با نرخ",
  disabled_not_serving: "غیرفعال — سرویس نمی‌دهد · {n} کلید تنظیم شده",
  no_keys: "کلیدی نیست",
  keys_healthy: "کلیدها: {healthy} از {total} سالم",
  next_key_back: "کلید بعدی تا {when} دیگر برمی‌گردد",
  circuit_unknown: "مدار نامعلوم",
  circuit_open_probes: "مدار باز · آزمودن تا {when} دیگر",
  circuit_closed_failures: "مدار بسته · {n} خطای اخیر",
  circuit_state: "مدار: {state}",
  state_open: "باز",
  state_closed: "بسته",
  state_half_open: "نیمه‌باز",
  in_flight: "{n} در جریان",
  models_line: "مدل‌ها: {parts}",
  models_none: "مدل‌ها: هیچ‌کدام اعلام یا ردیابی نشده‌اند",
  reporting_of: "{reporting} از {declared} مدل سهمیه گزارش می‌کنند",
  reporting_passthrough: "{reporting} مدل عبوری سهمیه گزارش می‌کنند · ۰ مدل اعلام‌شده",
  reporting_none: "۰ مدل اعلام‌شده",
  quota_unknown_headers: "سهمیه نامعلوم — هدر محدودیت نرخی دیده نشده · {reporting}",
  quota_bar_title: "{remaining} از {limit} درخواست مانده (کمترین گزارش‌شده)",
  reset_capped: "بازنشانی دست‌کم ۱۰ دقیقه بعد از گزارش (راهنمای ≥۱۰ دقیقه‌ای سقف خورده)",
  reset_unknown: "بازنشانی نامعلوم",
  resets_in: "بازنشانی تا {when} دیگر",
  lowest_reported: "کمترین گزارش‌شده: {model} · {remaining}{of_limit} درخواست مانده · {reset} · گزارش‌شده در {age} پیش · {reporting}",
  of_limit: " از {limit}",
  router_cap: "سقف روتر (RPM تنظیم‌شده): {parts}",
  rpm_used_left: "{model} ‏{used}/{limit} مصرف‌شده · {left} مانده{reset}",
  rpm_reset: " · بازنشانی تا {when} دیگر",
  more_n: "+{n} مورد دیگر",
  measured_unavailable: "اندازه‌گیری در دسترس نیست — خطای ذخیره‌سازی (نه ترافیک صفر)",
  measured_none: "در ۲۴ ساعت گذشته ترافیک اندازه‌گیری‌شده‌ای نیست — نامعلوم",
  measured_line: "اندازه‌گیری ۲۴ ساعته: {rate}٪ موفقیت · {samples} نمونه{extra}",
  p50_unknown: " · p50 نامعلوم (موفقیتی نیست)",
  measured_speed_line: "سرعت ۲۴ ساعته: {parts}",
  measured_speed_none: "سرعت ۲۴ ساعته: TTFT / تولید نامعلوم — هنوز نمونه‌ای نیست",
  n_providers: "{n} ارائه‌دهنده",
  ready_untested: "آماده (تست‌نشده)",
  ready_unverified: "آماده (تأییدنشده)",
  rate_limited: "محدودشده با نرخ",
  status_ready: "آماده",
  status_cooling: "در حال خنک‌شدن",
  status_unavailable: "در دسترس نیست",
  untested_title: "هنوز درخواست موفقی روی این مسیر دیده نشده است",
  untested_member_title: "موفقیتی دیده شده، اما نه روی عضوی که اکنون آماده است — مسیری که الان پاسخ می‌دهد تست‌نشده است",
  no_model_assigned: "(مدلی تخصیص نیافته)",
  ctx_default: "{n} زمینه (پیش‌فرض)",
  ctx_plain: "{n} زمینه",
  ctx_default_title: "عدد پیش‌فرض است — پنجره زمینه واقعی مدل نامعلوم است",
  ticket_n: "تیکت {n}",
  assignment_refreshed: "تخصیص تازه شد: {when}",
  catalog_replay_pending_cap: "بازپخش کاتالوگ در انتظار است",
  catalog_replay_pending_title: "اسنپ‌شات ذخیره‌شده کاتالوگ هنوز بازپخش نشده است، پس مدل‌های کاتالوگ و ارقام سطح/کیفیت آن‌ها ممکن است هنوز نباشند — این تخصیص‌ها نهایی نیستند",
  offline_fallback: "جایگزین آفلاین پیشنهاد می‌شود",
  online_ready: "آنلاین و آماده",
  ready_untested_cap: "آماده (تست‌نشده)",
  ready_untested_title: "هر نقش مدل تخصیص‌یافته دارد، اما هنوز درخواست موفقی روی مسیر هیچ نقشی دیده نشده است",
  roles_not_ready: "همه نقش‌ها آماده نیستند",
  unavailable_stale_cap: "در دسترس نیست (قدیمی)",
  page_stale_banner: "اتصال قطع شد — این صفحه ممکن است قدیمی باشد (آخرین به‌روزرسانی موفق وضعیت {when})",
  page_stale_banner_never: "اتصال قطع شد — این صفحه ممکن است قدیمی باشد (هنوز به‌روزرسانی موفق وضعیتی نبوده است)",
  page_updated_status: "به‌روزرسانی {when} · وضعیت هر 5 ثانیه خودکار تازه می‌شود",
  page_opened_static: "باز شده در {when} · این صفحه هنگام باز شدن دوباره تازه می‌شود (وضعیت خودکار تازه می‌شود)",
  assignment_refresh_failed: "تازه‌سازی تخصیص ناموفق بود — تخصیص‌ها در دسترس نیستند",
  could_not_assignments: "تخصیص‌ها بارگذاری نشدند: {msg}",
  roles_unavailable_stale: "نقش‌ها در دسترس نیستند (قدیمی): {msg}",
  roles_locked: "نقش‌ها قفل‌اند: {msg}",
  status_title_word: "وضعیت: {word}",
  status_title_reason: "وضعیت: {word} — آخرین خطای بالادستی HTTP {status}",
  passthrough_all: "(عبور همه)",
  passthrough_badge: "+ عبور",
  passthrough_title: "عبور: مدل‌های اعلام‌نشده هم به این ارائه‌دهنده فرستاده می‌شوند",
  no_models_declared: "(مدلی اعلام نشده)",
  origin_file: "فایل",
  origin_runtime: "زمان اجرا",
  no_key: "بدون کلید",
  keys_fraction: "{healthy} از {total} کلید",
  keys_fraction_title: "کلیدهای سالم / کل کلیدها",
  not_serving: "سرویس نمی‌دهد",
  provider_disabled_title: "ارائه‌دهنده غیرفعال است",
  circuit_open_title: "مدار باز است (خطای 5xx آن را قطع کرده)",
  circuit_half_open_title: "مدار نیمه‌باز است (در حال آزمودن)",
  circuit_closed_failures_title: "مدار بسته است اما تازه‌ترین نتایج خطا هستند (زیر آستانه قطع) — افت‌کرده است، نه سالم",
  circuit_closed: "مدار بسته",
  circuit_closed_title: "مدار بسته است (خطای اخیری نیست)",
  no_health_data_title: "داده سلامتی نیست",
  could_not_providers: "ارائه‌دهنده‌ها بارگذاری نشدند (در دسترس نیست): {msg}",
  n_combos: "{n} ترکیب",
  auto_badge: "خودکار",
  auto_title: "ترکیب خودکار ساخته‌شده",
  origin_file_title: "در vibe-router.toml اعلام شده",
  origin_generated: "ساخته‌شده",
  origin_generated_title: "از ارائه‌دهنده‌های هم‌مدل ساخته شده",
  origin_runtime_title: "در زمان اجرا ساخته شده",
  shadows_file: "روی فایل سایه انداخته",
  shadows_file_title: "ترکیب زمان اجرا روی ترکیب هم‌نامِ فایل سایه انداخته؛ حذفش ترکیب فایل را برمی‌گرداند",
  select_test: "انتخاب برای تست",
  delete: "حذف",
  confirm_delete_combo: "ترکیب زمان اجرای «{name}» حذف شود؟",
  delete_failed: "حذف ناموفق بود: {msg}",
  could_not_combos: "ترکیب‌ها بارگذاری نشدند (در دسترس نیست): {msg}",
  combo_required: "نام و دست‌کم یک مدل لازم است.",
  saved: "ذخیره شد!",
  save_failed: "ذخیره ناموفق بود: {msg}",
  n_aliases: "{n} نام مستعار",
  confirm_delete_alias: "نام مستعار «{name}» حذف شود؟",
  could_not_aliases: "نام‌های مستعار بارگذاری نشدند (در دسترس نیست): {msg}",
  alias_required: "نام مستعار و مقصد لازم است.",
  alias_saved: "نام مستعار ذخیره شد!",
  n_proxies: "{n} پروکسی",
  active: "فعال",
  confirm_remove_proxy: "پروکسی «{name}» حذف شود؟",
  could_not_proxies: "پروکسی‌ها بارگذاری نشدند (در دسترس نیست): {msg}",
  proxy_url_required: "آدرس پروکسی لازم است.",
  proxy_updated: "پروکسی به‌روز شد!",
  proxy_unchanged: "پروکسی از قبل هست (بدون تغییر).",
  proxy_added: "پروکسی اضافه شد!",
  add_failed: "افزودن ناموفق بود: {msg}",
  server_returned: "سرور {status} برگرداند",
  copied_clipboard: "✓ در کلیپ‌بورد کپی شد!",
  copy_script_failed: "اسکریپت کپی نشد: {msg}. ‏/api/relay/worker.js را در مرورگر باز کنید.",
  unpriced_warning: "هشدار: {n} درخواست بدون نرخ قیمت اعلام‌شده سرویس گرفته‌اند — کل هزینه کمتر از واقع نشان داده شده است.",
  could_not_costs: "هزینه‌ها بارگذاری نشدند (در دسترس نیست): {msg}",
  tester_specify: "یک مدل، ترکیب یا نام مستعار مقصد مشخص کنید",
  tester_prompt_required: "اول یک پرامپت وارد کنید",
  tester_no_text: "در {ms} میلی‌ثانیه کامل شد، اما هیچ متن پاسخی برگردانده نشد",
  tester_no_text_reasoning: "در {ms} میلی‌ثانیه کامل شد، اما هیچ متن پاسخی برگردانده نشد (فقط استدلال)",
  tester_no_text_tool: "در {ms} میلی‌ثانیه کامل شد، اما هیچ متن پاسخی برگردانده نشد (فقط فراخوانی ابزار)",
  tester_no_text_reasoning_tool: "در {ms} میلی‌ثانیه کامل شد، اما هیچ متن پاسخی برگردانده نشد (فقط استدلال و فراخوانی ابزار)",
  connecting: "در حال اتصال...",
  tester_key_note: " — تست به کلید API استنتاج نیاز دارد (server.api_keys)؛ اگر با کلید مدیر فرق دارد، آن را در فیلد کلید استنتاج بالا وارد کنید.",
  failed_in: "در {ms} میلی‌ثانیه ناموفق بود",
  streaming: "در حال دریافت پاسخ...",
  upstream_finish_error: "بالادست finish_reason: error گزارش کرد",
  failed_in_msg: "در {ms} میلی‌ثانیه ناموفق بود: {msg}",
  truncated_in: "در {ms} میلی‌ثانیه بریده شد (استریم بدون [DONE] تمام شد)",
  completed_in: "در {ms} میلی‌ثانیه کامل شد",
  error_msg: "خطا: {msg}",
  execution_failed: "اجرا ناموفق بود",
  dim_rpm: "درخواست/دقیقه",
  dim_rpd: "درخواست/روز",
  dim_rpw: "درخواست/هفته",
  dim_rpmo: "درخواست/ماه",
  dim_tpm: "توکن/دقیقه",
  dim_tpd: "توکن/روز",
  dim_tpw: "توکن/هفته",
  dim_tpmo: "توکن/ماه",
  dim_concurrency: "هم‌زمان",
  unit_requests: "درخواست",
  unit_tokens: "توکن",
  basis_monthly: "محدودیت ماهانه اعلام‌شده",
  basis_daily_x30: "محدودیت روزانه اعلام‌شده × ۳۰ روز",
  basis_smaller: "کمترِ محدودیت روزانه اعلام‌شده × ۳۰ و محدودیت ماهانه اعلام‌شده",
  estimate_line: "≈ {value} {unit} در ماه ({basis})",
  stated_limits: "محدودیت اعلام‌شده دارد",
  quota_unknown_badge: "سهمیه نامعلوم",
  quota_unknown_badge_title: "هیچ منبع کاتالوگی محدودیت سهمیه رایگانی اعلام نکرده است",
  endpoint_unknown: "نقطه پایانی نامعلوم",
  known_free: "{n} رایگانِ معلوم",
  known_paid: "{n} پولیِ معلوم",
  free_paid_unknown: "{n} رایگان/پولی نامعلوم",
  free_models_line: "مدل‌ها: {total} · {stated} با سهمیه اعلام‌شده · {unknown} سهمیه نامعلوم / اعلام‌نشده",
  billing_line: "صورتحساب: {value} (اعلام‌شده توسط اپراتور)",
  duplicate_of: "ثبت تکراریِ {name} است (نقطه پایانی و محدودیت‌های اعلام‌شده یکسان) — در مجموع‌ها یک بار حساب می‌شود.",
  free_quota_unknown: "سهمیه رایگان نامعلوم است — محدودیت اعلام‌شده‌ای در کاتالوگ نیست.",
  stated_line: "اعلام‌شده: {parts}",
  stated_no_numeric: "اعلام‌شده: سهمیه عددی نیست (فقط یادداشت) — سهمیه نامعلوم",
  meta_basis: "مبنا {value}",
  meta_resets: "بازنشانی {value}",
  meta_source: "منبع {value}",
  stated_identically: "برای {n} مدل یکسان اعلام شده{names} — فقط یک بار نشان داده می‌شود و هرگز ضرب نمی‌شود (مشترک‌بودن بین حساب یا جدا بودن برای هر مدل اعلام نشده است)",
  monthly_estimate: "برآورد ماهانه: {parts}",
  monthly_estimate_unknown: "برآورد ماهانه نامعلوم است — محدودیت روزانه یا ماهانه اعلام‌شده‌ای نیست.",
  multiple_sets: "چند مجموعه محدودیت اعلام‌شده متفاوت هست — برآورد ماهانه‌ای برای ارائه‌دهنده نیست (مجموعه‌ها با هم جمع نمی‌شوند؛ مشترک‌بودن نامعلوم است).",
  no_registered_providers: "ارائه‌دهنده ثبت‌شده‌ای نیست — سهمیه رایگان نامعلوم است.",
  total_requests_known: "مجموع برآورد ماهانه درخواست‌ها فقط از مقادیر اعلام‌شده: ≈ {value} درخواست در ماه از {counted} ارائه‌دهنده؛ {without} از {total} ارائه‌دهنده برآورد ماهانه درخواستِ اعلام‌شده ندارند (نامعلوم، نه صفر).",
  total_requests_unknown: "مجموع ماهانه درخواست‌ها نامعلوم است — هیچ ارائه‌دهنده‌ای روی مدل‌های رایگانِ معلوم محدودیت روزانه/ماهانه درخواستِ اعلام‌شده ندارد ({without} از {total} ارائه‌دهنده بدون برآورد اعلام‌شده).",
  total_tokens_known: "مجموع برآورد ماهانه توکن‌ها فقط از مقادیر اعلام‌شده: ≈ {value} توکن در ماه از {counted} ارائه‌دهنده؛ {without} از {total} ارائه‌دهنده برآورد ماهانه توکنِ اعلام‌شده ندارند (نامعلوم، نه صفر).",
  total_tokens_unknown: "مجموع ماهانه توکن‌ها نامعلوم است — هیچ ارائه‌دهنده‌ای روی مدل‌های رایگانِ معلوم محدودیت روزانه/ماهانه توکنِ اعلام‌شده ندارد ({without} از {total} ارائه‌دهنده بدون برآورد اعلام‌شده).",
  providers_stated_line: "ارائه‌دهنده‌های دارای سهمیه اعلام‌شده: {stated} · سهمیه نامعلوم / اعلام‌نشده: {unknown}",
  duplicates_counted_once: " · ثبت‌های تکراری یک بار حساب شده‌اند: {names}",
  could_not_free_tiers: "سهمیه‌های رایگان بارگذاری نشدند (در دسترس نیست): {msg}",
  one_time_credit_line: "اعتبار یک‌باره — {n} توکن، تکرارشونده نیست",
  one_time_credit_unknown: "اعتبار یک‌باره — اندازه اعتبار اعلام نشده است، تکرارشونده نیست",
  one_time_credit_badge: "اعتبار یک‌باره",
  one_time_credit_excluded: "فقط یک اعتبار محدود است: در برآورد ماهانه یا مجموع‌های اصلی حساب نمی‌شود و هرگز سهمیه روزانه رایگان به حساب نمی‌آید.",
  offer_note_line: "یادداشت: {note}",
  offer_claim_link: "صفحه دریافت / ارائه‌دهنده",
  offer_requires_card: "کارت لازم است",
  offer_requires_deposit: "سپرده لازم است",
  free_tier_offer_line: "سطح رایگان (محدودیت‌های تکرارشونده اعلام‌شده)",
  card_or_deposit_offer_line: "کارت یا سپرده لازم است",
  unknown_offer_line: "پیشنهاد شناخته‌شده نیست — رایگانِ تکرارشونده به حساب نمی‌آید",
  catalog_offers_title: "اعتبار یک‌باره در کاتالوگ (ثبت‌نشده)",
  catalog_offers_desc: "این ارائه‌دهنده‌های کاتالوگ یک اعتبار محدود یک‌باره اعلام کرده‌اند، نه سهمیه روزانه یا رایگانِ تکرارشونده. تا وقتی اپراتور ارائه‌دهنده و اعتبارنامه‌اش را ثبت نکند، اینجا مسیری ندارند. اندازه اعتباری که هیچ منبعی اعلام نکرده باشد «اعلام‌نشده» نشان داده می‌شود و هرگز ساخته نمی‌شود.",
  catalog_offer_unregistered: "ثبت‌نشده: تا وقتی اپراتور این ارائه‌دهنده را پیکربندی نکند، مسیری ندارد.",
  catalog_offer_models: "مدل‌ها: {names}",
  copy: "کپی",
  copy_request_id: "کپی شناسه درخواست",
  copy_trace_id: "کپی شناسه ردیابی",
  trace_id_label: "ردیابی",
  copied: "✓ کپی شد",
  copy_failed_manual: "کپی نشد — دستی انتخاب کنید",
  no_snippets: "سرور قطعه‌کدی برنگرداند.",
  could_not_connect: "قطعه‌کدهای اتصال بارگذاری نشدند: {msg}",
  cache_read_n: "خواندن کش {n}",
  cache_creation_n: "ساختن کش {n}",
  cache_subset_title: "توکن‌های کش پرامپت، از قبل در مجموع پرامپت آمده‌اند",
  est_badge: "~برآورد",
  est_badge_title: "برآوردی است، ارائه‌دهنده گزارش نکرده",
  could_not_usage: "مصرف بارگذاری نشد (در دسترس نیست): {msg}",
};

function t(key, vars) {
  const dict = lang === "fa" ? I18N_FA : I18N_EN;
  let s = dict[key] ?? I18N_EN[key];
  if (s == null) {
    // Never render the key name as if it were UI text.
    console.error("missing i18n key:", key);
    return "";
  }
  if (vars) {
    for (const [name, value] of Object.entries(vars)) {
      let text = String(value);
      // Pure numbers render in Persian digits in fa; values
      // carrying ids/URLs/units stay exactly as served.
      if (lang === "fa" && /^[0-9][0-9.,]*$/.test(text)) {
        text = text
          .replace(/[0-9]/g, (d) => "۰۱۲۳۴۵۶۷۸۹"[Number(d)])
          .replace(".", "٫");
      }
      s = s.split("{" + name + "}").join(text);
    }
  }
  return s;
}

// Bidi-isolate a server-provided id/URL inside a translated
// sentence so it cannot reorder the surrounding text in RTL.
function ltr(value) {
  return "\u2066" + String(value) + "\u2069";
}

function healthWord(word) {
  switch (word) {
    case "healthy": return t("health_healthy");
    case "cooling": return t("health_cooling");
    case "degraded": return t("health_degraded");
    case "rate_limited": return t("health_rate_limited");
    default: return t("health_unknown");
  }
}

function circuitStateWord(state) {
  switch (state) {
    case "open": return t("state_open");
    case "closed": return t("state_closed");
    case "half-open": return t("state_half_open");
    default: return ltr(state);
  }
}

function applyStaticI18n() {
  document.querySelectorAll("[data-i18n]").forEach((node) => {
    node.textContent = t(node.dataset.i18n);
  });
  document.querySelectorAll("[data-i18n-title]").forEach((node) => {
    node.title = t(node.dataset.i18nTitle);
  });
  document.querySelectorAll("[data-i18n-placeholder]").forEach((node) => {
    node.placeholder = t(node.dataset.i18nPlaceholder);
  });
  document.querySelectorAll("[data-i18n-aria-label]").forEach((node) => {
    node.setAttribute("aria-label", t(node.dataset.i18nAriaLabel));
  });
  // Input values that are localized defaults (the tester
  // prompt, wave 85 batch B: it stayed English in fa).
  // Only the untouched default follows the language: once
  // the user edits the field, a language switch must not
  // overwrite their text.
  document.querySelectorAll("[data-i18n-value]").forEach((node) => {
    if (!node.dataset.i18nValueWired) {
      node.dataset.i18nValueWired = "1";
      node.addEventListener("input", () => {
        node.dataset.userEdited = "1";
      });
    }
    if (node.dataset.userEdited !== "1") {
      node.value = t(node.dataset.i18nValue);
    }
  });
  const toggle = $("lang-toggle");
  if (toggle) toggle.textContent = lang === "fa" ? "English" : "فارسی";
}

// Reload the status data plus the current page's data:
// the status poll owns the status page, the current page's
// loader owns the rest; other pages reload when navigated
// to. Shared by language switches and unlocking (wave 79
// batch C: unlock reloaded only status, leaving a locked
// Providers/Combos page errored until re-clicked).
// Page-loader generations (wave 85 batch B): a slow load
// started before unlocking (or before a language switch /
// re-navigation) used to land after the newer load and
// overwrite the unlocked view with the stale locked
// error. Each loader begins a generation and renders
// only while it is still the current one; a superseded
// load drops its result (success and failure alike).
const pageLoadGen = {};
function beginPageLoad(name) {
  pageLoadGen[name] = (pageLoadGen[name] || 0) + 1;
  return pageLoadGen[name];
}
function isCurrentPageLoad(name, gen) {
  return pageLoadGen[name] === gen;
}

function reloadCurrentView() {
  markPageLoaded(currentPage);
  loadStatus(true);
  const loaders = {
    connect: loadConnect,
    assignment: loadAssignment,
    providers: loadProviders,
    "free-tiers": loadFreeTiers,
    combos: loadCombos,
    aliases: loadAliases,
    proxies: loadProxies,
    costs: loadCosts,
    usage: loadUsage,
  };
  if (loaders[currentPage]) loaders[currentPage]();
}

function rerenderForLang() {
  renderPageStaleBanner();
  reloadCurrentView();
  // The key badge is state, not static text: re-apply its label.
  renderKeyUI();
}

function setLang(next, persist) {
  lang = next === "fa" ? "fa" : "en";
  document.documentElement.lang = lang;
  document.documentElement.dir = lang === "fa" ? "rtl" : "ltr";
  if (persist) safeStorageSet("local", LANG_KEY, lang);
  applyStaticI18n();
}

function initLang() {
  const saved = safeStorageGet("local", LANG_KEY);
  const detected = (navigator.language || "").toLowerCase().startsWith("fa")
    ? "fa"
    : "en";
  setLang(saved === "fa" || saved === "en" ? saved : detected, false);
  $("lang-toggle")?.addEventListener("click", () => {
    setLang(lang === "fa" ? "en" : "fa", true);
    rerenderForLang();
  });
}

// ---------------------------------------------------------------- ADMIN KEY

const KEY_STORAGE = "vibe_router_admin_key";
let adminKey = safeStorageGet("session", KEY_STORAGE) || "";
// Playground inference key (wave 78 batch C): with distinct
// server.admin_keys the tester sent the admin key to
// /v1/chat/completions and always 401'd. Session-only like
// the admin key, sent only to the inference endpoint.
const INFERENCE_KEY_STORAGE = "vibe_router_inference_key";

function clearAdminKey() {
  adminKey = "";
  safeStorageRemove("session", KEY_STORAGE);
}

// Lock drops the tester inference key too (wave 86 batch
// C): it used to survive Lock in sessionStorage and in the
// tester input, so "locked" still left a live inference
// credential on the page.
function clearInferenceKey() {
  safeStorageRemove("session", INFERENCE_KEY_STORAGE);
  const input = $("test-inference-key");
  if (input) input.value = "";
}

// Key-badge state (wave 83 batch C): a saved key used to
// read "Unlocked" immediately, before any request proved
// it — a wrong key looked exactly like a right one until
// the next poll 401'd. "unverified" until a successful
// authenticated status poll (loadStatus) proves the key;
// "locked" after a 401 or the Lock button; "changing"
// while the bar is open to replace a saved key (the badge
// keeps showing the previous state's verdict, and Escape
// returns to it). A key restored from session storage
// starts unverified for the same reason.
let keyState = adminKey ? "unverified" : "none";
let prevKeyState = "none";

function authHeaders() {
  // X-Vibe-Admin marks a deliberate admin call so bodyless DELETEs pass the
  // server's CSRF check (a cross-site simple request cannot set this header).
  const h = { "X-Vibe-Admin": "1" };
  if (adminKey) h.Authorization = "Bearer " + adminKey;
  return h;
}

function renderKeyUI() {
  const bar = $("api-key-bar");
  const status = $("api-key-status");
  const actions = $("api-key-actions");
  if (!bar || !status) return;
  bar.hidden = !(keyState === "locked" || keyState === "changing");
  const shown = keyState === "changing" ? prevKeyState : keyState;
  if (shown === "locked") {
    status.hidden = false;
    status.textContent = t("locked");
    status.className = "badge err";
  } else if (shown === "verified") {
    status.hidden = false;
    status.textContent = t("unlocked");
    status.className = "badge ok";
  } else if (shown === "unverified") {
    status.hidden = false;
    status.textContent = t("key_unverified");
    status.className = "badge warn";
  } else {
    status.hidden = true;
  }
  // Lock / change-key are reachable whenever a key is
  // saved (wave 83 batch C: previously the only way to
  // drop or replace it was closing the tab). While the
  // change bar is open, Lock stays as the destructive
  // exit and Change hides (the bar is already open).
  if (actions) {
    actions.hidden = !adminKey;
    const change = $("api-key-change");
    if (change) change.hidden = keyState === "changing";
  }
  syncComboEditorLock();
}

// Locked first touch (wave 149 batch C): data that
// never loaded because the dashboard is locked is
// locked, not stale — the wave-93 rule for the stale
// banner, applied to every badge. Only a failure
// while unlocked (or unverified) may read stale.
function staleOrLockedLabel() {
  return keyState === "locked" ? t("locked") : t("unavailable_stale");
}
function staleOrLockedStatusLabel() {
  return keyState === "locked" ? t("locked") : t("status_unavailable_stale");
}
function staleOrLockedCapLabel() {
  return keyState === "locked" ? t("locked") : t("unavailable_stale_cap");
}

// Locked dashboard (wave 100 batch C): the combo editor
// stayed live while locked, inviting edits that could
// only 401. Disable its inputs/save while locked; the
// tester keeps its own inference-key path. Wave 149
// batch C: the alias/proxy editors had the same hole.
function syncComboEditorLock() {
  const locked = keyState === "locked";
  for (const id of [
    "combo-name",
    "combo-desc",
    "combo-models",
    "combo-strategy",
    "combo-save",
    "alias-name",
    "alias-target",
    "alias-save",
    "proxy-url",
    "proxy-tag",
    "proxy-id",
    "proxy-save",
  ]) {
    const node = $(id);
    if (node) node.disabled = locked;
  }
  if (!locked && typeof syncComboStrategyControls === "function") {
    syncComboStrategyControls();
  }
}

function initKeyUI() {
  renderKeyUI();
  $("api-key-save")?.addEventListener("click", () => {
    adminKey = $("api-key-input").value.trim();
    $("api-key-input").value = "";
    if (adminKey) {
      safeStorageSet("session", KEY_STORAGE, adminKey);
      // Saved, not proven: "Unlocked" waits for the poll.
      keyState = "unverified";
    } else {
      safeStorageRemove("session", KEY_STORAGE);
      keyState = "locked";
    }
    renderKeyUI();
    reloadCurrentView();
  });
  $("api-key-lock")?.addEventListener("click", () => {
    // Lock clears the session key outright; the reload
    // then surfaces the locked state instead of leaving
    // unlocked data standing as current. The tester
    // inference key goes with it (wave 86 batch C).
    clearAdminKey();
    clearInferenceKey();
    keyState = "locked";
    $("api-key-input").value = "";
    renderKeyUI();
    reloadCurrentView();
  });
  $("api-key-change")?.addEventListener("click", () => {
    prevKeyState = keyState === "changing" ? prevKeyState : keyState;
    keyState = "changing";
    renderKeyUI();
    $("api-key-input")?.focus();
  });
  $("api-key-input")?.addEventListener("keydown", (e) => {
    if (e.key === "Enter") $("api-key-save").click();
    if (e.key === "Escape" && keyState === "changing") {
      keyState = prevKeyState;
      $("api-key-input").value = "";
      renderKeyUI();
    }
  });
  const inferenceKeyInput = $("test-inference-key");
  if (inferenceKeyInput) {
    inferenceKeyInput.value = safeStorageGet("session", INFERENCE_KEY_STORAGE) || "";
    inferenceKeyInput.addEventListener("input", () => {
      const value = inferenceKeyInput.value.trim();
      if (value) safeStorageSet("session", INFERENCE_KEY_STORAGE, value);
      else safeStorageRemove("session", INFERENCE_KEY_STORAGE);
    });
  }
}

// ---------------------------------------------------------------- THEME

const THEME_KEY = "vibe_router_theme";

function initTheme() {
  const saved = safeStorageGet("local", THEME_KEY) || safeStorageGet("local", "vr_theme");
  const preferred = window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  applyTheme(saved || preferred);

  $("theme-toggle").addEventListener("click", () => {
    const cur = document.documentElement.getAttribute("data-theme") || "dark";
    const next = cur === "dark" ? "light" : "dark";
    applyTheme(next);
    safeStorageSet("local", THEME_KEY, next);
  });
}

function applyTheme(theme) {
  document.documentElement.setAttribute("data-theme", theme);
  const icon = $("theme-toggle").querySelector(".theme-icon");
  if (icon) icon.textContent = theme === "dark" ? "☼" : "☾";
}

// ---------------------------------------------------------------- NAVIGATION

document.querySelectorAll(".tab").forEach((btn) => {
  btn.addEventListener("click", () => showPage(btn.dataset.page, "push"));
});

document.querySelectorAll(".tab-link").forEach((link) => {
  link.addEventListener("click", (e) => {
    e.preventDefault();
    showPage(link.dataset.page, "push");
  });
});

let currentPage = "status";

// Tab hash state (wave 91 batch C L4, wave 92 batch C):
// the active page rides in location.hash (`#usage`) so a
// reload and a shared link land on the same tab instead
// of always resetting to Status. Only a real tab name
// counts; anything else is Status. A user click pushes a
// history entry, so back/forward walk the tabs the user
// actually visited (wave 91 wrote every click with
// replaceState, so back left the dashboard instead of
// returning to the previous tab); normalization — the
// initial load and a hashchange the browser already
// recorded, including an unknown hash resolving to
// Status — replaces, so it adds no entry of its own.
function pageFromHash() {
  const name = window.location.hash.replace(/^#/, "");
  const known = [...document.querySelectorAll(".tab")].some(
    (b) => b.dataset.page === name
  );
  return known ? name : "status";
}

window.addEventListener("hashchange", () => {
  const name = pageFromHash();
  // Also when the page is already current but the hash is
  // not its name (an unknown hash typed over `#status`):
  // showPage normalizes it back with replaceState.
  if (name !== currentPage || window.location.hash !== "#" + name) {
    showPage(name);
  }
});

function showPage(name, historyMode = "replace") {
  currentPage = name;
  // pushState/replaceState, not location.hash assignment:
  // no scroll jump and no hashchange echo of our own
  // write. Clicking the already-active tab writes
  // nothing, so it stacks no duplicate history entry.
  const hash = "#" + name;
  if (window.location.hash !== hash) {
    if (historyMode === "push") {
      window.history.pushState(null, "", hash);
    } else {
      window.history.replaceState(null, "", hash);
    }
  }
  document.querySelectorAll(".tab").forEach((b) =>
    b.classList.toggle("active", b.dataset.page === name)
  );
  // On a phone the tab strip overflows horizontally:
  // keep the active tab in view (nearest edge, no
  // vertical page movement) however the page was reached.
  document
    .querySelector(".tab.active")
    ?.scrollIntoView({ block: "nearest", inline: "nearest" });
  document.querySelectorAll(".page").forEach((p) => {
    p.hidden = p.id !== "page-" + name;
  });
  if (name === "connect") loadConnect();
  if (name === "assignment") loadAssignment();
  if (name === "providers") loadProviders();
  if (name === "free-tiers") loadFreeTiers();
  if (name === "combos") loadCombos();
  if (name === "aliases") loadAliases();
  if (name === "proxies") loadProxies();
  if (name === "costs") loadCosts();
  if (name === "usage") loadUsage();
  markPageLoaded(name);
}

// ---------------------------------------------------------------- API

async function api(path, opts = {}) {
  // The key this request authenticates with (wave 84 batch C):
  // a 401 verdict belongs to that key only. loadStatus already
  // guarded its success verdict this way; the shared handler
  // did not, so a slow poll sent with the old key could land
  // after the user saved a new one and clear the new key.
  const keyAtStart = adminKey;
  const headers = { ...(opts.headers || {}), ...authHeaders() };
  const resp = await fetch(path, { ...opts, headers });
  if (resp.status === 401) {
    // A stored key the server just rejected is a bad key: drop it
    // (and the "Unlocked" badge with it) instead of replaying it
    // on every poll and leaving the dashboard looking unlocked —
    // but only when the rejected key is still the current one.
    // A key saved (or locked) mid-flight keeps its own verdict.
    if (adminKey === keyAtStart) {
      clearAdminKey();
      keyState = "locked";
      renderKeyUI();
    }
    // The status rides the error (wave 93 batch C):
    // the status poll must tell an expected locked
    // 401 (no/wrong admin key yet) from a dead
    // server — only the latter is "connection lost".
    const authError = new Error(t("auth_required_error"));
    authError.status = 401;
    throw authError;
  }
  if (!resp.ok) {
    let detail = "";
    try {
      detail = (await resp.json()).error?.message ?? "";
    } catch {
      detail = resp.statusText;
    }
    const httpError = new Error(detail || resp.status);
    httpError.status = resp.status;
    throw httpError;
  }
  return resp.status === 204 ? null : resp.json();
}

// Raw fetch that still carries the admin key (playground, relay script).
function authFetch(path, opts = {}) {
  const headers = { ...(opts.headers || {}), ...authHeaders() };
  return fetch(path, { ...opts, headers });
}

// Copy text on any origin (wave 85 batch B): the async
// Clipboard API exists only in secure contexts, so on a
// plain-HTTP LAN dashboard every copy button failed.
// Try it first, then the legacy textarea + execCommand
// path, which works on http. Returns whether the text
// reached the clipboard; callers present the exact text
// for manual copying when it did not.
async function copyText(text) {
  const clipboard = navigator.clipboard;
  if (clipboard?.writeText) {
    try {
      await clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to the legacy path.
    }
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  area.setSelectionRange(0, area.value.length);
  let ok = false;
  try {
    ok = document.execCommand("copy");
  } catch {
    ok = false;
  }
  area.remove();
  return ok;
}

function fmtTokens(n) {
  if (n == null) return "0";
  return n >= 1_000_000
    ? (n / 1_000_000).toFixed(1) + "M"
    : n >= 1_000
      ? (n / 1_000).toFixed(1) + "k"
      : String(n);
}

// Measured TTFT / decode-speed cards (Status + Costs, fed by
// /api/costs metrics). Honesty: a null average is "n/a",
// never 0, and the sample count behind each average always
// shows — an average over 1 sample must not read like one
// over 1,000. Throughput arrives in milli-tokens/sec.
function renderSpeedCards(prefix, m) {
  $(prefix + "-avg-ttft").textContent =
    m.avg_ttft_ms != null ? `${m.avg_ttft_ms} ms` : "n/a";
  $(prefix + "-avg-ttft-samples").textContent = t("samples_n", {
    n: m.ttft_samples || 0,
  });
  $(prefix + "-avg-throughput").textContent =
    m.avg_throughput_tps_milli != null
      ? `${(m.avg_throughput_tps_milli / 1000).toFixed(1)} tok/s`
      : "n/a";
  $(prefix + "-avg-throughput-samples").textContent = t("samples_n", {
    n: m.throughput_samples || 0,
  });
}

function speedCardsUnavailable(prefix) {
  for (const suffix of [
    "-avg-ttft", "-avg-ttft-samples",
    "-avg-throughput", "-avg-throughput-samples",
  ]) {
    const node = $(prefix + suffix);
    if (node) node.textContent = t("unavailable");
  }
}

function fmtUsd(micros) {
  if (!micros) return "$0.0000";
  // Non-zero spend under $0.00005 would round to "$0.0000" at 4dp,
  // indistinguishable from free: mark it as a small positive amount.
  if (micros > 0 && micros < 50) return "<$0.0001";
  return "$" + (micros / 1_000_000).toFixed(4);
}

// Spend with unpriced rows is a floor, never a total: zero priced
// micros + unpriced rows is "unknown", not $0.0000 (which reads
// as free); a positive priced sum renders as a ≥ floor.
function fmtUsdFloor(micros, unpriced) {
  if (unpriced > 0 && !micros) return t("cost_unknown_unpriced");
  if (unpriced > 0) return "≥ " + fmtUsd(micros);
  return fmtUsd(micros);
}

function fmtTime(tsMs) {
  const d = new Date(tsMs);
  return d.toLocaleTimeString(lang === "fa" ? "fa-IR" : [], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

// ---------------------------------------------------------------- STATUS & TOKENS

// The 5s poll must not stack overlapping loads on a slow server:
// a tick that finds a load already running is skipped, so a late
// response can never overwrite a newer one with staler data.
let statusLoadInFlight = false;
let statusReloadQueued = false;

// Stale-page banner (wave 86 batch C): the 5s poll only
// refreshes the status page, so on Providers/Combos/etc. a
// dead server left the last-loaded data standing as current
// with no age. A failed poll now marks whichever page is
// showing as possibly stale, with the last successful
// status update time; the next successful poll clears it.
let lastStatusOkAt = null;
let statusPollFailed = false;

// Page-age label (wave 87 batch C): the 5s poll refreshes
// only the status page, so Providers/Combos/etc. sat
// stale with no age while looking current. The label
// names when the showing page was opened (status: when
// it last updated), so old data never presents as fresh.
// Reloading every page on the poll instead would rebuild
// editor forms under the operator's hands.
const pageLoadedAt = {};
function markPageLoaded(name) {
  pageLoadedAt[name] = Date.now();
  renderPageUpdated();
}
function renderPageUpdated() {
  const node = $("page-updated");
  if (!node) return;
  // "Updated" is earned by a successful status poll
  // (wave 93 batch C): before the first one — the
  // locked first-touch state — and while locked, no
  // freshness label stands over data that never
  // loaded. Non-status pages keep their factual
  // opened-at label.
  if (currentPage === "status") {
    if (lastStatusOkAt == null || keyState === "locked") {
      node.hidden = true;
      return;
    }
    node.hidden = false;
    node.textContent = t("page_updated_status", {
      when: ltr(fmtTime(lastStatusOkAt)),
    });
    return;
  }
  const at = pageLoadedAt[currentPage];
  if (at == null) {
    node.hidden = true;
    return;
  }
  node.hidden = false;
  node.textContent = t("page_opened_static", { when: ltr(fmtTime(at)) });
}
function renderPageStaleBanner() {
  const banner = $("page-stale-banner");
  if (!banner) return;
  banner.hidden = !statusPollFailed;
  if (statusPollFailed) {
    banner.textContent =
      lastStatusOkAt == null
        ? t("page_stale_banner_never")
        : t("page_stale_banner", { when: ltr(fmtTime(lastStatusOkAt)) });
  }
}

// ---------------------------------------------------------------- DATA POLICY
//
// Operator-declared data-policy surface (wave 40 batch C),
// fed by /api/status `data_policy` + providers[].data_policy.
// Declarations are operator-declared, not verified; a null
// field is unknown / not stated and is never rendered as
// no-training, zero retention, or unrestricted. Eligibility
// is judged server-side by the routing gate's own check and
// stays null (—) when no operator requirement is configured:
// absence of a restriction is not a privacy verdict, so the
// unrestricted badge is neutral, never green.

function dataPolicyRetentionWord(retention, days) {
  switch (retention) {
    case "zero": return t("data_policy_retention_zero");
    case "safety_only": return t("data_policy_retention_safety_only");
    case "retained":
      return days != null
        ? t("data_policy_retention_days", { days })
        : t("data_policy_retention_retained");
    default: return t("unknown_not_stated");
  }
}

function dataPolicyRequirementParts(requirement) {
  const parts = [];
  if (requirement.require_no_training) {
    parts.push(t("data_policy_req_no_train"));
  }
  if (requirement.max_retention === "zero") {
    parts.push(t("data_policy_req_retention_zero"));
  } else if (requirement.max_retention) {
    parts.push(t("data_policy_req_retention", {
      retention: dataPolicyRetentionWord(requirement.max_retention, null),
    }));
  }
  if (Array.isArray(requirement.regions)) {
    parts.push(t("data_policy_req_regions", {
      regions: ltr(requirement.regions.length ? requirement.regions.join(", ") : "∅"),
    }));
  }
  return parts;
}

function renderDataPolicyCard(p) {
  const card = el("div", "quota-card");
  const head = el("div", "quota-head");
  const title = el("div");
  title.appendChild(el("span", "quota-provider", p.id));
  if (p.display_name && p.display_name !== p.id) {
    title.appendChild(el("div", "quota-display", p.display_name));
  }
  head.appendChild(title);
  const policy = p.data_policy || null;
  if (p.data_policy_eligible === true) {
    head.appendChild(badge(t("data_policy_badge_eligible"), "ok"));
  } else if (p.data_policy_eligible === false) {
    head.appendChild(badge(t("data_policy_badge_ineligible"), "err"));
  } else if (policy) {
    head.appendChild(badge(t("data_policy_badge_declared"), ""));
  } else {
    head.appendChild(badge(t("unknown"), ""));
  }
  card.appendChild(head);

  if (!policy) {
    card.appendChild(el("div", "quota-unknown", t("data_policy_no_declaration")));
    return card;
  }
  card.appendChild(el("div", "quota-line",
    policy.training === false
      ? t("data_policy_training_no")
      : policy.training === true
        ? t("data_policy_training_yes")
        : t("data_policy_training_unknown")));
  card.appendChild(el("div", "quota-line", t("data_policy_retention_line", {
    retention: dataPolicyRetentionWord(policy.retention, policy.retention_days),
  })));
  card.appendChild(el("div", "quota-line",
    Array.isArray(policy.regions) && policy.regions.length
      ? t("data_policy_regions_line", { regions: ltr(policy.regions.join(", ")) })
      : t("data_policy_regions_unknown")));
  // Provenance, not proof: who declared it, where they read
  // it, and when — each unknown when not stated.
  const provenance = [
    t("data_policy_declared_by", {
      // The server's honesty label is the fixed word
      // "operator"; localize it, keep any other value verbatim.
      by: policy.declared_by === "operator"
        ? t("data_policy_declared_by_operator")
        : ltr(policy.declared_by || t("unknown_not_stated")),
    }),
    t("data_policy_source", { source: ltr(policy.source || t("unknown_not_stated")) }),
    t("data_policy_as_of", { date: ltr(policy.as_of || t("unknown_not_stated")) }),
    t("data_policy_provenance_note"),
  ];
  card.appendChild(el("div", "quota-unknown", provenance.join(" · ")));
  return card;
}

// Render-on-change slice for the data-policy card (wave 41
// audit): the 5s status poll rebuilt every provider card
// each time even when nothing changed. The slice is the
// exact JSON of everything the card renders — language,
// summary, and each provider's id/display/policy/
// eligibility — so an unchanged poll skips the DOM rebuild
// entirely and any rendered change (including a language
// switch) re-renders. A failed poll clears it, so recovery
// always re-renders.
let lastDataPolicySlice = null;

function renderDataPolicy(statusData) {
  const summary = statusData.data_policy || {};
  const providers = statusData.providers || [];
  const slice = JSON.stringify([
    lang,
    summary,
    providers.map((p) => [p.id, p.display_name, p.data_policy, p.data_policy_eligible]),
  ]);
  if (slice === lastDataPolicySlice) return;
  lastDataPolicySlice = slice;
  const requirement = summary.requirement || null;
  const parts = requirement ? dataPolicyRequirementParts(requirement) : [];
  const policyBadge = $("data-policy-badge");
  // A requirement object with no restricting part restricts
  // nothing: render it as unrestricted, never as an empty
  // badge over a "requirement: ." detail line.
  if (parts.length === 0) {
    // Unrestricted is the absence of a restriction, never a
    // green verdict.
    policyBadge.textContent = t("data_policy_unrestricted");
    policyBadge.className = "badge";
    $("data-policy-detail").textContent = t("data_policy_detail_unrestricted");
  } else {
    policyBadge.textContent = parts.join(" · ");
    // Green only when at least one provider is eligible under
    // the requirement; zero eligible is the loud state (every
    // constrained request 403s), unknown counts stay neutral.
    policyBadge.className = `badge ${
      summary.providers_eligible === 0 ? "err" : summary.providers_eligible > 0 ? "ok" : ""
    }`;
    $("data-policy-detail").textContent = t("data_policy_detail_requirement", {
      requirement: parts.join(" · "),
    });
  }
  // Provider counts are exact small integers: fmtCount keeps
  // them exact (no 1.0k rounding) and in Persian digits in fa.
  const count = (value) => (value == null ? t("unavailable") : fmtCount(value));
  $("stat-data-policy-declared").textContent = count(summary.providers_declared);
  $("stat-data-policy-unknown").textContent = count(summary.providers_unknown);
  // Null eligibility = not judged (no requirement), shown as
  // —, never as an all-eligible count.
  $("stat-data-policy-eligible").textContent =
    summary.providers_eligible == null ? "—" : fmtCount(summary.providers_eligible);
  $("stat-data-policy-ineligible").textContent =
    summary.providers_ineligible == null ? "—" : fmtCount(summary.providers_ineligible);
  const grid = $("data-policy-grid");
  grid.replaceChildren(...providers.map((p) => renderDataPolicyCard(p)));
  if (providers.length === 0) {
    grid.appendChild(el("div", "quota-unknown", t("data_policy_no_providers")));
  }
}

// A failed poll must not leave stale counts or provider cards
// standing as current.
function renderDataPolicyUnavailable() {
  lastDataPolicySlice = null;
  const grid = $("data-policy-grid");
  if (grid) grid.replaceChildren();
  const policyBadge = $("data-policy-badge");
  if (policyBadge) {
    policyBadge.textContent = staleOrLockedLabel();
    policyBadge.className = "badge err";
  }
  for (const id of [
    "data-policy-detail",
    "stat-data-policy-declared", "stat-data-policy-unknown",
    "stat-data-policy-eligible", "stat-data-policy-ineligible",
  ]) {
    const node = $(id);
    if (node) node.textContent = t("unavailable");
  }
}

async function loadStatus(force = false) {
  if (statusLoadInFlight) {
    // A poll tick is skipped, but an explicit reload
    // (unlock, language switch) must not be: queue a
    // rerun and supersede the in-flight load's
    // generation so its stale result cannot render over
    // the newer view (wave 85 batch B).
    if (force) {
      beginPageLoad("status");
      statusReloadQueued = true;
    }
    return;
  }
  const gen = beginPageLoad("status");
  statusLoadInFlight = true;
  // The key this poll authenticates with: a key saved or
  // locked mid-flight must not inherit this poll's verdict.
  const keyAtStart = adminKey;
  try {
    const [statusData, totals, costsData, healthData] = await Promise.all([
      api("/api/status"),
      api("/api/usage/totals"),
      api("/api/costs").catch(() => null),
      api("/api/health").catch(() => null),
    ]);

    if (!isCurrentPageLoad("status", gen)) return;
    // Poll succeeded: clear any stale-page banner (wave 86
    // batch C) and stamp the last-good time it reports.
    lastStatusOkAt = Date.now();
    statusPollFailed = false;
    renderPageStaleBanner();
    pageLoadedAt.status = lastStatusOkAt;
    renderPageUpdated();
    // "Unlocked" is earned here (wave 83 batch C): the
    // authenticated poll succeeded AND the server actually
    // required admin auth — with an open admin surface the
    // same success proves nothing about the saved key, so
    // it stays (or returns to) unverified.
    if (adminKey && adminKey === keyAtStart) {
      const proven = statusData.admin_auth_required === true;
      if (keyState === "changing") {
        prevKeyState = proven ? "verified" : "unverified";
      } else if (keyState === "unverified" || keyState === "verified") {
        keyState = proven ? "verified" : "unverified";
      }
      renderKeyUI();
    }

    $("endpoint").textContent = statusData.endpoint;
    // Version comes from the status payload; absent = show nothing
    // rather than a hardcoded guess.
    $("version").textContent = statusData.version ? `v${statusData.version}` : "";
    $("stat-requests").textContent = fmtTokens(totals.requests);
    $("stat-ok").textContent = fmtTokens(totals.succeeded);
    $("stat-fail").textContent = fmtTokens(totals.failed);
    // "Client Auth" is about inference clients, so it reads
    // inference_auth_required — auth_required is the admin
    // surface's semantics and would claim a client key is needed
    // when only the dashboard is locked (or vice versa).
    const clientAuthRequired = statusData.inference_auth_required ?? statusData.auth_required;
    $("stat-auth").textContent = clientAuthRequired ? t("api_key_required") : t("open");
    // Open client auth AND open admin is the dangerous combination:
    // anyone who can reach the port owns the dashboard too. The
    // status payload carries no bind address, so the badge claims
    // nothing about loopback — it just names the exposure.
    $("open-auth-badge").hidden = !(
      !clientAuthRequired && statusData.admin_auth_required === false
    );

    const prompt = totals.prompt_tokens || 0;
    const comp = totals.completion_tokens || 0;
    const totalReported = prompt + comp;
    const estRows = totals.estimated_usage_rows || 0;

    $("stat-tokens-prompt").textContent = fmtTokens(prompt);
    $("stat-tokens-completion").textContent = fmtTokens(comp);
    $("stat-tokens-reported-total").textContent = t("total_recorded", { n: fmtTokens(totalReported) });
    $("stat-estimated-rows").textContent = t("n_requests", { n: estRows });
    // Prompt-cache subsets of the prompt total, from
    // /api/usage/totals (same field names as /api/costs metrics):
    // they stay readable even when the costs fetch fails.
    $("stat-tokens-cache-read").textContent = fmtTokens(totals.cache_read_input_tokens || 0);
    $("stat-tokens-cache-creation").textContent = fmtTokens(totals.cache_creation_input_tokens || 0);

    const ratioBadge = $("token-ratio-badge");
    if (totals.requests > 0) {
      const ratio = Math.round((estRows / totals.requests) * 100);
      ratioBadge.textContent = t("pct_estimated", { n: ratio });
      ratioBadge.className = `badge ${ratio > 25 ? "warn" : ratio === 0 ? "ok" : ""}`;
    } else {
      // Zero traffic (wave 86 batch C): a green "0%
      // estimated" claimed measured usage that does not
      // exist — neutral dash, like the latency n/a.
      ratioBadge.textContent = "—";
      ratioBadge.className = "badge";
    }

    if (costsData && costsData.metrics) {
      const m = costsData.metrics;
      const totalMicros = costsData.breakdown?.total_micros || 0;
      $("stat-total-spend").textContent = fmtUsdFloor(
        totalMicros,
        costsData.breakdown?.unpriced_rows || 0
      );
      // Zero requests: latency is n/a, never a measured-looking 0 ms.
      $("stat-avg-latency").textContent = m.requests > 0 ? `${m.avg_latency_ms || 0} ms` : "n/a";
      $("stat-percentiles").textContent =
        m.requests > 0
          ? `${m.p50_latency_ms || 0} / ${m.p95_latency_ms || 0} / ${m.p99_latency_ms || 0} ms`
          : "n/a";
      renderSpeedCards("stat", m);
      const unpriced = costsData.breakdown?.unpriced_rows || 0;
      const unpricedBadge = $("unpriced-badge");
      unpricedBadge.hidden = unpriced === 0;
      if (unpriced > 0) {
        unpricedBadge.textContent = t("unpriced_requests", { n: unpriced });
      }
    } else {
      // Fetch failure is "unavailable", never $0 / 0ms: the old
      // code left the initial zeros standing, indistinguishable
      // from a fresh install with no spend.
      $("stat-total-spend").textContent = t("unavailable");
      $("stat-avg-latency").textContent = t("unavailable");
      $("stat-percentiles").textContent = t("unavailable");
      speedCardsUnavailable("stat");
      const unpricedBadge = $("unpriced-badge");
      unpricedBadge.hidden = false;
      unpricedBadge.textContent = t("costs_unavailable");
    }

    const circuitBadge = $("circuit-summary-badge");
    if (!healthData || !Array.isArray(healthData.circuits)) {
      circuitBadge.textContent = t("circuits_unavailable");
      circuitBadge.className = "badge err";
    } else if (healthData.circuits.length === 0) {
      // No circuit has ever been observed: that is absence of
      // evidence, not evidence of health — never green.
      circuitBadge.textContent = t("circuits_no_data");
      circuitBadge.className = "badge";
    } else {
      const openCount = healthData.circuits.filter((c) => c.state === "open").length;
      const halfOpenCount = healthData.circuits.filter((c) => c.state === "half-open").length;
      const degradedCount = healthData.circuits.filter(
        (c) => c.state === "closed" && c.consecutive_failures > 0
      ).length;
      const unknownCount = healthData.circuits.filter(
        (c) => c.state !== "open" && c.state !== "half-open" && c.state !== "closed"
      ).length;
      if (openCount > 0) {
        circuitBadge.textContent = t("circuits_open", { n: openCount });
        circuitBadge.className = "badge err";
      } else if (halfOpenCount > 0) {
        circuitBadge.textContent = t("circuits_half_open", { n: halfOpenCount });
        circuitBadge.className = "badge warn";
      } else if (degradedCount > 0) {
        circuitBadge.textContent = t("circuits_degraded", { n: degradedCount });
        circuitBadge.className = "badge degraded";
      } else if (unknownCount > 0) {
        circuitBadge.textContent = t("circuits_unknown");
        circuitBadge.className = "badge warn";
      } else {
        circuitBadge.textContent = t("circuits_healthy");
        circuitBadge.className = "badge ok";
      }
    }

    const cache = statusData.cache || {};
    const cacheHits = cache.hits || 0;
    const cacheMisses = cache.misses || 0;
    const cachedTotal = (cache.cached_prompts || 0) + (cache.cached_streams || 0);
    $("stat-cache-count").textContent = fmtTokens(cachedTotal);
    $("stat-cache-mem").textContent = `${((cache.memory_bytes || 0) / 1_048_576).toFixed(1)} MB`;
    const cacheBadge = $("cache-badge");
    if (cacheHits + cacheMisses === 0) {
      // Zero traffic: a 0% hit rate is no evidence either way,
      // so the rate and badge stay neutral instead of reading
      // as a measured (bad or good) rate.
      $("stat-cache-rate").textContent = "—";
      cacheBadge.textContent = t("no_cache_traffic");
      cacheBadge.className = "badge";
    } else {
      const cacheRate = ((cache.hit_rate || 0) * 100).toFixed(1);
      $("stat-cache-rate").textContent = `${cacheRate}%`;
      cacheBadge.textContent = t("cache_hits_misses", { hits: cacheHits, misses: cacheMisses });
      cacheBadge.className = `badge ${cacheHits > cacheMisses ? "ok" : ""}`;
    }

    // Guardrails card: config toggle state (on/off badge),
    // the configured actions, and cumulative counters since
    // start. Counts and kinds only — the server never sends
    // a matched value, so none can render here.
    const guardrails = statusData.guardrails || {};
    const guardrailsCounters = guardrails.counters || {};
    const guardrailsBadge = $("guardrails-badge");
    guardrailsBadge.textContent = guardrails.enabled ? t("guardrails_on") : t("guardrails_off");
    guardrailsBadge.className = `badge ${guardrails.enabled ? "ok" : ""}`;
    $("guardrails-actions").textContent = t("guardrails_actions", {
      pii: guardrails.pii_action || "warn",
      injection: guardrails.injection_action || "warn",
    });
    $("stat-guardrails-scanned").textContent = fmtTokens(guardrailsCounters.requests_scanned || 0);
    $("stat-guardrails-matches").textContent = fmtTokens(guardrailsCounters.requests_with_matches || 0);
    $("stat-guardrails-blocked").textContent = fmtTokens(guardrailsCounters.blocked_requests || 0);
    $("stat-guardrails-redacted").textContent = fmtTokens(guardrailsCounters.redacted_total || 0);
    $("guardrails-kinds").textContent = t("guardrails_kinds", {
      email: guardrailsCounters.email || 0,
      phone: guardrailsCounters.phone || 0,
      card: guardrailsCounters.credit_card || 0,
      api: guardrailsCounters.api_key || 0,
      iban: guardrailsCounters.iban || 0,
      injection: guardrailsCounters.injection || 0,
    });

    // Data-policy summary + per-provider declaration cards,
    // from the same status payload.
    renderDataPolicy(statusData);

    // Quota/health cards + daily-budget strip. Countdowns and
    // ages are server-computed durations anchored at fetch
    // time (see fmtCountdown), refreshed by this 5s poll.
    renderQuota(healthData, statusData, Date.now());

    loadAssignmentPreview();
  } catch (e) {
    if (!isCurrentPageLoad("status", gen)) return;
    console.error("Failed to load status:", e);
    // An auth failure is not a connection failure
    // (wave 93 batch C): a locked dashboard (no admin
    // key entered yet, or a rejected one) answering
    // 401/403 is the expected first-touch state — the
    // key bar says so — not "connection lost" over a
    // page that never loaded. A dead server (fetch
    // rejects, no status) or a 5xx still marks the
    // current page possibly stale (wave 86 batch C):
    // non-status pages have no poll of their own.
    statusPollFailed = !(e && (e.status === 401 || e.status === 403));
    renderPageStaleBanner();
    renderPageUpdated();
    // Stale quota cards must not stand as current.
    renderQuotaUnavailable();
    // Same for data-policy counts and declaration cards.
    renderDataPolicyUnavailable();
    const circuitBadge = $("circuit-summary-badge");
    if (circuitBadge) {
      circuitBadge.textContent = staleOrLockedStatusLabel();
      circuitBadge.className = "badge err";
    }
    // Every card fed by this fetch reads "unavailable", not the
    // initial 0 / $0.0000 placeholders (which look like a fresh
    // install). A later successful poll overwrites them.
    $("open-auth-badge").hidden = true;
    $("version").textContent = "";
    for (const id of [
      "endpoint",
      "stat-requests", "stat-ok", "stat-fail", "stat-auth",
      "stat-tokens-prompt", "stat-tokens-completion",
      "stat-tokens-reported-total", "stat-estimated-rows",
      "stat-total-spend", "stat-avg-latency", "stat-percentiles",
      "stat-avg-ttft", "stat-avg-ttft-samples",
      "stat-avg-throughput", "stat-avg-throughput-samples",
      "stat-cache-rate", "stat-cache-count", "stat-cache-mem",
      "stat-guardrails-scanned", "stat-guardrails-matches",
      "stat-guardrails-blocked", "stat-guardrails-redacted",
      "guardrails-actions", "guardrails-kinds",
      "data-policy-detail",
      "stat-data-policy-declared", "stat-data-policy-unknown",
      "stat-data-policy-eligible", "stat-data-policy-ineligible",
    ]) {
      const node = $(id);
      if (node) node.textContent = t("unavailable");
    }
    // The badges fed by this fetch must not keep their last
    // (possibly green) verdict standing as if it were current.
    for (const id of ["token-ratio-badge", "cache-badge", "guardrails-badge", "data-policy-badge"]) {
      const node = $(id);
      if (node) {
        node.textContent = staleOrLockedLabel();
        node.className = "badge err";
      }
    }
    const unpricedBadge = $("unpriced-badge");
    if (unpricedBadge) {
      unpricedBadge.hidden = false;
      unpricedBadge.textContent = t("costs_unavailable");
    }
    // The roles preview is fed by its own fetch: retry it so it
    // either refreshes or marks itself unavailable, never stale.
    loadAssignmentPreview();
  } finally {
    statusLoadInFlight = false;
    if (statusReloadQueued) {
      statusReloadQueued = false;
      loadStatus(true);
    }
  }
}

// ---------------------------------------------------------------- PROVIDER QUOTA & HEALTH

// Server durations (reset_in_ms, age_ms, earliest_cooldown_ms)
// are anchored at fetch: the client clock never has to agree
// with the server's, only measure elapsed time since the poll.
function fmtDurationMs(ms) {
  const secs = Math.max(0, Math.round(ms / 1000));
  if (secs < 60) return t("dur_s", { n: secs });
  const mins = Math.floor(secs / 60);
  if (mins < 60) return secs % 60 ? t("dur_ms", { m: mins, s: secs % 60 }) : t("dur_m", { n: mins });
  const hours = Math.floor(mins / 60);
  return mins % 60 ? t("dur_hm", { h: hours, m: mins % 60 }) : t("dur_h", { n: hours });
}

function fmtCountdown(resetInMs, fetchedAt) {
  const remaining = resetInMs - (Date.now() - fetchedAt);
  return remaining <= 0 ? t("due") : fmtDurationMs(remaining);
}

function fmtAge(ageMs, fetchedAt) {
  return fmtDurationMs(ageMs + (Date.now() - fetchedAt));
}

function bareModel(providerId, model) {
  const prefix = providerId + "/";
  return model && model.startsWith(prefix) ? model.slice(prefix.length) : model;
}

function quotaBar(fraction, label) {
  const pct = Math.max(0, Math.min(100, fraction * 100));
  const bar = el("div", "quota-bar");
  bar.title = label;
  const fill = el("div", "quota-fill" + (pct < 10 ? " low" : pct < 25 ? " mid" : ""));
  fill.style.width = pct + "%";
  bar.appendChild(fill);
  return bar;
}

function renderDailyBudget(budget, fetchedAt) {
  const strip = $("daily-budget-strip");
  if (!strip) return;
  if (!budget) {
    strip.hidden = true;
    strip.replaceChildren();
    return;
  }
  strip.hidden = false;
  strip.replaceChildren();
  const line = el("div", "quota-line");
  line.appendChild(el("b", "", t("daily_budget")));
  if (budget.spent_today_micros == null || budget.remaining_micros == null) {
    // Cap set but no cached same-day total: unknown, not $0.
    line.appendChild(
      document.createTextNode(
        t("budget_unknown", { cap: fmtUsd(budget.cap_micros) })
      )
    );
  } else {
    line.appendChild(
      document.createTextNode(
        t("budget_spent", { spent: fmtUsd(budget.spent_today_micros), cap: fmtUsd(budget.cap_micros), remaining: fmtUsd(budget.remaining_micros) })
      )
    );
  }
  strip.appendChild(line);
  if (budget.spent_today_micros != null && budget.cap_micros > 0) {
    // Spent fraction: colour by how much cap is left, matching
    // the quota bars (low remaining = red).
    const left = budget.remaining_micros / budget.cap_micros;
    const bar = el("div", "quota-bar");
    bar.title = t("budget_remaining_title");
    const fill = el(
      "div",
      "quota-fill" + (left < 0.1 ? " low" : left < 0.25 ? " mid" : "")
    );
    fill.style.width = Math.max(0, Math.min(100, left * 100)) + "%";
    bar.appendChild(fill);
    strip.appendChild(bar);
  }
  const meta = [t("budget_resets", { when: fmtCountdown(budget.reset_in_ms, fetchedAt) })];
  if (budget.unknown_spend_rows_today > 0) {
    meta.push(t("budget_unknown_rows", { n: budget.unknown_spend_rows_today }));
  }
  if (budget.spend_as_of_age_ms != null) {
    meta.push(t("budget_as_of", { age: fmtAge(budget.spend_as_of_age_ms, fetchedAt) }));
  }
  strip.appendChild(el("div", "quota-line", meta.join(" · ")));
}

// Per-client-key fairness caps from /api/status `per_api_key`
// (wave 33 audit L5: the status carried them, nothing rendered
// them). Aggregate only — the server never sends a per-key
// breakdown. Null (table absent) hides the strip.
function renderPerApiKey(caps) {
  const strip = $("per-api-key-strip");
  if (!strip) return;
  if (!caps) {
    strip.hidden = true;
    strip.replaceChildren();
    return;
  }
  strip.hidden = false;
  strip.replaceChildren();
  const line = el("div", "quota-line");
  line.appendChild(el("b", "", t("per_api_key")));
  const parts = [];
  if (caps.max_concurrent_requests != null) {
    parts.push(t("per_key_concurrent", { n: caps.max_concurrent_requests }));
  }
  if (caps.max_concurrent_body_mb != null) {
    parts.push(t("per_key_body", { n: caps.max_concurrent_body_mb }));
  }
  if (caps.requests_per_minute != null) {
    parts.push(t("per_key_rpm", { n: caps.requests_per_minute }));
  }
  parts.push(t("per_key_rejected", { n: caps.rejected_total || 0 }));
  line.appendChild(document.createTextNode(" · " + parts.join(" · ")));
  strip.appendChild(line);
}

// Client deadline from /api/status `deadline` (wave 72
// batch B): the operator switch plus cumulative
// accepted/clamped/exhausted counters since start. The
// header only ever tightens the operator budget; the
// strip states the switch honestly either way. Absent
// (older server) hides the strip.
function renderDeadline(deadline) {
  const strip = $("deadline-strip");
  if (!strip) return;
  if (!deadline) {
    strip.hidden = true;
    strip.replaceChildren();
    return;
  }
  strip.hidden = false;
  strip.replaceChildren();
  const line = el("div", "quota-line");
  line.appendChild(el("b", "", t("client_deadline")));
  const parts = [
    deadline.allow_client ? t("deadline_on") : t("deadline_off"),
    t("deadline_set", { n: deadline.client_set_total || 0 }),
    t("deadline_clamped", { n: deadline.client_clamped_total || 0 }),
    t("deadline_exhausted", { n: deadline.client_deadline_exhausted_total || 0 }),
  ];
  line.appendChild(document.createTextNode(" · " + parts.join(" · ")));
  strip.appendChild(line);
}

// Worst-state badge: disabled/open/no-keys outrank cooling and
// degraded, which outrank unknown; green only when every model
// in view is healthy (unknown is not healthy).
function quotaWorstBadge(p) {
  const counts = p.health_counts || {};
  const keys = p.keys || {};
  const circuit = p.circuit || null;
  if (p.enabled === false) return badge(t("disabled"), "err", t("disabled_title"));
  if (circuit && circuit.state === "open") return badge(t("circuit_open"), "err");
  if (keys.total > 0 && keys.healthy === 0) return badge(t("no_healthy_keys"), "err");
  if (circuit && circuit.state === "half-open") return badge(t("circuit_half_open"), "warn");
  if (counts.cooling > 0) return badge(t("cooling_n", { n: counts.cooling }), "cooling");
  if (
    counts.degraded > 0 ||
    (circuit && circuit.state === "closed" && circuit.consecutive_failures > 0)
  ) {
    return badge(t("degraded"), "degraded");
  }
  if (keys.total > 0 && keys.healthy < keys.total) return badge(t("keys_cooling"), "warn");
  if (counts.unknown > 0) return badge(t("unknown"), "", t("unknown_some_title"));
  if (counts.healthy > 0) return badge(t("healthy"), "ok");
  return badge(t("unknown"), "", t("unknown_yet_title"));
}

function renderQuotaCard(p, models, healthData, fetchedAt) {
  const card = el("div", "quota-card");

  const head = el("div", "quota-head");
  const title = el("div");
  title.appendChild(el("span", "quota-provider", p.id));
  if (p.display_name && p.display_name !== p.id) {
    title.appendChild(el("div", "quota-display", p.display_name));
  }
  head.appendChild(title);
  head.appendChild(quotaWorstBadge(p));
  card.appendChild(head);

  // Keys / circuit / in-flight line.
  const keys = p.keys || { healthy: 0, total: 0, earliest_cooldown_ms: null };
  const parts = [];
  if (p.enabled === false) {
    parts.push(t("disabled_not_serving", { n: keys.total }));
  } else {
    parts.push(keys.total === 0 ? t("no_keys") : t("keys_healthy", { healthy: keys.healthy, total: keys.total }));
    if (keys.earliest_cooldown_ms != null && keys.healthy < keys.total) {
      parts.push(t("next_key_back", { when: fmtCountdown(keys.earliest_cooldown_ms, fetchedAt) }));
    }
    if (!p.circuit) {
      parts.push(t("circuit_unknown"));
    } else if (p.circuit.state === "open" && p.circuit.tripped_until_ms != null) {
      parts.push(t("circuit_open_probes", { when: fmtCountdown(p.circuit.tripped_until_ms, fetchedAt) }));
    } else if (p.circuit.state === "closed" && p.circuit.consecutive_failures > 0) {
      parts.push(t("circuit_closed_failures", { n: p.circuit.consecutive_failures }));
    } else {
      parts.push(t("circuit_state", { state: circuitStateWord(p.circuit.state) }));
    }
  }
  const inFlight = models.reduce((sum, m) => sum + (m.in_flight || 0), 0);
  if (inFlight > 0) parts.push(t("in_flight", { n: inFlight }));
  card.appendChild(el("div", "quota-line", parts.join(" · ")));

  // Model health counts (declared + tracked union, server-side).
  const counts = p.health_counts || {};
  const countParts = ["healthy", "cooling", "degraded", "unknown"]
    .filter((word) => counts[word] > 0)
    .map((word) => `${counts[word]} ${healthWord(word)}`);
  card.appendChild(
    el(
      "div",
      "quota-line",
      countParts.length ? t("models_line", { parts: countParts.join(" · ") }) : t("models_none")
    )
  );

  // Quota: lowest reported remaining, never summed. The bar
  // exists only when both limit and remaining are known.
  const quota = p.quota || {};
  const reporting =
    quota.models_declared > 0
      ? t("reporting_of", { reporting: quota.models_reporting || 0, declared: quota.models_declared })
      : quota.models_reporting > 0
        ? t("reporting_passthrough", { reporting: quota.models_reporting })
        : t("reporting_none");
  const lowest = quota.lowest_remaining || null;
  if (!lowest) {
    card.appendChild(
      el("div", "quota-unknown", t("quota_unknown_headers", { reporting }))
    );
  } else {
    if (lowest.limit_requests != null && lowest.limit_requests > 0) {
      card.appendChild(
        quotaBar(
          lowest.remaining_requests / lowest.limit_requests,
          t("quota_bar_title", { remaining: lowest.remaining_requests, limit: lowest.limit_requests })
        )
      );
    }
    const resetPart = lowest.reset_clamped
      ? t("reset_capped")
      : lowest.reset_in_ms == null
        ? t("reset_unknown")
        : t("resets_in", { when: fmtCountdown(lowest.reset_in_ms, fetchedAt) });
    card.appendChild(
      el(
        "div",
        "quota-line",
        t("lowest_reported", {
          model: ltr(bareModel(p.id, lowest.model)),
          remaining: lowest.remaining_requests,
          of_limit: lowest.limit_requests != null ? t("of_limit", { limit: lowest.limit_requests }) : "",
          reset: resetPart,
          age: fmtAge(lowest.age_ms, fetchedAt),
          reporting,
        })
      )
    );
  }

  // Configured RPM is the router's own cap, labelled as such
  // and kept separate from provider-reported quota above.
  const capped = models
    .filter((m) => m.rpm_limit != null)
    .sort((a, b) => String(a.model).localeCompare(String(b.model)));
  if (capped.length > 0) {
    const shown = capped.slice(0, 3).map((m) => {
      const left = m.rpm_remaining != null ? m.rpm_remaining : m.rpm_limit - (m.rpm_used || 0);
      const reset =
        m.rpm_reset_after_ms != null
          ? t("rpm_reset", { when: fmtCountdown(m.rpm_reset_after_ms, fetchedAt) })
          : "";
      return t("rpm_used_left", { model: ltr(bareModel(p.id, m.model)), used: m.rpm_used || 0, limit: m.rpm_limit, left, reset });
    });
    if (capped.length > shown.length) shown.push(t("more_n", { n: capped.length - shown.length }));
    card.appendChild(
      el("div", "quota-line", t("router_cap", { parts: shown.join("; ") }))
    );
  }

  // Measured trailing-24h outcomes, pooled over served models.
  if (healthData.measured_available === false) {
    card.appendChild(
      el("div", "quota-unknown", t("measured_unavailable"))
    );
  } else if (!p.measured) {
    card.appendChild(el("div", "quota-unknown", t("measured_none")));
  } else {
    const p50s = models
      .filter((m) => m.measured && m.measured.latency_p50_ms != null)
      .sort((a, b) => (b.measured.samples || 0) - (a.measured.samples || 0))
      .slice(0, 3)
      .map((m) => `${ltr(bareModel(p.id, m.model))} p50 ${m.measured.latency_p50_ms}ms`);
    const p50Part = p50s.length
      ? ` · ${p50s.join(" · ")}`
      : p.measured.success_samples === 0
        ? t("p50_unknown")
        : "";
    card.appendChild(
      el(
        "div",
        "quota-line",
        t("measured_line", { rate: (p.measured.success_rate * 100).toFixed(1), samples: p.measured.samples, extra: p50Part })
      )
    );
    // Per-model measured TTFT p50 / decode tok/s on a second
    // line (portrait: the success line is already long).
    // Sample counts ride along; a model with only one of the
    // two figures shows only that one, and no speed samples
    // at all reads n/a rather than vanishing.
    const speed = models
      .filter(
        (m) =>
          m.measured &&
          (m.measured.ttft_p50_ms != null ||
            m.measured.throughput_p50_tps_milli != null)
      )
      .sort(
        (a, b) =>
          Math.max(b.measured.ttft_samples || 0, b.measured.throughput_samples || 0) -
          Math.max(a.measured.ttft_samples || 0, a.measured.throughput_samples || 0)
      )
      .slice(0, 3)
      .map((m) => {
        const parts = [];
        if (m.measured.ttft_p50_ms != null) {
          parts.push(
            `TTFT p50 ${m.measured.ttft_p50_ms}ms (${t("samples_n", { n: m.measured.ttft_samples || 0 })})`
          );
        }
        if (m.measured.throughput_p50_tps_milli != null) {
          parts.push(
            `${(m.measured.throughput_p50_tps_milli / 1000).toFixed(1)} tok/s (${t("samples_n", { n: m.measured.throughput_samples || 0 })})`
          );
        }
        return `${ltr(bareModel(p.id, m.model))} ${parts.join(" · ")}`;
      });
    card.appendChild(
      el(
        "div",
        "quota-line",
        speed.length
          ? t("measured_speed_line", { parts: speed.join(" · ") })
          : t("measured_speed_none")
      )
    );
  }

  return card;
}

// Empty-state onboarding (wave 31): shown on Status (quota grid)
// and Providers when no provider is registered — clear next
// steps instead of a bare "none configured" line. Guidance +
// copyable snippet; there is deliberately no add-provider form
// here (keys belong in env:/config or the admin API, not a
// dashboard form field that would linger in the page).
const ONBOARD_SNIPPET = [
  "[server]",
  "# Free path: sync Vibe Radar's catalog; call model \"free\".",
  'remote_catalog_url = "https://raw.githubusercontent.com/ChukarAI/Vibe_Radar/main/docs/catalog.json"',
  "",
  "# Or your own provider instead: comment the",
  "# remote_catalog_url line above, uncomment this block,",
  "# and export GROQ_API_KEY first. Exactly one path",
  "# should be live; copied whole, both used to activate",
  "# and validate warned when GROQ_API_KEY was unset",
  "# (wave 100 batch C).",
  "# [[providers]]",
  '# id = "groq"',
  '# base_url = "https://api.groq.com/openai/v1/chat/completions"',
  '# auth = { scheme = "Bearer", secret = "env:GROQ_API_KEY" }',
  '# models = [{ id = "llama-3.3-70b-versatile" }]',
].join("\n");

function renderOnboarding() {
  const card = el("div", "onboard-card");
  card.appendChild(el("h3", "onboard-title", t("onboard_title")));
  card.appendChild(el("p", "muted", t("onboard_intro")));
  const steps = el("ol", "onboard-steps");
  for (const key of [
    "onboard_step_catalog",
    "onboard_step_config",
    "onboard_step_api",
    "onboard_step_demo",
  ]) {
    steps.appendChild(el("li", "", t(key)));
  }
  card.appendChild(steps);
  card.appendChild(el("p", "muted font-xs", t("onboard_snippet_label")));
  const snippet = el("pre", "connect-snippet onboard-snippet", ONBOARD_SNIPPET);
  snippet.dir = "ltr";
  card.appendChild(snippet);
  const copyBtn = el("button", "btn-primary font-xs", t("copy"));
  copyBtn.addEventListener("click", async () => {
    // The snippet itself stays visible above for manual
    // selection when copying is unavailable.
    copyBtn.textContent = (await copyText(ONBOARD_SNIPPET))
      ? t("copied")
      : t("copy_failed_manual");
    setTimeout(() => { copyBtn.textContent = t("copy"); }, 2500);
  });
  card.appendChild(copyBtn);
  return card;
}

function renderQuota(healthData, statusData, fetchedAt) {
  // The budget strip rides /api/status, so it renders even
  // when /api/health failed.
  renderDailyBudget(statusData ? statusData.daily_budget : null, fetchedAt);
  renderPerApiKey(statusData ? statusData.per_api_key : null);
  renderDeadline(statusData ? statusData.deadline : null);
  const grid = $("quota-grid");
  const note = $("quota-note");
  if (!grid || !note) return;
  if (!healthData || !Array.isArray(healthData.providers)) {
    // Failed health fetch: clear the grid rather than leaving
    // stale cards standing as current.
    note.textContent = staleOrLockedLabel();
    note.className = "badge err";
    grid.replaceChildren();
    return;
  }
  note.textContent = t("n_providers", { n: healthData.providers.length });
  note.className = "badge";
  const modelsByProvider = {};
  for (const m of healthData.models || []) {
    const provider = m.provider || String(m.model || "").split("/")[0];
    (modelsByProvider[provider] = modelsByProvider[provider] || []).push(m);
  }
  grid.replaceChildren(
    ...healthData.providers.map((p) =>
      renderQuotaCard(p, modelsByProvider[p.id] || [], healthData, fetchedAt)
    )
  );
  if (healthData.providers.length === 0) {
    grid.appendChild(renderOnboarding());
  }
}

function renderQuotaUnavailable() {
  for (const id of ["daily-budget-strip", "per-api-key-strip", "deadline-strip"]) {
    const strip = $(id);
    if (strip) {
      strip.hidden = true;
      strip.replaceChildren();
    }
  }
  const grid = $("quota-grid");
  const note = $("quota-note");
  if (grid) grid.replaceChildren();
  if (note) {
    note.textContent = staleOrLockedLabel();
    note.className = "badge err";
  }
}

// ---------------------------------------------------------------- ROLES / ASSIGNMENT

function renderRoleCard(roleKey, roleData) {
  const card = el("div", `role-card role-${roleKey}`);

  const header = el("div", "role-header");
  header.appendChild(el("span", "role-title", roleKey));
  const status = roleData.status || "unavailable";
  // "ready" is only proven when readiness.basis says a success
  // was actually observed on a ready member; never_observed,
  // observed_success_not_ready_member (wave 86 batch C: the
  // proven member is cooling, the ready one untested), or a
  // missing basis is an untested route and renders amber,
  // distinct from a proven-ready green badge. Only a true
  // observed_success is green.
  const basis = roleData.readiness?.basis;
  const provenReady = status === "ready" && basis === "observed_success";
  const untestedReady = status === "ready" && !provenReady;
  const statusCls = provenReady
    ? "ok"
    : untestedReady
      ? "warn"
      : status === "cooling"
        ? "cooling"
        : status === "rate_limited"
          ? "rate_limited"
          : "";
  const statusText =
    status === "rate_limited"
      ? t("rate_limited")
      : untestedReady
        ? basis === "never_observed" ||
          basis === "observed_success_not_ready_member"
          ? t("ready_untested")
          : t("ready_unverified")
        : status === "ready"
          ? t("status_ready")
          : status === "cooling"
            ? t("status_cooling")
            : status === "unavailable"
              ? t("status_unavailable")
              : ltr(status);
  header.appendChild(
    badge(
      statusText,
      statusCls,
      untestedReady
        ? basis === "observed_success_not_ready_member"
          ? t("untested_member_title")
          : t("untested_title")
        : undefined
    )
  );
  card.appendChild(header);

  const modelWrap = el("div");
  const model = roleData.model ? String(roleData.model) : "";
  if (!model) {
    modelWrap.appendChild(el("span", "muted", t("no_model_assigned")));
  } else {
    const isVr = model.startsWith("VIBE_ROUTER_") || model.startsWith("VR_");
    modelWrap.appendChild(el("span", isVr ? "badge badge-vibe-router-combo" : "role-model", model));
    if (roleData.name) {
      modelWrap.appendChild(document.createTextNode(" "));
      modelWrap.appendChild(el("span", "muted font-xs", roleData.name));
    }
  }
  card.appendChild(modelWrap);

  const meta = el("div", "role-meta");
  meta.appendChild(badge(roleData.class || "generic", "role-class-badge"));
  if (roleData.context_window) {
    meta.appendChild(
      badge(
        t(roleData.context_window_defaulted ? "ctx_default" : "ctx_plain", { n: fmtTokens(roleData.context_window) }),
        "role-class-badge",
        roleData.context_window_defaulted
          ? t("ctx_default_title")
          : undefined
      )
    );
  }
  if (roleData.recommended_ticket_size) {
    meta.appendChild(badge(t("ticket_n", { n: roleData.recommended_ticket_size }), "role-class-badge"));
  }
  // Wave 95 batch C: the role's stated offer rides the
  // card meta through the same offerLine as free-tiers
  // (fa/en strings reused), so a one-time credit role
  // is labelled here too, never as recurring free. The
  // note, when stated, is the badge title verbatim.
  const roleOfferLine = offerLine(roleData.offer);
  if (roleOfferLine) {
    meta.appendChild(
      badge(
        roleOfferLine,
        roleData.offer.type === "free_tier" ||
          roleData.offer.type === "card_or_deposit"
          ? "role-class-badge role-offer-badge"
          : "warn role-offer-badge",
        roleData.offer.note ? ltr(roleData.offer.note) : undefined
      )
    );
  }
  card.appendChild(meta);

  return card;
}

async function loadAssignment() {
  const gen = beginPageLoad("assignment");
  const grid = $("roles-full-grid");
  try {
    const data = await api("/api/assignment");
    if (!isCurrentPageLoad("assignment", gen)) return;
    $("assignment-refreshed").textContent = t("assignment_refreshed", { when: ltr(data.refreshed_at) });
    const offlineBadge = $("assignment-offline-badge");
    const roles = Object.values(data.roles || {});
    // Green only with evidence: at least one role whose readiness
    // basis is an actually observed success. All-ready-but-never-
    // observed is "Ready (untested)" in amber, matching the cards —
    // never a green "Online Ready" over untested routes.
    const anyProven = roles.some(
      (r) => r.status === "ready" && r.readiness?.basis === "observed_success"
    );
    const allReady = roles.length > 0 && roles.every((r) => r.status === "ready");
    if (data.offline_fallback_recommended) {
      offlineBadge.textContent = t("offline_fallback");
      offlineBadge.className = "badge err";
      offlineBadge.title = "";
    } else if (data.catalog_replay_pending) {
      // Wave 97 batch C: until the first catalog replay
      // completes, tier/quality nulls are not
      // stated-unknown and catalog roles may still be
      // missing — never badge this window green/ready.
      offlineBadge.textContent = t("catalog_replay_pending_cap");
      offlineBadge.className = "badge warn";
      offlineBadge.title = t("catalog_replay_pending_title");
    } else if (allReady && anyProven) {
      offlineBadge.textContent = t("online_ready");
      offlineBadge.className = "badge ok";
      offlineBadge.title = "";
    } else if (allReady) {
      offlineBadge.textContent = t("ready_untested_cap");
      offlineBadge.className = "badge warn";
      offlineBadge.title = t("ready_untested_title");
    } else {
      offlineBadge.textContent = t("roles_not_ready");
      offlineBadge.className = "badge warn";
      offlineBadge.title = "";
    }
    grid.replaceChildren();
    for (const [key, role] of Object.entries(data.roles)) {
      grid.appendChild(renderRoleCard(key, role));
    }
  } catch (e) {
    if (!isCurrentPageLoad("assignment", gen)) return;
    // The badge and refresh line must not keep claiming readiness
    // or a fresh refresh time when the load just failed.
    const offlineBadge = $("assignment-offline-badge");
    offlineBadge.textContent = staleOrLockedCapLabel();
    offlineBadge.className = "badge err";
    offlineBadge.title = "";
    $("assignment-refreshed").textContent = t("assignment_refresh_failed");
    grid.replaceChildren(el("p", "muted", t("could_not_assignments", { msg: ltr(e.message) })));
  }
}

async function loadAssignmentPreview() {
  const gen = beginPageLoad("assignment-preview");
  try {
    const data = await api("/api/assignment");
    if (!isCurrentPageLoad("assignment-preview", gen)) return;
    const previewGrid = $("roles-preview-grid");
    previewGrid.replaceChildren();
    for (const [key, role] of Object.entries(data.roles)) {
      previewGrid.appendChild(renderRoleCard(key, role));
    }
  } catch (e) {
    if (!isCurrentPageLoad("assignment-preview", gen)) return;
    // Never leave the previous role cards standing as current.
    const previewGrid = $("roles-preview-grid");
    if (previewGrid) {
      previewGrid.replaceChildren(
        el("p", "muted", t(keyState === "locked" ? "roles_locked" : "roles_unavailable_stale", { msg: ltr(e.message) }))
      );
    }
  }
}

// ---------------------------------------------------------------- PROVIDERS

async function loadProviders() {
  const gen = beginPageLoad("providers");
  try {
    const [providers, healthData] = await Promise.all([
      api("/api/providers"),
      api("/api/health").catch(() => null),
    ]);
    if (!isCurrentPageLoad("providers", gen)) return;

    $("providers-count").textContent = t("n_providers", { n: providers.length });
    const rows = $("provider-rows");
    rows.replaceChildren();
    const providerNote = $("provider-note");
    providerNote.hidden = providers.length > 0;
    providerNote.replaceChildren();
    if (providers.length === 0) {
      providerNote.appendChild(renderOnboarding());
    }

    // healthData is null when /api/health failed: rows must
    // still render, with every circuit "unknown" — dereferencing
    // it here used to crash the whole providers page.
    const circuitMap = {};
    for (const c of healthData?.circuits || []) circuitMap[c.provider] = c;

    for (const p of providers) {
      const tr = el("tr");

      const modelsCell = td("");
      if (p.enabled === false) {
        modelsCell.appendChild(badge(t("disabled"), "err", t("disabled_title")));
        modelsCell.appendChild(document.createTextNode(" "));
      }
      if (p.models.length > 0) {
        for (const m of p.models) {
          const h = m.health || "unknown";
          const badgeCls = h === "healthy" ? "ok" : h === "cooling" ? "cooling" : h === "degraded" ? "degraded" : h === "rate_limited" ? "rate_limited" : "";
          modelsCell.appendChild(
            badge(
              m.id,
              badgeCls,
              m.last_error_status != null && h !== "healthy"
                ? t("status_title_reason", { word: healthWord(h), status: m.last_error_status })
                : t("status_title_word", { word: healthWord(h) })
            )
          );
          modelsCell.appendChild(document.createTextNode(" "));
        }
        // Passthrough beside declared models too (wave 82
        // batch C): the marker used to show only when no
        // models were declared, hiding that undeclared
        // models also forward. It wraps with the declared
        // badges in the cell, portrait included.
        if (p.passthrough) {
          modelsCell.appendChild(
            badge(t("passthrough_badge"), "", t("passthrough_title"))
          );
        }
      } else {
        modelsCell.appendChild(
          el(
            "span",
            "muted font-xs",
            p.passthrough ? t("passthrough_all") : t("no_models_declared")
          )
        );
      }

      const originCell = td("");
      originCell.appendChild(p.from_file ? badge(t("origin_file"), "") : badge(t("origin_runtime"), ""));
      originCell.appendChild(document.createTextNode(" "));
      const keyCount = p.key_count || 0;
      const healthyKeys = p.healthy_keys ?? keyCount;
      originCell.appendChild(
        keyCount === 0
          ? badge(t("no_key"), "")
          : badge(
              t("keys_fraction", { healthy: healthyKeys, total: keyCount }),
              // Green only when every key is healthy; a partial
              // pool is degraded, not ok.
              healthyKeys === keyCount ? "ok" : healthyKeys === 0 ? "cooling" : "warn",
              t("keys_fraction_title")
            )
      );

      const circuit = circuitMap[p.id];
      // No health data (fetch failed) or no circuit entry is
      // "unknown", never a fabricated "closed (healthy)".
      const circuitState = !healthData ? "unknown" : circuit ? circuit.state : "unknown";
      const circuitBadge =
        p.enabled === false
          ? badge(t("not_serving"), "", t("provider_disabled_title"))
          : circuitState === "open"
            ? badge(t("circuit_open"), "err", t("circuit_open_title"))
            : circuitState === "half-open"
              ? badge(t("circuit_half_open"), "warn", t("circuit_half_open_title"))
              : circuitState === "closed" && circuit && circuit.consecutive_failures > 0
                ? badge(
                    t("circuit_closed_failures", { n: circuit.consecutive_failures }),
                    "degraded",
                    t("circuit_closed_failures_title")
                  )
                : circuitState === "closed"
                  ? badge(t("circuit_closed"), "ok", t("circuit_closed_title"))
                : badge(t("circuit_unknown"), "", t("no_health_data_title"));

      tr.appendChild(td("mono font-bold", p.id));
      tr.appendChild(td("mono muted font-xs", p.base_url));
      tr.appendChild(modelsCell);
      tr.appendChild(originCell);
      tr.appendChild(td("", circuitBadge));
      rows.appendChild(tr);
    }
  } catch (e) {
    if (!isCurrentPageLoad("providers", gen)) return;
    console.error("Failed to load providers:", e);
    $("providers-count").textContent = staleOrLockedLabel();
    // Old rows must not stand as the current provider list.
    $("provider-rows").replaceChildren();
    const note = $("provider-note");
    note.hidden = false;
    note.textContent = t("could_not_providers", { msg: ltr(e.message) });
  }
}

// ---------------------------------------------------------------- COMBOS

async function loadCombos() {
  const gen = beginPageLoad("combos");
  try {
    const [combos, models] = await Promise.all([api("/api/combos"), api("/v1/models")]);
    if (!isCurrentPageLoad("combos", gen)) return;

    $("combos-count").textContent = t("n_combos", { n: combos.length });
    $("combo-note").hidden = true;
    const list = $("combo-list");
    list.replaceChildren();

    const dl = $("model-list");
    dl.replaceChildren();
    for (const m of models.data || []) {
      const opt = el("option");
      opt.value = m.id;
      dl.appendChild(opt);
    }

    for (const c of combos) {
      // Origin comes from the server (`auto`/`origin`): generated
      // auto-combos are named after models, not a VR_ prefix.
      const isAuto = c.auto === true || c.origin === "auto";
      const div = el("div", `combo ${isAuto ? "is-vibe-router-combo is-vr-combo" : ""}`);

      div.appendChild(el("span", "name", c.name));
      if (isAuto) div.appendChild(badge(t("auto_badge"), "badge-vibe-router-combo", t("auto_title")));
      div.appendChild(
        c.origin === "file" || (c.from_file && !c.shadowed_file)
          ? badge(t("origin_file"), "", t("origin_file_title"))
          : isAuto
            ? badge(t("origin_generated"), "", t("origin_generated_title"))
            : badge(t("origin_runtime"), "", t("origin_runtime_title"))
      );
      if (c.shadowed_file) {
        div.appendChild(
          badge(t("shadows_file"), "warn", t("shadows_file_title"))
        );
      }
      // Strategy/sticky badge (wave 52): round-robin combos
      // state their batch; fallback is the plain ladder.
      // Generated auto-combos keep their generated ordering
      // and carry no strategy badge.
      if (!isAuto) {
        if (c.strategy === "round_robin") {
          div.appendChild(
            badge(
              t("combo_strategy_badge_rr", { n: c.sticky_limit ?? 3 }),
              "ok",
              t("combo_strategy_title_rr", { n: c.sticky_limit ?? 3 })
            )
          );
        } else {
          div.appendChild(
            badge(t("combo_strategy_badge_fallback"), "", t("combo_strategy_title_fallback"))
          );
        }
      }
      // Stated offer badge (wave 100 batch C): same
      // offerLine as models/roles; a one-time-credit
      // member labels the combo here too.
      const comboOffer = offerLine(c.offer);
      if (comboOffer) {
        div.appendChild(
          badge(
            comboOffer,
            c.offer && c.offer.type === "free_tier" ? "ok" : "warn",
            c.offer && c.offer.note ? ltr(c.offer.note) : undefined
          )
        );
      }
      div.appendChild(el("span", "chain", c.models.join(" → ")));

      const actions = el("span", "actions");
      // Edit populates the editor from the listed combo —
      // file combos too (saving then shadows the file combo,
      // warned in the editor). Generated auto-combos are
      // not editable: they regenerate from declared models.
      if (!isAuto) {
        const editBtn = el("button", "btn-edit-combo", t("edit_combo"));
        editBtn.dataset.name = c.name;
        editBtn.addEventListener("click", () => {
          $("combo-name").value = c.name;
          $("combo-desc").value = c.description || "";
          $("combo-models").value = (c.models || []).join(", ");
          $("combo-strategy").value =
            c.strategy === "round_robin" ? "round_robin" : "fallback";
          $("combo-sticky").value = c.sticky_limit ?? 3;
          syncComboStrategyControls();
          const warn = $("combo-shadow-warning");
          const shadowsFile =
            c.origin === "file" || (c.from_file && !c.shadowed_file);
          warn.hidden = !shadowsFile;
          if (shadowsFile) warn.textContent = t("combo_shadow_warning");
          $("combo-editor").open = true;
          $("combo-name").focus();
        });
        actions.appendChild(editBtn);
      }
      const testBtn = el("button", "btn-test-combo", t("select_test"));
      testBtn.dataset.name = c.name;
      testBtn.addEventListener("click", () => {
        $("test-model").value = c.name;
        showPage("combos");
        $("test-prompt").focus();
      });
      actions.appendChild(testBtn);

      // Delete only for runtime combos (including one shadowing
      // a file combo — deleting it restores the file version).
      // File combos are config-managed; auto/catalog combos
      // would simply regenerate.
      if (c.origin === "runtime" && !isAuto) {
        const delBtn = el("button", "btn-del danger", t("delete"));
        delBtn.dataset.name = c.name;
        delBtn.addEventListener("click", async () => {
          if (!confirm(t("confirm_delete_combo", { name: c.name }))) return;
          try {
            await api(`/api/combos/${encodeURIComponent(c.name)}`, { method: "DELETE" });
            loadCombos();
          } catch (e) {
            alert(t("delete_failed", { msg: e.message }));
          }
        });
        actions.appendChild(delBtn);
      }

      div.appendChild(actions);
      list.appendChild(div);
    }
  } catch (e) {
    if (!isCurrentPageLoad("combos", gen)) return;
    console.error("Failed to load combos:", e);
    // Never-loaded locked data is locked, not stale
    // (wave 100 batch C; helper wave 149).
    $("combos-count").textContent = staleOrLockedLabel();
    $("combo-list").replaceChildren();
    const note = $("combo-note");
    note.hidden = false;
    note.textContent = t("could_not_combos", { msg: ltr(e.message) });
  }
}

// The sticky batch only means something under round-robin:
// disabled (and sent as explicit null) under fallback.
function syncComboStrategyControls() {
  const rr = $("combo-strategy")?.value === "round_robin";
  const sticky = $("combo-sticky");
  if (sticky) sticky.disabled = !rr;
}
$("combo-strategy")?.addEventListener("change", syncComboStrategyControls);
syncComboStrategyControls();

$("combo-save")?.addEventListener("click", async () => {
  const msg = $("combo-message");
  msg.textContent = "";
  const name = $("combo-name").value.trim();
  const models = $("combo-models").value.split(",").map((s) => s.trim()).filter(Boolean);

  if (!name || models.length === 0) {
    msg.textContent = t("combo_required");
    return;
  }
  // Explicit strategy/sticky payload (wave 52): the picker
  // states the operator's intent, so fallback sends nulls
  // (clears any stored round-robin) and round-robin sends
  // its batch — never an omit the API would preserve over.
  const strategy = $("combo-strategy").value;
  let stickyLimit = null;
  if (strategy === "round_robin") {
    stickyLimit = Number($("combo-sticky").value);
    if (!Number.isInteger(stickyLimit) || stickyLimit < 1) {
      msg.textContent = t("combo_sticky_invalid");
      return;
    }
  }
  // A cleared description sends explicit null (wave 53
  // audit): the API preserves the stored one on omit, so
  // omitting a blank box could never erase it — the editor
  // states the operator's intent, like strategy/sticky.
  const description = $("combo-desc").value;
  try {
    await api("/api/combos", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        name,
        description: description || null,
        models,
        strategy: strategy === "round_robin" ? "round_robin" : null,
        sticky_limit: stickyLimit,
      }),
    });
    $("combo-name").value = "";
    $("combo-desc").value = "";
    $("combo-models").value = "";
    $("combo-strategy").value = "fallback";
    $("combo-sticky").value = 3;
    syncComboStrategyControls();
    $("combo-shadow-warning").hidden = true;
    msg.textContent = t("saved");
    setTimeout(() => { msg.textContent = ""; }, 2000);
    loadCombos();
  } catch (e) {
    msg.textContent = t("save_failed", { msg: e.message });
  }
});

// ---------------------------------------------------------------- VIRTUAL ALIASES

async function loadAliases() {
  const gen = beginPageLoad("aliases");
  try {
    const data = await api("/api/aliases");
    if (!isCurrentPageLoad("aliases", gen)) return;
    const aliases = data.aliases || {};
    const keys = Object.keys(aliases);
    $("aliases-count").textContent = t("n_aliases", { n: keys.length });
    const tbody = $("alias-rows");
    tbody.replaceChildren();
    const aliasNote = $("alias-note");
    aliasNote.hidden = keys.length > 0;
    if (keys.length === 0) aliasNote.textContent = t("no_aliases");

    for (const key of keys) {
      const tr = el("tr");
      tr.appendChild(td("mono font-bold", key));
      tr.appendChild(td("mono muted font-xs", aliases[key]));

      const actionCell = td("right");
      const delBtn = el("button", "btn-del danger font-xs", t("delete"));
      delBtn.dataset.alias = key;
      delBtn.addEventListener("click", async () => {
        if (!confirm(t("confirm_delete_alias", { name: key }))) return;
        try {
          await api(`/api/aliases/${encodeURIComponent(key)}`, { method: "DELETE" });
          loadAliases();
        } catch (e) {
          alert(t("delete_failed", { msg: e.message }));
        }
      });
      actionCell.appendChild(delBtn);
      tr.appendChild(actionCell);
      tbody.appendChild(tr);
    }
  } catch (e) {
    if (!isCurrentPageLoad("aliases", gen)) return;
    console.error("Failed to load aliases:", e);
    $("aliases-count").textContent = staleOrLockedLabel();
    $("alias-rows").replaceChildren();
    const note = $("alias-note");
    note.hidden = false;
    note.textContent = t("could_not_aliases", { msg: ltr(e.message) });
  }
}

$("alias-save")?.addEventListener("click", async () => {
  const msg = $("alias-message");
  msg.textContent = "";
  const alias = $("alias-name").value.trim();
  const target = $("alias-target").value.trim();

  if (!alias || !target) {
    msg.textContent = t("alias_required");
    return;
  }
  try {
    await api("/api/aliases", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ alias, target }),
    });
    $("alias-name").value = "";
    $("alias-target").value = "";
    msg.textContent = t("alias_saved");
    setTimeout(() => { msg.textContent = ""; }, 2000);
    loadAliases();
  } catch (e) {
    msg.textContent = t("save_failed", { msg: e.message });
  }
});

// ---------------------------------------------------------------- PROXIES & RELAY

async function loadProxies() {
  const gen = beginPageLoad("proxies");
  try {
    const data = await api("/api/proxies");
    if (!isCurrentPageLoad("proxies", gen)) return;
    const proxies = data.proxies || [];
    $("proxies-count").textContent = t("n_proxies", { n: proxies.length });
    const tbody = $("proxy-rows");
    tbody.replaceChildren();
    const proxyNote = $("proxy-note");
    proxyNote.hidden = proxies.length > 0;
    if (proxies.length === 0) proxyNote.textContent = t("no_proxies");

    for (const p of proxies) {
      const tr = el("tr");
      tr.appendChild(td("mono font-bold", p.id));
      tr.appendChild(td("", badge(p.tag, p.tag === "cf-worker" ? "badge-vibe-router-combo" : "ok")));
      tr.appendChild(td("mono muted font-xs", p.url));
      tr.appendChild(td("", p.enabled ? badge(t("active"), "ok") : badge(t("disabled"), "cooling")));

      const actionCell = td("right");
      const delBtn = el("button", "btn-del danger font-xs", t("delete"));
      delBtn.dataset.id = p.id;
      delBtn.addEventListener("click", async () => {
        if (!confirm(t("confirm_remove_proxy", { name: p.id }))) return;
        try {
          await api(`/api/proxies/${encodeURIComponent(p.id)}`, { method: "DELETE" });
          loadProxies();
        } catch (e) {
          alert(t("delete_failed", { msg: e.message }));
        }
      });
      actionCell.appendChild(delBtn);
      tr.appendChild(actionCell);
      tbody.appendChild(tr);
    }
  } catch (e) {
    if (!isCurrentPageLoad("proxies", gen)) return;
    console.error("Failed to load proxies:", e);
    $("proxies-count").textContent = staleOrLockedLabel();
    $("proxy-rows").replaceChildren();
    const note = $("proxy-note");
    note.hidden = false;
    note.textContent = t("could_not_proxies", { msg: ltr(e.message) });
  }
}

// Derive a proxy id from the URL's host, port, and path only —
// never userinfo or query/fragment (mirrors the CLI's
// derive_proxy_id). Deriving from the raw URL minted an id
// containing the password, which then persisted and listed
// (GET /api/proxies redacts the url, not the id).
function deriveProxyId(url) {
  const rest = url.includes("://") ? url.split("://").slice(1).join("://") : url;
  const authorityEnd = rest.search(/[/?#]/);
  const authority = authorityEnd === -1 ? rest : rest.slice(0, authorityEnd);
  const hostPort = authority.slice(authority.lastIndexOf("@") + 1);
  let path = "";
  if (authorityEnd !== -1 && rest[authorityEnd] === "/") {
    const tail = rest.slice(authorityEnd);
    const pathEnd = tail.search(/[?#]/);
    path = pathEnd === -1 ? tail : tail.slice(0, pathEnd);
  }
  const id = (hostPort + path)
    .replace(/[^a-zA-Z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return id || "proxy";
}

$("proxy-save")?.addEventListener("click", async () => {
  const msg = $("proxy-message");
  msg.textContent = "";
  const url = $("proxy-url").value.trim();
  const tag = $("proxy-tag").value;
  const customId = $("proxy-id").value.trim();

  if (!url) {
    msg.textContent = t("proxy_url_required");
    return;
  }
  const id = customId || deriveProxyId(url);

  try {
    // Omit enabled/weight: the admin API preserves the stored
    // pair on update (hardcoding them silently re-enabled a
    // disabled proxy and reset its weight).
    const result = await api("/api/proxies", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id, url, tag }),
    });
    $("proxy-url").value = "";
    $("proxy-id").value = "";
    msg.textContent =
      result?.outcome === "updated"
        ? t("proxy_updated")
        : result?.outcome === "unchanged"
          ? t("proxy_unchanged")
          : t("proxy_added");
    setTimeout(() => { msg.textContent = ""; }, 2000);
    loadProxies();
  } catch (e) {
    msg.textContent = t("add_failed", { msg: e.message });
  }
});

$("btn-copy-worker-script")?.addEventListener("click", async () => {
  const btn = $("btn-copy-worker-script");
  try {
    const resp = await authFetch("/api/relay/worker.js");
    if (!resp.ok) {
      // Never copy an error envelope to the clipboard as if it
      // were the worker script.
      throw new Error(t("server_returned", { status: resp.status }));
    }
    const script = await resp.text();
    const manual = $("relay-script-manual");
    const note = $("relay-copy-note");
    if (await copyText(script)) {
      if (manual) manual.hidden = true;
      if (note) note.hidden = true;
      const orig = btn.textContent;
      btn.textContent = t("copied_clipboard");
      setTimeout(() => { btn.textContent = orig; }, 2500);
    } else {
      // Plain-HTTP LAN with no working copy path: present
      // the exact script selected in a box the operator
      // can copy manually, with the localized reason.
      if (manual) {
        manual.value = script;
        manual.hidden = false;
        manual.focus();
        manual.select();
      }
      if (note) {
        note.textContent = t("copy_failed_manual");
        note.hidden = false;
      }
    }
  } catch (e) {
    alert(t("copy_script_failed", { msg: e.message }));
  }
});

// ---------------------------------------------------------------- COSTS & LATENCY

// Daily usage trend (wave 65 batch B), fed by
// /api/usage/daily?days=30: one bar per UTC day of
// recorded requests, zero days included by the API.
// Honesty: an all-zero window renders the empty state
// with no bars (never a fake baseline bar), today is
// hatched and labelled partial, and each bar's title
// carries the exact requests/succeeded/failed/tokens
// and the priced cost (a floor when unpriced rows ride
// that day, via fmtUsdFloor). A failed load clears the
// chart and says so instead of leaving stale bars.
async function loadDailyUsage() {
  const gen = beginPageLoad("daily-usage");
  const chart = $("daily-chart");
  const note = $("daily-chart-note");
  try {
    const data = await api("/api/usage/daily?days=30");
    if (!isCurrentPageLoad("daily-usage", gen)) return;
    const series = Array.isArray(data.series) ? data.series : [];
    chart.replaceChildren();
    const max = series.reduce((m, d) => Math.max(m, d.requests || 0), 0);
    $("daily-axis-from").textContent = series.length ? series[0].date : "";
    $("daily-axis-to").textContent = series.length
      ? series[series.length - 1].date
      : "";
    $("daily-axis-max").textContent =
      max > 0 ? t("daily_max_label", { n: fmtCount(max) }) : "";
    if (max === 0) {
      note.textContent = t("daily_empty");
      return;
    }
    for (const d of series) {
      const wrap = el("div", "daily-bar-wrap");
      wrap.title = t("daily_bar_title", {
        date: ltr(d.date),
        requests: fmtCount(d.requests || 0),
        succeeded: fmtCount(d.succeeded || 0),
        failed: fmtCount(d.failed || 0),
        tokens: fmtCount(d.total_tokens || 0),
        cost: fmtUsdFloor(d.cost_micros || 0, d.unpriced_rows || 0),
      });
      const bar = el(
        "div",
        "daily-bar" + (d.partial ? " daily-bar-partial" : "")
      );
      // A nonzero day always shows at least a sliver; a
      // zero day shows nothing above the axis.
      bar.style.height =
        d.requests > 0
          ? Math.max(2, ((d.requests || 0) / max) * 100) + "%"
          : "0";
      wrap.appendChild(bar);
      chart.appendChild(wrap);
    }
    const unpriced = series.reduce((sum, d) => sum + (d.unpriced_rows || 0), 0);
    note.textContent =
      t("daily_note") +
      (unpriced > 0
        ? " " + t("daily_unpriced_note", { n: fmtCount(unpriced) })
        : "");
  } catch (e) {
    if (!isCurrentPageLoad("daily-usage", gen)) return;
    console.error("Failed to load daily usage:", e);
    chart.replaceChildren();
    $("daily-axis-from").textContent = "";
    $("daily-axis-to").textContent = "";
    $("daily-axis-max").textContent = "";
    note.textContent = t("could_not_daily", { msg: ltr(e.message) });
  }
}

async function loadCosts() {
  const gen = beginPageLoad("costs");
  // The trend loads independently: a costs failure must
  // not hide it, nor its failure the costs tables.
  loadDailyUsage();
  try {
    const data = await api("/api/costs");
    if (!isCurrentPageLoad("costs", gen)) return;
    const m = data.metrics || {};
    const b = data.breakdown || {};

    $("costs-total-spend").textContent = fmtUsdFloor(b.total_micros || 0, b.unpriced_rows || 0);
    // Zero requests: latency is n/a, never a measured-looking 0 ms.
    $("costs-avg-lat").textContent = m.requests > 0 ? `${m.avg_latency_ms || 0} ms` : "n/a";
    $("costs-p50").textContent = m.requests > 0 ? `${m.p50_latency_ms || 0} ms` : "n/a";
    $("costs-p95-p99").textContent =
      m.requests > 0 ? `${m.p95_latency_ms || 0} / ${m.p99_latency_ms || 0} ms` : "n/a";
    renderSpeedCards("costs", m);

    const fillSpend = (tbodyId, entries) => {
      const tbody = $(tbodyId);
      tbody.replaceChildren();
      for (const [name, line] of Object.entries(entries || {})) {
        const tr = el("tr");
        // Rows booked before a provider/model served
        // carry an empty key: label it, never blank
        // (wave 97 batch C).
        tr.appendChild(td("mono font-bold", name || t("unattributed_label")));
        tr.appendChild(td("", fmtTokens(line.requests)));
        tr.appendChild(td("", fmtTokens(line.prompt_tokens)));
        tr.appendChild(td("", fmtTokens(line.cache_read_input_tokens)));
        tr.appendChild(td("", fmtTokens(line.cache_creation_input_tokens)));
        tr.appendChild(td("", fmtTokens(line.completion_tokens)));
        tr.appendChild(
          td("right mono font-bold ok", fmtUsdFloor(line.cost_micros, line.unpriced_rows || 0))
        );
        tbody.appendChild(tr);
      }
    };
    fillSpend("costs-provider-rows", b.by_provider);
    fillSpend("costs-model-rows", b.by_model);
    // By-tag attribution (wave 74 batch B): retained raw
    // rows only, not a partition (the overlap note above
    // the table states it in the UI language), explicit
    // untagged bucket, floor marker via fmtUsdFloor, and
    // the retention caveat shown only when folded
    // history exists.
    const byTag = b.by_tag || { tags: {}, untagged: null, retention_truncated: false };
    const tagTbody = $("costs-tag-rows");
    tagTbody.replaceChildren();
    const tagRow = (name, line) => {
      const tr = el("tr");
      const nameCell = td("mono font-bold tag-name", name);
      nameCell.dir = "ltr";
      tr.appendChild(nameCell);
      tr.appendChild(td("", fmtTokens(line.requests)));
      tr.appendChild(td("", fmtTokens(line.succeeded)));
      tr.appendChild(td("", fmtTokens(line.failed)));
      tr.appendChild(td("", fmtTokens(line.total_tokens)));
      tr.appendChild(
        td("right mono font-bold ok", fmtUsdFloor(line.cost_micros, line.unpriced_rows || 0))
      );
      tagTbody.appendChild(tr);
    };
    for (const [name, line] of Object.entries(byTag.tags || {})) tagRow(name, line);
    if (byTag.untagged) tagRow(t("untagged_label"), byTag.untagged);
    const tagRetention = $("costs-tag-retention-note");
    tagRetention.hidden = !byTag.retention_truncated;
    if (byTag.retention_truncated) {
      tagRetention.textContent = t("tag_retention_note");
    }
    const unpriced = b.unpriced_rows || 0;
    const note = $("costs-unpriced-note");
    note.hidden = unpriced === 0;
    if (unpriced > 0) {
      note.textContent = t("unpriced_warning", { n: unpriced });
    }
  } catch (e) {
    if (!isCurrentPageLoad("costs", gen)) return;
    console.error("Failed to load costs:", e);
    $("costs-total-spend").textContent = t("unavailable");
    $("costs-avg-lat").textContent = t("unavailable");
    $("costs-p50").textContent = t("unavailable");
    $("costs-p95-p99").textContent = t("unavailable");
    speedCardsUnavailable("costs");
    // The spend tables must not keep the previous load's rows
    // standing as current figures.
    $("costs-provider-rows").replaceChildren();
    $("costs-model-rows").replaceChildren();
    $("costs-tag-rows").replaceChildren();
    $("costs-tag-retention-note").hidden = true;
    const note = $("costs-unpriced-note");
    note.hidden = false;
    note.textContent = t("could_not_costs", { msg: ltr(e.message) });
  }
}

$("btn-refresh-costs")?.addEventListener("click", loadCosts);

// ---------------------------------------------------------------- PLAYGROUND TESTER

// Tester in-flight guard (wave 85 batch B): a second
// click while a request streamed fired a duplicate
// inference request, and the two streams interleaved
// into one output box.
let testerInFlight = false;
$("btn-run-test")?.addEventListener("click", async () => {
  if (testerInFlight) return;
  const model = $("test-model").value.trim();
  const prompt = $("test-prompt").value.trim();
  const outBox = $("test-output-box");
  const statusEl = $("test-status");

  if (!model) {
    statusEl.textContent = t("tester_specify");
    return;
  }
  // An empty prompt used to spend a real inference
  // request on a blank user message (wave 92 batch C):
  // reject it here, in the UI language, before any fetch.
  if (!prompt) {
    statusEl.textContent = t("tester_prompt_required");
    $("test-prompt").focus();
    return;
  }

  const runBtn = $("btn-run-test");
  testerInFlight = true;
  runBtn.disabled = true;
  try {
  statusEl.textContent = t("connecting");
  outBox.hidden = false;
  outBox.textContent = "";

  const t0 = performance.now();
  try {
    // Inference endpoint, inference key: the field above
    // when filled, else the admin key (single-key setups
    // where admin falls back to inference). Never authFetch:
    // it would overwrite Authorization with the admin key.
    const inferenceKey =
      ($("test-inference-key")?.value || "").trim() ||
      safeStorageGet("session", INFERENCE_KEY_STORAGE) ||
      adminKey;
    const headers = { "content-type": "application/json" };
    if (inferenceKey) headers.Authorization = "Bearer " + inferenceKey;
    const resp = await fetch("/v1/chat/completions", {
      method: "POST",
      headers,
      body: JSON.stringify({
        model,
        messages: [{ role: "user", content: prompt }],
        stream: true,
      }),
    });

    if (!resp.ok) {
      let errText = resp.statusText;
      try {
        const errJson = await resp.json();
        errText = errJson.error?.message || errText;
      } catch {}
      if (resp.status === 401) {
        // The playground spends inference quota, so it needs an
        // inference key (server.api_keys); a distinct admin key
        // (server.admin_keys) alone cannot run it.
        errText += t("tester_key_note");
      }
      outBox.textContent = `[HTTP ${resp.status}] ${errText}`;
      statusEl.textContent = t("failed_in", { ms: (performance.now() - t0).toFixed(0) });
      return;
    }

    statusEl.textContent = t("streaming");
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let text = "";

    // SSE events: a payload may span several `data:` lines
    // (joined with "\n"); the event ends at a blank line. Strip
    // exactly one leading space after the colon, per spec.
    // A terminal failure after commit arrives as an in-stream
    // `data: {"error": ...}` frame with no [DONE] (an upstream
    // error chunk may even be followed by [DONE]): track both
    // so neither reads as "Completed".
    let dataLines = [];
    let sawDone = false;
    let streamError = null;
    // A completion can finish with no text at all —
    // reasoning-only (the cap spent thinking), a tool
    // call with no prose, or an empty choice (wave 92
    // batch C). Track what did arrive so the verdict
    // names it instead of a plain "Completed" over an
    // empty box.
    let sawReasoning = false;
    let sawToolCall = false;
    let finishReason = null;
    const flushSseEvent = () => {
      if (dataLines.length === 0) return;
      const dataStr = dataLines.join("\n");
      dataLines = [];
      if (dataStr === "[DONE]") {
        sawDone = true;
        return;
      }
      try {
        const parsed = JSON.parse(dataStr);
        if (parsed.error) {
          streamError =
            typeof parsed.error === "string"
              ? parsed.error
              : parsed.error.message || JSON.stringify(parsed.error);
          return;
        }
        const choice = parsed.choices?.[0];
        if (choice?.error) {
          streamError =
            streamError ||
            (typeof choice.error === "string"
              ? choice.error
              : choice.error.message || JSON.stringify(choice.error));
        }
        if (choice?.finish_reason) {
          finishReason = choice.finish_reason;
          if (finishReason === "error") {
            streamError = streamError || t("upstream_finish_error");
          }
        }
        const delta = choice?.delta || choice?.message || {};
        if (
          (typeof delta.reasoning_content === "string" &&
            delta.reasoning_content) ||
          (typeof delta.reasoning === "string" && delta.reasoning)
        ) {
          sawReasoning = true;
        }
        if (
          (Array.isArray(delta.tool_calls) && delta.tool_calls.length > 0) ||
          delta.function_call
        ) {
          sawToolCall = true;
        }
        // Content is a string on the OpenAI shape, an
        // array of text parts on some providers; a
        // refusal is text the user should see, not an
        // empty completion.
        let deltaText = "";
        if (typeof delta.content === "string") {
          deltaText = delta.content;
        } else if (Array.isArray(delta.content)) {
          deltaText = delta.content
            .map((part) =>
              typeof part === "string"
                ? part
                : typeof part?.text === "string"
                  ? part.text
                  : ""
            )
            .join("");
        }
        if (!deltaText && typeof delta.refusal === "string") {
          deltaText = delta.refusal;
        }
        text += deltaText;
        outBox.textContent = text;
      } catch {}
    };
    const handleSseLine = (line) => {
      const bare = line.endsWith("\r") ? line.slice(0, -1) : line;
      if (bare === "") {
        flushSseEvent();
      } else if (bare.startsWith("data:")) {
        const rest = bare.slice(5);
        dataLines.push(rest.startsWith(" ") ? rest.slice(1) : rest);
      }
    };

    // A network chunk can split an SSE line anywhere: buffer the
    // trailing partial line across chunks and only parse whole
    // lines, then flush whatever remains at end of stream.
    let sseBuffer = "";
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      sseBuffer += decoder.decode(value, { stream: true });
      const lines = sseBuffer.split("\n");
      sseBuffer = lines.pop();
      for (const line of lines) handleSseLine(line);
    }
    sseBuffer += decoder.decode();
    if (sseBuffer.trim()) handleSseLine(sseBuffer);
    flushSseEvent();
    const elapsed = (performance.now() - t0).toFixed(0);
    if (streamError) {
      outBox.textContent = text ? `${text}\n[error] ${streamError}` : `[error] ${streamError}`;
      statusEl.textContent = t("failed_in_msg", { ms: elapsed, msg: streamError });
    } else if (!sawDone) {
      statusEl.textContent = t("truncated_in", { ms: elapsed });
    } else if (!text) {
      // Finished cleanly but produced no text: say what
      // it did produce (reasoning and/or a tool call, or
      // nothing) in both the status and the output box,
      // with the finish reason when it explains the
      // emptiness (e.g. `length`).
      const key =
        sawReasoning && sawToolCall
          ? "tester_no_text_reasoning_tool"
          : sawReasoning
            ? "tester_no_text_reasoning"
            : sawToolCall
              ? "tester_no_text_tool"
              : "tester_no_text";
      let note = t(key, { ms: elapsed });
      if (finishReason && finishReason !== "stop") {
        note += ` (finish_reason: ${finishReason})`;
      }
      outBox.textContent = note;
      statusEl.textContent = note;
    } else {
      statusEl.textContent = t("completed_in", { ms: elapsed });
    }
    loadStatus();
  } catch (e) {
    outBox.textContent = t("error_msg", { msg: e.message });
    statusEl.textContent = t("execution_failed");
  }
  } finally {
    testerInFlight = false;
    runBtn.disabled = false;
  }
});

// ---------------------------------------------------------------- FREE TIERS
//
// Catalog-stated free quota only (/api/free-tiers). Unknown is
// rendered as unknown / not stated — never unlimited, never
// zero. Identical stated limit sets arrive collapsed from the
// server and are shown once, never multiplied by model count.
// Totals are labelled sum-of-stated-only with the count of
// providers that have no stated estimate beside them.

const LIMIT_DIMENSIONS = [
  ["rpm", "dim_rpm"],
  ["rpd", "dim_rpd"],
  ["rpw", "dim_rpw"],
  ["rpmo", "dim_rpmo"],
  ["tpm", "dim_tpm"],
  ["tpd", "dim_tpd"],
  ["tpw", "dim_tpw"],
  ["tpmo", "dim_tpmo"],
  ["concurrency", "dim_concurrency"],
];

function fmtCount(n) {
  return Number(n).toLocaleString(lang === "fa" ? "fa-IR" : "en-US");
}

function estimateText(estimate, unit) {
  if (!estimate) return null;
  const basis =
    estimate.basis === "stated_monthly"
      ? t("basis_monthly")
      : estimate.basis === "stated_daily_x30"
        ? t("basis_daily_x30")
        : t("basis_smaller");
  return t("estimate_line", { value: fmtCount(estimate.value), unit: t(unit), basis });
}

function offerLine(offer) {
  if (!offer) return null;
  if (offer.type === "one_time_credit") {
    return offer.grant_tokens_total != null
      ? t("one_time_credit_line", { n: fmtCount(offer.grant_tokens_total) })
      : t("one_time_credit_unknown");
  }
  if (offer.type === "free_tier") return t("free_tier_offer_line");
  if (offer.type === "card_or_deposit") return t("card_or_deposit_offer_line");
  // Fail closed (wave 96 batch C): `unknown` is the wire
  // type for unrecognized catalog offer vocabulary, and
  // any future type this build does not know reads the
  // same way — labelled not-recurring-free, never
  // silently unlabelled beside quota lines.
  return t("unknown_offer_line");
}

function appendOfferLines(card, offer, claimUrl, requiresCard, requiresDeposit) {
  const line = offerLine(offer);
  if (line) {
    const row = el("div", "quota-line quota-offer-line");
    if (offer.type === "one_time_credit") {
      row.appendChild(badge(t("one_time_credit_badge"), "warn"));
      row.appendChild(document.createTextNode(" "));
    }
    row.appendChild(document.createTextNode(line));
    card.appendChild(row);
  }
  if (offer && offer.type === "one_time_credit") {
    card.appendChild(el("div", "quota-unknown", t("one_time_credit_excluded")));
  }
  const gates = [];
  if (requiresCard) gates.push(t("offer_requires_card"));
  if (requiresDeposit) gates.push(t("offer_requires_deposit"));
  if (gates.length) card.appendChild(el("div", "quota-line", gates.join(" · ")));
  if (offer && offer.note) {
    card.appendChild(el("div", "quota-line quota-offer-note", t("offer_note_line", { note: ltr(offer.note) })));
  }
  if (typeof claimUrl === "string" && /^https?:\/\//i.test(claimUrl)) {
    const row = el("div", "quota-line");
    const link = el("a", "quota-claim-link", t("offer_claim_link"));
    link.href = claimUrl;
    link.target = "_blank";
    link.rel = "noopener noreferrer";
    row.appendChild(link);
    card.appendChild(row);
  }
}

function renderCatalogOfferCard(offer) {
  const card = el("div", "quota-card");
  const head = el("div", "quota-head");
  const title = el("div");
  title.appendChild(el("span", "quota-provider", offer.name || offer.provider_id));
  if (offer.name && offer.name !== offer.provider_id) {
    title.appendChild(el("div", "quota-display", offer.provider_id));
  }
  head.appendChild(title);
  head.appendChild(badge(t("one_time_credit_badge"), "warn"));
  card.appendChild(head);
  appendOfferLines(
    card,
    {
      type: "one_time_credit",
      grant_tokens_total: offer.grant_tokens_total,
      note: offer.note,
    },
    offer.claim_url,
    Array.isArray(offer.models) && offer.models.some((m) => m.requires_card),
    Array.isArray(offer.models) && offer.models.some((m) => m.requires_deposit)
  );
  const models = Array.isArray(offer.models) ? offer.models : [];
  if (models.length) {
    const shown = models.slice(0, 4).map((m) => m.id).join(", ");
    card.appendChild(
      el(
        "div",
        "quota-line",
        t("catalog_offer_models", {
          names:
            ltr(shown) +
            (models.length > 4 ? ` ${t("more_n", { n: models.length - 4 })}` : ""),
        })
      )
    );
    // Per-model grants when they differ from the single
    // provider figure (or no single figure was stated):
    // each stated size is shown, none invented.
    for (const model of models) {
      if (model.grant_tokens_total != null && model.grant_tokens_total !== offer.grant_tokens_total) {
        card.appendChild(
          el(
            "div",
            "quota-line",
            `${ltr(model.id)}: ${t("one_time_credit_line", { n: fmtCount(model.grant_tokens_total) })}`
          )
        );
      }
      if (model.note && model.note !== offer.note) {
        card.appendChild(
          el("div", "quota-line quota-offer-note", `${ltr(model.id)}: ${t("offer_note_line", { note: ltr(model.note) })}`)
        );
      }
    }
  }
  card.appendChild(el("div", "quota-unknown", t("catalog_offer_unregistered")));
  return card;
}

function renderFreeTierCard(p) {
  const card = el("div", "quota-card");
  const head = el("div", "quota-head");
  const title = el("div");
  title.appendChild(el("span", "quota-provider", p.id));
  if (p.display_name && p.display_name !== p.id) {
    title.appendChild(el("div", "quota-display", p.display_name));
  }
  head.appendChild(title);
  head.appendChild(
    p.models_with_stated_quota > 0
      ? badge(t("stated_limits"), "ok")
      : badge(t("quota_unknown_badge"), "warn", t("quota_unknown_badge_title"))
  );
  card.appendChild(head);

  card.appendChild(el("div", "quota-line", p.base_url ? ltr(p.base_url) : t("endpoint_unknown")));
  const freeParts = [];
  if (p.free_models > 0) freeParts.push(t("known_free", { n: p.free_models }));
  if (p.paid_models > 0) freeParts.push(t("known_paid", { n: p.paid_models }));
  if (p.unknown_free_models > 0) freeParts.push(t("free_paid_unknown", { n: p.unknown_free_models }));
  card.appendChild(
    el(
      "div",
      "quota-line",
      t("free_models_line", { total: p.models_total, stated: p.models_with_stated_quota, unknown: p.models_unknown_quota }) +
        (freeParts.length ? ` · ${freeParts.join(" · ")}` : "")
    )
  );
  if (p.billing) {
    card.appendChild(el("div", "quota-line", t("billing_line", { value: ltr(p.billing) })));
  }
  if (p.duplicate_of) {
    card.appendChild(
      el(
        "div",
        "quota-unknown",
        t("duplicate_of", { name: ltr(p.duplicate_of) })
      )
    );
  }

  const sets = Array.isArray(p.limit_sets) ? p.limit_sets : [];
  if (sets.length === 0) {
    card.appendChild(
      el("div", "quota-unknown", t("free_quota_unknown"))
    );
  }
  for (const set of sets) {
    const limits = set.limits || {};
    const stated = LIMIT_DIMENSIONS.filter(([key]) => limits[key] != null).map(
      ([key, label]) => `${fmtCount(limits[key])} ${t(label)}`
    );
    card.appendChild(
      el(
        "div",
        "quota-line",
        stated.length
          ? t("stated_line", { parts: stated.join(" · ") })
          : t("stated_no_numeric")
      )
    );
    appendOfferLines(card, set.offer, set.claim_url, set.requires_card, set.requires_deposit);
    const meta = [];
    if (limits.basis) meta.push(t("meta_basis", { value: ltr(limits.basis) }));
    if (limits.reset_window) meta.push(t("meta_resets", { value: ltr(limits.reset_window) }));
    if (limits.source) meta.push(t("meta_source", { value: ltr(limits.source) }));
    if (meta.length) card.appendChild(el("div", "quota-line", meta.join(" · ")));
    const modelNames = Array.isArray(set.models) ? set.models : [];
    const shown = modelNames.slice(0, 4).join(", ");
    card.appendChild(
      el(
        "div",
        "quota-line",
        t("stated_identically", {
          n: set.model_count,
          names:
            (shown ? `: ${ltr(shown)}` : "") +
            (modelNames.length > 4 ? ` ${t("more_n", { n: modelNames.length - 4 })}` : ""),
        })
      )
    );
    const estimates = [
      estimateText(set.monthly_requests_estimate, "unit_requests"),
      estimateText(set.monthly_tokens_estimate, "unit_tokens"),
    ].filter(Boolean);
    if (!(set.offer && set.offer.type === "one_time_credit")) {
      card.appendChild(
        el(
          "div",
          estimates.length ? "quota-line" : "quota-unknown",
          estimates.length
            ? t("monthly_estimate", { parts: estimates.join(" · ") })
            : t("monthly_estimate_unknown")
        )
      );
    }
  }
  if (sets.length > 1) {
    card.appendChild(
      el(
        "div",
        "quota-unknown",
        t("multiple_sets")
      )
    );
  }
  return card;
}

async function loadFreeTiers() {
  const gen = beginPageLoad("free-tiers");
  const grid = $("free-tiers-grid");
  const note = $("free-tiers-note");
  const totalsBox = $("free-tiers-totals");
  const catalogBox = $("free-tiers-catalog-offers");
  const catalogGrid = $("free-tiers-catalog-grid");
  try {
    const data = await api("/api/free-tiers");
    if (!isCurrentPageLoad("free-tiers", gen)) return;
    const providers = Array.isArray(data.providers) ? data.providers : [];
    const catalogOffers = Array.isArray(data.catalog_offers) ? data.catalog_offers : [];
    const totals = data.totals || {};
    grid.replaceChildren(...providers.map(renderFreeTierCard));
    if (catalogBox && catalogGrid) {
      catalogGrid.replaceChildren(...catalogOffers.map(renderCatalogOfferCard));
      catalogBox.hidden = catalogOffers.length === 0;
    }
    note.hidden = providers.length > 0;
    if (providers.length === 0) {
      note.textContent = t("no_registered_providers");
    }
    totalsBox.replaceChildren();
    const reqTotal = totals.monthly_requests_estimate_stated_only;
    const tokTotal = totals.monthly_tokens_estimate_stated_only;
    totalsBox.appendChild(
      el(
        "div",
        "quota-line",
        reqTotal != null
          ? t("total_requests_known", { value: fmtCount(reqTotal), counted: totals.providers_counted_in_requests_total, without: totals.providers_without_monthly_requests_estimate, total: totals.providers_total })
          : t("total_requests_unknown", { without: totals.providers_without_monthly_requests_estimate, total: totals.providers_total })
      )
    );
    totalsBox.appendChild(
      el(
        "div",
        "quota-line",
        tokTotal != null
          ? t("total_tokens_known", { value: fmtCount(tokTotal), counted: totals.providers_counted_in_tokens_total, without: totals.providers_without_monthly_tokens_estimate, total: totals.providers_total })
          : t("total_tokens_unknown", { without: totals.providers_without_monthly_tokens_estimate, total: totals.providers_total })
      )
    );
    totalsBox.appendChild(
      el(
        "div",
        "quota-line",
        t("providers_stated_line", { stated: totals.providers_with_stated_quota, unknown: totals.providers_unknown_quota }) +
          (Array.isArray(totals.duplicate_registrations_excluded) &&
          totals.duplicate_registrations_excluded.length
            ? t("duplicates_counted_once", { names: ltr(totals.duplicate_registrations_excluded.join(", ")) })
            : "")
      )
    );
    totalsBox.hidden = false;
  } catch (e) {
    if (!isCurrentPageLoad("free-tiers", gen)) return;
    grid.replaceChildren();
    if (catalogBox && catalogGrid) {
      catalogGrid.replaceChildren();
      catalogBox.hidden = true;
    }
    totalsBox.hidden = true;
    totalsBox.replaceChildren();
    note.hidden = false;
    note.textContent = t("could_not_free_tiers", { msg: ltr(e.message) });
  }
}

// ---------------------------------------------------------------- CONNECT

// Tool order matches the server renderer's presentation order.
const CONNECT_TOOLS = ["claude-code", "codex", "cursor", "cline", "opencode", "openai"];

async function loadConnect() {
  const gen = beginPageLoad("connect");
  const list = $("connect-list");
  const note = $("connect-note");
  try {
    const data = await api("/api/connect");
    if (!isCurrentPageLoad("connect", gen)) return;
    list.replaceChildren();
    note.hidden = true;
    for (const id of CONNECT_TOOLS) {
      const tool = data.tools?.[id];
      if (!tool) continue;
      const card = el("div", "connect-card");
      const head = el("div", "connect-head");
      head.appendChild(el("h3", null, tool.title || id));
      const copyBtn = el("button", "btn-primary font-xs", t("copy"));
      copyBtn.addEventListener("click", async () => {
        copyBtn.textContent = (await copyText(tool.snippet))
          ? t("copied")
          : t("copy_failed_manual");
        setTimeout(() => { copyBtn.textContent = t("copy"); }, 2500);
      });
      head.appendChild(copyBtn);
      card.appendChild(head);
      for (const warning of tool.warnings || []) {
        const warn = el("p", "connect-warning", "⚠ " + warning);
        warn.dir = "auto";
        card.appendChild(warn);
      }
      // Snippet text is server-rendered but still inserted with
      // textContent only, like every dynamic value here.
      const snippet = el("pre", "connect-snippet mono", tool.snippet);
      snippet.dir = "ltr";
      card.appendChild(snippet);
      list.appendChild(card);
    }
    if (list.childElementCount === 0) {
      note.hidden = false;
      note.textContent = t("no_snippets");
    }
  } catch (e) {
    if (!isCurrentPageLoad("connect", gen)) return;
    list.replaceChildren();
    note.hidden = false;
    note.textContent = t("could_not_connect", { msg: ltr(e.message) });
  }
}

// ---------------------------------------------------------------- USAGE LOG

async function loadUsage() {
  const gen = beginPageLoad("usage");
  try {
    const rows = await api("/api/usage/recent?limit=50");
    if (!isCurrentPageLoad("usage", gen)) return;
    const tbody = $("usage-rows");
    tbody.replaceChildren();
    const usageNote = $("usage-note");
    usageNote.hidden = rows.length > 0;
    if (rows.length === 0) usageNote.textContent = t("no_requests");

    for (const r of rows) {
      const isEst = r.usage_estimated;
      const prefix = isEst ? "~" : "";
      const promptTok = r.prompt_tokens ? `${prefix}${fmtTokens(r.prompt_tokens)}` : "0";
      const compTok = r.completion_tokens ? `${prefix}${fmtTokens(r.completion_tokens)}` : "0";

      const tokenCell = td("mono right", `${promptTok} / ${compTok}`);
      // Per-request prompt-cache subsets of the prompt total,
      // shown only when nonzero so cache-free rows stay clean.
      const cacheParts = [];
      if (r.cache_read_input_tokens) {
        cacheParts.push(t("cache_read_n", { n: fmtTokens(r.cache_read_input_tokens) }));
      }
      if (r.cache_creation_input_tokens) {
        cacheParts.push(t("cache_creation_n", { n: fmtTokens(r.cache_creation_input_tokens) }));
      }
      if (cacheParts.length > 0) {
        const cacheLine = el("div", "muted font-xs", cacheParts.join(" · "));
        cacheLine.title = t("cache_subset_title");
        tokenCell.appendChild(cacheLine);
      }
      if (isEst) {
        tokenCell.appendChild(document.createTextNode(" "));
        const est = el("span", "estimated", t("est_badge"));
        est.title = t("est_badge_title");
        tokenCell.appendChild(est);
      }

      const tr = el("tr");
      tr.appendChild(td("mono muted font-xs", fmtTime(r.ts_ms)));
      tr.appendChild(td("mono font-bold", r.requested_model));
      const servedCell = td(
        "mono muted font-xs",
        `${r.provider || "—"} / ${r.served_model || "—"}`
      );
      // Failovers badge + expandable route trail. Every value
      // renders via textContent (el/td/badge): candidate and
      // combo names are operator/upstream strings, never HTML.
      const route = r.route && Array.isArray(r.route.attempts) ? r.route : null;
      let trailRow = null;
      // Operation + combo strategy (wave 52): a side-operation
      // row names its operation, and a round-robin serve names
      // its strategy, beside the failover/cache badges.
      if (r.failovers > 0 || route || r.cached || r.operation) {
        const meta = el("div", "route-meta");
        if (r.operation) meta.appendChild(badge(r.operation, ""));
        if (route && route.combo_strategy) {
          meta.appendChild(
            badge(
              t("route_combo_strategy", {
                strategy: route.combo_strategy,
                n: route.sticky_limit ?? "—",
              }),
              "ok"
            )
          );
        }
        if (r.failovers > 0) {
          meta.appendChild(badge(t("failovers_badge", { n: r.failovers }), "warn"));
        }
        if (r.cached) meta.appendChild(badge(t("cached_badge"), "ok"));
        if (route && route.attempts.length > 0) {
          const toggle = el("button", "route-toggle", t("route_show"));
          toggle.type = "button";
          toggle.setAttribute("aria-expanded", "false");
          toggle.addEventListener("click", () => {
            if (!trailRow) return;
            trailRow.hidden = !trailRow.hidden;
            toggle.setAttribute("aria-expanded", String(!trailRow.hidden));
            toggle.textContent = t(trailRow.hidden ? "route_show" : "route_hide");
          });
          meta.appendChild(toggle);
        }
        if (meta.childNodes.length > 0) servedCell.appendChild(meta);
      }
      // Correlation id (wave 60 batch B): the same value
      // the client saw on x-vibe-request-id, with a copy
      // affordance for quoting it back in a lookup.
      // Pre-v7 rows carry null and show nothing.
      if (r.request_id) {
        const idLine = el("div", "request-id-line");
        const idText = el("span", "mono muted font-xs", r.request_id);
        idText.dir = "ltr";
        idLine.appendChild(idText);
        const copyBtn = el("button", "route-toggle", t("copy_request_id"));
        copyBtn.type = "button";
        copyBtn.addEventListener("click", async () => {
          copyBtn.textContent = (await copyText(r.request_id))
            ? t("copied")
            : t("copy_failed_manual");
          setTimeout(() => { copyBtn.textContent = t("copy_request_id"); }, 2500);
        });
        idLine.appendChild(copyBtn);
        servedCell.appendChild(idLine);
      }
      // Client W3C trace id (wave 71 batch B): the same
      // value the client saw on x-vibe-trace-id, with a
      // copy affordance for quoting it back in a lookup.
      // Untraced / pre-v9 rows carry null and show nothing.
      if (r.trace_id) {
        const traceLine = el("div", "request-id-line");
        const traceText = el(
          "span",
          "mono muted font-xs",
          `${t("trace_id_label")} ${r.trace_id}`
        );
        traceText.dir = "ltr";
        traceLine.appendChild(traceText);
        const traceCopyBtn = el("button", "route-toggle", t("copy_trace_id"));
        traceCopyBtn.type = "button";
        traceCopyBtn.addEventListener("click", async () => {
          traceCopyBtn.textContent = (await copyText(r.trace_id))
            ? t("copied")
            : t("copy_failed_manual");
          setTimeout(() => { traceCopyBtn.textContent = t("copy_trace_id"); }, 2500);
        });
        traceLine.appendChild(traceCopyBtn);
        servedCell.appendChild(traceLine);
      }
      // Client-stated request tags (wave 74 batch B): the
      // canonical label set the row recorded, as chips.
      // Untagged / pre-v10 rows carry null and show
      // nothing. Text only, never markup: a tag is
      // client-stated input.
      if (Array.isArray(r.tags) && r.tags.length > 0) {
        const chips = el("div", "tag-chips");
        chips.setAttribute("aria-label", t("tags_label"));
        for (const tag of r.tags) {
          const chip = el("span", "badge tag-chip mono", tag);
          chip.dir = "ltr";
          chips.appendChild(chip);
        }
        servedCell.appendChild(chips);
      }
      tr.appendChild(servedCell);
      const statusCell = td("", badge(r.status, r.status < 300 ? "ok" : "err"));
      if (r.error_code) {
        statusCell.appendChild(el("div", "muted font-xs mono", r.error_code));
      }
      tr.appendChild(statusCell);
      tr.appendChild(tokenCell);
      // TTFT sub-line under total latency: null (non-streaming,
      // cache, failed, pre-v8 rows) reads n/a, never 0 and
      // never the total dressed up as TTFT.
      const latencyCell = td("mono right muted font-xs", `${r.latency_ms} ms`);
      latencyCell.appendChild(
        el(
          "div",
          "muted font-xs",
          r.ttft_ms != null ? t("usage_ttft", { n: r.ttft_ms }) : "TTFT n/a"
        )
      );
      tr.appendChild(latencyCell);
      tbody.appendChild(tr);

      if (route && route.attempts.length > 0) {
        trailRow = el("tr", "route-trail-row");
        trailRow.hidden = true;
        const cell = td("route-trail-cell");
        cell.colSpan = 6;
        const head = [];
        if (route.combo) head.push(t("route_combo", { name: route.combo }));
        if (route.combo_strategy) {
          head.push(
            t("route_combo_strategy", {
              strategy: route.combo_strategy,
              n: route.sticky_limit ?? "—",
            })
          );
        }
        if (route.chain_len != null) {
          head.push(t("route_chain_len", { n: route.chain_len }));
        }
        if (route.served) head.push(t("route_served", { model: route.served }));
        if (route.affinity) {
          head.push(
            t("route_affinity", {
              outcome: route.affinity.outcome,
              source: route.affinity.source,
            })
          );
          if (route.affinity.promoted_from_index != null) {
            head.push(
              t("route_affinity_from", { n: route.affinity.promoted_from_index })
            );
          }
        }
        if (route.truncated) head.push(t("route_truncated"));
        if (head.length > 0) {
          cell.appendChild(el("div", "muted font-xs", head.join(" · ")));
        }
        const list = el("ol", "route-trail");
        const outcomeKeys = {
          served: "outcome_served",
          failed: "outcome_failed",
          client_error: "outcome_client_error",
          context_overflow: "outcome_context_overflow",
          blocked_cooldown: "outcome_blocked_cooldown",
          blocked_rate_limited: "outcome_blocked_rate_limited",
          demoted_capability: "outcome_demoted_capability",
          demoted_context: "outcome_demoted_context",
          demoted_modality: "outcome_demoted_modality",
          skipped_budget: "outcome_skipped_budget",
          skipped_capability: "outcome_skipped_capability",
          skipped_data_policy: "outcome_skipped_data_policy",
          skipped_price_ceiling: "outcome_skipped_price_ceiling",
          skipped_provider_preference: "outcome_skipped_provider_preference",
          skipped_require_parameters: "outcome_skipped_require_parameters",
          malformed: "outcome_malformed",
          format_mismatch: "outcome_format_mismatch",
          budget_blocked: "outcome_budget_blocked",
          not_tried_attempt_cap: "outcome_not_tried_attempt_cap",
          not_tried_deadline: "outcome_not_tried_deadline",
        };
        for (const a of route.attempts) {
          const outcomeKey = outcomeKeys[a.outcome];
          const parts = [
            `#${a.index} ${a.candidate}`,
            outcomeKey ? t(outcomeKey) : a.outcome,
          ];
          if (a.status != null) parts.push(t("route_status", { n: a.status }));
          if (a.sends) parts.push(t("route_sends", { n: a.sends }));
          if (a.blocked_for_ms != null) {
            parts.push(t("route_blocked_for", { n: a.blocked_for_ms }));
          }
          if (a.cooldown_ms != null) {
            parts.push(t("route_cooldown", { n: a.cooldown_ms }));
          }
          if (a.verdict) parts.push(t("route_verdict", { v: a.verdict }));
          if (!a.contacted) parts.push(t("route_not_contacted"));
          list.appendChild(el("li", "mono font-xs", parts.join(" · ")));
        }
        cell.appendChild(list);
        trailRow.appendChild(cell);
        tbody.appendChild(trailRow);
      }
    }
  } catch (e) {
    if (!isCurrentPageLoad("usage", gen)) return;
    console.error("Failed to load usage:", e);
    $("usage-rows").replaceChildren();
    const note = $("usage-note");
    note.hidden = false;
    note.textContent = t("could_not_usage", { msg: ltr(e.message) });
  }
}

// Enter submits the field's own action (wave 101 batch
// C): only the admin-key field wired Enter, so on the
// tester/alias/proxy/combo fields — phone keyboard "go"
// included — Enter did nothing and the button hunt was
// the only path. The combo models field is excluded: it
// carries a datalist, where Enter confirms a suggestion
// mid-list and must not save a half-typed chain. A
// disabled button (locked dashboard) stays inert.
for (const [inputId, buttonId] of [
  ["test-model", "btn-run-test"],
  ["test-prompt", "btn-run-test"],
  ["test-inference-key", "btn-run-test"],
  ["alias-name", "alias-save"],
  ["alias-target", "alias-save"],
  ["proxy-url", "proxy-save"],
  ["proxy-id", "proxy-save"],
  ["combo-name", "combo-save"],
  ["combo-desc", "combo-save"],
  ["combo-sticky", "combo-save"],
]) {
  $(inputId)?.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.isComposing) {
      e.preventDefault();
      $(buttonId)?.click();
    }
  });
}

// ---------------------------------------------------------------- INIT

initLang();
initTheme();
initKeyUI();
loadStatus();
// Always, not only off Status: an empty or unknown hash
// normalizes to `#status` (replaceState, no new entry).
showPage(pageFromHash());
$("btn-refresh-status")?.addEventListener("click", () => loadStatus(true));
$("btn-refresh-connect")?.addEventListener("click", loadConnect);
$("btn-refresh-free-tiers")?.addEventListener("click", loadFreeTiers);
setInterval(loadStatus, 5000);