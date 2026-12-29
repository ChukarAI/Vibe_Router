//! Prometheus text exposition at `GET /api/metrics`.
//!
//! The route is registered inside the nested `/api` router, so it
//! inherits the admin auth + CSRF middleware and the outer
//! host guard exactly like every other dashboard route. There is
//! deliberately no top-level `/metrics`: an unauthenticated scrape
//! endpoint would publish provider/model inventory and traffic
//! totals to anyone who can reach the port. In open mode (no keys
//! configured) `/api/metrics` is as open as the rest of `/api/*` —
//! the README says so next to the scrape example.
//!
//! The encoder is hand-rolled (zero new dependencies): HELP/TYPE
//! lines plus `name{label="value"} value` samples, all values
//! unsigned integers (counts, bytes, micro-dollars, unix seconds,
//! 0/1 state sets), so no float formatting can drift.
//!
//! Label discipline is the security contract of this module.
//! Labels are only ever: fixed vocabularies owned by this file
//! (surface, result, gate, kind, outcome, state, partition), the
//! build version, and registry identity — concrete
//! `provider/model` ids and provider ids that are currently
//! registered. Never a role, a base URL, a key, a proxy, or error
//! text. Per-model health is intersected with the registry's
//! concrete models, so a client-minted passthrough model name
//! tracked by the health state never becomes a label (unbounded
//! cardinality and a client-controlled string in the scrape);
//! combos and aliases are excluded for the same reason — they are
//! not concrete models. Per-provider series likewise come from
//! the registry's provider list, not from whatever the circuit
//! tracker happens to remember.
//!
//! Cardinality is capped, not merely registry-bound: a
//! discovery/catalog registry can declare tens of thousands of
//! concrete models, and six series per model would explode a
//! Prometheus target. Per-model series cover at most
//! [`MAX_LABELLED_MODELS`] models and per-provider series at
//! most [`MAX_LABELLED_PROVIDERS`] providers, prioritising
//! entries with observed state (non-unknown health, non-closed
//! or failing circuits) over alphabetical order, so the models
//! an operator is alerting on survive the cap. The omitted
//! counts are exported (`vibe_router_metrics_omitted`) —
//! truncation is never silent — and the registry totals
//! (`vibe_router_models`, `vibe_router_providers`) stay exact.
//! Health/circuit reads are intersected with the registry
//! inside the health crate, so client-minted tracked names are
//! not even cloned per scrape.
//!
//! Two counter lifetimes, named so they cannot be confused:
//! process counters (`*_total` without the `recorded_` prefix)
//! count since process start and reset on restart; `recorded_*`
//! counters are read from the persisted usage store through
//! `AppState::costs_cached` (TTL-cached, so a scrape can lag the
//! newest rows by that TTL) and survive restarts for as long as
//! the store retains history. A storage failure degrades instead
//! of erroring: process metrics and gauges still render,
//! Client-stated request tags (wave 74 batch B) are never
//! a label either: the only tag series is the unlabelled
//! `vibe_router_tagged_requests_total` counter, because a
//! self-asserted label has unbounded cardinality and no
//! identity behind it. `vibe_router_usage_metrics_available` reads 0, and the
//! `recorded_*` families are omitted entirely — unknown is never
//! rendered as zero traffic.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{OriginalUri, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use vibe_router_core::ModelRegistry;

use crate::routes::reject_unknown_query;
use crate::state::{AppState, BODY_WEIGHT_UNIT_BYTES};

/// Cap on models carrying per-model series (6 series each:
/// 4 health states + backoff + cooling), so a scrape stays
/// under ~7k labelled series however large the registry grew.
pub(crate) const MAX_LABELLED_MODELS: usize = 1024;
/// Cap on providers carrying per-provider series (5 each:
/// 3 circuit states + failures + key states are 2 more).
pub(crate) const MAX_LABELLED_PROVIDERS: usize = 256;

/// One sample: label pairs (possibly empty) and an unsigned value.
type Sample<'a> = (&'a [(&'a str, &'a str)], u64);

/// Minimal Prometheus text encoder. Families are emitted in call
/// order; callers keep that order deterministic (sorted registry
/// identity, fixed vocabularies).
#[derive(Default)]
struct Encoder {
    buf: String,
}

impl Encoder {
    fn family(&mut self, name: &str, kind: &str, help: &str, samples: &[Sample<'_>]) {
        debug_assert!(
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':'),
            "metric name must be exposition-safe: {name}"
        );
        self.buf.push_str("# HELP ");
        self.buf.push_str(name);
        self.buf.push(' ');
        escape_help(&mut self.buf, help);
        self.buf.push('\n');
        self.buf.push_str("# TYPE ");
        self.buf.push_str(name);
        self.buf.push(' ');
        self.buf.push_str(kind);
        self.buf.push('\n');
        for (labels, value) in samples {
            self.buf.push_str(name);
            if !labels.is_empty() {
                self.buf.push('{');
                for (i, (key, val)) in labels.iter().enumerate() {
                    if i > 0 {
                        self.buf.push(',');
                    }
                    self.buf.push_str(key);
                    self.buf.push_str("=\"");
                    escape_label_value(&mut self.buf, val);
                    self.buf.push('"');
                }
                self.buf.push('}');
            }
            self.buf.push(' ');
            self.buf.push_str(&value.to_string());
            self.buf.push('\n');
        }
    }

