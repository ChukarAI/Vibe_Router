//! The upstream-call abstraction.
//!
//! `vibe-router-routing` drives requests through the [`UpstreamClient`] trait defined
//! here, so the routing core never names `reqwest` or any concrete provider.
//! `vibe-router-providers` supplies the only v0.1 implementation (generic
//! OpenAI-compatible HTTP); a custom provider with its own protocol is a
//! second implementation registered by provider id — the extension point
//! stays open without the core knowing about it.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;

use crate::Capability;

/// Shared "a send actually left for the upstream" signal.
///
/// The routing driver books an RPM slot before each send and may
/// refund it only while nothing was dispatched (local refusal,
/// deadline/budget stop, cancellation *before* dispatch). The
/// transport marks this signal at dispatch time — immediately
/// before the HTTP request is sent — so a client disconnect
/// *after* dispatch can never refund a send the upstream may
/// already be processing (which would bypass the per-model RPM
/// limit and under-record spend). Cancellation before dispatch
/// leaves it unmarked and the refund still happens.
///
/// [`Self::child`] mints a per-send signal whose mark also marks
/// the parent: the driver holds the parent for the whole
/// `execute`, the transport marks a child per actual send (key
/// rotation sends several), and each side can ask about exactly
/// the send(s) it booked.
#[derive(Debug, Clone, Default)]
pub struct ContactSignal {
    own: Arc<AtomicBool>,
    parents: Vec<Arc<AtomicBool>>,
    /// Contacted sends dispatched under this signal
    /// (wave 80 audit): a child marks once per actual
    /// send, so key rotation inside one `execute`
    /// counts every send on the parent the driver
    /// holds, not one per execute.
    own_sends: Arc<AtomicU32>,
    parent_sends: Vec<Arc<AtomicU32>>,
    /// A stream pump owns this send's health bookkeeping
    /// (in-flight count + canary claim) while set: the pump's
    /// terminal/neutral path releases them, so the driver's
    /// reservation guard must not release them a second time
    /// when the route future is cancelled during the
    /// pre-first-content commit gate (wave 69 batch B). The
    /// transport sets it when the pump spawns behind the gate
    /// and clears it when the gate returns a failure to the
    /// driver — from there the driver's own verdict record
    /// owns the release again, exactly like a JSON failure.
    pump_own: Arc<AtomicBool>,
    pump_parents: Vec<Arc<AtomicBool>>,
}

impl ContactSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// A per-send child: marking it marks this signal too, but
    /// [`Self::is_contacted`] on the child reports only the
    /// child's own send.
    pub fn child(&self) -> Self {
        let mut parents = Vec::with_capacity(self.parents.len() + 1);
        parents.push(Arc::clone(&self.own));
        parents.extend(self.parents.iter().cloned());
        let mut pump_parents = Vec::with_capacity(self.pump_parents.len() + 1);
        pump_parents.push(Arc::clone(&self.pump_own));
        pump_parents.extend(self.pump_parents.iter().cloned());
        let mut parent_sends = Vec::with_capacity(self.parent_sends.len() + 1);
        parent_sends.push(Arc::clone(&self.own_sends));
        parent_sends.extend(self.parent_sends.iter().cloned());
        Self {
            own: Arc::new(AtomicBool::new(false)),
            parents,
            own_sends: Arc::new(AtomicU32::new(0)),
            parent_sends,
            pump_own: Arc::new(AtomicBool::new(false)),
            pump_parents,
        }
    }

    /// Record that this send was dispatched to the upstream.
    /// Idempotent per signal: a repeat mark is the same
    /// send, never a second one; each rotated key marks
    /// its own child.
    pub fn mark_contacted(&self) {
        if !self.own.swap(true, Ordering::SeqCst) {
            self.own_sends.fetch_add(1, Ordering::SeqCst);
            for parent in &self.parent_sends {
                parent.fetch_add(1, Ordering::SeqCst);
            }
        }
        for parent in &self.parents {
            parent.store(true, Ordering::SeqCst);
        }
    }

    /// Contacted sends dispatched under this signal: for
    /// a parent, every child's send (key rotation inside
    /// one execute included); for a child, its own.
    pub fn contacted_sends(&self) -> u32 {
        self.own_sends.load(Ordering::SeqCst)
    }

    /// Whether this signal's own send (or, for a parent, any of
    /// its children) was dispatched.
    pub fn is_contacted(&self) -> bool {
        self.own.load(Ordering::SeqCst)
    }

    /// Hand this send's health bookkeeping to the stream pump
    /// (see `pump_own`): marking a child marks the parent the
    /// driver holds, like [`Self::mark_contacted`].
    pub fn mark_pump_owns(&self) {
        self.pump_own.store(true, Ordering::SeqCst);
        for parent in &self.pump_parents {
            parent.store(true, Ordering::SeqCst);
        }
    }

    /// Take the bookkeeping back: the commit gate failed and
    /// the attempt returns to the driver as an ordinary
    /// failure, whose verdict record releases in-flight/claim.
    pub fn clear_pump_owns(&self) {
        self.pump_own.store(false, Ordering::SeqCst);
        for parent in &self.pump_parents {
            parent.store(false, Ordering::SeqCst);
        }
    }

    /// Whether a stream pump currently owns this send's health
    /// bookkeeping release.
    pub fn pump_owns(&self) -> bool {
        self.pump_own.load(Ordering::SeqCst)
    }
}

