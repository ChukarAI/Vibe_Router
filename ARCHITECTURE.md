# Vibe Router — Architecture

A single-binary, Rust-native LLM router: OpenAI (`/v1/chat/completions`),
Anthropic (`/v1/messages`), and OpenAI Responses (`/v1/responses`) client
surfaces in; OpenAI-, Anthropic-, Gemini-, and Ollama-format providers out;
health- and rate-limit-aware failover between them.

**Status:** implemented (v0.1, pre-1.0; 1.0.0 in preparation). This document
records the design rationale and the 9Router reference analysis — Part 1 is
a snapshot from the initial design phase (December 2026) and is **not**
re-verified against current 9Router; treat its counts and claims as dated. the workspace under `crates/` is the built
system. Where the prose below says "v0.1 ships only X", the code has since grown
(Anthropic tool use, tagged proxies, unified storage); the layering and the
trait boundaries it describes still hold.

---

## Part 1 — What 9Router is (reference analysis)

9Router is a Next.js application: a full web dashboard *and* an OpenAI-compatible
gateway in one process. Requests enter at `/v1/*` Next routes, are handled by a
shared core (`src/sse` + the `open-sse` package), translated across wire formats,
executed against an upstream, and streamed back.

Its essential runtime model, stripped of the web framework:

```
client ──/v1/*──▶ request parse
                   ├─ resolve model string (alias? combo? provider/model?)
                   ├─ select credential (account pool)
                   ├─ detect source wire format
                   ├─ translate request  (source → canonical → target)
                   ├─ execute upstream  (executor per provider family)
                   ├─ on 401/403: refresh token, retry
                   ├─ on fallback-eligible error: cooldown account, next candidate
                   └─ translate response / SSE stream back to client format
```

The concepts worth carrying into a Rust rewrite, and how 9Router implements each:

| Concept | 9Router's mechanism | Worth keeping |
|---|---|---|
| Provider abstraction | ~130 hand-written JS registry files, one per provider, each a static config object; a code-generated `index.js` imports them all | **The idea, not the mechanism.** Data-driven registry is the right shape; 130 static source files is not. |
| Model handling | `provider/models` table + per-model metadata (capabilities, context/output limits, strip lists, upstream id) | Yes, as data. |
| Failover | `handleComboChat`: ordered candidate list, try each, move on on any fallback-eligible error | Yes — simple and correct. |
| Retry | per-status retry table (`DEFAULT_RETRY_CONFIG`); separate from failover | Yes, keep retry and failover as distinct layers. |
| Error classification | an ordered **rule table** (`ERROR_RULES`): text rules first, then status rules, each yielding `shouldFallback` + `cooldownMs`; exponential backoff for rate limits | **The single best idea in the codebase.** Classification as config, not code. |
| Rate-limit handling | per-account and per-model cooldown timestamps (`rateLimitedUntil`, `modelLock_*` flat fields) + exponential backoff capped at 15 levels | Yes; a proper in-memory state object instead of flat DB fields. |
| Health checks | mostly implicit — inferred from live error state. Explicit probing is partial (`/api/health`, tunnel healthchecks) | Start implicit (error-driven), add explicit probing later. |
| OpenAI-compatible API | `/v1/chat/completions`, `/v1/messages`, `/v1/responses`, `/v1/models` | Yes. |
| Streaming/SSE | stream translation pipeline with per-format chunk converters, stall/first-token timeouts | Yes. |
| Routing strategies | `fallback`, `round-robin` (with sticky limit), `fusion` (panel + judge) | `fallback` in v0.1; others later. |
| Capability auto-switch | inspect the current user turn for required modalities (vision/pdf/audio/video) and reorder the candidate list | Later; it depends on a capability catalog. |
| Config | JSON state in `db.json` (providers, connections, aliases, combos, keys, settings) | Yes, but TOML for static config and a small store for state. |
| Web UI | full Next.js dashboard (React, flow diagrams, i18n, SAML/OIDC SSO) | **No.** Replace with a tiny embedded static UI. |

### The three-tier fallback idea

9Router's product framing is a cost ladder: **subscription → cheap → free**.
A "combo" is a named ordered list of `provider/model` strings; requesting the
combo name walks the list until one succeeds. This is the whole value
proposition, and it is a *data structure*, not an algorithm. Vibe Router keeps
exactly that.

### What to deliberately leave behind

- Shipping a Node.js/React server runtime to get a gateway.
- One source file per provider.
- Provider-scoped concerns leaking into the routing core (9Router's core imports
  provider-specific executors and model resolvers directly).
- The sprawling surface: MITM proxy, tunnels, skills marketplace, cloud sync,
  SSO, media providers, 130 providers. None of it belongs in v0.1.

---

## Part 2 — Vibe Router architecture

### Design principles

1. **One binary, one process.** No Node runtime, no separate UI server, no
   container requirement. Static assets for the UI are compiled into the binary.
2. **The routing core knows nothing about specific providers.** It operates on a
   `Provider` trait and on data. Adding a provider must not touch routing code.
3. **Behaviour is configuration.** Error classification, retry policy, cooldown
   parameters, and combo membership are all data, editable at runtime.
4. **Async, bounded, low-memory.** One Tokio runtime, bounded channels, streaming
   by default so memory does not scale with response length.
5. **Degradable.** Every optional subsystem (health probes, catalog sync, UI)
   can fail or be disabled without affecting request serving.

### Layered view

```
                     ┌────────────────────────────────────────────┐
   CLI client ──▶    │  vibe-router-cli   (serve / config / models / ...)  │
                     └────────────────────────────────────────────┘
                     ┌────────────────────────────────────────────┐
   HTTP client ──▶   │  vibe-router-server                                │
   (OpenAI API)      │   /v1/chat/completions  /v1/models         │
   Browser    ──▶    │   /v1/messages  /v1/responses              │
                     │   /v1/assignment  side endpoints           │
                     │   /api/* admin surface   embedded UI       │
                     └───────────────┬────────────────────────────┘
                                     │
                     ┌───────────────▼────────────────────────────┐
                     │  vibe-router-routing                               │
                     │   resolve → select → execute → react      │
                     │   (alias, combo, failover, retry,          │
                     │    cooldown, rate-limit window)            │
                     └───────┬───────────────┬────────────────────┘
                             │               │  state
              ┌──────────────▼────────┐  ┌───▼─────────────────────┐
              │  vibe-router-providers         │  │  vibe-router-health              │
              │   Provider trait      │  │   availability +        │
              │   built-in transports │  │   rate-limit state      │
              └──────────────┬────────┘  └─────────────────────────┘
                             │
              ┌──────────────▼────────────────────────────────────┐
              │  vibe-router-translate   (wire-format converter pairs)     │
              └──────────────┬────────────────────────────────────┘
                             │
              ┌──────────────▼────────┐  ┌──────────────────────────┐
              │  vibe-router-core             │  │  vibe-router-config / vibe-router-storage  │
              │  Provider trait,     │  │  TOML + env, hot reload, │
              │  Model, Combo,       │  │  usage + state store     │
              │  error types         │  ├──────────────────────────┤
              └──────────────────────┘  │  vibe-router-cache       │
                                        │  bounded LRU prompt +    │
                                        │  stream cache            │
                                        └──────────────────────────┘
```

Dependency direction is strictly downward. **`vibe-router-providers` never imports
`vibe-router-routing`**, and `vibe-router-routing` never imports a concrete provider. That
inversion is what makes "add a provider without touching the core" structural
rather than a matter of discipline.

### Request flow (v0.1)

```
POST /v1/chat/completions  { model: "fast-cheap", stream: true }
  │
  1. auth            verify API key (constant-time) against configured keys
  2. resolve         "fast-cheap" → combo? alias? → ordered Vec<Candidate>
  3. select          ask vibe-router-health for candidates not in cooldown;
                     apply rate-limit window; pick first available
  4. translate       source format → provider target format (vibe-router-translate)
  5. execute         provider transport (HTTP, streaming body)
     ├─ success      stream SSE back, translate chunks, record usage
     ├─ retryable    (per retry policy) retry same candidate
     ├─ fallback-eligible  record failure in vibe-router-health, goto 3
     └─ hard error   return OpenAI-shaped error to client
  6. finish          emit usage, release rate-limit token
```

The candidate list is materialised **before** execution. Failover is then a loop
over an already-decided list, which keeps the hot path free of policy lookups.

Streaming chat attempts are held uncommitted behind a pre-first-content
commit gate in the transport: envelope chunks (role/ping/usage-only, bounded
count/bytes) buffer until the first usable converted chunk, so an upstream
`200` that then errors, ends empty, or stalls before content returns as an
ordinary attempt failure (error payload classified by derived status, e.g.
`overloaded_error` = 529) and the walk retries/fails over before any byte
reaches the client; health is booked once, by the driver's classifier
verdict, never also by the stream pump. Side operations, cache replays, and
pre-warms are not gated. Streaming response headers therefore normally wait
for first content (bounded by the first-chunk/stall timeouts and the request
budget), so a terminal failure is a real HTTP status with an error envelope. The opt-in
`strategy.stream_early_commit_ms` grace changes only that timing: routing that
outlives the grace commits the response to `200` SSE with an immediate
keep-alive and 15s heartbeats while failover continues; a terminal failure
after commit can then only be an in-stream error frame (OpenAI
`data: {"error": {...}}` with no `[DONE]`; Anthropic `error` event +
`message_stop`), telemetry headers are omitted (unknown at commit), the usage
row keeps the real terminal status and error code, and a client disconnect
during the grace or during committed silence cancels routing and books
`499`. Absent the setting, behaviour is byte-identical to the uncommitted
path. The pump's terminal verdict also tracks terminal evidence
(`[DONE]`/finish_reason, `message_stop`/`message_delta` stop_reason,
`finishReason`, `done: true`): content then EOF with none is a
`StreamEvent::Truncated` failure, and no surface synthesizes a clean
end for it (error frame instead; usage row 502/`stream_truncated`;
never cacheable).

When every candidate is blocked (cooldown / rate-limit window), routing
waits for the earliest reopen only up to `strategy.max_blocked_wait_ms`
(default 2s, 0 = never wait) and inside the request budget; beyond the cap
it fails fast with the terminal 429/503 + `Retry-After` instead of sleeping
inside the request for a whole cooldown, which queued every request behind
the block under load.

Per-member retry budget (`strategy.max_member_elapsed_ms`
defaults to 30000 since wave 96 batch A, `0` disables it;
`strategy.max_member_attempts` stays opt-in):
`strategy.max_member_elapsed_ms` bounds one member's attempt (sends plus
same-candidate retry sleeps) by `min(global deadline, attempt start + cap)`,
passed to the transport as the request deadline and used for the
retry-delay overrun check — only while an untried candidate remains behind
the member, so the sole/last member keeps the full global budget and the
cap can only hasten failover, never manufacture a terminal timeout.
`strategy.max_member_attempts` (validated `1..=strategy.max_attempts`)
caps contacted sends to one member, first send included, as an extra
condition in the retry gate. A member bound that ends an attempt is named
honestly in the route explanation (`member_budget_exhausted: true`,
additive, serialized only when true). Independently of the bounds, a
same-candidate retry never fires before the upstream's stated
`Retry-After`: the effective delay is `max(configured, stated)`; with an
untried alternative behind the member a stated wait longer than the
configured delay fails over immediately instead of sleeping, the
sole/last member sleeps the stated wait, and a wait past the remaining
(member, when capped) budget ends the attempt.

