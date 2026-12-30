//! Core vocabulary for Vibe Router.
//!
//! Mostly types and traits: everything downstream is expressed in these
//! terms so that neither side of the routing/provider boundary has to
//! depend on the other. The exceptions are self-contained helpers with
//! no downstream policy in them — canonical model identity
//! ([`identity`]), effort/quality metadata ([`model`]), and host
//! hardware / portable-path detection ([`runtime`], the one place
//! here that reads the environment and filesystem).
//!
//! Dependency direction is strictly downward: `vibe-router-core`
//! depends on no other workspace crate.

#![forbid(unsafe_code)]

pub mod candidate;
pub mod classify;
pub mod client_deadline;
pub mod combo;
pub mod data_policy;
pub mod error;
pub mod format;
pub mod identity;
pub mod model;
pub mod model_list;
pub mod payload;
pub mod price_ceiling;
pub mod provider;
pub mod provider_event;
pub mod provider_preference;
pub mod registry;
pub mod request_tags;
pub mod runtime;
pub mod trace_context;
pub mod upstream;

pub use candidate::{Candidate, Resolution};
pub use classify::{
    body_stated_wait, body_stated_wait_at, candidate_scoped_verdict_status, error_detail,
    floor_fallback_cooldown, in_stream_error_detail, in_stream_error_status,
    is_account_billing_wording, is_account_state_wording, is_auth_verdict_on_pacing_envelope,
    is_auth_wording, is_clear_account_wording, is_content_filter_error,
    is_content_filter_only_wording, is_content_filter_wording, is_context_overflow_only_wording,
    is_context_overflow_wording, is_dead_model_only_wording, is_invalid_model_wording,
    is_non_json_gateway_detail, is_overloaded_wording, is_permission_wording,
    is_quota_account_billing_wording, is_quota_account_wording, is_quota_wording,
    is_rate_limit_wording, key_cooldown_floor, key_cooldown_floor_for_status,
    needle_at_token_start, needle_at_token_start_not_key_governed,
    needle_contains_not_key_governed, parse_stated_wait, pool_less_generic_auth_outcome,
    pre_stream_effective_status, scrub_exact_secrets, scrub_upstream_error_message,
    transient_upstream_status, typed_numeric_status, with_normalized_code_segments,
    ErrorClassifier, RetryHint, ACCOUNT_BLOCKED_COOLDOWN_MS, ACCOUNT_BLOCKED_NEEDLES,
    QUOTA_COOLDOWN_FLOOR_MS, QUOTA_NEEDLES,
};
pub use client_deadline::{
    parse_client_deadline_ms, ClientDeadline, DeadlineSource, CLIENT_DEADLINE_DISABLED_MESSAGE,
};
pub use combo::{
    is_auto_model, is_reserved_provider_id, Combo, ComboStrategy, AUTO_MODEL, AUTO_MODELS,
    DEFAULT_STICKY_LIMIT, RESERVED_PROVIDER_IDS,
};
pub use data_policy::{
    combo_data_policy, DataPolicy, DataPolicyExclusion, DataPolicyRequirement, Retention,
};
pub use error::{
    capped_echo, CooldownScope, Fallback, Outcome, RouterError, RouterResult, UpstreamErrorFields,
};
pub use format::{gemini_effective_url, validate_gemini_base_url, WireFormat};
pub use identity::canonical_model_identity;
pub use model::{
    effort_rank, sanitize_capabilities, sanitize_effort_levels, Capability, Model, ModelSpec,
    MonthlyEstimate, MonthlyEstimateBasis, PriceMicros, QualitySignal, QualityTier, StatedLatency,
    StatedLimits, StatedOffer, StatedOfferKind, UnitPriceMicros, EFFORT_LADDER, MAX_PRICE_MICROS,
    MONTHLY_ESTIMATE_DAYS,
};
pub use model_list::{
    ModelList, MAX_FALLBACK_ENTRIES, MAX_MODEL_LIST_ENTRIES, MAX_MODEL_LIST_ENTRY_BYTES,
};
pub use payload::{
    anthropic_block_usable, anthropic_body_usable, anthropic_delta_usable,
    body_has_top_level_error, gemini_body_usable, normalize_body_usage, normalize_usage_object,
    ollama_body_usable, openai_body_usable, openai_choice_error, openai_choice_error_finished,
    openai_choice_stated_error, openai_choice_usable, read_canonical_usage, stream_choice_identity,
    token_field_unreadable, CanonicalUsage, ChoiceFrameMode, ChoiceFrameOutcome,
    ChoiceTrackOutcome, ChoiceTracker, PostTerminalBound, MAX_SANE_TOKEN_COUNT,
    MAX_TRACKED_STREAM_CHOICES, POST_TERMINAL_MAX_ELAPSED, POST_TERMINAL_MAX_IGNORED_FRAMES,
};
pub use price_ceiling::{
    dollars_to_micros, judged_price, persisted_rate_for, PersistedRate, PriceCeiling,
    PriceCeilingExclusion, MAX_PRICE_CEILING_DOLLARS,
};
pub use provider::{
    expand_tilde_home, home_dir, lookup_env_var, open_regular_file, parse_secret_reference,
    read_secret_file, redact_url_for_log, valid_env_name, Auth, HeaderScheme, KeyPool,
    KeySelectionStrategy, Provider, ProviderKind, SecretRef, Transport, MAX_SECRET_FILE_BYTES,
};
pub use provider_event::{ProviderEvent, ProviderEventKind, ProviderEventSink};
pub use provider_preference::{
    apply_preferred_max_latency, apply_preferred_min_throughput, sort_candidates, ModelSortSuffix,
    ProviderDataCollection, ProviderPreference, ProviderSort, ProviderSortBy,
    ProviderSortPartition,
};
pub use registry::{MeasuredStats, ModelInfo, ModelRegistry};
pub use request_tags::{
    extract_body_request_tags, is_valid_request_tag, parse_request_tags_header, RequestTags,
    MAX_REQUEST_TAGS, MAX_REQUEST_TAG_CHARS, REQUEST_TAGS_DISABLED_MESSAGE,
};
pub use runtime::{
    expand_portable_path, normalize_to_portable, pid_is_alive, setup_portable_temp,
    HardwareProfile, RuntimeProfile,
};
pub use trace_context::{
    is_valid_trace_id, parse_traceparent, valid_tracestate, ParsedTraceparent, TraceContext,
    MAX_TRACESTATE_CHARS,
};
pub use upstream::{
    BinaryResponse, ContactSignal, FinishLockedChoice, MultipartPart, StreamEvent, TransportError,
    TransportErrorKind, TtftSignal, UpstreamClient, UpstreamOperation, UpstreamRequest,
    UpstreamResponse, Usage,
};