/// Shared measured-TTFT cell for one attempt (wave 63 batch
/// B). The driver mints a fresh signal per send (failover and
/// same-candidate retries each get their own, so a serving
/// attempt's figure never includes time spent on candidates
/// before it); the transport stamps it once, when the first
/// content-bearing streamed chunk arrives, with the elapsed
/// time from that send's dispatch. The server reads it when
/// booking the usage row. Unstamped = unknown (non-streaming
/// serve, cache hit, no content ever arrived) — never zero,
/// never total latency. First stamp wins; clones share the
/// cell.
#[derive(Debug, Clone)]
pub struct TtftSignal {
    /// Elapsed milliseconds, `u64::MAX` = unstamped.
    millis: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for TtftSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl TtftSignal {
    pub fn new() -> Self {
        Self {
            millis: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
        }
    }

    /// Record the first content-bearing chunk's arrival.
    /// Later calls are ignored: TTFT is the first token.
    pub fn stamp(&self, elapsed: Duration) {
        let ms = u64::try_from(elapsed.as_millis())
            .unwrap_or(u64::MAX - 1)
            .min(u64::MAX - 1);
        let _ = self
            .millis
            .compare_exchange(u64::MAX, ms, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Whether a content-bearing chunk has been stamped.
    pub fn is_stamped(&self) -> bool {
        self.millis.load(Ordering::SeqCst) != u64::MAX
    }

    /// The measured TTFT in milliseconds, when stamped.
    pub fn get_ms(&self) -> Option<u64> {
        match self.millis.load(Ordering::SeqCst) {
            u64::MAX => None,
            ms => Some(ms),
        }
    }
}

/// Which OpenAI-compatible surface one attempt serves. `Chat` is
/// the canonical completion path (all wire formats, translation,
/// streaming). Every other variant is a *side endpoint*: it is
/// forwarded verbatim (model id rewritten) to an OpenAI-format
/// upstream whose model declaration states the matching
/// [`Capability`] — never translated, never sent to a model that
/// merely looks like it might serve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpstreamOperation {
    #[default]
    Chat,
    Embeddings,
    Rerank,
    Moderations,
    AudioSpeech,
    AudioTranscriptions,
    AudioTranslations,
    ImagesGenerations,
    ImagesEdits,
    /// Anthropic `POST /v1/messages/count_tokens`: forwarded
    /// verbatim (model id rewritten) to an Anthropic-format
    /// upstream only. Not a side endpoint in the capability
    /// sense — no stated capability gates it; the routing
    /// layer selects it only for an Anthropic-dialect
    /// candidate and estimates locally otherwise. It records
    /// nothing: no usage/cost row, no cooldown, no budget or
    /// RPM booking (the transport likewise suppresses key
    /// cooling / observed-limit recording for it).
    CountTokens,
}

impl UpstreamOperation {
    /// The stated capability a candidate must carry to serve
    /// this operation. `None` for chat: chat capability is the
    /// baseline every declared model is assumed to offer (the
    /// tools/vision tri-states refine it), while a side endpoint
    /// requires positive stated evidence.
    pub fn required_capability(self) -> Option<Capability> {
        Some(match self {
            UpstreamOperation::Chat | UpstreamOperation::CountTokens => return None,
            UpstreamOperation::Embeddings => Capability::Embeddings,
            UpstreamOperation::Rerank => Capability::Rerank,
            UpstreamOperation::Moderations => Capability::Moderations,
            UpstreamOperation::AudioSpeech => Capability::AudioSpeech,
            UpstreamOperation::AudioTranscriptions => Capability::AudioTranscriptions,
            UpstreamOperation::AudioTranslations => Capability::AudioTranslations,
            UpstreamOperation::ImagesGenerations => Capability::ImagesGenerations,
            UpstreamOperation::ImagesEdits => Capability::ImagesEdits,
        })
    }

    /// Path suffix replacing `chat/completions` in the provider's
    /// configured endpoint (or appended to a bare `…/v1` base).
    /// `None` for chat, whose URL is the configured `base_url`
    /// exactly as declared. Rerank is `/rerank` (the Cohere/Jina
    /// shape every OpenAI-compatible rerank upstream states);
    /// there is no OpenAI rerank endpoint to mirror.
    pub fn path_suffix(self) -> Option<&'static str> {
        Some(match self {
            UpstreamOperation::Chat => return None,
            UpstreamOperation::Embeddings => "embeddings",
            UpstreamOperation::Rerank => "rerank",
            UpstreamOperation::Moderations => "moderations",
            UpstreamOperation::AudioSpeech => "audio/speech",
            UpstreamOperation::AudioTranscriptions => "audio/transcriptions",
            UpstreamOperation::AudioTranslations => "audio/translations",
            UpstreamOperation::ImagesGenerations => "images/generations",
            UpstreamOperation::ImagesEdits => "images/edits",
            UpstreamOperation::CountTokens => "messages/count_tokens",
        })
    }

    /// Short name for logs and error messages (`embeddings`, …).
    pub fn name(self) -> &'static str {
        match self {
            UpstreamOperation::Chat => "chat",
            UpstreamOperation::Embeddings => "embeddings",
            UpstreamOperation::Rerank => "rerank",
            UpstreamOperation::Moderations => "moderations",
            UpstreamOperation::AudioSpeech => "audio/speech",
            UpstreamOperation::AudioTranscriptions => "audio/transcriptions",
            UpstreamOperation::AudioTranslations => "audio/translations",
            UpstreamOperation::ImagesGenerations => "images/generations",
            UpstreamOperation::ImagesEdits => "images/edits",
            UpstreamOperation::CountTokens => "messages/count_tokens",
        }
    }