Cache-aware session affinity (`[strategy.affinity]`, opt-in, default
off) pins a session to the concrete model that last served it so the
provider-side prompt cache stays warm. The server derives the session
identity after Caveman/RTK/guardrails — `x-vibe-session` header, else
`prompt_cache_key`, else a fingerprint of the stable prompt prefix
(leading system/developer text + tools + first user message,
`cache_control` stripped, ≥1024 canonical bytes) — hashes it with a
truncated hash of the presenting client key's material
(never its slot index, so pins survive key reordering and
a slot's next occupant inherits nothing; open-auth shares
one namespace), the stated user, and the requested
model/combo as salt/scope,
and passes only the truncated hash to the driver as the internal
`_vibe_affinity` marker (stripped before any upstream send, like
`_vibe_retry`; client-supplied markers are neutralized at ingress).
The pin store (`vibe-router-routing::AffinityStore`) is in-memory,
TTL- and capacity-bound with LRU eviction, shared across config
reloads (capacity resizes live), and reports aggregate counters only.
The driver promotes the pin after the capability filter, the
daily-budget gate, and latency ordering, only within its capability
tier; `auto/cheap`/`auto/tiered` are exempt and a judge retry turns
affinity off. A merely-blocked pin (cooldown, budget, capability)
fails over immediately and is kept (its TTL refreshes, like
a pinned serve's, only up to a total-age cap of 4× the TTL,
after which the session re-probes); a contacted failure
re-pins; no pin is written on client error or total
failure. The `x-vibe-affinity: on` header cannot enable an
operator-off affinity unless
`strategy.affinity.allow_header_override` is set. Affinity-active
multi-member combo requests skip the combo prompt cache, and the
outcome (`hit|promoted|failed|miss|blocked`) rides the response headers and
the route explanation.

Response healing (`[response_healing]`, opt-in, default
off, wave 70 batch B) is the egress counterpart of the
ingress transforms: bounded, syntax-only repair of JSON
text in `vibe-router-translate::healing` (pure, closed
repair list — one fence strip, one balanced-value prose
extract, trailing-comma removal, raw-control escaping in
strings, missing-closer append gated on a non-truncation
finish and a finished final token). Resolution precedence
is header (`x-vibe-response-healing`, every surface) >
body `plugins` (chat/Anthropic/Responses honoured;
count_tokens and side surfaces parse it loud and strip
it inert, a multipart `plugins` part is a loud 400 —
consumed and stripped at ingress before the cache key
and any upstream send on every surface, never forwarded
verbatim; unknown ids and entry keys beside `id` are a
loud local 400) > config (hot-reloadable
atomic in `AppState`, cumulative counters beside it).
Healing is non-streaming only (stream combination is a
loud 400 naming the stating surface) and bypasses the
prompt cache get and put like a pre-warm. It applies to
the canonical egress body after finish-reason
normalization and before cost injection / surface
conversion, so Anthropic `tool_use.input` and Responses
`function_call.arguments` derive from the same healed
canonical arguments; eligible slots are JSON-requested
message string content and tool-argument strings only.
Acceptance requires the repaired text to parse (top-level
object for `json_object` / tool arguments); anything else
passes verbatim and valid JSON passes byte-identical, so
healing can never fabricate completeness or fail a
request. Transparency is the `x-vibe-response-healed`
(+ `-kinds`) headers and the `response_healing` status
counters; accounting and logging carry counts/kinds only,
never content.

On the client edge, request-body collection (the three strict-JSON
extractors, 32 MiB limit) runs under `server.body_read_timeout_ms`
(default 60s, hot-reloadable, no off switch): a trickling or unfinished
body answers `408` in the surface envelope instead of holding the
connection indefinitely. The deadline covers collection only, never
response streaming. An outermost panic guard likewise turns a handler
panic into a `500` surface envelope (`internal_error`, payload logged
server-side only) instead of a dropped connection; a panic inside an
already-committed streaming body still aborts that stream, since no
envelope is possible after the `200` head.

The concurrent inference count is bounded the same way, by
`server.max_concurrent_requests` (absent = hardware-profile default:
VPS 32, Portable 128, Workstation 256, the `cache.max_memory_mb`
pattern; explicit values honored, `0` rejected, no off switch).
Per-request resources were already capped, but the count was not:
measured ~84 KB RSS + 2 FDs per sleeping request and ~5.9 MB per
1 MiB-body request, retained after disconnect — 1,000 concurrent
100 KB requests ≈ 700 MB + 2,000 FDs, reachable by legitimate
parallel-agent load. A permit is taken after auth and before the
body extractor (rejected bodies are never read; saturation never
masks a 401), held until the response stream ends (moved into the
relay/outcome task, including the early-commit path; cache hits
release at return), and excess requests are rejected — never
queued — with `503` (`overloaded` / Anthropic `overloaded_error`,
distinct from a 429 quota window) + `Retry-After: 1`. Dashboard,
models, and admin routes are exempt. The gate resizes on config
reload: held permits are never revoked, a shrink admits nothing
new until in-flight drains below the new limit, and growing
back cannot admit while held still exceeds the grown limit.
`GET /api/status` reports
`concurrency.{limit,in_flight,rejected_total}`.

The same gate carries a second, byte-weighted dimension,
`server.max_concurrent_body_mb` (absent = hardware-profile
default: VPS 64, Portable 256, Workstation 512 MiB; explicit
values honored, `0` rejected, no off switch): a budget over
the summed declared request-body sizes of in-flight inference
requests. The count cap alone admitted count x the 32 MiB
body limit — 32 x 32 MiB = 1 GiB of bodies on the VPS profile,
before JSON-parse expansion. Each permit is charged its
request's `Content-Length` (rounded up to 64 KiB units,
capped at the 32 MiB body limit; no usable length — chunked
transfer — is charged the full 32 MiB body limit, since a
chunked body may be max-size) in the same extractor, before
the body is read; once collected, an unknown-length charge
settles to the actual body length (collection ran under the
full charge), so small chunked bodies stay count-bound for
the upstream wait exactly like declared-length ones. The
charge is held and released with
the permit: completion, error return, stream end, and client
disconnect all drop it. Small requests stay count-bound
exactly as before — the profile budgets hold the full profile
request count at a 2 MiB average body — while many large
bodies are bounded by bytes (two max-size bodies at once on
VPS, not 32). A lone request is always admitted to an empty
byte gate, even one larger than the whole budget, so a single
max-size body never starves; it is only rejected, retryably,
while other charges are held. Byte saturation answers the
same `503` (`overloaded` / `overloaded_error`) +
`Retry-After: 1` as count saturation and counts into the same
`concurrency.rejected_total`; the byte dimension itself is
not on the wire. The budget resizes on config reload like
the count cap: shrinking never revokes held charges and
converges as in-flight requests drain. Admission is one
predicate under one mutex (`in_flight < limit && (held == 0
|| held + weight <= budget)`), which replaced the earlier
semaphore + shrink-debt emulation of the count-only case.

Fairness between client keys is the same mechanism one level
in: `[limits.per_api_key]` gives every configured inference
key its own slot — a `ConcurrencyGate` (count and/or byte
caps, lone-request rule included) plus an exact fixed-window
RPM counter (100% margin; an operator fairness policy, not an
upstream quota). Identity is the first matching configured
key, found by constant-time comparison against every key with
no early exit (duplicate keys share one slot); slots are
bounded by the key count, never keyed by presented strings,
so probing cannot mint state. The gate rides inside the auth
pair, so identity index and slot vector always come from one
config generation across a hot reload; resizing reuses
surviving slots, preserving held permits and the RPM window
(`set_limit`, never a refund), and the aggregate rejection
counter carries over. Acquisition order in the permit
extractor is per-key concurrency → global gate → per-key RPM,
so a concurrency rejection never burns RPM budget, while RPM
itself is booked at the extractor and therefore counts cache
hits (client request rate, not upstream spend). Rejections
are distinct from the global verdicts — `503`
`client_concurrency_limit` (Anthropic `overloaded_error`) and
`429` `client_rate_limit_exceeded` (Anthropic
`rate_limit_error`) — because other keys still serve.
`GET /api/status` reports the caps plus aggregate
`rejected_total` only. No per-key spend cap exists: keys are
anonymous slots, and spend attribution is deferred until
there is a named-client identity model.

Accepted connections are bounded one layer below that, by
`server.max_connections` (absent = hardware-profile default:
VPS 128, Portable 256, Workstation 512, the same pattern;
explicit values honored, `0` rejected, no off switch). The
request gate cannot see pre-header connections — they sit
pre-auth and pre-request, held only by hyper's 30s
header-read timeout (the hand-rolled accept loop sets
hyper's timer so that timeout actually fires; axum's serve
never did, and hyper-util's `auto` builder would park
pre-first-byte connections in its unbounded HTTP/2-preface
sniff, so the loop drives hyper's http1 builder directly).
The timeout bounds each such connection's lifetime, not
their count: measured ~13 KiB RSS + 1 FD per idle/pre-header
connection, 3,000 held at once without resistance, and at a
1024 soft FD limit ~1,014 of them (a sustained ~34/s
refresh) exhaust the process — legitimate clients hang in
the accept backlog, accept errors back off 1s at a time, and
no FD remains for upstream connections. The accept loop
therefore takes a permit from a second gate of the same
resizable reject-don't-queue kind before spawning each
connection task, held until the connection closes; excess
connections are accepted and closed immediately (counted,
trace-logged, never left queueing in the backlog), with no
backoff — accept succeeded, and sleeping would only delay
legitimate connections behind a flood. Defaults sit above
the profile request caps (4x on VPS, where the fixed
dashboard/admin/pooled-idle overhead does not shrink; 2x
elsewhere) so saturated inference plus dashboard, models,
admin, and pooled idle keep-alive connections fit, while
the worst case — connection cap + one upstream connection
per in-flight request + baseline FDs (~170/394/778) — stays
under a 1024 soft limit on every profile, including Auto
resolving to Workstation on a small VPS. An effective
connection cap at or below the effective request cap warns
at startup/reload (saturated inference would starve the
dashboard). The gate resizes on config reload like the
request gate, graceful drain and the EMFILE accept backoff
are unchanged, and `GET /api/status` reports
`connections.{limit,open,rejected_total}`.

### Failover, retry, and rate limits — separated

Three distinct layers, because conflating them is what makes 9Router's cooldown
behaviour hard to reason about:

| Layer | Question it answers | Owns |
|---|---|---|
| **Retry** | "Should I try *this* candidate again?" | attempt count, backoff, per-status rules |
| **Failover** | "Should I try the *next* candidate?" | ordered list, error classification |
| **Health** | "Should this candidate even be considered?" | cooldown expiry, rate-limit window, probe results |

Error classification is an ordered rule table in config (adopting 9Router's best
idea, implemented originally):

```toml
[[error_rules]]
match = { Text = "rate limit" }     # substring, case-insensitive
fallback = true
backoff = true                      # exponential

[[error_rules]]
match = { Status = 503 }
fallback = true
cooldown_ms = 5000

[[error_rules]]
match = { Status = 400 }
fallback = false                    # client's fault; don't punish the provider
```

Evaluated top to bottom, first match wins, text rules before status rules.
The same classifier judges an error wherever it lands: pre-stream, at the
commit gate, and as a typed in-stream error after first content (status,
message text, and stated wait all carried into the verdict), so cooldown,
backoff escalation, and custom rules are identical pre/post content. A stated
`Retry-After` floors a fallback verdict's health cooldown (capped at
`limits.cooldown.max_ms`); it never under-cools below the rule and never
converts a non-fallback verdict. Key marks mirror the rotation loop in both
places: only 401/403 retire a key and only 429 cools one.
Unclassified 4xx (except the account-scoped 401/402/403/429, which keep their
configured rules / fallback verdict, and the candidate-scoped
404/405/408/410/413/415/421/424/426/451, which fail over) does **not** fall
back — a request-scoped error says nothing about the provider.

