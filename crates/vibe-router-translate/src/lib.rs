//! Wire-format translation through a canonical representation.
//!
//! The routing core carries an OpenAI-shaped body. Anthropic clients
//! (`/v1/messages`) and OpenAI Responses clients (`/v1/responses`)
//! are translated into that shape on the way in and back on the way
//! out; Anthropic-, Gemini-, and Ollama-shaped upstreams get the
//! reverse conversion at the transport (upstream-only formats —
//! there is no Gemini or Ollama client surface). RTK compression (`rtk`) shrinks oversized canonical tool
//! results before routing, dual-writing verbatim Anthropic
//! `tool_result` blocks so both upstream shapes see the same
//! text. Guardrails (`guardrails`) scan canonical request text
//! for PII/secret patterns and prompt-injection phrases under
//! warn/redact/block actions, dual-writing redactions into
//! verbatim Anthropic blocks the same way. The Responses surface keeps its echo state
//! server-side (`ResponsesContext`) and writes no `_vibe_*`
//! extensions at all. The genuinely load-bearing pieces are
//! the two Anthropic converters and the SSE machinery: an incremental
//! decoder (bytes → events) and a frame writer (events → SSE bytes)
//! with usage capture, both pure functions with no I/O so they test in
//! isolation.
//!
//! ## Canonical extensions
//!
//! Some Anthropic detail has no OpenAI shape: thinking-block
//! signatures, document/search-result blocks, `tool_result.is_error`,
//! mixed text+tool_result ordering, the exact `thinking` /
//! `output_config` config, server-tool definitions. Those ride the
//! canonical body in `_vibe_*` fields so an Anthropic client talking
//! to an Anthropic upstream loses nothing:
//!
//! * `_vibe_anthropic_blocks` + `_vibe_anthropic_role` + `_vibe_turn`
//!   on the first canonical message of a turn whose blocks cannot be
//!   represented faithfully (the turn's other canonical messages
//!   carry only `_vibe_turn` and are skipped on reconstruction);
//!   `_vibe_anthropic_message_fields` beside them carries the
//!   Anthropic message object's stated extra fields, restored onto
//!   the upstream message object;
//! * `_vibe_stated_prompt` on the opening canonical stream
//!   chunk from an Anthropic upstream (wave 85 batch A): the
//!   message_start prompt side, read by booking at once so a
//!   mid-stream disconnect keeps the exact prompt; stripped
//!   client-side by the relay and from OpenAI-format upstream
//!   frames by the pump, so only the converter can state it;
//! * `_vibe_thinking_blocks` on an assistant message (response side);
//! * `_vibe_thinking`, `_vibe_output_config`, `_vibe_system_blocks`
//!   at the top level; `_vibe_anthropic_tool` on a tool definition;
//! * `_vibe_is_error` on a tool message; `_vibe_server_blocks` /
//!   `_vibe_text_blocks` on a response message (server-tool and
//!   cited-text blocks), `_vibe_container` on a response, and
//!   `_vibe_service_tier` / `_vibe_container` / `_vibe_mcp_servers`
//!   / `_vibe_context_management` on a request;
//! * `_vibe_anthropic_fields` bags every unenumerated Anthropic
//!   top-level request field (`cache_control`, `inference_geo`,
//!   `speed`, `diagnostics`, and future fields; the
//!   Anthropic-surface `fallbacks` list is router-enforced
//!   and stripped at server ingress, before translation)
//!   verbatim; it restores only toward an Anthropic upstream and
//!   marks the request require-anthropic-format when non-empty,
//!   as do non-standard `thinking` types (`between_tools`,
//!   `compaction`, …);
//! * `_vibe_anthropic_beta` / `_vibe_openai_beta`
//!   carry the client's beta header values to the
//!   transport (extracted by the routing driver, never sent in a
//!   body);
//! * `_vibe_prewarm` marks an Anthropic `max_tokens: 0` cache
//!   pre-warm (set only by the Anthropic translator, only for
//!   that exact spelling; incompatible stream/thinking/
//!   structured-output/forced-tool-choice combinations are
//!   refused locally there). It always rides with
//!   `_vibe_require_anthropic_format`, the driver extracts it
//!   into `UpstreamRequest::prewarm`, and the Anthropic
//!   upstream converter emits `max_tokens: 0` only when the
//!   marker is present — a bare canonical `0` (e.g. an OpenAI
//!   client) stays loud, never the 4096 default;
//! * `_vibe_require_anthropic_format` marks a request carrying
//!   Anthropic-only features (server tools,
//!   `mcp_servers`/`container`/`context_management`, assistant
//!   server-tool history, Files-API `file_id` image/document
//!   blocks, url-sourced documents, assistant-turn image/document
//!   blocks) that would silently degrade toward an
//!   OpenAI-shaped upstream; the driver extracts it into
//!   `UpstreamRequest::require_anthropic_format` and execution
//!   refuses non-Anthropic candidates.
//!   `_vibe_require_anthropic_reason` rides beside it naming
//!   the actual offending field(s) for that refusal (wave
//!   79); the driver extracts and strips both.
//!
//! `_vibe_*` fields are stripped before an OpenAI-shaped upstream
//! sees the body (see `chat::translate_request`); the OpenAI-shaped
//! translation of the same content (reasoning text, file parts,
//! placeholder text) is always present alongside them. Standard-ish
//! extensions that OpenAI-shaped upstreams may honour —
//! `reasoning_content`, `cache_control` on parts/tools,
//! `reasoning_signature` / `redacted_thinking` stream deltas — are
//! not stripped.
//!
//! Depends on: vibe-router-core.