    /// Whether a 2xx answer is expected to be non-JSON bytes
    /// (synthesized audio). Transcriptions answer JSON or plain
    /// text depending on the client's `response_format`; the
    /// transport decides from the upstream content type there.
    pub fn expects_binary(self) -> bool {
        matches!(self, UpstreamOperation::AudioSpeech)
    }
}

/// One part of a `multipart/form-data` request body, parsed by
/// the server so the `model` field can be rewritten per
/// candidate during failover (a verbatim byte forward would pin
/// the first candidate's upstream model id). The transport
/// re-encodes parts under a fresh boundary per attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartPart {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub data: Vec<u8>,
}

/// One fully-prepared attempt against a specific provider.
///
/// Built by the routing driver: `body` is the client request with `model`
/// already rewritten to the upstream id, and the timeouts come from config.
#[derive(Debug, Clone)]
pub struct UpstreamRequest {
    pub provider_id: String,
    /// Upstream model id (after any alias rewrite).
    pub model: String,
    pub body: Value,
    pub stream: bool,
    /// Surface this attempt serves; `Chat` unless a side
    /// endpoint routed it. Side operations require the matching
    /// stated capability on the executing generation's model
    /// declaration (re-validated at execution like
    /// `require_free`) and an OpenAI-format provider whose
    /// endpoint URL can be derived (see
    /// [`UpstreamOperation::path_suffix`]).
    pub operation: UpstreamOperation,
    /// Parsed multipart parts for the multipart side
    /// surfaces (`audio/transcriptions`, `audio/translations`,
    /// `images/edits`);
    /// `Some` replaces `body` as the wire payload (the `model`
    /// part is rewritten to [`Self::model`] at encode time).
    pub multipart: Option<Vec<MultipartPart>>,
    /// Abort if upstream response headers do not arrive in time.
    pub connect_timeout: Duration,
    /// Abort if the first usable converted chunk does not
    /// arrive in time (comments/envelope/partial lines do
    /// not count, wave 87 batch B).
    pub first_chunk_timeout: Duration,
    /// Abort if usable converted chunks stall mid-stream
    /// for longer than this.
    pub chunk_stall_timeout: Duration,
    /// Absolute end of the client request's total budget, when the
    /// caller enforces one. The transport caps every phase (each key
    /// attempt in a rotation, headers + body together, headers +
    /// first streamed chunk) at the time remaining until this
    /// instant, so one `execute` cannot overrun the budget by
    /// multiplying per-attempt timeouts. `None` = only the
    /// per-phase timeouts above apply. A gated chat stream that
    /// has produced its first usable chunk inside the budget is
    /// not killed at the deadline — the deadline bounds getting
    /// to first content, not generation time (the stall timeout
    /// governs that); no usable content by the deadline is a
    /// timeout attempt failure the driver can fail over on.
    pub deadline: Option<Instant>,
    /// Opt-in cap on the stream's total lifetime, measured from
    /// when the stream opens (2xx headers received). `None` (the
    /// default) = no total cap: a stream trickling inside
    /// `chunk_stall_timeout` may run indefinitely. When set, the
    /// transport cuts a stream still open at the cap — partial
    /// content, a terminal [`StreamEvent::Error`] instead of
    /// `[DONE]`/`Done`. Distinct from `deadline`: the request
    /// budget bounds getting to first byte and never kills an
    /// opened stream; this cap exists precisely to bound
    /// generation time when the operator asks for it. Ignored
    /// for non-streaming requests.
    pub stream_total_timeout: Option<Duration>,
    /// Half-open canary claim token issued by the health tracker's
    /// reserve, when this attempt is the provider's single probe.
    /// The transport carries it into the stream-completion verdict
    /// so only the claim's owner can move the breaker or release
    /// the claim; a stale attempt's late verdict cannot. `None`
    /// for ordinary (closed-breaker) attempts.
    pub probe_claim: Option<u64>,
    /// True when the health reservation for this attempt
    /// incremented the model's `in_flight` count, so the
    /// stream pump's terminal/neutral record owns one
    /// decrement. `false` for an ephemeral reservation
    /// (health hard cap): the pump must not decrement an
    /// entry a sibling minted later (wave 83 batch B).
    /// Direct constructions without a reservation keep
    /// the legacy `true`.
    pub in_flight_owned: bool,
    /// The daily-budget gate restricted this request to known-free
    /// candidates at resolve time. The transport re-validates the
    /// *current* provider generation's stated free state before
    /// contacting it: a provider that became paid (or unknown)
    /// between resolution and execution must not serve an
    /// over-budget request.
    pub require_free: bool,
    /// The candidate came from a generated free-only
    /// chain (wave 92 batch A). The transport
    /// re-validates the *current* provider generation is
    /// still unmetered — known-free or operator-declared
    /// subscription, with no nonzero persisted operator
    /// rate — before contacting it: a provider that
    /// became paid (or unknown, or rate-metered) between
    /// resolution and execution must not serve a chain
    /// restricted to free members. Local refusal, no
    /// contact, the driver fails over.
    pub require_unmetered: bool,
    /// The request carries tools and the candidate was not stated
    /// incapable at resolve time. Re-validated at execution like
    /// `require_free`: a candidate that became stated-incapable
    /// must not receive a tool request.
    pub require_tools: bool,
    /// The request carries image content; same re-validation as
    /// `require_tools` for stated vision support.
    pub require_vision: bool,
    /// Effective data-policy requirement for this request
    /// (operator floor tightened by the per-request header;
    /// empty = unrestricted). Re-validated at execution
    /// against the current provider generation's declaration
    /// like `require_free`: a provider whose declaration was
    /// removed or weakened between resolution and execution
    /// must not serve a constrained request.
    pub data_policy_requirement: crate::DataPolicyRequirement,
    /// Effective price ceiling for this request (operator
    /// floor tightened by the client's `provider.max_price`
    /// / `x-vibe-max-price`; empty = unrestricted).
    /// Re-validated at execution against the current provider
    /// generation's stated price / free state / subscription
    /// declaration like `require_free`: a candidate whose
    /// price rose above the ceiling (or became unknown)
    /// between resolution and execution must not serve a
    /// capped request.
    pub price_ceiling: crate::PriceCeiling,
    /// The Anthropic client's `anthropic-beta` header value, to
    /// forward to Anthropic-shaped upstreams only. Beta features
    /// (extended thinking variants, structured outputs, …) are
    /// opt-in per request via this header; dropping it silently
    /// disables the feature the client asked for. `None` when the
    /// client sent none. Never forwarded to OpenAI-shaped upstreams.
    pub anthropic_beta: Option<String>,
    /// The Anthropic client's `anthropic-version` header
    /// value, to forward to Anthropic-shaped upstreams
    /// only (wave 83 batch A: Claude Code states its API
    /// version per request and the gateway dropped it).
    /// Precedence: a provider-config `anthropic-version`
    /// header is the operator's deliberate pin and wins;
    /// this client value fills only when the config
    /// states none. `None` when the client sent none (or
    /// no unambiguous one). Never forwarded to
    /// OpenAI-shaped upstreams.
    pub anthropic_version: Option<String>,
    /// The client's `openai-beta` header value, to forward
    /// to OpenAI-shaped upstreams only (wave 87 batch A:
    /// it was silently dropped on every surface). A
    /// provider-config `openai-beta` header is the
    /// operator's deliberate pin and wins; this client
    /// value fills only when the config states none.
    /// `None` when the client sent none. Never forwarded
    /// to non-OpenAI-shaped upstreams; the drop signals
    /// as `openai-beta` in `x-vibe-dropped-fields`.
    pub openai_beta: Option<String>,
    /// W3C trace-context propagation (wave 71 batch B): the
    /// outbound `traceparent` for this attempt
    /// (`00-<trace-id>-<gateway-span-id>-<01|00>`), present
    /// only when the client sent a valid inbound header and
    /// `[trace_context]` is enabled. The same value rides
    /// every attempt of one client request (key rotation,
    /// same-candidate retry, failover), so all upstream hops
    /// share one parent. `None` = no header is sent; a trace
    /// id is never fabricated. Never part of the body or
    /// the prompt-cache key.
    pub traceparent: Option<String>,
    /// The client's verbatim `tracestate`, forwarded only
    /// beside a valid `traceparent` when it passed the
    /// length/character gate. Never stored or echoed.
    pub tracestate: Option<String>,
    /// The request carries Anthropic-only features (server tools,
    /// `mcp_servers`/`container`/`context_management`, assistant
    /// server-tool history, Files-API `file_id` blocks, url-sourced
    /// documents, assistant-turn image/document blocks) with no
    /// OpenAI shape. Execution refuses a candidate whose current
    /// provider generation is not Anthropic-format — locally, without contact — so a combo
    /// fails over to an Anthropic candidate and a direct
    /// OpenAI-format model errors honestly instead of silently
    /// degrading the features (a server tool sent as a plain
    /// function tool, verbatim fields stripped, history dropped).
    pub require_anthropic_format: bool,
    /// The actual Anthropic-only field(s)/feature(s) the
    /// request carries (wave 79 audit), named in the
    /// refusal message instead of every feature family.
    /// `None` when the requirement has no client-stated
    /// cause to name (count_tokens, a bare pre-warm).
    pub anthropic_only_reason: Option<String>,
    /// Anthropic cache pre-warm (`max_tokens: 0` on
    /// `/v1/messages` only): the canonical body carries the
    /// internal `_vibe_prewarm` marker and
    /// `require_anthropic_format` is set. Execution refuses a
    /// non-Anthropic candidate pre-contact, the Anthropic
    /// converter emits `max_tokens: 0` only for this request,
    /// and an empty-content `stop_reason: "max_tokens"` answer
    /// is the expected success — not a shapeless 2xx to fail
    /// over from. `false` for every other request, including
    /// an OpenAI/Responses zero, which keeps its existing
    /// meaning on those surfaces.
    pub prewarm: bool,
    /// Dispatch signal for this attempt's booked RPM slot: the
    /// transport marks a child of it at the moment a send is
    /// dispatched (see [`ContactSignal`]). The driver creates a
    /// fresh one per `execute` and consults it when deciding
    /// whether a cancelled/refused attempt may refund its slot.
    pub contact: ContactSignal,
    /// Remaining contacted-send budget for this execute
    /// (wave 80 audit): the driver passes
    /// `min(max_attempts remaining, max_member_attempts
    /// remaining)` so key rotation inside the transport
    /// stops at the same caps the driver enforces
    /// between executes, instead of one execute rotating
    /// through every key past them. `None` = no cap
    /// stated (count_tokens, standalone transport use);
    /// local no-contact rotations (unusable secret) do
    /// not consume it. Dispatched sends report back on
    /// [`Self::contact`]'s count.
    pub send_budget: Option<u32>,
    /// Measured-TTFT cell for this send (see [`TtftSignal`]):
    /// the transport stamps it at the first content-bearing
    /// streamed chunk, timed from this send's dispatch (key
    /// rotation re-times from the serving key's dispatch).
    /// The driver creates a fresh one per `execute` and hands
    /// the clone to the server on the routed outcome.
    pub ttft: TtftSignal,
    /// Canonical health key for this attempt when the
    /// candidate's provider is an exact twin of another
    /// registration (wave 97 batch A; see
    /// `Candidate::health_provider`): the transport's
    /// health accounting (observed limits, rotation
    /// re-admission, stream-pump verdict, proactive
    /// pacing) must book under the same key the driver
    /// reserved, not the raw twin id. `None` = the
    /// ordinary `provider_id/model` key.
    pub health_model: Option<String>,
}