### Provider abstraction

```rust
// lives in vibe-router-core so neither side has to depend on the other
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> ProviderKind;              // chat | embedding | ...
    fn display_name(&self) -> &str;
    fn transport(&self) -> &Transport;           // base url, format, quirks
    fn auth(&self) -> &Auth;                     // key pool + scheme
    fn models(&self) -> &[ModelSpec];            // declared models
    fn find_model(&self, id: &str) -> Option<Model> { /* default */ }
}
```

Built-in providers are instances built from **config records**, not code:

```toml
[[providers]]
id = "openrouter"
base_url = "https://openrouter.ai/api/v1/chat/completions"
format = "openai"
auth = { scheme = "Bearer", secret = "env:OPENROUTER_KEY" }
[[providers.models]]
id = "anthropic/claude-sonnet-4"
context = 200_000
```

A provider that needs real custom behaviour (a non-standard protocol, a special
auth dance) becomes a small crate that implements `Provider` and registers
itself. That is the escape hatch — used rarely, since ~90% of the long tail is
"OpenAI-shaped HTTP with a different base URL and header."

### Model reasoning capability (effort levels)

A model may declare which explicit `reasoning_effort` values it accepts, as
`ModelSpec::effort_levels`. The ladder is fixed —
`minimal < low < medium < high < xhigh` (`vibe-router-core::EFFORT_LADDER`) —
and the field has three states:

| Value | Meaning | Router behaviour |
|---|---|---|
| absent (`None`) | unknown | `reasoning_effort` passes through untouched |
| `[]` | known to accept none | the field is stripped before forwarding |
| `["low", …]` | supported subset | advertised on `GET /v1/models`; requests are clamped to the highest supported level at or below the requested one, or stripped when none qualifies (never upgraded) |

Declarations come from two sources with a strict precedence: **the config
file wins**. A `[[providers.models]] effort_levels` entry in
`vibe-router.toml` is validated at load (an unknown level name is a config
error); the remote catalog may carry the same field on its models, where
unknown names are instead dropped fail-closed during ingest. Registry
overlays never replace a config-declared model, so the config value is the
effective one whenever both exist; the catalog value fills in models the
config does not declare.

`GET /v1/models` advertises the result additively: model entries gain
`effort_levels` when known (**absent when unknown** — unlike the
stated-metadata fields below, which are always present and `null` when
unknown), and combo entries gain `models` (their ordered
member ids) so a client such as Vibe Assembly can intersect member ladders
for a combo. Coercion itself is a pure function in `vibe-router-translate`
(`coerce_reasoning_effort`), applied by the HTTP transport against the
concrete target model of each attempt — including a combo's selected
member — so an upstream never receives a level it is known to reject.
Coercion covers every effort spelling in the body (flat
`reasoning_effort`, nested `reasoning.effort`, the verbatim
Anthropic thinking/output config, Ollama `think`), because each
converter reads a different one and the OpenAI identity forwards
them all; a strip signals in `x-vibe-dropped-fields`. Native
conversion of an explicit effort is generation-aware where the
wire format is: Gemini 3+ takes `thinkingLevel` (no disable, no
xhigh on 3.x), Gemini 2.5 a capped `thinkingBudget` (Pro cannot
disable), Anthropic a thinking budget (unknown levels reject
loudly; effort skipped for a temperature conflict or a cramped
`max_tokens` signals as dropped), Ollama `think` as boolean or
level string.

### Model-intelligence advertising

The same endpoint states what the router knows about each model, so
clients do not have to guess quality/capability from an id. Every field
below is present on every entry and `null` when unknown — never a
guessed value:

| Field | Source / semantics |
|---|---|
| `context_length`, `max_output` | Config/catalog/storage declaration. Combo = minimum over members, only when all members are known. |
| `supports_tools` | Stated tri-state (config/catalog/storage/discovery). Combo = true only when all members support tools, false when any is known not to. |
| `supports_vision` | Stated tri-state, same discipline as `supports_tools`. Only an explicit `false` is evidence of absence; the capability filter skips stated-incapable candidates for tool/image requests and never skips an unknown (with a safety valve: filtering that would empty the chain keeps the original list). |
| `free` | Explicit free/keyless statement, or derived from a known price (both sides zero). A `:free` id suffix alone is not a pricing claim. Combo = true only when all members are known-free, false when any is known-paid. |
| `price_micros {prompt, completion}` | Per million tokens. Explicitly persisted rate wins, then catalog/config/storage declaration. Embedded default rates are cost-estimation fallbacks and are never advertised. Combo = the shared price only when all members agree. Catalog ingestion is tolerant: a bare `price_micros: 0` is a stated zero price; a bare positive total has no prompt/completion split and is treated as unknown rather than inventing one; malformed prices degrade to unknown and never skip the entry. |
| `latency_p50_ms`, `success_rate`, `samples`, `success_samples`, `ttft_p50_ms`, `ttft_samples`, `throughput_p50_tps_milli`, `throughput_samples` | Measured over the trailing 24h of recorded usage (final outcomes; p50 over successes, `success_samples` is the count behind it — latency evidence floors count successes, not total samples). Cache hits and daily-budget-exceeded rows are excluded — neither contacted the model, so neither is upstream evidence. Combo/alias aggregates describe requests addressed to that id. When the router has no measured samples, catalog-stated figures (`latency_p50_ms` or probe `latency_ms`, `success_rate`, `samples` from any feed shape) are advertised in the first three fields instead; measured wins whole-block, never merged field-by-field, and `success_samples` stays null for stated figures (never derived from a stated rate). The TTFT/throughput fields are measured-only (wave 63 batch B: first content-bearing streamed chunk; reported-token decode rate with the 16-token/500 ms floors), null for stated figures and whenever no qualifying sample exists. Stated combo aggregates use guarantee semantics: slowest member latency, weakest member success rate and sample count, all members known. All null with neither measured nor stated figures. |
| `rpm_used`, `rpm_limit`, `rpm_reset_after_ms`, `observed_limit` | Live health state on the client surface. `rpm_limit` null = no configured limit; `rpm_reset_after_ms` = ms until the RPM window resets, null when no finite limit's window is running; combo entries are null because member quotas are separate. |

Catalog overlays fill only fields a declared model left unknown; a
stated config/runtime value always wins. Runtime model declarations
persist the same metadata (including `effort_levels`) through storage,
with older stored payloads reading back as unknown.

### Role assignment ranking