    fn counter(&mut self, name: &str, help: &str, samples: &[Sample<'_>]) {
        self.family(name, "counter", help, samples);
    }

    fn gauge(&mut self, name: &str, help: &str, samples: &[Sample<'_>]) {
        self.family(name, "gauge", help, samples);
    }
}

/// HELP text escaping per the exposition format: backslash and
/// newline. Other control characters cannot appear in our static
/// HELP strings; replace them defensively so a future string can
/// never break the line structure.
fn escape_help(out: &mut String, help: &str) {
    for ch in help.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
}

/// Label value escaping per the exposition format: backslash,
/// double quote, and newline. Any other control character (a
/// carriage return smuggled into a model id, say) has no valid
/// escape in the format and would make the scrape unparseable, so
/// it is replaced rather than emitted raw.
fn escape_label_value(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
}

/// `GET /api/metrics` — Prometheus text exposition. Admin-guarded
/// by the nested `/api` router's middleware; see module docs.
pub async fn api_metrics(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = reject_unknown_query(&uri, true) {
        return err;
    }
    // Concurrent scrapes share one render (wave 99
    // batch B, admin herd residual): the exposition
    // rebuild (registry list, per-model health/circuit
    // snapshots, formatting) ran per scrape on a tokio
    // worker. Sequential scrapes still render fresh -
    // counters never stale past the flight.
    // Wave 101 batch B: the synchronous render segment
    // itself still ran on the claiming tokio worker
    // (registry list + sort, health snapshot for every
    // concrete model before the cardinality cap,
    // circuit snapshots, formatting) — a large catalog
    // registry made one scrape stall a worker, and
    // sequential scrapes repeated it. Like the other
    // admin surfaces, the recorded counters fetch first
    // (TTL-cached single-flight, bounded) and the whole
    // synchronous segment runs on a dedicated thread,
    // never a worker and never queued behind storage
    // scans on the shared blocking pool.
    let compute_state = state.clone();
    let result = state
        .admin_payload(crate::state::AdminSurface::Metrics, move || async move {
            let costs = compute_state
                .costs_cached()
                .await
                .map_err(|e| e.message().to_string());
            crate::state::run_on_dedicated_thread("api-metrics", move || {
                Arc::new(crate::state::SerializedPayload::from_body(
                    axum::body::Bytes::from(render_sync(&compute_state, costs)),
                ))
            })
            .await
            .map_err(|e| {
                tracing::warn!("api metrics build failed: {e}");
                crate::state::AdminPayloadError::build_failed("metrics", &e)
            })
        })
        .await;
    match result {
        Ok(payload) => (
            [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
            payload.body.clone(),
        )
            .into_response(),
        // The render is infallible; a flight error here
        // is unreachable by construction, answered in
        // the admin envelope rather than panicking.
        Err(crate::state::AdminPayloadError::Persistence(message))
        | Err(crate::state::AdminPayloadError::Build(message)) => crate::routes::admin_error(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            &message,
            "server_error",
            "internal_error",
        ),
        // Transient build failure (wave 128 batch B):
        // the dedicated render thread could not spawn
        // under load — retryable 503 + Retry-After,
        // like the other admin surfaces and the models
        // listing (wave 127).
        Err(crate::state::AdminPayloadError::Transient(message)) => {
            let mut resp = crate::routes::admin_error(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                &message,
                "server_error",
                "service_unavailable",
            );
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("1"),
            );
            resp
        }
        // Cold scrape past the cold bound (wave 120
        // batch B): retryable 503 + Retry-After, like
        // the other admin surfaces; the flight lands
        // the render for the next scrape.
        Err(crate::state::AdminPayloadError::ColdComputing) => {
            let mut resp = crate::routes::admin_error(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "metrics payload is still computing after a cold start; retry shortly",
                "server_error",
                "service_unavailable",
            );
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("1"),
            );
            resp
        }
    }
}

/// The synchronous exposition render (wave 101 batch
/// B), run on a dedicated thread by [`api_metrics`]
/// with the recorded counters already fetched. Process
/// counters/gauges read here, after the fetch, so they
/// stay as fresh as the flight allows; the recorded
/// families keep their stated TTL lag.
fn render_sync(
    state: &Arc<AppState>,
    costs: Result<
        (
            vibe_router_storage::CostBreakdown,
            vibe_router_storage::UsageMetricsSummary,
        ),
        String,
    >,
) -> String {
    let mut enc = Encoder::default();

    // ------------------------------------------------ process counters
    let auth = state.failed_auth_surface_counts();
    let auth_owned: Vec<(Vec<(&str, &str)>, u64)> = auth
        .iter()
        .map(|(surface, count)| (vec![("surface", *surface)], *count))
        .collect();
    let auth_samples: Vec<Sample<'_>> = auth_owned
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.counter(
        "vibe_router_auth_failures_total",
        "Authentication failures (401 responses) since process start, by surface. \
         The sum over surfaces is auth.failed_total on GET /api/status.",
        &auth_samples,
    );

    let cache = state.cache.stats();
    enc.counter(
        "vibe_router_cache_lookups_total",
        "Prompt-cache lookups since process start. A stream-cache hit is counted \
         in result=hit here and again in vibe_router_cache_stream_hits_total.",
        &[
            (&[("result", "hit")], cache.hits),
            (&[("result", "miss")], cache.misses),
        ],
    );
    enc.counter(
        "vibe_router_cache_stream_hits_total",
        "Stream-cache hits since process start (a subset of cache lookups with \
         result=hit).",
        &[(&[], cache.stream_hits)],
    );
    enc.counter(
        "vibe_router_cache_evictions_total",
        "Prompt-cache entries evicted or expired since process start.",
        &[(&[], cache.evictions)],
    );

    let (conc_limit, conc_in_flight, conc_rejected) = state.concurrency.snapshot();
    let (conn_limit, conn_open, conn_rejected) = state.connections.snapshot();
    enc.counter(
        "vibe_router_concurrency_rejected_total",
        "Acquisitions rejected by a saturated gate since process start: \
         gate=inference is the concurrent-request gate (503 responses), \
         gate=connections is the accepted-connection cap (connections closed \
         at accept).",
        &[
            (&[("gate", "inference")], conc_rejected),
            (&[("gate", "connections")], conn_rejected),
        ],
    );

    enc.counter(
        "vibe_router_rtk_saved_bytes_total",
        "Exact tool-result bytes removed by RTK compression since process \
         start. Bytes only; no token or dollar derivation.",
        &[(&[], state.rtk_saved_total())],
    );

    let guardrails = state.guardrails_counters();
    enc.counter(
        "vibe_router_guardrails_requests_scanned_total",
        "Requests scanned by guardrails since process start.",
        &[(&[], guardrails.requests_scanned)],
    );
    enc.counter(
        "vibe_router_guardrails_requests_with_matches_total",
        "Scanned requests with at least one guardrails match since process start.",
        &[(&[], guardrails.requests_with_matches)],
    );
    enc.counter(
        "vibe_router_guardrails_blocked_requests_total",
        "Requests refused locally by a guardrails block action since process start.",
        &[(&[], guardrails.blocked_requests)],
    );
    enc.counter(
        "vibe_router_guardrails_redacted_total",
        "Guardrails matches replaced under the redact action since process start.",
        &[(&[], guardrails.redacted_total)],
    );
    enc.counter(
        "vibe_router_guardrails_unscannable_text_total",
        "Base64 text documents guardrails could not bounded-decode for scanning \
         since process start.",
        &[(&[], guardrails.unscannable_text_total)],
    );
    enc.counter(
        "vibe_router_guardrails_matches_total",
        "Guardrails matches since process start, by kind. Counts and kinds only; \
         a matched value is never recorded.",
        &[
            (&[("kind", "email")], guardrails.email),
            (&[("kind", "phone")], guardrails.phone),
            (&[("kind", "credit_card")], guardrails.credit_card),
            (&[("kind", "api_key")], guardrails.api_key),
            (&[("kind", "iban")], guardrails.iban),
            (&[("kind", "injection")], guardrails.injection),
        ],
    );

    let affinity = state.affinity.counters();
    enc.counter(
        "vibe_router_affinity_outcomes_total",
        "Chat requests where session affinity engaged, by outcome          (hit/promoted/failed/miss/blocked/spilled) since process start.          Aggregate only: no session identity or pinned model is ever          labelled.",
        &[
            (&[("outcome", "hit")], affinity.hits),
            (&[("outcome", "promoted")], affinity.promoted),
            (&[("outcome", "failed")], affinity.failed),
            (&[("outcome", "miss")], affinity.misses),
            (&[("outcome", "blocked")], affinity.blocked),
            (&[("outcome", "spilled")], affinity.spilled),
        ],
    );
    enc.counter(
        "vibe_router_affinity_records_total",
        "Session-affinity pins written since process start.",
        &[(&[], affinity.records)],
    );
    enc.counter(
        "vibe_router_affinity_evictions_total",
        "Session-affinity pins evicted (capacity) or expired since          process start.",
        &[(&[], affinity.evictions)],
    );
    enc.gauge(
        "vibe_router_affinity_entries",
        "Live session-affinity pins right now.",
        &[(&[], affinity.entries as u64)],
    );

    // Health-map hard caps: aggregate occupancy/activity
    // only. Entries may exceed the cap only by pinned RPM
    // config; ephemeral refusals are mints the cap turned
    // away (served without tracked state). No tracked
    // model/provider name is ever a label here.
    let health = state.health.counters();
    enc.gauge(
        "vibe_router_health_entries",
        "Tracked per-model health entries right now; may exceed          vibe_router_health_entry_cap only by pinned RPM config.",
        &[(&[], health.entries as u64)],
    );
    enc.gauge(
        "vibe_router_health_entry_cap",
        "Hard cap on tracked per-model health entries.",
        &[(&[], health.entry_cap as u64)],
    );
    enc.gauge(
        "vibe_router_health_pinned_entries",
        "Health entries pinned by a configured RPM limit right now.",
        &[(&[], health.pinned_entries as u64)],
    );
    enc.gauge(
        "vibe_router_health_circuits",
        "Tracked per-provider circuit breakers right now.",
        &[(&[], health.circuits as u64)],
    );
    enc.gauge(
        "vibe_router_health_circuit_cap",
        "Hard cap on tracked per-provider circuit breakers.",
        &[(&[], health.circuit_cap as u64)],
    );
    enc.counter(
        "vibe_router_health_cap_evictions_total",
        "Idle health entries/circuits evicted to mint at the hard cap          since process start, by kind.",
        &[
            (&[("kind", "entry")], health.entry_cap_evictions),
            (&[("kind", "circuit")], health.circuit_cap_evictions),
        ],
    );
    enc.counter(
        "vibe_router_health_ephemeral_refusals_total",
        "Health entry/circuit mints refused by the hard cap or key-byte          cap since process start, by kind; the model/provider was served          without tracked state.",
        &[
            (&[("kind", "entry")], health.entry_ephemeral_refusals),
            (&[("kind", "circuit")], health.circuit_ephemeral_refusals),
        ],
    );

    enc.counter(
        "vibe_router_tagged_requests_total",
        "Authenticated inference outcomes that carried valid recorded \
         client-stated request tags since process start. Unlabelled by \
         design: a tag value is self-asserted and never a label.",
        &[(&[], state.tagged_requests_total())],
    );

    enc.counter(
        "vibe_router_deferred_usage_records_dropped_total",
        "Deferred usage records dropped at the in-flight bound since process \
         start; each drop is a usage row that was never recorded.",
        &[(&[], state.deferred_records_dropped_total())],
    );

    // ------------------------------------------------ gauges: process
    enc.gauge(
        "vibe_router_build_info",
        "Build information; always 1, the version is in the label.",
        &[(&[("version", env!("CARGO_PKG_VERSION"))], 1)],
    );
    enc.gauge(
        "vibe_router_process_start_time_seconds",
        "Process start time as seconds since the Unix epoch.",
        &[(&[], state.started_at_unix)],
    );

    // ------------------------------------------------ gauges: registry
    let registry = state.registry.clone();
    let list = registry.list();
    let mut concrete: Vec<&str> = list
        .iter()
        .filter(|m| m.owned_by != "combo" && m.owned_by != "alias")
        .map(|m| m.id.as_str())
        .collect();
    concrete.sort_unstable();
    concrete.dedup();
    let provider_ids = registry.provider_ids();
    enc.gauge(
        "vibe_router_models",
        "Registered models: kind=addressable counts every listed id (concrete \
         models, combos, aliases); kind=concrete counts provider/model ids only.",
        &[
            (&[("kind", "addressable")], list.len() as u64),
            (&[("kind", "concrete")], concrete.len() as u64),
        ],
    );
    enc.gauge(
        "vibe_router_providers",
        "Registered serving providers.",
        &[(&[], provider_ids.len() as u64)],
    );

    // ------------------------------------------------ gauges: cache
    enc.gauge(
        "vibe_router_cache_enabled",
        "Whether the prompt cache is consulted (1) or disabled (0).",
        &[(&[], u64::from(state.cache_enabled()))],
    );
    enc.gauge(
        "vibe_router_cache_entries",
        "Entries currently held by the prompt cache, by partition.",
        &[
            (&[("partition", "prompt")], cache.cached_prompts as u64),
            (&[("partition", "stream")], cache.cached_streams as u64),
        ],
    );
    enc.gauge(
        "vibe_router_cache_memory_bytes",
        "Approximate bytes held by the prompt cache (both partitions).",
        &[(&[], cache.memory_bytes as u64)],
    );
    enc.gauge(
        "vibe_router_cache_memory_limit_bytes",
        "Prompt-cache memory limit in bytes (both partitions).",
        &[(&[], cache.max_memory_bytes as u64)],
    );

    // ------------------------------------------------ gauges: gates
    enc.gauge(
        "vibe_router_concurrency_in_flight",
        "Permits currently held: gate=inference is in-flight inference \
         requests, gate=connections is open accepted connections.",
        &[
            (&[("gate", "inference")], conc_in_flight as u64),
            (&[("gate", "connections")], conn_open as u64),
        ],
    );
    enc.gauge(
        "vibe_router_concurrency_limit",
        "Effective permit cap of each gate.",
        &[
            (&[("gate", "inference")], conc_limit as u64),
            (&[("gate", "connections")], conn_limit as u64),
        ],
    );
    if let Some((byte_limit_units, held_units)) = state.concurrency.byte_snapshot() {
        enc.gauge(
            "vibe_router_concurrency_held_bytes",
            "Declared request-body bytes currently charged against the \
             inference gate byte budget (64 KiB accounting units, so this \
             rounds each held request up to a whole unit).",
            &[(
                &[("gate", "inference")],
                (held_units as u64).saturating_mul(BODY_WEIGHT_UNIT_BYTES as u64),
            )],
        );
        enc.gauge(
            "vibe_router_concurrency_byte_limit_bytes",
            "Inference gate byte budget over summed declared request-body sizes.",
            &[(
                &[("gate", "inference")],
                (byte_limit_units as u64).saturating_mul(BODY_WEIGHT_UNIT_BYTES as u64),
            )],
        );
    }

    // ------------------------------------------------ gauges: budget
    // Omitted entirely when no cap is configured; spend/remaining
    // omitted when no same-day total is cached (unknown, never a
    // fabricated zero) — the same honesty rule as /api/status.
    if let Some(budget) = state.budget.snapshot() {
        enc.gauge(
            "vibe_router_daily_budget_cap_micros",
            "Configured daily spend cap in micro-dollars. Absent when no cap \
             is configured.",
            &[(&[], budget.cap_micros)],
        );
        if let Some(spent) = budget.spent_today_micros {
            enc.gauge(
                "vibe_router_daily_budget_spent_today_micros",
                "Recorded spend today (UTC) in micro-dollars, from the budget \
                 gate's cached total. Absent when the total is unknown.",
                &[(&[], spent)],
            );
        }
        if let Some(remaining) = budget.remaining_micros {
            enc.gauge(
                "vibe_router_daily_budget_remaining_micros",
                "Daily budget remaining in micro-dollars. Absent when the \
                 spent total is unknown.",
                &[(&[], remaining)],
            );
        }
    }

    // ------------------------------------------------ gauges: model health
    // Registry-intersected concrete models only (see module docs).
    // A concrete model the health tracker has never seen reads
    // state=unknown — absence of evidence, not health.
    // Exact-twin canonical health keys (wave 146 batch
    // B): health books under the canonical twin id
    // (wave 97), so the non-canonical twin read
    // unknown beside its cooling twin while the
    // listing, assignment, and dashboard read the
    // shared verdict. Judge each label through its
    // canonical key, as those surfaces do.
    let health_keys: Vec<String> = concrete
        .iter()
        .map(|m| registry.health_model_id(m))
        .collect();
    let health_refs: Vec<&str> = health_keys.iter().map(String::as_str).collect();
    let health = state.health.snapshot_for(&health_refs);
    let health_by_key: HashMap<&str, &vibe_router_health::ModelHealth> =
        health.iter().map(|h| (h.model.as_str(), h)).collect();
    let health_by_model: HashMap<&str, &vibe_router_health::ModelHealth> = concrete
        .iter()
        .zip(health_keys.iter())
        .filter_map(|(model, key)| {
            health_by_key
                .get(key.as_str())
                .map(|entry| (*model, *entry))
        })
        .collect();
    // Cardinality cap (see module docs): models with observed
    // health first, then the rest, alphabetical within each
    // group (concrete is sorted); emission stays alphabetical.
    let labelled_models: Vec<&str> = {
        let (observed, unobserved): (Vec<&str>, Vec<&str>) = concrete.iter().partition(|m| {
            health_by_model
                .get(**m)
                .is_some_and(|h| h.health_word() != "unknown")
        });
        let mut selected: Vec<&str> = observed
            .into_iter()
            .chain(unobserved)
            .take(MAX_LABELLED_MODELS)
            .collect();
        selected.sort_unstable();
        selected
    };
    let now = Instant::now();
    let mut health_samples: Vec<(Vec<(&str, &str)>, u64)> = Vec::new();
    let mut backoff_samples: Vec<(Vec<(&str, &str)>, u64)> = Vec::new();
    let mut cooling_samples: Vec<(Vec<(&str, &str)>, u64)> = Vec::new();
    for model in &labelled_models {
        let entry = health_by_model.get(model);
        let word = entry.map(|h| h.health_word()).unwrap_or("unknown");
        for state_word in ["healthy", "cooling", "degraded", "unknown"] {
            health_samples.push((
                vec![("model", model), ("state", state_word)],
                u64::from(word == state_word),
            ));
        }
        backoff_samples.push((
            vec![("model", model)],
            entry.map(|h| u64::from(h.backoff_level)).unwrap_or(0),
        ));
        let cooling_ms = entry
            .and_then(|h| h.cooling_until)
            .and_then(|t| t.checked_duration_since(now))
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        cooling_samples.push((vec![("model", model)], cooling_ms));
    }
    let health_refs: Vec<Sample<'_>> = health_samples
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.gauge(
        "vibe_router_model_health",
        "Per-model health state set over registered concrete models: exactly \
         one state is 1 per labelled model. unknown means no success or \
         provider fault observed by this process. Combos, aliases, and \
         unregistered (client-minted) model names never appear. Capped at \
         1024 models (observed health first); see \
         vibe_router_metrics_omitted.",
        &health_refs,
    );
    let backoff_refs: Vec<Sample<'_>> = backoff_samples
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.gauge(
        "vibe_router_model_backoff_level",
        "Current cooldown backoff level per registered concrete model.",
        &backoff_refs,
    );
    let cooling_refs: Vec<Sample<'_>> = cooling_samples
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.gauge(
        "vibe_router_model_cooling_remaining_milliseconds",
        "Milliseconds until the model's cooldown or pacing window lifts; \
         0 when not cooling.",
        &cooling_refs,
    );

    // ------------------------------------------------ gauges: providers
    let provider_refs: Vec<&str> = provider_ids.iter().map(String::as_str).collect();
    // Circuits book under the canonical twin provider
    // too (wave 146 batch B; see model health above):
    // judge each provider label through its canonical
    // id, as the dashboard rollup already does.
    let circuit_keys: Vec<String> = provider_ids
        .iter()
        .map(|id| registry.canonical_health_provider_id(id))
        .collect();
    let circuit_refs: Vec<&str> = circuit_keys.iter().map(String::as_str).collect();
    let circuits = state.health.circuit_snapshots_for(&circuit_refs);
    let circuits_by_key: HashMap<&str, &vibe_router_health::CircuitSnapshot> =
        circuits.iter().map(|c| (c.provider.as_str(), c)).collect();
    let circuits_by_provider: HashMap<&str, &vibe_router_health::CircuitSnapshot> = provider_refs
        .iter()
        .zip(circuit_keys.iter())
        .filter_map(|(id, key)| circuits_by_key.get(key.as_str()).map(|c| (*id, *c)))
        .collect();
    // Same cardinality cap for providers: non-closed or
    // failing circuits first, then alphabetical.
    let labelled_providers: Vec<&str> = {
        let (active, quiet): (Vec<&str>, Vec<&str>) = provider_refs.iter().partition(|id| {
            circuits_by_provider
                .get(**id)
                .is_some_and(|c| c.state != "closed" || c.consecutive_failures > 0)
        });
        let mut selected: Vec<&str> = active
            .into_iter()
            .chain(quiet)
            .take(MAX_LABELLED_PROVIDERS)
            .collect();
        selected.sort_unstable();
        selected
    };
    enc.gauge(
        "vibe_router_metrics_omitted",
        "Registered models/providers omitted from the per-model and          per-provider series by the cardinality caps (1024 models,          256 providers; observed-state entries are kept first).          0 means every registered entry is labelled.",
        &[
            (
                &[("kind", "model")],
                (concrete.len() - labelled_models.len()) as u64,
            ),
            (
                &[("kind", "provider")],
                (provider_ids.len() - labelled_providers.len()) as u64,
            ),
        ],
    );
    let mut circuit_samples: Vec<(Vec<(&str, &str)>, u64)> = Vec::new();
    let mut failure_samples: Vec<(Vec<(&str, &str)>, u64)> = Vec::new();
    let mut key_samples: Vec<(Vec<(&str, &str)>, u64)> = Vec::new();
    for &id in &labelled_providers {
        // No circuit entry yet means no failure was ever recorded
        // for this provider by this process: closed, honestly.
        let circuit = circuits_by_provider.get(id);
        let state_word = circuit.map(|c| c.state.as_str()).unwrap_or("closed");
        for word in ["closed", "open", "half-open"] {
            circuit_samples.push((
                vec![("provider", id), ("state", word)],
                u64::from(state_word == word),
            ));
        }
        failure_samples.push((
            vec![("provider", id)],
            circuit
                .map(|c| u64::from(c.consecutive_failures))
                .unwrap_or(0),
        ));
        if let Some(provider) = registry.provider(id) {
            let total = provider.key_pool.total_keys();
            let healthy = provider.key_pool.healthy_keys();
            key_samples.push((vec![("provider", id), ("state", "healthy")], healthy as u64));
            key_samples.push((
                vec![("provider", id), ("state", "cooling")],
                total.saturating_sub(healthy) as u64,
            ));
        }
    }
    let circuit_refs: Vec<Sample<'_>> = circuit_samples
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.gauge(
        "vibe_router_provider_circuit_state",
        "Per-provider circuit breaker state set over registered providers: \
         exactly one state is 1 per labelled provider. Capped at 256 \
         providers (non-closed/failing first); see \
         vibe_router_metrics_omitted.",
        &circuit_refs,
    );
    let failure_refs: Vec<Sample<'_>> = failure_samples
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.gauge(
        "vibe_router_provider_circuit_consecutive_failures",
        "Consecutive upstream failures counted by each registered provider's \
         circuit breaker.",
        &failure_refs,
    );
    let key_refs: Vec<Sample<'_>> = key_samples
        .iter()
        .map(|(labels, value)| (labels.as_slice(), *value))
        .collect();
    enc.gauge(
        "vibe_router_provider_keys",
        "API keys per registered provider by state: healthy keys are selectable \
         now, cooling keys are in a cooldown or pacing window. Counts only; \
         key material never appears.",
        &key_refs,
    );

    // ------------------------------------------------ recorded counters
    // Persisted usage only, through the same TTL-cached read the
    // dashboard costs view uses. On storage failure the recorded
    // families are omitted and availability reads 0; everything
    // above still renders.
    match costs {
        Ok((breakdown, summary)) => {
            enc.gauge(
                "vibe_router_usage_metrics_available",
                "Whether the persisted usage store answered for this scrape \
                 (1) or the recorded_* families were omitted (0).",
                &[(&[], 1)],
            );
            let other = summary
                .requests
                .saturating_sub(summary.succeeded)
                .saturating_sub(summary.failed);
            enc.counter(
                "vibe_router_recorded_requests_total",
                "Requests recorded in the persisted usage store (raw rows plus \
                 the retention rollup) over all retained history, by outcome: \
                 succeeded is a 2xx final status, failed is a final status of \
                 400 or above except 499, other is everything else (including \
                 client disconnects). Recorded rows only: dropped deferred \
                 records and crashes can lose rows, and the read is TTL-cached \
                 so it can lag the newest rows.",
                &[
                    (&[("outcome", "succeeded")], summary.succeeded),
                    (&[("outcome", "failed")], summary.failed),
                    (&[("outcome", "other")], other),
                ],
            );
            enc.counter(
                "vibe_router_recorded_prompt_tokens_total",
                "Prompt tokens over all recorded usage rows. Estimated rows \
                 contribute their estimate; see \
                 vibe_router_recorded_estimated_usage_rows_total.",
                &[(&[], summary.prompt_tokens)],
            );
            enc.counter(
                "vibe_router_recorded_completion_tokens_total",
                "Completion tokens over all recorded usage rows. Estimated rows \
                 contribute their estimate.",
                &[(&[], summary.completion_tokens)],
            );
            enc.counter(
                "vibe_router_recorded_cache_read_input_tokens_total",
                "Cache-read input tokens over all recorded usage rows (a subset \
                 of prompt tokens, as reported by upstreams).",
                &[(&[], summary.cache_read_input_tokens)],
            );
            enc.counter(
                "vibe_router_recorded_cache_creation_input_tokens_total",
                "Cache-creation input tokens over all recorded usage rows (a \
                 subset of prompt tokens, as reported by upstreams).",
                &[(&[], summary.cache_creation_input_tokens)],
            );
            enc.counter(
                "vibe_router_recorded_estimated_usage_rows_total",
                "Recorded usage rows whose token counts were estimated rather \
                 than reported by the upstream.",
                &[(&[], summary.estimated_rows)],
            );
            enc.counter(
                "vibe_router_recorded_streamed_requests_total",
                "Recorded requests that streamed.",
                &[(&[], summary.streamed_requests)],
            );
            enc.counter(
                "vibe_router_recorded_failovers_total",
                "Candidates skipped via failover across all recorded requests.",
                &[(&[], summary.failovers)],
            );
            // Sum/count pairs (no labels: cardinality) so
            // rate(sum)/rate(count) is the windowed mean an
            // operator can alert on. Latency's count is the
            // recorded_requests_total sum over outcomes (every
            // recorded row contributes its latency); TTFT and
            // throughput carry their own sample counts because
            // only qualifying rows contribute. Zero samples
            // emit 0 sum + 0 count: unknown, never fabricated.
            enc.counter(
                "vibe_router_recorded_latency_milliseconds_total",
                "Sum of recorded request latency in milliseconds over all \
                 retained history (raw rows plus the retention rollup). \
                 Every recorded row contributes, so rate() of this divided \
                 by rate() of vibe_router_recorded_requests_total summed \
                 over outcomes is the windowed mean latency. Recorded rows \
                 only and TTL-cached like the other recorded_* counters: \
                 dropped deferred records and crashes can lose rows, and \
                 the read can lag the newest rows.",
                &[(&[], summary.latency_sum_ms)],
            );
            enc.counter(
                "vibe_router_recorded_ttft_milliseconds_total",
                "Sum of measured time-to-first-token in milliseconds over \
                 recorded TTFT samples (streamed, non-cached rows with a \
                 stamped TTFT no greater than their latency) over all \
                 retained history. Pair with \
                 vibe_router_recorded_ttft_samples_total: rate(sum) divided \
                 by rate(samples) is the windowed mean TTFT. Rows without \
                 a sample contribute nothing; zero samples means TTFT is \
                 unknown, not zero. Recorded rows only and TTL-cached like \
                 the other recorded_* counters.",
                &[(&[], summary.ttft_sum_ms)],
            );
            enc.counter(
                "vibe_router_recorded_ttft_samples_total",
                "Recorded rows carrying a measured TTFT sample, the count \
                 behind vibe_router_recorded_ttft_milliseconds_total.",
                &[(&[], summary.ttft_samples)],
            );
            enc.counter(
                "vibe_router_recorded_throughput_milli_tps_total",
                "Sum of per-request measured decode-throughput samples in \
                 milli-tokens per second over all retained history. A \
                 sample needs a streamed, completed serve with reported \
                 (non-estimated) completion tokens, at least 16 tokens \
                 over a decode window of at least 500 milliseconds. Pair \
                 with vibe_router_recorded_throughput_samples_total: \
                 rate(sum) divided by rate(samples) divided by 1000 is the \
                 windowed mean-of-rates in tokens per second, not the \
                 aggregate tokens per second across requests. Zero samples \
                 means throughput is unknown, not zero. Recorded rows only \
                 and TTL-cached like the other recorded_* counters.",
                &[(&[], summary.throughput_milli_sum)],
            );
            enc.counter(
                "vibe_router_recorded_throughput_samples_total",
                "Recorded rows carrying a qualifying measured decode-\
                 throughput sample, the count behind \
                 vibe_router_recorded_throughput_milli_tps_total.",
                &[(&[], summary.throughput_samples)],
            );
            enc.counter(
                "vibe_router_recorded_cost_micros_total",
                "Priced recorded cost in micro-dollars over all retained \
                 history. Rows with no matching rate contribute nothing here \
                 and are counted in vibe_router_recorded_unpriced_rows_total, \
                 so this is a floor, not a total, while unpriced rows exist.",
                &[(&[], breakdown.total_micros)],
            );
            enc.counter(
                "vibe_router_recorded_unpriced_rows_total",
                "Recorded usage rows priced with no matching rate; their cost \
                 is unknown, not zero.",
                &[(&[], breakdown.unpriced_rows)],
            );
        }
        Err(e) => {
            // The error text stays in the log; it can carry store
            // paths and must never reach the scrape body.
            tracing::warn!("metrics: persisted usage unavailable, recorded_* omitted: {e}");
            enc.gauge(
                "vibe_router_usage_metrics_available",
                "Whether the persisted usage store answered for this scrape \
                 (1) or the recorded_* families were omitted (0).",
                &[(&[], 0)],
            );
        }
    }

    enc.buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_escapes_label_values_and_help() {
        let mut enc = Encoder::default();
        enc.counter(
            "vibe_router_test_total",
            "back\\slash and\nnewline",
            &[(&[("model", "p/\"quoted\"\\back\nline\rreturn\u{1}ctl")], 7)],
        );
        assert_eq!(
            enc.buf,
            "# HELP vibe_router_test_total back\\\\slash and\\nnewline\n\
             # TYPE vibe_router_test_total counter\n\
             vibe_router_test_total{model=\"p/\\\"quoted\\\"\\\\back\\nline\u{fffd}return\u{fffd}ctl\"} 7\n"
        );
    }

    #[tokio::test]
    async fn api_metrics_renders_recorded_and_process_families_wave101() {
        // Wave 101 batch B: the synchronous render moved
        // to a dedicated thread with the recorded
        // counters fetched first; the exposition must
        // still carry process families, registry gauges,
        // and the recorded_* availability verdict.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let resp = api_metrics(
            State(state),
            OriginalUri("/api/metrics".parse().expect("uri")),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let body = String::from_utf8(bytes.to_vec()).expect("utf8 exposition");
        assert!(body.contains("vibe_router_build_info"), "{body}");
        assert!(body.contains("vibe_router_models{"), "{body}");
        assert!(
            body.contains("vibe_router_usage_metrics_available 1"),
            "{body}"
        );
        assert!(
            body.contains("vibe_router_recorded_requests_total{"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn api_metrics_twin_health_canonical_wave146() {
        // Wave 146 batch B: health and circuits book
        // under the canonical exact-twin id (wave 97),
        // and the listing, assignment, and dashboard
        // judge through it, but metrics read the raw
        // spelling - the non-canonical twin read
        // state=unknown / circuit closed beside its
        // cooling twin, so an alert on the twin label
        // never fired. Both series now judge the
        // canonical identity under each label.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"a\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"b\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        // Cooling booked under the canonical twin, as
        // the driver books it for either spelling.
        state.health.record(
            "a/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(502)
                    .with_cooldown(std::time::Duration::from_secs(600)),
            ),
        );
        let resp = api_metrics(
            State(state),
            OriginalUri("/api/metrics".parse().expect("uri")),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let body = String::from_utf8(bytes.to_vec()).expect("utf8 exposition");
        for model in ["a/m", "b/m"] {
            assert!(
                body.contains(&format!(
                    "vibe_router_model_health{{model=\"{model}\",state=\"cooling\"}} 1"
                )),
                "{model} reads the shared cooling verdict:\n{body}"
            );
        }
        for provider in ["a", "b"] {
            assert!(
                body.contains(&format!(
                    "vibe_router_provider_circuit_consecutive_failures{{provider=\"{provider}\"}} 1"
                )),
                "{provider} reads the shared circuit failures:\n{body}"
            );
        }
    }

    #[test]
    fn encoder_renders_unlabelled_and_multi_label_samples() {
        let mut enc = Encoder::default();
        enc.gauge("vibe_router_plain", "plain", &[(&[], 0)]);
        enc.gauge(
            "vibe_router_labelled",
            "labelled",
            &[
                (&[("a", "1"), ("b", "2")], 3),
                (&[("a", "1"), ("b", "3")], 4),
            ],
        );
        assert_eq!(
            enc.buf,
            "# HELP vibe_router_plain plain\n\
             # TYPE vibe_router_plain gauge\n\
             vibe_router_plain 0\n\
             # HELP vibe_router_labelled labelled\n\
             # TYPE vibe_router_labelled gauge\n\
             vibe_router_labelled{a=\"1\",b=\"2\"} 3\n\
             vibe_router_labelled{a=\"1\",b=\"3\"} 4\n"
        );
    }
}