impl UpstreamRequest {
    /// The health-tracker key this attempt books under.
    pub fn health_key(&self) -> std::borrow::Cow<'_, str> {
        match &self.health_model {
            Some(model) => std::borrow::Cow::Borrowed(model),
            None => std::borrow::Cow::Owned(format!("{}/{}", self.provider_id, self.model)),
        }
    }
}

/// Token accounting extracted from a completed response.
///
/// The `estimated` flag exists because an estimate must never be presented
/// as authoritative: providers that do not report usage (or report it only
/// on streams we did not read to the end) leave us counting characters, and
/// logs and the UI have to be able to tell the two apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// True when these numbers were estimated by us rather than reported by
    /// the provider. Prompt tokens are almost always 0 when estimated — we
    /// only see the outgoing body, not the provider's tokenization.
    pub estimated: bool,
    /// Prompt tokens served from a prompt cache, when the provider reports
    /// them (Anthropic `cache_read_input_tokens`, OpenAI
    /// `prompt_tokens_details.cached_tokens`). Zero when unreported — never
    /// estimated. These used to be dropped in both translation directions,
    /// silently understating cached input for clients that do cost math.
    pub cache_read_input_tokens: u32,
    /// Prompt tokens spent writing to a prompt cache, when reported
    /// (Anthropic `cache_creation_input_tokens`).
    pub cache_creation_input_tokens: u32,
    /// Unit-billing quantities on side operations (wave 58
    /// batch B), stated/known or absent (`None` = unknown,
    /// never zero): images actually returned (`data[]`
    /// length), speech input characters (Unicode scalars of
    /// the input sent upstream; set by the server, which owns
    /// the request), transcription duration in milliseconds
    /// (stated `usage.seconds`), rerank search units in
    /// micro-units (stated `search_units` x 1,000,000, so
    /// fractional units survive). Pricing sums a stated unit
    /// component with any stated token component and books
    /// unpriced when either is unrated.
    pub images_returned: Option<u32>,
    pub speech_input_chars: Option<u32>,
    pub transcription_millis: Option<u64>,
    pub search_units_micro: Option<u64>,
    /// The provider stated a token field in an unreadable
    /// spelling (float/string/negative — wave 78 audit):
    /// the readable counts beside it are kept for display,
    /// but the row books unpriced exactly as the
    /// non-streaming extractor treats the same bill, never
    /// priced on a silently-zeroed side.
    pub unreadable: bool,
}