`GET /v1/assignment` keeps its response shape, plus an additive per-role `readiness` evidence object (observed success/error ages and retry-after from this process's real traffic; `never_observed` = no success observed by this process, never probed). Configured roles
(`[roles]`) always win. For an unconfigured role, candidates are
ranked from the same stated metadata plus measured aggregates and
live health — boss/debug by tier then score then success rate, code
with stated tool support first, chat preferring standard tier then
lowest measured speed p50 — a proven TTFT p50 (at least 5 TTFT
samples, wave 64 batch B) ranks ahead of every total-duration
p50, which ranks ahead of unknown, mirroring `auto/fast` — with ready candidates preferred within a rank
class. The old name heuristic remains only as the final tiebreak,
and a setup with no usable metadata falls back to it entirely, so
metadata-free deployments behave exactly as before.

Measured evidence has a sample floor: an aggregate with fewer than
5 samples is treated as unknown in ranking, and latency evidence
needs 5 *success* samples (the p50 is computed over successes, so
four failures plus one fast success is not a fast model) — the same
floor the latency ordering uses. A single lucky success cannot
outrank a flagship and a single failure cannot activate ranking on
its own. An assignment read also feeds its aggregates to the
registry's measured-stats ordering, like a models listing does.
Roles are ranked independently with no exclusion — boss and debug
use identical keys and normally pick the same model, and other
roles can collide too. That is known and parked as a product
decision (de-duplicating would force a weaker pick for one role),
not a bug to fix silently. A combo's `context_window` is the
minimum over members with a known context; boss/code fall back to
documented numeric defaults (131072 / 65536) when no context is
known, because the contract's `context_window` is numeric — and each
role carries `context_window_defaulted` so a consumer can tell a
fallback default from a stated window.

### Web UI

A single static HTML/CSS/JS bundle embedded with `rust-embed`, served from the
same port. It shows: endpoint + key, provider status, model list, combo
editor, usage log, costs (with Avg TTFT / Avg Decode Speed
cards on Status and Costs, wave 64 batch B: all-history means
with the sample count always shown, `n/a` and 0 samples when
unknown, English/Persian; per-model 24h TTFT/decode in the
model list and per-request TTFT in the usage log; and a daily
usage trend, wave 65 batch B: last-30-UTC-day recorded-request
bars from `GET /api/usage/daily`, today hatched as partial,
exact per-day numbers in bar tooltips, honest empty state),
quota/health cards, a Free Tiers tab
(catalog-stated limits only), a Connect tab (per-tool connection snippets,
the same renderer as `vibe-router env`), and an API playground — in English
and Persian, with RTL layout for Persian (numbers/ids stay LTR). No build step, no
framework, no Node. The admin API it calls is a small JSON surface under
`/api/*` — deliberately **not versioned** (only the client-compat surface
is `/v1/*`). Admin auth is `server.admin_keys` / `server.admin_key_env`
when configured, else the inference keys; with no keys of either kind the
server is in open mode (no auth — a loopback/trusted-network trust zone
only). A distinct admin key is also accepted on the read-only
`GET /v1/models` and `GET /v1/assignment`, but playground chat still
requires an inference key. `GET /api/assignment` serves the same
assignment payload as `GET /v1/assignment` on the admin surface (admin
auth, admin error envelope). Telemetry response headers
(`x-vibe-router-cost-micros` / `-latency-ms` / `-cache` / `-provider`)
are each duplicated under a short `x-vr-*` alias with the same value.
Routed responses also carry `x-vibe-router-failovers` and, when a
candidate (or the cache) actually served, `x-vibe-router-served-model`,
each with its `x-vr-*` alias; both are absent on early-committed
streams (headers precede the routing outcome) and pre-routing
rejections, and served-model is absent on routed errors. Successes served by a
native-format candidate also carry `x-vibe-dropped-fields` when
translation dropped top-level client fields it cannot express
(names only, capped/sanitized in the translate crate; absent on
early-committed streams, cache hits, and routed errors).
Tool-call finish-reason normalization (wave 57 batch B,
`vibe-router-translate::finish`): a complete tool call (id and
name seen, or a named legacy `function_call`) ending under a
`stop`/`end_turn` terminal label is promoted to the tool-call
label on every egress surface — OpenAI chat (JSON in the
handlers before the cache put, streaming in the SSE relay so
recorded frames are normalized, stream-cache replay
re-normalizes pre-existing recordings), Anthropic
(`stop_reason: "tool_use"`), Responses (completed
function-call items; an `error` finish fails the response),
and Anthropic/Gemini/Ollama upstream translation. Only the
label moves; `length`/`content_filter`/`error` always win and
a nameless call never promotes. Non-streaming successes and
cache hits signal promotion with
`x-vibe-finish-reason-normalized: tool_calls`; live streams
log it and flag the stream outcome (headers precede the
terminal chunk). The converse lock (waves 59–61): a
non-allowlisted terminal label mapped to
`stop`/`end_turn`/`incomplete` (Gemini `OTHER`, Ollama
`load`, unknown Anthropic stop reason) beside a complete
call is never re-promoted — the lock holds through
Anthropic/Responses converters (JSON and stream, marker
never emitted) and the cache, whose entries carry the
locked choice identities (explicit `index`, else chunk
position) as metadata reapplied on hit/replay, so
interleaved choices at array position 0 neither suppress
each other nor let a locked choice promote from a new
position, and such a turn is never callable live,
cached, streamed, or replayed.
Terminal-error selection ranks explicit upstream refusals above
generic/empty/local fallbacks (429 > 401/403 > 402 > 504/408 >
candidate-scoped 4xx > generic) and preserves an upstream-stated
`Retry-After` unclamped by the health-cooldown ceiling. The driver
fills a `RouteExplanation` sink progressively on every return path
(early returns included): combo, chain length, served candidate,
`fell_back_past` (semantics unchanged), failover transitions, and a
capped chronological attempt trail of outcome codes / statuses /
counts only — never a detail string, URL, or credential. The server
serializes it as byte-capped `{"v":1,...}` JSON into the nullable
`usage.route_explanation` column (schema v4 additive migration,
usage table only; the rollup never carries trails), books the real
failover count on failed rows, and returns it sanitized to known
fields as `route` (plus `error_code` / `cached`) on
`GET /api/usage/recent`; the dashboard renders a failovers badge and
expandable trail with `textContent` only.
Request-id correlation (wave 60 batch B,
`crates/vibe-router-server/src/request_id.rs`): a middleware
inside CORS and outside the panic guard and host guard mints
`vr_` + 32 lowercase hex chars at ingress for the twelve
inference paths (exact match; `/v1/models` and
`/v1/assignment` mint nothing, a CORS preflight mints
nothing), strips any inbound `x-request-id` /
`x-vibe-request-id` so a client-minted value is never
adopted or forwarded, inserts the id as a request
extension, and stamps both response headers on whatever
comes back — handler, extractor/guard rejection, 405, or
panic 500. Generation is zero-dependency: SHA-256 over a
per-process seed (OS randomness where available, process
start, pid) and an atomic counter, truncated to 128 bits.
Handlers read the extension (`InferenceRequestId`) and
thread the id through every booking path — `record_for`,
cache hits, the stream cost resolver, early-committed
streams, side routes, and the disconnect booking — into
the nullable `usage.request_id` column (schema v7 additive
migration plus a partial index; pre-v7 rows read `null`,
the rollup never carries ids; storage refuses a malformed
value at the boundary). The id never enters the
prompt-cache key and is never sent upstream.
`count_tokens` is header-only (no row). Lookup is
`request_id` on `GET /api/usage/recent` rows, an
exact-match `?request_id=` filter there (malformed or
duplicate parameters are loud `400`s), the appended
`request_id` export column (CSV/JSONL), and the dashboard
Recent log's id line with copy affordance (fa/en); both
header spellings are in the CORS expose list.
W3C trace-context propagation (wave 71 batch B,
`crates/vibe-router-core/src/trace_context.rs`): the same
ingress middleware, on the same twelve inference paths,
strictly validates a single inbound `traceparent` (lowercase
hex only, nonzero trace/parent ids, version `ff` forbidden,
v00 exactly 55 chars, future versions tolerated with extra
fields ignored and normalized to `00` outbound, sampled bit
forwarded faithfully, reserved flag bits cleared). Any
failure ignores the header entirely, never a `400`; a
`baggage` header is stripped at ingress and never forwarded
or stored (deliberate non-goal: it routinely carries
user/session identifiers), and a `tracestate` forwards
verbatim only as a single value of at most 1024
visible-ASCII/tab characters, dropped alone when bad, never
stored or echoed. A valid trace derives one gateway span id
per client request (first 8 bytes of SHA-256 over a domain
string and the minted request id, nonzero-checked) and is
inserted as a request extension while the raw inbound headers
are stripped; the middleware stamps `x-vibe-trace-id` and
`traceparent: 00-<trace-id>-<gateway-span>-<01|00>` on every
inference outcome, overwriting handler/upstream values, and
removes both when no valid trace was presented (a trace id is
never fabricated; CORS preflights and non-inference paths are
untouched). Handlers thread the `TraceContext` explicitly
through the routing driver (`route_operation_traced` /
`count_tokens_traced`; the untraced wrappers pass `None`) into
`UpstreamRequest.traceparent`/`tracestate` beside
`anthropic_beta`, never into the body, prompt-cache key, or
prompt log; `build_request` sets both headers on every
attempt and wire format (OpenAI/Anthropic/Gemini/Ollama,
multipart included), so key rotation, same-candidate retry,
and failover all present the same gateway parent, proxy/relay
hops carry them as ordinary headers, a provider-configured
static header wins per header, and a header the transport
rejects is dropped without failing the request. The trace id
is booked beside `request_id` on success, cache-hit,
routed-error, and 499 disconnect rows into the nullable
`usage.trace_id` column (schema v9 additive migration plus a
partial index; pre-v9 and untraced rows read `null`, storage
refuses a malformed value at the boundary; `count_tokens`
books no row) and surfaced as `trace_id` on
`GET /api/usage/recent` rows, an exact-match `?trace_id=`
filter there (malformed, duplicate, or combined with
`request_id` are loud `400`s, well-formed unknown is empty),
the appended `trace_id` export column, and the dashboard
Recent log's trace line with copy affordance (fa/en);
`traceparent`/`tracestate` join the CORS allow list and
`x-vibe-trace-id`/`traceparent` the expose list.
`[trace_context] enabled` defaults on (the client explicitly
sent a standard propagation header), is hot-reloadable, and
when off the three headers are stripped at ingress unread
with nothing forwarded, echoed, or stored; `/api/status`
reports `trace_context.{enabled,valid,invalid}` cumulative
counters and no Prometheus metric ever carries a trace-id
label. The trace id never influences auth, rate limiting,
affinity, or routing. Honestly scoped: this propagates trace
context and records the trace id; it does not create, store,
or export spans, the gateway span id is a hop identity, and
no span appears in any backend until OpenTelemetry export
exists.
Client deadline header (wave 72 batch B,
`crates/vibe-router-core/src/client_deadline.rs`): the same
ingress middleware, on the same twelve inference paths,
parses a single `x-vibe-deadline-ms` value (positive integer
milliseconds, digits only; zero/negative/non-integer and
duplicate/multiple values resolve to a loud surface `400`
answered by the handler from the extension, auth/body
precedence unchanged, zero upstream contact, no echo) and
resolves it once against the ingress router snapshot:
`effective = min(strategy.request_budget_ms, header)`,
tighten-only, a larger value clamping rather than
rejecting. The raw header is stripped at ingress (never
forwarded, never in the prompt-cache key — deadline and
no-deadline requests share entries and a hit inside any
deadline serves), the typed `ClientDeadline` rides a
request extension, and handlers thread it explicitly
through `route_operation_traced` / `count_tokens_traced`
(never through the body; no body-field spelling exists).
The driver applies the effective bound verbatim as the
walk's wall-clock budget — same origin and scope as the
operator budget: attempts, retry sleeps, blocked-candidate
waits, and per-member caps composing by `min()` — so the
echo, the counters, and the bound routing used all
describe the ingress snapshot even if a reload lands
mid-request. It never kills an opened stream
(`stream_total_timeout_ms` stays operator-only) and caps
waiting, not spend: an attempt contacted before the
deadline may still bill upstream. The middleware stamps
`x-vibe-deadline-ms: <effective>` on every inference
outcome (success, stream, early-commit, cache hit, routed
error, pre-routing rejection, wrong method), overwriting
handler/upstream values, and removes it when the header
was absent or rejected; the echo is the effective cap, not
remaining time. The header joins the CORS allow list and
the echo the expose list; preflights and non-inference
paths are untouched. Terminal fidelity is unchanged: a
better upstream verdict still wins, and only when the
client bound was binding and no better error exists does
the terminal detail name the client deadline in the
existing request-budget-exhaustion shape, with the
existing `not_tried_deadline` trail for the remainder. The
route explanation gains additive `deadline_source`
(`client`/`operator`) and `deadline_ms`, present only when
the client set the header, plus `deadline_exhausted: true`
only when the client bound ended the walk (kept through
the usage-recent pick-list); the exhausted counter is
booked exactly once, by the handler on direct paths and by
the early-commit route task on race paths. A native
`count_tokens` forward is bounded by the same effective
deadline and a cut count falls back to the local estimate
like any native-count failure. `strategy.allow_client_deadline`
defaults on (tightening only), is hot-reloadable, and when
off a presented header is a loud `400` naming the switch;
`/api/status` reports
`deadline.{allow_client,client_set_total,client_clamped_total,client_deadline_exhausted_total}`
cumulative counters (accepted headers counted once at
ingress; rejected ones count nothing), rendered as a
dashboard status strip (fa/en).
Gateway-own rate-limit headers (wave 73 batch B): when
`limits.per_api_key.requests_per_minute` is configured, the
permit extractor records the presenting key's exact
fixed-window snapshot (limit, remaining, reset phase) into
a `RateLimitReport` cell the ingress middleware inserted,
after booking on success, as-is on a pre-booking
concurrency rejection, `remaining` 0 on the RPM `429`
itself; the middleware stamps it on whatever returns —
success, stream, early-commit, cache hit, routed error,
permit rejection — in the surface spelling
(`x-ratelimit-limit-requests` / `-remaining-requests` /
`-reset-requests` as a ceil-seconds duration on the OpenAI
surfaces, `anthropic-ratelimit-requests-limit` /
`-remaining` / `-reset` as an RFC 3339 instant on
`/v1/messages` and `count_tokens`), CORS-exposed both
ways. No snapshot (unauthenticated, open mode, cap
unconfigured, wrong method, preflight) stamps nothing,
and every rate-limit name in either spelling — requests,
tokens, generic trio, Anthropic input/output token names
— is stripped or overwritten on every inference outcome,
so a client never reads a relayed upstream quota (shared
with other clients, and under failover possibly a model
the next request never touches) or a token figure this
gateway does not cap as its own cap. There are no token
headers: no per-key TPM cap exists to report. The reset
header rides only while a window is running, `remaining`
is the state at response-header time (concurrent requests
on the same key may consume more), and the fixed window
refills in full at the reset.
Client-stated request tags (wave 74 batch B,
`crates/vibe-router-core/src/request_tags.rs`): the same
ingress middleware reads `x-vibe-tags` and its migration
alias `x-litellm-tags` on the twelve inference paths
(comma-separated, at most 8 tags of 1-64 characters from
`[A-Za-z0-9._:/=-]`, deduplicated to a canonical sorted
set; both spellings present must agree exactly), strips
both headers from the head so header tags are never
forwarded and never enter the prompt-cache key, and
inserts an `InferenceTags` extension carrying the header
verdict, the ingress snapshot of
`usage.record_request_tags`, and a `TagsReport` echo cell
pre-filled for valid header tags. Handlers resolve header
over body `metadata.tags` (JSON surfaces; read-only
extraction, the body forwarded exactly as it arrived, so
body tags reach the upstream inside `metadata`, and
`metadata` is already a non-shaping cache-key field)
before any cache lookup or upstream contact; malformed
tags, a differing alias pair, or tags while recording is
off are a loud surface `400` with zero upstream contact
and the report cleared, so a rejected set never echoes.
The canonical set threads explicitly beside the trace id
to every usage row (cache hit, routed error, stream
terminal, early-commit, 499 disconnect) and the middleware
stamps `x-vibe-router-tags` from the report cell on every
inference outcome that carried valid tags, overwriting
handler/upstream values and removing the name when
untagged or rejected; a body-tagged request rejected
before the handler could validate the body (auth, wrong
method) echoes nothing, and the tagged counter books
authenticated outcomes only. Storage schema v10 adds
nullable `usage.tags` (canonical JSON array) plus the
`usage_tag(usage_id, tag)` side table indexed on `tag`;
the storage crate re-validates the set at its boundary
(a malformed set stores NULL with no side rows), row and
side rows write in one transaction, and retention folding
deletes side rows with their folded rows in the same
transaction. `count_tokens` validates and echoes but books
no row and stores nothing. Read surfaces: `tags`
array-or-null on `GET /api/usage/recent` rows with a
repeatable AND `?tag=` filter over the side table, a
comma-joined `tags` export column under the existing CSV
formula guard, and `breakdown.by_tag` in the cost
breakdown (one compound statement over retained raw rows:
per-tag lines counting a multi-tag row in full under each
tag, an explicit untagged bucket, `cost_is_floor` from
unpriced rows, `retention_truncated` from folded-history
existence; a pre-v10 read-only database counts its raw
rows untagged instead of failing). The dashboard renders
tag chips and a by-tag Costs table with overlap/floor
caveats (fa/en), the CLI costs output gains the by-tag
section, `/api/status` reports
`usage_tags.{enabled,tagged_total}`, and Prometheus gains
only the unlabelled `vibe_router_tagged_requests_total`:
a self-asserted tag value is never a label, never an
identity, and never used for auth, routing, affinity,
rate limiting, budgets, or the cache key. Per-tag budgets
are out of scope.
Admin errors share one envelope: `{"error": {"message", "type", "code"}}`.
Usage aggregates carry the prompt-cache subsets under the same names
everywhere: `cache_read_input_tokens` / `cache_creation_input_tokens`
(subsets of `prompt_tokens`, never additional tokens) appear on
`GET /api/usage/totals`, the `totals` object of `GET /api/status`,
each `GET /api/usage/recent` row, and the `GET /api/costs` metrics
and breakdown lines; the dashboard's Recent Request Log shows them
per request when nonzero.
`GET /api/usage/daily?days=N` (wave 65 batch B, admin guard,
default 30, cap 366, invalid is a loud `400`) is the per-UTC-day
time series behind the Costs trend: zero-filled days, today
`partial`, `succeeded` 200-299 / `failed` >=400 except 499 (the
`totals` classification), tokens as recorded with
`estimated_rows`, priced `cost_micros` plus `unpriced_rows` /
`cost_is_floor`. Storage unions raw rows grouped by UTC day with
the per-day retention rollup, which already stores every summed
field, so the series is exact before and after folding; no
schema change was needed. Totals and the daily series
are 10s TTL single-flight caches (daily keyed by day
count and UTC day): under traffic they can lag recorded
rows by up to the TTL, longer only while storage reads
keep failing and a stale snapshot stands; waiters on an
in-flight scan get that stale snapshot rather than a
500. The flight owns its scan past any caller timeout,
so an abandoned blocking scan is never duplicated.
Model aggregates go further: stale-while-revalidate, so
the assignment read serves the standing snapshot
immediately and only a cold cache waits the bound.
Assignment and models fetch aggregates + proven history
in parallel under one shared 2s cold bound (wave 93):
past it the read degrades honestly
(`evidence_unavailable` / measured fields null) while
the flights land their snapshots for the next poll, and
serve start warms both flights from boot so a restart's
first poll rarely pays the bound. The registry re-lists
after the evidence waits, so catalog metadata landing
mid-wait is reflected in tier/quality. Concurrent
assignment polls share one payload computation (no TTL
serving past the flight), its synchronous segment runs
on the blocking pool, credential verdicts judge in
parallel under one total deadline with expired verdicts
stale-served behind a background refresh, and each
computation logs its phase durations with the
cold/stale/fresh evidence state.

### Prometheus metrics

`GET /api/metrics` (hand-rolled encoder in
`crates/vibe-router-server/src/metrics.rs`, zero new
dependencies) is registered inside the nested `/api` router, so
it inherits admin auth + CSRF middleware and the outer host
guard; there is deliberately no top-level `/metrics`. In open
mode it is as open as the rest of `/api/*` (README carries the
warning next to the scrape example). Two counter lifetimes are
named apart: process counters count since start (auth failures
split per surface — inference/anthropic/readonly/admin, summed
for `/api/status` — cache lookups with stream hits separate,
gate rejections, RTK saved bytes, guardrails, deferred-record
drops), while `vibe_router_recorded_*` counters read persisted
usage only, through `AppState::costs_cached()` (the dashboard
costs TTL cache), with HELP text stating the recorded-rows and
lag caveats. The recorded families include unlabelled
latency/TTFT/decode-throughput sum+count pairs (wave 64
batch C: `recorded_latency_milliseconds_total` over every
recorded row, `recorded_ttft_milliseconds_total` +
`recorded_ttft_samples_total`, `recorded_throughput_milli_tps_total`
+ `recorded_throughput_samples_total`), so `rate(sum)/rate(count)`
is the windowed mean; throughput is a mean of per-request
rates, and zero samples emit 0 + 0 (unknown, never fabricated). A storage failure degrades: process metrics and
gauges render, `vibe_router_usage_metrics_available` is 0, and
the recorded families are omitted rather than zeroed. Gauges
cover build/start, registry counts, cache, gates (including
the byte budget), the daily budget (omitted when unconfigured
or unknown), per-model health, and per-provider circuit/keys.
Labels are fixed vocabularies plus registered identity only:
per-model series are intersected with the registry's concrete
models (client-minted passthrough names, combos, and aliases
never become labels), per-provider series come from the
registry provider list, and role/base_url/keys/proxy/error
text are never labels. Label values and HELP text are escaped
by the encoder; all values are unsigned integers.

### Configuration

- `vibe-router.toml` — providers, models, combos, error rules, auth, ports.
  The CLI serve loop watches the file's stamp (mtime + length + content
  hash) and hot-reloads without dropping in-flight requests; the watcher
  lives in `vibe-router-cli`, not in the config crate.