#![forbid(unsafe_code)]

pub mod anthropic;
pub mod anthropic_upstream;
pub mod caveman;
mod chat;
mod common;
mod dropped;
pub mod effort;
pub mod finish;
pub mod gemini_upstream;
pub mod guardrails;
pub mod healing;
pub mod ndjson;
pub mod ollama_upstream;
pub mod responses;
pub mod rtk;
mod sse;

pub use anthropic::{
    anthropic_prewarm_error, anthropic_response_to_stream_events, anthropic_stream_error_events,
    anthropic_stream_error_events_typed, anthropic_stream_finish_events,
    anthropic_to_openai_request, openai_chunk_to_anthropic_events, openai_to_anthropic_response,
    openai_to_anthropic_response_with_stops, validate_anthropic_tool_declarations,
    AnthropicStreamState,
};
pub use anthropic_upstream::{
    anthropic_to_openai_response, openai_to_anthropic_request, AnthropicToOpenAiStream,
};
pub use caveman::{apply_caveman, apply_caveman_anthropic};
pub use chat::{
    strip_canonical_extensions, translate_request, translator_for, Translator, OPENAI_IDENTITY,
};
pub use common::validate_canonical_tool_choice;
pub use dropped::{
    cap_dropped_fields, dropped_fields, DROPPED_OVERFLOW_SENTINEL, MAX_DROPPED_FIELDS,
};
pub use effort::{clamp_reasoning_effort, coerce_reasoning_effort};
pub use finish::{
    apply_finish_locked_markers, normalize_tool_finish_reason, normalize_tool_finish_reason_report,
    strip_finish_locked_markers, FinishNormalization, ToolFinishStreamNormalizer,
};
pub use gemini_upstream::{
    gemini_to_openai_response, openai_to_gemini_request, GeminiToOpenAiStream,
};
pub use guardrails::{
    apply_guardrails, apply_guardrails_anthropic, apply_guardrails_bytes, apply_guardrails_side,
    apply_guardrails_text, GuardrailKind, GuardrailsConfig, GuardrailsStats, InjectionAction,
    PiiAction,
};
pub use healing::{
    heal_canonical_response, heal_json_text, HealKind, HealOutcome, HealingContentMode,
    HealingStats,
};
pub use ndjson::{NdjsonDecoder, NdjsonFailure};
pub use ollama_upstream::{
    ollama_to_openai_response, openai_to_ollama_request,
    openai_to_ollama_request_with_client_options, OllamaToOpenAiStream,
};
pub use responses::{
    openai_chunk_to_responses_events, openai_to_responses_response,
    responses_response_to_stream_events, responses_stream_error_events,
    responses_stream_error_events_typed, responses_stream_finish_events,
    responses_to_openai_request, ResponsesContext, ResponsesError, ResponsesStreamState,
};
pub use rtk::{apply_rtk, apply_rtk_anthropic, RtkConfig, RtkStats};
pub use sse::{
    chunk_is_pure_trailing_usage, encode_frame, SseDecoder, SseEvent, SseFailure, UsageAccumulator,
    DONE_TOKEN,
};