impl Usage {
    pub fn is_zero(&self) -> bool {
        self.prompt_tokens == 0 && self.completion_tokens == 0
    }

    /// Usage exactly as the provider reported it.
    pub fn reported(prompt_tokens: u32, completion_tokens: u32) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            estimated: false,
            ..Default::default()
        }
    }

    /// Usage exactly as the provider reported it, including prompt-cache
    /// accounting when the provider reports it.
    pub fn reported_with_cache(
        prompt_tokens: u32,
        completion_tokens: u32,
        cache_creation_input_tokens: u32,
        cache_read_input_tokens: u32,
    ) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            estimated: false,
            cache_creation_input_tokens,
            cache_read_input_tokens,
            ..Default::default()
        }
    }

    /// Usage we inferred ourselves; callers that display totals must say so.
    pub fn estimated(prompt_tokens: u32, completion_tokens: u32) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            estimated: true,
            ..Default::default()
        }
    }
}

/// Identity of one finish-locked choice, carried as cache
/// entry metadata (the stored body/frames never carry the
/// lock marker itself). A complete JSON body identifies the
/// choice by its array position — exact even beside a
/// duplicate stated `index`. A stream identifies it the way
/// call assembly does: the explicit choice `index` when the
/// chunk states one, else its array position in the chunk
/// (`explicit_index` keeps an explicit 0 distinct from a
/// positional 0 in a mixed stream). Position alone is not a
/// stream identity: interleaved choices each sit at position
/// 0 in their own chunk, so a position-keyed lock suppressed
/// the wrong choice's promotion and let the locked choice
/// promote from a new position (wave 61 audit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FinishLockedChoice {
    /// Array position in a complete response body.
    BodyPosition(usize),
    /// Streamed choice identity across chunks.
    StreamChoice {
        /// True when `value` is the stated choice `index`,
        /// false when it is the chunk array position.
        explicit_index: bool,
        /// The stated index, or the array position.
        value: u64,
    },
}