- Environment variables for secrets and overrides (never write keys into TOML).
- A small state store (SQLite via `rusqlite`) for runtime-authored data:
  providers, combos, aliases, proxies, price rates, usage rows (plus the
  `usage_rollup` fold and the persisted `catalog_snapshot`).
  Health/cooldown state is in-memory only and resets on restart. There
  is no request-log file: usage lives in SQLite, process logs go to
  stderr via tracing (`server.log_dir` is accepted for compatibility,
  ignored, and warned about at validate/serve when explicitly set).
  The serve banner is the stdout surface; log lines never mix into it. Raw usage rows are retention-bounded
  (`storage.usage_retention_days`, default 90, `0` = keep forever):
  the writer folds expired rows into a per-UTC-day `usage_rollup`
  (provider × served model × combo × role) in bounded
  fold-then-delete transactions, so aggregates stay exact while the
  raw table stops growing. Rows younger than 48 hours (the budget
  day and trailing-24h aggregates read raw) and the newest 5,000
  rows are never folded; latency percentiles are exact while no
  folded row contributes and histogram bucket bounds afterwards.
  New databases use incremental auto-vacuum so prunes return pages;
  existing ones keep their mode until an operator runs `VACUUM`.

### Proxy auto-discovery

`server.auto_discover_proxies` defaults **on**: at startup (restart-only;
a hot reload changing it warns and keeps the built value) the server
registers the first set host proxy variable (`HTTPS_PROXY`/`https_proxy`,
then `HTTP_PROXY`/`http_proxy`, then `ALL_PROXY`/`all_proxy`) and probes
the common local VPN ports `127.0.0.1:10808`, `10809`, `7890`, `2080`
(50 ms TCP connect each), registering responders as
`http://127.0.0.1:<port>` entries. Discovered proxies are ordinary
`direct`-tagged pool entries: the transport's sticky selection
(FNV-1a over the provider id / credential identifier, no tag whitelist)
may route upstream traffic through them exactly like configured
proxies. Set it `false` for hermetic tests or locked-down deployments.

---

## Part 3 — Project structure

```
vibe-router/
├── Cargo.toml                      # workspace
├── README.md
├── ARCHITECTURE.md                 # this document
├── vibe-router.toml.example        # the one canonical example (parse-tested)
├── crates/
│   ├── vibe-router-core/           # Provider trait, Model, Combo, Candidate,
│   │                               #   error/status types, format enum,
│   │                               #   canonical model identity, hardware/
│   │                               #   runtime-profile detection.
│   │                               #   Depends on: nothing.
│   ├── vibe-router-config/         # TOML + env parsing, validation, error rules.
│   │                               #   Depends on: vibe-router-core.
│   ├── vibe-router-providers/      # Registry + config-built providers, HTTP
│   │                               #   transport, key pools, proxies, catalog,
│   │                               #   discovery.
│   │                               #   Depends on: core, config, health, translate.
│   ├── vibe-router-translate/      # Wire formats; request/response/SSE converters.
│   │                               #   Depends on: vibe-router-core.
│   ├── vibe-router-health/         # Availability: cooldowns, rate-limit
│   │                               #   windows, backoff, circuit breakers.
│   │                               #   Depends on: vibe-router-core.
│   ├── vibe-router-routing/        # Resolution (alias/combo), selection,
│   │                               #   retry loop, failover driver.
│   │                               #   Depends on: core, health.
│   ├── vibe-router-storage/        # SQLite usage + runtime state (sync Store
│   │                               #   + async backend, one schema).
│   │                               #   Depends on: no workspace crate.
│   ├── vibe-router-cache/          # Bounded LRU prompt + stream cache.
│   │                               #   Depends on: vibe-router-core.
│   ├── vibe-router-server/         # HTTP server: /v1/* compat routes,
│   │                               #   /api/* admin routes, SSE, embedded UI.
│   │                               #   Depends on: core, config, providers,
│   │                               #   health, routing, translate, storage,
│   │                               #   cache, ui.
│   ├── vibe-router-ui/             # Static assets (embedded at build time).
│   │                               #   Depends on: no workspace crate.
│   └── vibe-router-cli/            # Arg parsing, subcommands, TUI, MCP server.
│                                   #   Depends on: core, config, providers,
│                                   #   server, storage, health.
└── src/main.rs                     # thin entrypoint: parse args, hand to CLI.
```

`main.rs` stays trivial so the binary is a library with a CLI skin — which also
makes integration testing easy (drive the whole stack in-process).

**Why a workspace, given "minimal dependencies"?** Compile time and binary size
are what a single binary buys; a workspace does not cost either (one binary is
still produced). What it buys is the dependency boundary above, enforced by the
compiler. That boundary *is* the "providers don't touch routing core"
requirement. If later compile time matters, the crates collapse into modules of
one crate without API changes, because module boundaries already match.

---

## Part 4 — Core modules and responsibilities

