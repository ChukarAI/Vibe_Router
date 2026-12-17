# Vibe Router — Architecture

A single-binary, Rust-native LLM router: OpenAI-compatible API in, pluggable
providers out, with health- and rate-limit-aware failover.

**Status:** implemented (v0.1). This document records the design rationale and
the 9Router reference analysis; the workspace under `crates/` is the built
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
   CLI client ──▶    │  vr-cli   (serve / config / models / ...)  │
                     └────────────────────────────────────────────┘
                     ┌────────────────────────────────────────────┐
   HTTP client ──▶   │  vr-server                                │
   (OpenAI API)      │   /v1/chat/completions  /v1/models         │
   Browser    ──▶    │   /v1/messages (later)   embedded UI       │
                     └───────────────┬────────────────────────────┘
                                     │
                     ┌───────────────▼────────────────────────────┐
                     │  vr-routing                               │
                     │   resolve → select → execute → react      │
                     │   (alias, combo, failover, retry,          │
                     │    cooldown, rate-limit window)            │
                     └───────┬───────────────┬────────────────────┘
                             │               │  state
              ┌──────────────▼────────┐  ┌───▼─────────────────────┐
              │  vr-providers         │  │  vr-health              │
              │   Provider trait      │  │   availability +        │
              │   built-in transports │  │   rate-limit state      │
              └──────────────┬────────┘  └─────────────────────────┘
                             │
              ┌──────────────▼────────────────────────────────────┐
              │  vr-translate   (wire formats, canonical IR)      │
              └──────────────┬────────────────────────────────────┘
                             │
              ┌──────────────▼────────┐  ┌──────────────────────────┐
              │  vr-core             │  │  vr-config / vr-storage  │
              │  Provider trait,     │  │  TOML + env, hot reload, │
              │  Model, Combo,       │  │  usage + state store     │
              │  error types         │  └──────────────────────────┘
              └──────────────────────┘
```

Dependency direction is strictly downward. **`vr-providers` never imports
`vr-routing`**, and `vr-routing` never imports a concrete provider. That
inversion is what makes "add a provider without touching the core" structural
rather than a matter of discipline.

### Request flow (v0.1)

```
POST /v1/chat/completions  { model: "fast-cheap", stream: true }
  │
  1. auth            verify API key (constant-time) against configured keys
  2. resolve         "fast-cheap" → combo? alias? → ordered Vec<Candidate>
  3. select          ask vr-health for candidates not in cooldown;
                     apply rate-limit window; pick first available
  4. translate       source format → provider target format (vr-translate)
  5. execute         provider transport (HTTP, streaming body)
     ├─ success      stream SSE back, translate chunks, record usage
     ├─ retryable    (per retry policy) retry same candidate
     ├─ fallback-eligible  record failure in vr-health, goto 3
     └─ hard error   return OpenAI-shaped error to client
  6. finish          emit usage, release rate-limit token
```

The candidate list is materialised **before** execution. Failover is then a loop
over an already-decided list, which keeps the hot path free of policy lookups.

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
[[error_rule]]
match = { text = "rate limit" }     # substring, case-insensitive
fallback = true
backoff = true                      # exponential

[[error_rule]]
match = { status = 503 }
fallback = true
cooldown_ms = 5000

[[error_rule]]
match = { status = 400 }
fallback = false                    # client's fault; don't punish the provider
```

Evaluated top to bottom, first match wins, text rules before status rules.
Unclassified 4xx (except 401/403/429) does **not** fall back — a request-scoped
error says nothing about the provider.

### Provider abstraction

```rust
// lives in vr-core so neither side has to depend on the other
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> ProviderKind;              // chat | embedding | ...
    fn models(&self) -> &[ModelSpec];            // static or discovered
    fn transport(&self) -> &Transport;           // base url, auth, format, quirks
    fn discover_models(&self) -> Option<DiscoverySource>;   // v0.2+
}
```

Built-in providers are instances built from **config records**, not code:

```toml
[[provider]]
id = "openrouter"
base_url = "https://openrouter.ai/api/v1/chat/completions"
format = "openai"
auth = { header = "Authorization", scheme = "bearer", from = "env:OPENROUTER_KEY" }
[[provider.models]]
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
`effort_levels` when known, and combo entries gain `models` (their ordered
member ids) so a client such as Vibe Assembly can intersect member ladders
for a combo. Coercion itself is a pure function in `vibe-router-translate`
(`coerce_reasoning_effort`), applied by the HTTP transport against the
concrete target model of each attempt — including a combo's selected
member — so an upstream never receives a level it is known to reject.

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
| `price_micros {prompt, completion}` | Per million tokens. Explicitly persisted rate wins, then catalog/config/storage declaration. Embedded default rates are cost-estimation fallbacks and are never advertised. Combo = the shared price only when all members agree. |
| `latency_p50_ms`, `success_rate`, `samples`, `success_samples` | Measured over the trailing 24h of recorded usage (final outcomes; p50 over successes, `success_samples` is the count behind it — latency evidence floors count successes, not total samples). Cache hits and daily-budget-exceeded rows are excluded — neither contacted the model, so neither is upstream evidence. All null with no samples. Combo/alias aggregates describe requests addressed to that id. |
| `rpm_used`, `rpm_limit`, `observed_limit` | Live health state on the client surface. `rpm_limit` null = no configured limit; combo entries are null because member quotas are separate. |

Catalog overlays fill only fields a declared model left unknown; a
stated config/runtime value always wins. Runtime model declarations
persist the same metadata (including `effort_levels`) through storage,
with older stored payloads reading back as unknown.

### Role assignment ranking

`GET /v1/assignment` keeps its exact response shape. Configured roles
(`[roles]`) always win. For an unconfigured role, candidates are
ranked from the same stated metadata plus measured aggregates and
live health — boss/debug by tier then score then success rate, code
with stated tool support first, chat preferring standard tier then
lowest measured p50 — with ready candidates preferred within a rank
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
known, because the contract's `context_window` is numeric.

### Web UI

A single static HTML/CSS/JS bundle embedded with `rust-embed`, served from the
same port. v0.1 shows: endpoint + key, provider status, model list, combo
editor, request log. No build step, no framework, no Node. The admin API it
calls is a small versioned JSON surface under `/api/`.

### Configuration

- `vibe-router.toml` — providers, models, combos, error rules, auth, ports.
  Watched for changes; hot reload without dropping in-flight requests.
- Environment variables for secrets and overrides (never write keys into TOML).
- A small state store (SQLite via `rusqlite`, or JSON) for runtime-only data:
  usage rows, cooldown state (if persistence is wanted), generated API keys.

---

## Part 3 — Project structure

```
vibe-router/
├── Cargo.toml                 # workspace
├── README.md
├── ARCHITECTURE.md            # this document
├── config/
│   └── vibe-router.toml.example
├── crates/
│   ├── vr-core/               # Provider trait, Model, Combo, Candidate,
│   │                          #   error/status types, format enum.
│   │                          #   Depends on: nothing.
│   ├── vr-config/             # TOML + env parsing, validation, hot reload.
│   │                          #   Depends on: vr-core.
│   ├── vr-providers/          # Provider trait impls for the built-in
│   │                          #   OpenAI-compatible transport; registry that
│   │                          #   builds providers from config records.
│   │                          #   Depends on: vr-core, vr-translate.
│   ├── vr-translate/          # wire formats + canonical IR; request and
│   │                          #   response/SSE converters. No provider knowledge.
│   │                          #   Depends on: vr-core.
│   ├── vr-health/             # availability state: cooldowns, rate-limit
│   │                          #   windows, backoff levels, (later) probe results.
│   │                          #   Depends on: vr-core.
│   ├── vr-routing/            # resolution (alias/combo), selection policy,
│   │                          #   retry loop, failover driver. Talks to
│   │                          #   providers only through the trait.
│   │                          #   Depends on: vr-core, vr-health.
│   ├── vr-storage/            # usage logging + state persistence.
│   │                          #   Depends on: vr-core.
│   ├── vr-server/             # HTTP server: /v1/* compatibility routes,
│   │                          #   /api/* admin routes, SSE, embedded UI.
│   │                          #   Depends on: vr-routing, vr-providers,
│   │                          #   vr-translate, vr-config, vr-storage, vr-ui.
│   ├── vr-ui/                 # static assets (embedded at build time).
│   └── vr-cli/                # arg parsing, subcommands, logging setup.
│                              #   Depends on: vr-server (+ others as needed).
└── src/main.rs                # thin entrypoint: parse args, hand to vr-cli.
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
| `vr-core` | The vocabulary: `Provider` trait, `Model`, `ModelSpec`, `Combo`, `Candidate`, `WireFormat`, `RouterError`. Zero logic. | Any I/O, any policy. |
| `vr-config` | Load/validate TOML + env, expose typed config, watch file, emit reload events. | Interpreting config (routing reads it, config doesn't route). |
| `vr-providers` | Turn config records into live `Provider` values; the OpenAI-compatible HTTP transport; connection pooling; timeouts; proxy env. | Deciding which provider to use. |
| `vr-translate` | Convert request/response between wire formats via a canonical internal representation; SSE chunk conversion; `[DONE]` handling. | Talking to the network. |
| `vr-health` | Track per-`(provider, model)` availability: cooldown until, backoff level, rate-limit window and token count; answer "is this candidate usable now?". | Executing requests. |
| `vr-routing` | The decision path: resolve a model string to candidates, order them, apply health filter, drive retry + failover, record outcomes back into health. | HTTP, formats. |
| `vr-storage` | Append usage rows and request logs; rotate; expose aggregates. | Anything on the request path except a final write. |
| `vr-server` | HTTP surface: compat routes, admin API, SSE plumbing, auth middleware, embedded static UI, graceful shutdown. | Policy decisions (delegates to routing). |
| `vr-ui` | Static bundle. | Nothing server-side. |
| `vr-cli` | Subcommands: `serve`, `config (edit/validate)`, `providers (list/test)`, `models`, `combos`, `status`. | Business logic. |

### The contract that keeps it clean

`vr-routing` consumes exactly two interfaces:

```rust
trait ProviderRegistry: Send + Sync {
    fn resolve(&self, model: &str) -> Resolution;   // Candidates or error
    fn get(&self, id: &str) -> Option<Arc<dyn Provider>>;
}

trait HealthView: Send + Sync {
    fn usable(&self, c: &Candidate) -> Usability;   // Ready | Cooldown(until) | RateLimited(until)
    fn record(&self, c: &Candidate, outcome: Outcome);
}
```

`vr-server` wires a concrete `vr-providers` registry and a concrete `vr-health`
store into `vr-routing` at startup. Everything else in the binary is a detail of
those two implementations.

---

## Part 5 — MVP boundary

### v0.1 — included

**API surface**
- `POST /v1/chat/completions` (streaming + non-streaming)
- `GET /v1/models`
- OpenAI-shaped error bodies and status codes
- Single API key auth (`Authorization: Bearer`), constant-time compare

**Routing**
- Model string resolution: literal `provider/model`, alias, combo name
- Combos as ordered candidate lists with `fallback` strategy
- Config-driven error classification rule table
- Retry (per-status attempts + delay), distinct from failover
- Per-`(provider, model)` cooldown with exponential backoff, capped
- Simple rate-limit window: fixed window per model, configurable RPM/TPM

**Providers**
- Any OpenAI-compatible endpoint via config (base URL, auth header/scheme, models)
- One example OAuth-free provider set in the example config

**Streaming**
- SSE passthrough and translation for OpenAI-format chunks
- Client disconnect detection; stall timeout
- Non-streaming aggregation when `stream: false`

**Operational**
- TOML config with env overrides and hot reload
- Structured logging (tracing), request log to file
- Usage logging (prompt/completion tokens, model, latency, status)
- Embedded static UI: provider status, model list, combo editor, log viewer
- CLI: `serve`, `config validate`, `providers list`, `models`, `status`
- Graceful shutdown; single static binary

### Explicitly postponed (and why)

Several items originally postponed here have since been implemented and are
noted as such; the rest remain future work.

| Feature | Status / why later |
|---|---|
| Anthropic `/v1/messages` (in **and** out) | **Implemented.** Full bidirectional tool use, streaming tool calls, and vision; native Anthropic upstreams via configured `format`. |
| Gemini, Responses-API formats | Later. Translation surface is large; the converter-pair seam is ready. |
| Key-pool strategies (`round-robin` / `least-loaded` / `weighted`) | **Implemented.** Per-provider multi-key pools with 429 backoff and 401/403 auth-fault retirement. |
| Combo-level `round-robin` / `sticky` / `fusion` strategies | Later. `fallback` covers the value proposition. Opt-in measured-latency ordering (`server.combo_latency_ordering`, default off; ≥5 success samples, unmeasured keep relative order, never drops; stats fed every 60s in the background while ordering or auto-combos is enabled and expire after 2h unrefreshed) is implemented as ordering only, not a strategy. |
| Multi-account pools per provider | **Implemented.** See key-pool strategies above. |
| Cost tracking (micro-dollar pricing) | **Implemented.** Per-request cost from a persisted rate table; cost breakdowns and p50/p95/p99 latency. |
| Quota tracking / budget enforcement | **Implemented** as a daily spend cap: `limits.daily_budget_micros` (absent = disabled, zero is a config error). At/over the cap (UTC day, recorded spend cached ≤30s) routing restricts to known-free candidates; none available → 429 `daily_budget_exceeded`. Per-key/per-model quotas remain future work. |
| Capability auto-switch (vision/pdf reordering) | **Implemented** as capability *filtering* for tools and vision: candidates stated incapable (`supports_tools`/`supports_vision` = false) are skipped for requests that need them; unknowns are never skipped and an all-incapable chain keeps its original list. PDF/audio/video filtering remains future work. |
| Model catalog sync (e.g. models.dev) | **Implemented.** `RemoteCatalog` (`Vibe_Radar`) sync in `vr-providers::catalog`; credential-preserving merge, SSRF-guarded new providers, `daily-free` auto-combo. `providers_catalog[]` is consumed narrowly: auto-register only stated keyless + `truly_free` + `openai_compat`; other entries overlay metadata on configured providers only. See Part 6. |
| Provider auto-discovery | **Implemented.** `Vibe Local` UDP + HTTP discovery in `vr-providers::discovery` (`server.auto_discover_local`). |
| Automatic combo generation | **Implemented.** The catalog's `daily_free_chain` builds the `daily-free` runtime combo (alias `free`). |
| OAuth / device-code provider flows | Highest complexity, lowest value for a single-user VPS router. API keys first. |
| Explicit upstream health probes | Availability is error-driven with proactive circuit-breaker recovery; active probing is reserved. |
| Dashboard auth (password/SSO/SAML) | API-key admin auth + CSRF guard **implemented**; password/SSO/SAML remain a deployment concern. |
| Cloud sync, tunnels, MITM, skills, media providers | Out of scope for the project's purpose. |

The v0.1 boundary is chosen so that a single user can point one client at one
endpoint and get working failover across cheap OpenAI-compatible providers,
with a usable UI — nothing more.

---

## Part 6 — Extensibility for discovery, sync, and auto-combos

These three features are the main reason for the trait/data split. Each began as
a reserved extension point; all three are now **implemented** in `vr-providers`
(`discovery` and `catalog`) and driven by background tasks in the CLI serve loop,
with the routing, health, and server crates untouched — exactly the property the
split was designed to guarantee. The original design notes are kept below.

### 1. Provider discovery

**Implemented:** `vr-providers::discovery` scans for `Vibe Local` nodes (UDP
`VIBE_DISCOVER_V1` on port 20131 + an HTTP `GET /v1/models` fallback), ingests
their model lists, and reconciles them into the registry as passthrough OpenAI
runtime providers, removing nodes that stop responding. Gated by
`server.auto_discover_local`; probe targets are injectable for hermetic tests.

**Reserved (original design):** `Provider::discover_models() -> Option<DiscoverySource>`

```rust
enum DiscoverySource {
    Static,                          // models declared in config (v0.1)
    OpenAiModelsEndpoint { url },    // GET /v1/models on the provider itself
    RemoteCatalog { url, mapping },  // a shared catalog (models.dev-style)
}
```

Because models are data attached to a provider, "discovering models" is just
*another source of that data*. Adding it touches `vr-providers` and a new
`vr-discovery` crate; `vr-routing`, `vr-health`, and `vr-server` are untouched.
A provider is free to declare a discovery source that v0.1 ignores — the field
is already on the trait, so nothing breaks later.

### 2. Automatic provider synchronization

**Implemented:** `vr-providers::catalog::sync_remote_catalog` fetches a
`Vibe_Radar` `RemoteCatalog` on a bounded 15s / 2 MB budget and reconciles it into
the registry: existing providers keep their configured transport and auth (only
new models are merged onto a runtime clone), new catalog-only providers are
SSRF-guarded and registered anonymously, and stale ids are removed. The CLI serve
loop runs an initial non-fatal pass plus a periodic task
(`server.remote_catalog_interval_secs`, 30s floor). The swap is atomic because
registry reads are snapshot reads.

**Reserved (original design):** a background task type in `vr-server` that owns exactly one job —
periodically refresh a `DiscoverySource` and hand the result to the registry.

The registry is built as a read-heavy, copy-on-write map behind an `Arc<RwLock>`
(or a generation-indexed snapshot). A swap of the model list is therefore atomic
from the request path's point of view, and in-flight requests keep their old
snapshot. That is the whole trick: sync is *safe* because reads are snapshot
reads, not because sync is careful.

Config stays the source of truth for everything sync does not know — auth,
endpoints, cost tier. Sync only fills in model metadata.

### 3. Automatic model combos

**Implemented:** catalog sync filters `daily_free_chain` to entries that resolve
in the registry and upserts a runtime `Combo` named `daily-free`, registering a
`free` alias when unset; an empty chain removes the combo. The auto-combo is
indistinguishable from a user-authored one on the request path.

**Reserved (original design):** `vr-combo-gen` (future crate) implementing:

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
| Provider discovery | `DiscoverySource` enum + `discover_models()` on the trait | Nothing |
| Catalog sync | Background task + snapshot reads in the registry | Nothing |
| Auto combos | `ComboGenerator` writing `ComboSpec` | Nothing |
| New routing strategy | `SelectionPolicy` impl | `vr-routing` gains a policy enum |
| Explicit health probe | `HealthView` implementation gains a probe writer | Nothing (health is already a trait) |
| New wire format | converter pair in `vr-translate` | Nothing |
| Custom provider behaviour | small crate impl'ing `Provider` | Nothing |

Every row in the last column reads "Nothing" — that is the test this
architecture is designed to pass, and it is the property 9Router does not have.

---

## Open decisions (need your call before implementation)

1. **HTTP stack.** `axum`/`hyper` (ecosystem, slightly heavier) vs a thinner
   `hyper`-only or `actix-web` choice. All satisfy the single-binary goal.
2. **Storage.** SQLite (`rusqlite`) vs a JSON file for state/usage. SQLite scales
   better and is still one compiled-in dependency.
3. **Async runtime scope.** Full Tokio vs a minimal single-threaded executor.
   A small VPS with modest concurrency may not need the multi-thread scheduler.
4. **UI technology.** Vanilla JS vs a precompiled framework output (Lit/Preact).
   Affects binary size and maintenance, not architecture.
5. **Target providers for v0.1's example config** — which 3–5 OpenAI-compatible
   endpoints to ship as worked examples.