/// A single event on a streaming response.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// One SSE `data:` payload, already unwrapped (JSON text or `[DONE]`).
    Chunk(String),
    /// Upstream finished normally.
    Done,
    /// The stream failed mid-flight. Failover is no longer possible — the
    /// client has already received bytes — so this is terminal for the
    /// request and must be surfaced.
    Error(String),
    /// The upstream closed after usable content with no terminal
    /// evidence (`[DONE]`/finish_reason, `message_stop`/
    /// `message_delta` stop_reason, or the native Gemini/Ollama
    /// marker): the answer is truncated, not complete. Terminal
    /// like [`StreamEvent::Error`], but distinguished so surfaces
    /// book `stream_truncated` and never synthesize a clean end.
    Truncated(String),
}

/// How an upstream call failed at the transport level (no HTTP status).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub kind: TransportErrorKind,
    pub message: String,
    /// For a no-contact refusal that reopens at a known time
    /// (every key in the pool cooling down): how long until the
    /// earliest reopen. The driver feeds this into the same
    /// wait-and-retry / `Retry-After` machinery as a health
    /// cooldown instead of surfacing a bare 503. `None` when no
    /// reopen is known.
    pub retry_after: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// Could not connect / DNS failure.
    Connect,
    /// Any timeout budget was exceeded.
    Timeout,
    /// A key's secret cannot be resolved or sent (missing env var,
    /// unreadable file, invalid header bytes), or every key in the
    /// pool is cooling down. The transport rotates past per-key
    /// faults; when this surfaces to the driver no upstream was
    /// contacted, so it is booked like [`Self::NotContacted`].
    NoCredential,
    /// The attempt never contacted an upstream for a local reason:
    /// the provider vanished from the registry, the SSRF guard
    /// blocked its target, every key is cooling down, the secret
    /// is missing/unusable, or execution-time re-validation
    /// (free/capability) refused the current provider generation.
    /// The driver fails over without booking a health verdict —
    /// no upstream evidence exists, so the candidate must not be
    /// cooled or counted toward the circuit breaker.
    NotContacted,
    /// The attempt never contacted an upstream because the
    /// request cannot be expressed in this candidate's wire
    /// shape: it requires Anthropic format
    /// (`require_anthropic_format`) and this candidate is not
    /// Anthropic-format, the native converter refused a field
    /// with no spelling in that shape (`response_format:
    /// json_object` toward Anthropic, audio toward Anthropic,
    /// …), or a side endpoint cannot be derived. Like
    /// [`Self::NotContacted`] for health/RPM accounting — no
    /// upstream evidence, the driver fails over — but distinct so
    /// a chain where every candidate refuses this way surfaces as
    /// a 400 invalid-request error (the request cannot be served
    /// by the addressed model/combo as configured), not a 503.
    FormatMismatch,
}