| Module | Responsibility | Not responsible for |
|---|---|---|
| `vibe-router-core` | The vocabulary: `Provider` trait, `Model`, `ModelSpec`, `Combo`, `Candidate`, `WireFormat`, `RouterError` — plus two pure-logic exceptions: canonical model identity (`identity.rs`, same-model grouping keys) and hardware/runtime-profile detection (`runtime.rs`, RAM/cores/portable markers, `{{PORTABLE_ROOT}}` expansion). | Network I/O, routing policy. |
| `vibe-router-config` | Load/validate TOML + env, expose typed config, error-classification rule engine. (The file watcher / hot-reload loop lives in `vibe-router-cli`.) | Interpreting config (routing reads it, config doesn't route); watching the file. |
| `vibe-router-providers` | Turn config records into live `Provider` values; the OpenAI-compatible HTTP transport; connection pooling; timeouts; proxy env. | Deciding which provider to use. |
| `vibe-router-translate` | Convert request/response between wire formats (OpenAI chat ↔ Anthropic messages ↔ Responses client surfaces; native Anthropic/Gemini/Ollama upstream shapes); SSE/NDJSON chunk conversion; translation-fidelity validation (inexpressible = loud error, never silent degradation). | Talking to the network. |
| `vibe-router-health` | Track per-`(provider, model)` availability: cooldown until, backoff level, rate-limit window and token count; answer "is this candidate usable now?". | Executing requests. |
| `vibe-router-routing` | The decision path: resolve a model string to candidates, order them, apply health filter, drive retry + failover, record outcomes back into health. | HTTP, formats. |
| `vibe-router-storage` | Persist usage rows and runtime state (providers/combos/aliases/proxies/rates/catalog_snapshot); expose aggregates and cost breakdowns. | Anything on the request path except a final write. |
| `vibe-router-server` | HTTP surface: compat routes, admin API, SSE plumbing, auth middleware, embedded static UI, graceful shutdown. | Policy decisions (delegates to routing). |
| `vibe-router-cache` | Bounded LRU prompt/stream cache; SHA-256 keys over the effective model id + whole request body minus the non-shaping denylist (`user`, `metadata`, `store`, `safety_identifier`, `prompt_cache_key`, `stream`, `_vibe_retry`), plus the opt-in per-client-key caller partition (`caller:` salt segment; `None` is byte-identical). | Routing or persistence. |
| `vibe-router-ui` | Static bundle. | Nothing server-side. |
| `vibe-router-cli` | Subcommands: `serve`, `config validate`, `providers`, `models`, `combos`, `rates`, `status`, `costs`, `alias`, `proxy`, `relay`, `env`, `tui`, `mcp`, `cache`, `update` (read-only `--check`); the serve loop's background tasks (config watcher/hot reload, discovery, catalog sync). | Business logic. |

### The contract that keeps it clean

`vibe-router-routing` consumes the `ModelRegistry` trait from
`vibe-router-core` (implemented by the `vibe-router-providers` registry)
and the `HealthView` trait from `vibe-router-health` (implemented by the
concrete `HealthState`, plus a `NoopHealth` for tests):

```rust
// vibe-router-core
pub trait ModelRegistry: Send + Sync {
    fn resolve(&self, model: &str) -> Result<Resolution, RouterError>;
    fn list(&self) -> Vec<ModelInfo>;
    fn measured_stats(&self, model: &str) -> Option<MeasuredStats> { None }
}

// vibe-router-health
pub trait HealthView: Send + Sync {
    fn peek(&self, candidate: &Candidate) -> Usability;    // no state change
    fn reserve(&self, candidate: &Candidate) -> Usability; // claim RPM slot / canary
    fn record(&self, candidate: &Candidate, outcome: Outcome);
    // + claim/refund/charge variants with no-op defaults
}
impl HealthView for HealthState { /* the concrete tracker */ }
```

`vibe-router-server` wires the concrete registry and `HealthState` into
the routing driver at startup.

### Translation fidelity contract

The canonical body is OpenAI-shaped; Anthropic detail with no
canonical spelling rides `_vibe_*` extensions (crate-root docs in
`vibe-router-translate`) and is stripped before an OpenAI-shaped
upstream sees the body. Unenumerated Anthropic top-level fields
bag into `_vibe_anthropic_fields`, restore only toward an
Anthropic upstream, and mark the request
require-anthropic-format (as do non-standard `thinking` types);
guardrails scan/redact the bag like other client text. Shared
validation (`validate_canonical_tool_choice`,
`reject_inexpressible`) makes inexpressible requests loud
`Err`/400 — required/named `tool_choice` without declared
tools, non-function/duplicate tools, non-object schemas,
non-text `modalities`, `audio`, `prediction`, non-default
`verbosity`, `safety_identifier`, `prompt_cache_key`, non-`auto`
`service_tier` toward native shapes — so combos fail over
instead of serving a mutilated request. The one declared known
loss is `cache_control`/`strict` toward Gemini/Ollama (dropped,
never blocking Claude Code failover). Anthropic
`max_tokens: 0` cache pre-warm (wave 37 batch C) rides the
`_vibe_prewarm` marker plus require-anthropic-format: the
Anthropic converter emits `0` only with the marker (never the
4096 default; a bare canonical zero stays loud),
stream/thinking/structured-output/forced-tool-choice
combinations refuse locally at ingress, non-Anthropic
candidates are skipped pre-contact, the transport accepts the
empty-content `stop_reason: "max_tokens"` answer as success
with usage preserved (absent usage unknown, not zero), and
the server bypasses prompt-cache get/put and judge retry
while affinity, guardrails/transforms, and the budget gate
apply as usual. `tests/conformance.rs` in the translate crate is the
table-driven fixture suite pinning outcomes per shape, the
no-`_vibe_`-leak invariant, and the known-loss declarations.

---

## Part 5 — MVP boundary

### v0.1 — included

**API surface** (grown since v0.1; current list)
- `POST /v1/chat/completions` (streaming + non-streaming)
- `POST /v1/messages` (Anthropic surface, streaming + non-streaming)
- `POST /v1/messages/count_tokens` (Anthropic token counting: same auth/envelope as `/v1/messages`; head of the resolved candidate chain after data-policy eligibility, no usage/cost/cooldown/budget recorded; Anthropic-dialect candidate counts natively with the body verbatim, any other dialect answers a documented local estimate over `system` + `messages` + `tools`; `x-vibe-count-tokens: native|estimate` states which, response stays `{"input_tokens": N}`)
- `POST /v1/responses` (OpenAI Responses surface; stateless — stored-response
  state and built-in server tools refuse loudly with `400` + `param`)
- Side endpoints, stated-capability gated: `POST /v1/embeddings`,
  `/v1/rerank`, `/v1/moderations`, `/v1/audio/speech`,
  `/v1/audio/transcriptions`, `/v1/audio/translations`,
  `/v1/images/generations`, `/v1/images/edits` — capability is
  stated in config/catalog, never inferred from the model id. Side
  pricing runs through the persisted rate table: token components
  (embeddings/moderations from stated `usage` tokens, rerank also
  from Cohere `meta.billed_units`/`meta.tokens`, transcriptions and
  images when token usage is stated) plus optional unit sides
  (wave 58: per returned image, per 1M speech input characters,
  per stated transcription second, per stated rerank search unit).
  A component that is stated but unrated — or a stated unit rate
  with no stated quantity — books unpriced, never a fabricated
  `0`; an explicit `0` unit rate states that side free.
  Every usage row records `operation` (`chat` default, else the side
  operation's name; schema v5 additive `usage.operation` column,
  pre-existing rows read `chat`), surfaced on `GET /api/usage/recent`
- `GET /v1/models`, `GET /v1/assignment` (+ `GET /api/assignment`)
- `GET /api/*` admin surface (status, providers, combos, usage, costs,
  free-tiers, connect, metrics, …) behind admin auth
- `vibe-router update --check` (read-only latest-release check)
- Surface-shaped error bodies and status codes (OpenAI / Anthropic /
  Responses envelopes)
- Split auth, constant-time compare: inference keys
  (`server.api_keys` / `api_key_env`) for `/v1/*` inference, distinct
  admin keys (`server.admin_keys` / `admin_key_env`) for `/api/*` and the
  dashboard, falling back to inference keys when unset; no keys of either
  kind = open mode (loopback/trusted-network only). A distinct admin key
  may read `GET /v1/models` / `GET /v1/assignment` but cannot spend
  inference quota

**Routing**
- Model string resolution: literal `provider/model`, alias, combo name
- Combos as ordered candidate lists with `fallback` strategy
- Config-driven error classification rule table
- Retry (per-status attempts + delay), distinct from failover
- Per-`(provider, model)` cooldown with exponential backoff, capped
- Simple rate-limit window: fixed window per model, configurable requests-per-minute (RPM only; no TPM scope is implemented)

**Providers**
- Any OpenAI-compatible endpoint via config (base URL, auth header/scheme, models)
- One example OAuth-free provider set in the example config

**Streaming**
- SSE passthrough and translation for OpenAI-format chunks
- Client disconnect detection; stall timeout
- Non-streaming aggregation when `stream: false`

**Operational**
- TOML config with env overrides and hot reload
- Structured logging (tracing) to stderr; usage in SQLite (no request-log file)
- Usage logging (prompt/completion tokens, model, latency, status, cost)
- End-to-end request-id correlation (wave 60): server-minted `vr_…` id on every inference outcome (`x-vibe-request-id` + `x-request-id` alias, CORS-exposed), stored on the usage row (schema v7), exact-match `?request_id=` lookup, export column, dashboard copy affordance; inbound ids never adopted/forwarded, never in the cache key
- W3C trace-context propagation (wave 71): a valid inbound `traceparent` propagates to every upstream attempt (one gateway span per client request, sampled flag faithful, `tracestate` verbatim when valid, `baggage` never forwarded/stored) and echoes as `x-vibe-trace-id` + `traceparent` on every inference outcome (CORS allow/expose updated), stored on the usage row (schema v9), exact-match `?trace_id=` lookup, export column, dashboard copy affordance, `/api/status` counters; invalid/absent/disabled is silent with no fabricated id, default on with `[trace_context] enabled = false` opt-out, no spans created/stored/exported
- Operator-declared data-policy routing (default off; declarations not verified, never inferred; unknown ineligible under a requirement; empty eligible set is a loud 403)
- Hard price ceiling (default off; operator floor and/or per-request `provider.max_price` / `x-vibe-max-price`, tighten-only; judged price includes any persisted operator rate — per side the higher of declared and persisted; over-ceiling and unknown-price candidates ineligible on every failover hop, known-free/subscription pass unless a nonzero persisted rate prices them; empty eligible set is a loud 403)
- Context-window eligibility (stated-too-small candidates demoted, never dropped; unknown window never demoted; latency ordering and affinity stay inside the context tier) and context-overflow retry (a clearly-worded upstream 400/413 overflow fails over to larger stated windows, no cooldown; no larger/unknown window left → the upstream's own 400 terminally)
- `GET /v1/models` query filters (AND-combined over stated fields: `capability`, `min_context`, `max_price_micros` + per-side variants, `free`/`tools`/`vision`; unknown never satisfies a stated-value filter in either direction; unknown/duplicate/malformed parameter is a loud 400) and streaming `usage.cost` on all three surfaces (held terminal usage chunk/event); per-request provider preference `provider: {order, only, ignore, allow_fallbacks, sort, require_parameters, data_collection, zdr, quantizations, preferred_max_latency, preferred_min_throughput}` applied after the data-policy/price-ceiling hard gates on chat/Anthropic/Responses/side endpoints and `count_tokens` (narrow/reorder only, `order` a segment boundary for latency/affinity, unknown slugs and unsupported keys loud 400; `sort` price/latency stated-data-only and throughput measured-decode-p50 (≥5 samples to move, unknown last, known-bad demoted, inert on side endpoints) within (tier, order-rank) segments, unknown last, default partition `none` — documented divergence from OpenRouter's `model`; `require_parameters` excludes stated-incapable candidates for tools/vision/effort/context/`response_format`-expressibility, unknown kept, empty remainder loud 400 with reason counts; both in the cache key via the canonical preference marker; `data_collection: "deny"`/`zdr: true` tighten the data-policy hard gate itself — declared no-training / declared zero retention, unknown ineligible, empty remainder loud 403 — merging with the `x-vibe-data-policy` header and operator floor by tightening only, `"allow"`/`zdr: false` never loosening, all in the canonical marker; non-empty `quantizations` is a loud 400, no stated quantization data exists to filter by and none is guessed from a model id, null/[] unset; `preferred_max_latency` soft-tiers each segment by stated p50 — meets / unknown / misses, stable, after sort/measured ordering, never excluding, affinity and count head follow it — stated p75/p90/p99 cutoffs loud 400; `preferred_min_throughput` soft-tiers by measured decode p50 (meet/unknown/miss, ≥5 samples, never excluding, count head follows, side-inert) with stated p75+ throughput cutoffs loud 400, null/{} unset); `:nitro` / `:floor` model suffixes (wave 66 batch B) merge at ingress into exactly that preference's `sort` throughput/price (whole-segment partition, same evidence rules: measured decode p50 at least 5 samples / stated-judged price, unknown last, known-bad demoted, nitro inert on side endpoints) over the base model's own resolved chain only — exact declared `x:nitro` names and passthrough upstream ids win over the suffix reading, unknown base loud 404 pre-cache, chained suffixes and conflicting spelled-out `provider.sort` loud 400s, identical sort redundant, suffix on `models[0]` sorts inside each list segment while a fallback-entry suffix is a loud 400, echo/usage/cache identity keep the suffixed spelling, not listed on `/v1/models`); client `models[]` fallback list behind operator opt-in `strategy.allow_client_model_lists` (default off — while off a list is a loud 400 naming the switch, checked pre-cache and in the driver; while on, entries resolve uniformly like direct requests, chains concatenate deduplicated, all gates apply per candidate, unknown/empty entries are loud 400s naming the entry, cap 16, `model` must equal `models[0]`, list order is a segment boundary for sort/latency/affinity/spill, list in the cache key via the `_vibe_models` marker, explanation label `models[0] (+N fallback)`; chat/Anthropic/Responses/JSON side endpoints/count_tokens, multipart transcriptions excepted); `fallbacks` spelling (wave 67 batch B, every JSON surface since wave 68 batch A: `model` + at most three `{"model": ...}` entries on chat/Anthropic/Responses/JSON side endpoints/`count_tokens`, exactly the `[model, ...fallbacks]` list above — same opt-in/gates/marker, combining with `models` or a malformed entry loud 400, `null`/`[]` unset, stripped at ingress and never forwarded; a multipart `fallbacks` part is a loud 400)
- Embedded static UI: provider status, model list, combo editor, usage log, playground
- CLI: `serve`, `config validate`, `providers`, `models`, `combos`, `rates`, `status`, `costs`, `alias`, `proxy`, `relay`, `env`, `tui`, `mcp`, `cache`, `update`
- Webhook alerts (opt-in `[alerts]`): operator webhook for `budget.threshold_crossed` / `budget.exhausted` (once per UTC day each), `provider.auth_failed` / `provider.exhausted` / `provider.secret_unresolvable` (key-pool transitions and unresolvable-secret attempts emitted by the transport where they happen, through core's non-blocking `ProviderEventSink` trait — the server alert sink implements it, wired in `build_router` beside `with_health`; credential faults (auth failure, unresolvable secret) pace at one per provider per 30 minutes, exhaustion until the earliest reopen clamped to 60s–24h, a dropped alert rolls its cooldown back under the 60s negative cooldown; `alerts.provider_events` default `true`, hot-reload toggle, no URL = nothing spawns; payloads carry provider id / upstream status / healthy+total counts / reopen seconds / timestamp, never key index, identity, secret, model, or prompt; pool-less paths record no mark and emit nothing except a configured header secret that cannot resolve; an unresolvable secret records no mark either but emits its own warning event with counts as-is (0/0 pool-less)) and `test.ping` (`POST /api/alerts/test`); HMAC-SHA256 signed, bounded queue (64, drop+count), 4 attempts, no redirects, at-least-once in-process; SSRF policy — public `https` by default, private/loopback only with `allow_private_targets`, metadata/link-local/credentialed/fragment URLs always rejected, DNS answers checked and pinned at delivery; `GET /api/status` reports delivery counters (never URL/secret); the webhook secret resolves at construction/reload and is cached for enqueue, so the provider-event path does no synchronous secret-file read, and budget cooldowns scope by day plus cap (plus threshold percent for the threshold event)
- Unauthenticated health probes (wave 62): `GET /health/live` (+`/healthz`) liveness `200 {"status":"ok"}` while the process serves, no dependency checks and no inventory/config/version detail; `GET /health/ready` (+`/readyz`) readiness `200` only when config is loaded, storage answers a cheap bounded ping, and the shutdown drain has not begun, else `503` with a fixed-vocabulary reason (`storage_unavailable`/`draining`) — readiness never claims upstream/provider health; loopback binds keep the DNS-rebinding Host guard on the probes even when keyed; the Dockerfile `HEALTHCHECK` curls `/health/ready`. `GET /v1/models/{id}` (rest-of-path id) returns exactly the listing entry under the same read-only auth, unlisted ids an honest `404` (`model_not_found`)
- Graceful shutdown; single binary (dynamically linked against glibc on Linux; 20.18 MB / 19.24 MiB (20,178,456 bytes) stripped x86_64 as measured 2027-01-02 (wave 176; platform-varying), ~15 MiB typical live RSS: mean 15.59 MiB over 6121 live one-minute sampler samples with assignment 200 (89 further non-200 rows in the current log, VM reaps/redeploys recovered by watchdog; 6210 samples in total, frozen 2026-12-23))

### Explicitly postponed (and why)

Several items originally postponed here have since been implemented and are
noted as such; the rest remain future work.

| Feature | Status / why later |
|---|---|
| Anthropic `/v1/messages` (in **and** out) | **Implemented.** Full bidirectional tool use, streaming tool calls, and vision; native Anthropic upstreams via configured `format`. |
| Gemini, Responses-API formats | **Implemented.** `POST /v1/responses` client surface (Codex; function + custom tools, loud 400s for stored state/server tools) and native Gemini + Ollama upstream formats (`format = "gemini"` / `"ollama"`), all translated through the canonical body with the fidelity contract above. Live proof 2026-12-21: Codex exact `OK` via `gemini/gemini-3.5-flash-lite` through the Router (`web_search` disabled; a Groq attempt hit upstream `429`), direct `/v1/responses` live `200` exact `OK` in 0.95 s via Groq `gpt-oss-120b`. |
| Key-pool strategies (`round-robin` / `least-loaded` / `weighted`) | **Implemented**, with a caveat: `weighted` is selectable but every key is built with weight 1 and no config/API surface sets per-key weights yet, so it currently behaves as round-robin. Per-provider multi-key pools with 429 backoff and 401/403 auth-fault retirement. |
| Combo-level `round-robin` / `sticky` / `fusion` strategies | **Round-robin implemented** (wave 51 batch B): per-combo `strategy = "round_robin"` + `sticky_limit` (default 3) rotates the starting member after that many consecutive successes (completion-counted, failures never consume the batch, serving member becomes current, in-memory cursor shared across reloads, restart resets); latency ordering and affinity are exempt on such combos, generated auto chains keep their ordering. `fusion` remains later. Wave 52: dashboard strategy picker (badge, Edit population incl. file combos with shadows-file warning, explicit strategy/sticky save), usage-log operation + combo-strategy display, CLI STRATEGY column; audit fixes for billed-units authority, combo preserve-on-omit, side-usage total derivation, duplicate-member rotation dedupe, strategy in the identity fingerprint, cache-hit strategy header, and rotation-cursor removal on combo delete. Exact-match cache semantics audited and pinned (HIT/MISS header, temperature/tool-call exact replay, shared across client keys by default). Wave 57 batch C: opt-in `cache.partition_by_client_key` (default off, hot-reloadable) partitions entries per presenting client key via the affinity salt (truncated hash of the key material) through the single `request_cache_key` helper (chat JSON/stream, Anthropic, Responses; side endpoints do not cache); off is byte-identical keys, open mode stays shared, role is not an axis, rotation cold-starts the caller's partition, and a reload toggle starts cold under the usual reload purge. Implemented ordering: opt-in measured-latency ordering (`server.combo_latency_ordering`, default off; ≥5 success samples, unmeasured keep relative order, never drops), the five generated auto models (`auto`/`coding`/`fast`/`cheap`/`tiered` ladders), and opt-in cache-aware session affinity (`[strategy.affinity]` — pin a session to its last server, promote within its capability tier, cost ladders exempt). |
| Multi-account pools per provider | **Implemented.** See key-pool strategies above. |
| Cost tracking (micro-dollar pricing) | **Implemented.** Per-request cost from a persisted rate table; cost breakdowns and p50/p95/p99 latency. Prompt-cache tokens price separately from the rest of the prompt: reported cache-read / cache-creation tokens are subsets of the canonical prompt total (Anthropic translation adds them to `input_tokens`; OpenAI `prompt_tokens` already includes cached tokens), are recorded on the usage row and folded into the rollup, and charge at stated cache rates when the persisted rate carries them (`cache_read_micros` / `cache_creation_micros` on `POST /api/rates`, `rates set --cache-read-micros/--cache-creation-micros`), otherwise at the Anthropic-convention multipliers of the prompt rate — 0.1x for a cache read, 1.25x for a cache creation. Declared `price_micros` keeps its `{prompt, completion}` wire shape and therefore always prices cache tokens at the multipliers. Cache components clamp to the prompt total, so a partial/hostile usage report can neither double-count nor underflow. Side operations may also bill by unit (wave 58 batch B): optional persisted unit rates (`image_micros` per returned image, `speech_char_micros` per 1M speech input Unicode scalars, `transcription_second_micros` per stated `usage.seconds` second with millis internally, `search_unit_micros` per stated fractional `search_units` with micro-units internally; `POST /api/rates`, `rates set --image-micros/--speech-char-micros/--transcription-second-micros/--search-unit-micros`; declared/frontier tiers never state them) price the stated/known quantity — returned `data[]` length, never requested `n` — summed with any stated token component in one half-up rounding. Either component unrated, a stated quantity with no stated unit rate, or a stated nonzero unit rate with no stated quantity books unpriced, never $0; an explicit `0` unit rate states that side free (an absent quantity beside it prices the token component). Quantities persist on the usage row (schema v6 nullable additive columns on `rates` and `usage`; NULL = unstated/absent) and surface on `/api/usage/recent` and the export. A unit-only persisted rate is nonzero for the budget/ceiling gates, so it never reads free on side operations; chat token pricing is untouched. The recorded figure is reported per request three ways that always agree: the stored usage row, the `x-vibe-router-cost-micros` header, and — on every non-streaming response whose body carries a `usage` object (chat, Anthropic, Responses, JSON side endpoints) — `usage.cost` (USD) + `usage.cost_micros` injected after recording (`inject_usage_cost` in `sse.rs`; the cache put precedes injection, so stored bodies carry no router cost and a hit replays a true `0`). Unknown cost (unpriced / record failed) omits the header and strips upstream-sent `cost`/`cost_micros`/`cost_details` from the body; no `usage` object is ever synthesized to carry cost. OpenAI chat streams carry the recorded cost in the held terminal usage chunk: the relay holds it until `[DONE]`/EOF, the caller records the row during the hold (`sse::CostResolver`; keep-alives ride the hold, a disconnect during it books exactly one row), and the cost is injected before release — early-commit and JSON-after-commit included, `include_usage: false` opted out, unknown cost absent never `0`, no usage chunk synthesized. Recordings stay pre-injection, so a stream-cache replay injects the hit's true `0`. No cost header on streams (headers precede the cost); Anthropic/Responses streams hold their terminal event (`message_delta` / `response.completed`) and inject the recorded cost the same way. |
| Quota tracking / budget enforcement | **Implemented** as a daily spend cap: `limits.daily_budget_micros` (absent = disabled, zero is a config error). At/over the cap (UTC day, recorded spend cached ≤30s) routing restricts to known-free candidates; none available → 429 `daily_budget_exceeded`. Uniform per-API-key fairness caps are **implemented** (`[limits.per_api_key]`: per-key concurrency count + declared-body bytes + fixed-window RPM; saturation 503/429 with `Retry-After`, other keys unaffected). Per-key *spend* caps remain future work — keys are anonymous slots, not named clients; the named-client design is recorded in `docs/design/named-client-spend-caps.md` (not implemented, awaiting owner decisions). |
| Capability auto-switch (vision/pdf reordering) | **Implemented**: capability *filtering* for tools and vision (candidates stated incapable — `supports_tools`/`supports_vision` = false — demote for requests that need them; unknowns are never demoted and an all-incapable chain keeps its original list), plus modality proven-capability demotion (wave 68 batch B): a chat body carrying pdf/audio/video evidence (evidence-only detection over the whole history; a bare `file_id` claims nothing) prefers candidates whose stated `capabilities` prove every required modality (`pdf`/`audio_input`/`video_input`); unproven candidates — absence is unknown, never incapability — demote behind proven ones as the least significant demotion-tier bit (`too_small*4 + incapable*2 + modality_unproven`), nobody excluded, none/all-proven inert, side endpoints inert, `count_tokens` head mirrors. |
| Model catalog sync (e.g. models.dev) | **Implemented.** `RemoteCatalog` (`Vibe_Radar`) sync in `vibe-router-providers::catalog`; credential-preserving merge, SSRF-guarded new providers, `daily-free` auto-combo. `providers_catalog[]` is consumed narrowly: auto-register only stated keyless + `truly_free` + `openai_compat`; other entries overlay metadata on configured providers only. See Part 6. |
| Provider auto-discovery | **Implemented.** `Vibe Local` UDP + HTTP discovery in `vibe-router-providers::discovery` (`server.auto_discover_local`). |
| Automatic combo generation | **Implemented.** Auto-combos (`server.auto_combos`, default on): one generated same-model combo per canonical model identity served by ≥2 providers, `others` for identity-unclear free entries, and five auto models over every declared model (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/tiered`; each capped at 64 members, name `auto` reserved; `server.auto_free_only`, opt-in default off, restricts generated chains to known-free + operator-declared subscription members, excluding known-paid and unknown-price alike). The catalog's `daily_free_chain` additionally builds the `daily-free` runtime combo (alias `free`). |
| 402 / content-filter key fault scope | **Owner decision (wave 85).** A 402's sibling keys are never tried and the model cooldown locks siblings; the content-filter 502 model cooldown is deliberate. Rescoping either is the owner's call, not a proven bug. Affinity/round-robin stream-open was audited the same wave and is NOT a bug: success is commit-gated on the first usable chunk, residual deliberate. |
| Mixed-choice stream fault amplifier | **Closed (wave 86 batch A).** One shared mixed verdict aligned with non-streaming: a usable non-error choice by terminal means success for health, key state, booking and cache on chat, Anthropic and Responses in any order; all-choices-error still rotates/cools. |
| Wave-86 deferred/policy suspicions | **Closed (wave 88).** anthropic-beta dropped-field signal, count_tokens guardrails/tool parity, malformed-Authorization loud `400` (no fallthrough), readiness ping within scope (zero-provider owner), FIFO-safe regular-file opens, dashboard header 390 render, symlink config anchor, watcher chmod/secret-mode poll, and unknown message/block keys (audit: no reachable loss). |
| Failed-attempt usage booking | **Owner decision (wave 85, unchanged).** Whether failed attempts on failover book usage/cost is the owner's call. |
| OAuth / device-code provider flows | Highest complexity, lowest value for a single-user VPS router. API keys first. |
| Explicit upstream health probes | Availability is error-driven with proactive circuit-breaker recovery; active probing is reserved. |
| Dashboard auth (password/SSO/SAML) | API-key admin auth + CSRF guard **implemented**; password/SSO/SAML remain a deployment concern. |
| Cloud sync, tunnels, MITM, skills | Out of scope for the project's purpose. Media *endpoints* are implemented as stated-capability-gated side endpoints (embeddings/rerank/moderations/speech/transcriptions/images, forwarded verbatim to OpenAI-format providers); there are no hand-written media providers. |

The v0.1 boundary is chosen so that a single user can point one client at one
endpoint and get working failover across cheap OpenAI-compatible providers,
with a usable UI — nothing more.

---

## Part 6 — Extensibility for discovery, sync, and auto-combos

These three features are the main reason for the trait/data split. Each began as
a reserved extension point; all three are now **implemented** in `vibe-router-providers`
(`discovery` and `catalog`) and driven by background tasks in the CLI serve loop,
with the routing, health, and server crates untouched — exactly the property the
split was designed to guarantee. The original design notes are kept below.

### 1. Provider discovery

**Implemented:** `vibe-router-providers::discovery` scans for `Vibe Local` nodes (UDP
`VIBE_DISCOVER_V1` on port 20131 + an HTTP `GET /v1/models` fallback), ingests
their model lists, and reconciles them into the registry as passthrough OpenAI
runtime providers, removing nodes that stop responding. Gated by
`server.auto_discover_local`; probe targets are injectable for hermetic tests.
`VIBE_LOCAL_TOKEN` rides only to loopback bases (probe and registration): a UDP
reply is unauthenticated, so LAN nodes register without auth and discovery's
trust boundary is the trusted LAN itself.

**Original design (not built as sketched):** a `discover_models()` hook on the trait. The shipped trait has no such method; discovery is a registry-level reconciler instead.

```rust
enum DiscoverySource {
    Static,                          // models declared in config (v0.1)
    OpenAiModelsEndpoint { url },    // GET /v1/models on the provider itself
    RemoteCatalog { url, mapping },  // a shared catalog (models.dev-style)
}
```

Because models are data attached to a provider, "discovering models" is just
*another source of that data*. It landed inside `vibe-router-providers`;
`vibe-router-routing`, `vibe-router-health`, and `vibe-router-server` were untouched.

### 2. Automatic provider synchronization

**Implemented:** `vibe-router-providers::catalog::sync_remote_catalog` fetches a
`Vibe_Radar` `RemoteCatalog` on a bounded 15s / 2 MB budget and reconciles it into
the registry: existing providers keep their configured transport and auth (only
new models are merged onto a runtime clone), new catalog-only providers are
SSRF-guarded and registered anonymously, and stale ids are removed. The CLI serve
loop runs an initial non-fatal pass plus a periodic task
(`server.remote_catalog_interval_secs`, 30s floor). The swap is atomic because
registry reads are snapshot reads.

**Reserved (original design):** a background task type in `vibe-router-server` that owns exactly one job —
periodically refresh a `DiscoverySource` and hand the result to the registry.

The registry is built as a read-heavy, copy-on-write map behind an `Arc<RwLock>`
(or a generation-indexed snapshot). A swap of the model list is therefore atomic
from the request path's point of view, and in-flight requests keep their old
snapshot. That is the whole trick: sync is *safe* because reads are snapshot
reads, not because sync is careful.

Config stays the source of truth for everything sync does not know — auth,
endpoints, cost tier. Sync only fills in model metadata.

### 3. Automatic model combos

**Implemented:** two generators. (1) Auto-combos
(`server.auto_combos`, default on, `vibe-router-providers::auto`): one
same-model combo per canonical model identity served by ≥2 providers,
named after the model, an `others` combo for identity-unclear free
entries, and five auto models over every declared concrete model
(`auto` free-first, `auto/coding` tool-capable/strong first,
`auto/fast` lowest measured/stated latency first with known-bad last,
`auto/cheap` known-free/lowest stated price first, `auto/tiered` a
cost ladder — operator-declared `billing = "subscription"` providers
first, then priced ascending, then unknown/unpriced-paid, known-free
last with 8 cap slots reserved for the best free members, and exempt
with `auto/cheap` from latency ordering; each capped at 64
members, orderings demote-never-drop with ≥5-sample evidence floors);
a generated name never shadows a config/runtime combo, alias, or
provider, and `auto` is a reserved name at every write boundary.
(2) Catalog sync filters `daily_free_chain` to entries that resolve in
the registry and upserts a runtime `Combo` named `daily-free`,
registering a `free` alias when unset; an empty chain removes the
combo. On the request path generated combos behave like authored ones,
One-time credit (wave 94 batch E): catalog billing
(`free_credits`), `credits_only` access, or a stated
`grant_tokens_total` derives a core `StatedOffer` on the
model spec (grant presence wins over `free: true` /
`truly_free` / zero price); snapshot replay re-derives it
from the retained raw feed slice. Guards treat it as never
known-free or unmetered (daily-free assembly and rebuild,
auto generation, driver budget/ceiling, HTTP execution
revalidation, assignment free-only/budget picks), while
normal routing with the operator credential is unchanged.
Surfaces label it honestly: free-tiers offer per limit set
plus grant in stated limits (never in quota, monthly
estimates, or totals), `catalog_offers` for unregistered
credits-only catalog providers, and additive `offer` on
`/v1/models` and assignment roles. Grant size is carried
only where stated; notes and claim URLs are verbatim.

but the admin surface distinguishes them: `/api/combos` and
`/api/status` carry additive `auto` / `origin`
(`"auto" | "file" | "runtime"`) fields, and the dashboard does not
offer delete on a generated combo (it would simply regenerate).

**Original design (not built as sketched):** a separate combo-gen crate implementing:

```rust
trait ComboGenerator: Send + Sync {
    fn build(&self, catalog: &ModelCatalog, policy: &GenPolicy) -> Vec<ComboSpec>;
}
```

An auto-combo generator is a pure function over a model catalog: given
"subscription → cheap → free" tiers and capability requirements, emit ordered
candidate lists. It needs nothing from the routing core — it only writes `Combo`
records into the same store the UI edits. A user-generated combo and an
auto-generated one are then indistinguishable on the request path, and "edit the
auto combo" just forks it into a manual one.

### Extension points at a glance

| Future feature | Extension point | What changes in the core |
|---|---|---|
| Provider discovery | background reconciliation into the registry (`vibe-router-providers::discovery`) | Nothing |
| Catalog sync | Background task + snapshot reads in the registry | Nothing |
| Auto combos | pure generator over registry entries (`vibe-router-providers::auto`) | Nothing |
| New routing strategy | `ComboStrategy` variant (`vibe-router-core`) + ordering/selection in the `vibe-router-routing` driver | Core gains a variant; routing gains the selection logic (no separate policy trait exists) |
| Explicit health probe | probe writer feeding `HealthState` | Nothing |
| New wire format | converter pair in `vibe-router-translate` | Nothing |
| Custom provider behaviour | small crate impl'ing `Provider` | Nothing |

Every row in the last column reads "Nothing" — that is the test this
architecture is designed to pass, and it is the property 9Router does not have.

---

## Decisions (formerly open)

1. **HTTP stack.** Decided: `axum` on `hyper`.
2. **Storage.** Decided: SQLite via `rusqlite`, one schema serving both
   the sync request path and the async admin API.
3. **Async runtime scope.** Decided: Tokio; `serve` uses the
   multi-thread runtime, one-shot CLI commands use current-thread.
4. **UI technology.** Decided: vanilla HTML/CSS/JS embedded with
   `rust-embed`; no build step.
5. **Example providers.** Decided: the worked examples live in the one
   canonical, parse-tested `vibe-router.toml.example` at the repo root.