/// A complete non-JSON answer (synthesized audio, or a
/// plain-text transcription). Boxed inside [`UpstreamResponse`]
/// so the enum stays small. `status` is 2xx; non-2xx answers
/// always arrive as JSON so error classification sees the
/// provider's message.
pub struct BinaryResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    pub usage: Option<Usage>,
}

/// The outcome of one upstream attempt.
pub enum UpstreamResponse {
    /// A complete JSON answer. `status` is the upstream HTTP status; 2xx
    /// means success.
    Json {
        status: u16,
        body: Value,
        usage: Option<Usage>,
        /// The upstream's stated wait on an error response
        /// (`Retry-After`, else its rate-limit reset hint),
        /// unclamped by the health-cooldown ceiling: terminal
        /// error selection preserves it for the client instead
        /// of substituting a shorter local cooldown. `None` on
        /// success and when the upstream stated no wait.
        retry_after: Option<Duration>,
        /// Top-level client fields translation could not express
        /// toward this candidate's wire format and dropped
        /// (names only, capped/sanitized by the translator).
        /// Empty when everything was expressed or forwarded.
        dropped_fields: Vec<String>,
        /// Wire format of the candidate that served (wave
        /// 83 batch D): stored with a cache entry so a hit
        /// recomputes dropped fields for the *current*
        /// request — the non-shaping fields excluded from
        /// the cache key (`user`/`metadata`/`store`/…)
        /// differ per request, so replaying the miss's
        /// header named fields the hit request never sent
        /// and missed ones it did. `None` on error/test
        /// responses that never cache.
        served_format: Option<crate::WireFormat>,
        /// The serving provider's Ollama client-options
        /// allowance, part of the same recomputation.
        served_allow_ollama_client_options: bool,
        /// Transport evidence that key rotation exhausted
        /// every healthy key before this error surfaced
        /// (wave 91 batch A, M1): the rotation loop tried
        /// or found cooling every key, so no untested key
        /// remains for a sibling model. False when
        /// rotation stopped early (send budget/member cap,
        /// deadline, health gate), when no rotation ran,
        /// and on success. The driver must not infer
        /// exhaustion from the status alone.
        rotation_exhausted: bool,
    },
    /// Upstream accepted the request and is streaming. `status` is 2xx.
    /// The receiver yields chunks until [`StreamEvent::Done`] or
    /// [`StreamEvent::Error`]. The channel is bounded on purpose: it applies
    /// backpressure to a slow reader and, when the receiver is dropped
    /// (client disconnect), the producer sees it and tears the upstream
    /// connection down.
    Stream {
        status: u16,
        events: tokio::sync::mpsc::Receiver<StreamEvent>,
        /// See `Json::dropped_fields`.
        dropped_fields: Vec<String>,
        /// See `Json::served_format`.
        served_format: Option<crate::WireFormat>,
        /// See `Json::served_allow_ollama_client_options`.
        served_allow_ollama_client_options: bool,
    },
    Binary(Box<BinaryResponse>),
    /// Never reached a parseable HTTP response.
    Transport(TransportError),
}

impl UpstreamResponse {
    /// Whether key rotation exhausted every healthy key
    /// before this response surfaced (see
    /// `Json::rotation_exhausted`).
    pub fn rotation_exhausted(&self) -> bool {
        matches!(
            self,
            UpstreamResponse::Json {
                rotation_exhausted: true,
                ..
            }
        )
    }

    /// Stamp the rotation-exhaustion evidence on a JSON
    /// error response (the rotation loop's return paths).
    pub fn with_rotation_exhausted(mut self, exhausted: bool) -> Self {
        if let UpstreamResponse::Json {
            rotation_exhausted, ..
        } = &mut self
        {
            *rotation_exhausted = exhausted;
        }
        self
    }
}

impl std::fmt::Debug for UpstreamResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamResponse::Json { status, .. } => write!(f, "Json(status={status})"),
            UpstreamResponse::Stream { status, .. } => write!(f, "Stream(status={status})"),
            UpstreamResponse::Binary(binary) => {
                write!(
                    f,
                    "Binary(status={}, bytes={})",
                    binary.status,
                    binary.body.len()
                )
            }
            UpstreamResponse::Transport(e) => f.debug_tuple("Transport").field(e).finish(),
        }
    }
}

/// Executes prepared requests. Implementations must not decide routing
/// policy — they perform one attempt and report what happened.
#[async_trait]
pub trait UpstreamClient: Send + Sync {
    async fn execute(&self, req: UpstreamRequest) -> UpstreamResponse;
}

#[cfg(test)]
mod tests {
    use super::{ContactSignal, TtftSignal};
    use std::time::Duration;

    #[test]
    fn child_mark_marks_parent_but_not_siblings() {
        let parent = ContactSignal::new();
        let first = parent.child();
        let second = parent.child();
        assert!(!parent.is_contacted());
        first.mark_contacted();
        assert!(first.is_contacted());
        assert!(
            parent.is_contacted(),
            "any dispatched send marks the parent"
        );
        assert!(
            !second.is_contacted(),
            "a sibling send that never dispatched stays refundable"
        );
        // Send counting (wave 80 audit): each child marks
        // once per dispatched send and the parent counts
        // them all; a repeat mark is the same send.
        assert_eq!(parent.contacted_sends(), 1);
        first.mark_contacted();
        assert_eq!(parent.contacted_sends(), 1, "repeat mark is one send");
        second.mark_contacted();
        assert_eq!(parent.contacted_sends(), 2);
        assert_eq!(second.contacted_sends(), 1);
    }

    #[test]
    fn ttft_signal_first_stamp_wins_and_unstamped_is_unknown() {
        let signal = TtftSignal::new();
        assert_eq!(signal.get_ms(), None, "unstamped is unknown, never zero");
        let clone = signal.clone();
        clone.stamp(Duration::from_millis(250));
        signal.stamp(Duration::from_millis(900));
        assert_eq!(signal.get_ms(), Some(250), "first content chunk wins");
        assert!(signal.is_stamped());
    }
}
