# Per-credential daily budget — design

> **Status: design only. NOT implemented.** Nothing here ships
> today: provider keys are an anonymous pool
> (`auth.secret` / `auth.secrets` / `auth.api_keys` /
> provider `api_keys`), usage rows record provider/model but
> not which credential served, and no per-credential budget
> exists. This doc records the demand evidence and the shape
> an implementation should take once the open decisions at
> the end are approved. It is the upstream twin of
> `named-client-spend-caps.md` (inbound client keys); the two
> subjects must not be conflated.

## Demand

The strongest current signal in comparable gateways is a
declared daily allowance **per upstream credential**, with
skip-and-failover semantics: an operator holds several keys
under one provider, each with a different known daily token
allowance (free tiers especially), and the router keeps
selecting an exhausted key, learning only from a 429
(9Router #6106, Dec 2026; the same gap named in
9router-go #2689). Per-key budgets with reset periods are
table stakes in LiteLLM / OpenRouter / Portkey-class
gateways. Router already has the reactive half — per-key
429 cooldown and pacing in the key pool — but no declared
allowance, so predictable exhaustion is discovered by
failure instead of avoided by accounting.

## Why identity first (again)

A budget needs a credential identity that survives what
operators routinely do to a key list, exactly as with
named clients:

- **Reorder.** Pool identity today is slot index; reordering
  must not move one key's spent allowance onto another.
- **Rotation.** Replacing a leaked key value under the same
  allowance must not reset the day's spend to zero.
- **Duplicates.** The same key value in two slots is one
  upstream allowance; silently splitting its budget across
  two counters would double-count headroom that does not
  exist.

So the unit is a **named credential** inside a provider.
Anonymous pool keys keep working unchanged (cooldown/pacing
only, no budget); naming a credential is additive.

## Proposed config

```toml
[[providers]]
id = "groq"
base_url = "https://api.groq.com/openai/v1"

[[providers.credentials]]
name = "free-a"                  # stable identity; budget key
key_env = "GROQ_KEY_A"           # or: key = "..." (literal)
daily_token_budget = 7000000     # prompt+completion tokens, UTC day

[[providers.credentials]]
name = "free-b"
key_env = "GROQ_KEY_B"
# no daily_token_budget: attributed, not capped
```

- `name`: required, unique within the provider, stable
  across rotation/reorder. Attribution key is
  `provider/name`.
- Exactly one of `key` / `key_env`, mirroring existing
  secret handling. The value is a credential; the name is
  not, and is safe to show on admin surfaces.
- `daily_token_budget`: optional, `> 0` when set (0 is a
  config error, omit to disable). **Tokens first**, not
  dollars: free-tier allowances are stated in tokens, and
  stale price tables must not decide routing. A
  `daily_budget_micros` sibling can reuse the same counter
  later if declared pricing proves trustworthy.
- Duplicate key values across a provider's credentials and
  its anonymous pool are a config error once any credential
  is named (indistinguishable at the wire), as are duplicate
  names. Pure-anonymous configs keep today's semantics.

## Accounting

- `UsageRecord` gains additive `credential: Option<String>`
  (`provider/name`; `None` for anonymous/keyless traffic),
  SQLite schema bump to the next free version (v6 is unit
  pricing) — additive nullable column + index,
  old rows honestly unattributed. Attribution is always on
  for named credentials, capped or not.
- Charge = reported prompt + completion tokens, streaming
  final usage included. When upstream omits usage, charge
  the existing flagged estimate (`usage_estimated`) — never
  zero forever, which would make the budget a lie for
  exactly the providers that hide usage. Estimated charges
  are counted separately in the status shape so the floor
  caveat is visible, mirroring `unknown_spend_rows_today`.
- The counter is a rollup over today's (UTC) usage rows —
  usage rows are the single source of truth, so a restart
  neither resets nor double-counts the allowance. An
  in-memory cache mirrors the daily-budget gate's pattern
  (cheap synchronous check on the request path), refreshed
  on record and at the UTC boundary.
- **Tripwire semantics**, stated plainly: the check reads
  spend recorded *before* the send. Concurrent in-flight
  requests can overshoot by their combined cost; there is
  no pre-authorisation hold in v1. The bound is documented,
  not marketed as a hard financial wall.

## Routing semantics

- Pool selection skips a credential whose recorded spend is
  at/over budget, exactly as it skips a cooling-down key —
  same `blocked` shape, distinct reason
  (`budget_exhausted`, reset at next UTC midnight) so route
  explanation and health can say *why* a key is idle.
- If every credential of a candidate is exhausted, the
  candidate is passed over and failover continues to the
  next combo member — the router must not call upstream
  "just to check".
- Only when no candidate remains does the request fail:
  HTTP 429, code `credential_daily_budget_exceeded`
  (Anthropic `rate_limit_error`), `Retry-After` to the next
  UTC midnight. This is distinct from the global
  `daily_budget_exceeded` and the proposed client
  `client_daily_budget_exceeded`: three scopes, three
  codes, one shared gate evaluation path.
- Affinity pins yield to exhaustion (a pinned model whose
  credentials are all spent fails over and keeps its pin,
  like a blocked pin today). `auto_free_only` chains are
  unaffected in membership; exhaustion is a runtime state,
  not a price class.

## Visibility

- `/api/status` + provider health: per named credential —
  name, budget (null when uncapped), used today, estimated
  rows today, exhausted flag, reset time. Never key values,
  never slot indices as identity.
- Metrics: aggregate skip/rejection counters by error code;
  **no `credential` label in v1** (cardinality + operator
  names published to scrapers), same call as named clients.
- Route explanation gains the `budget_exhausted` outcome
  code; no upstream text, no key material.

## Tests an implementation must bring

1. Config: valid credentials parse; duplicate name and
   duplicate key value (credential/credential and
   credential/anonymous-pool) rejected without echoing the
   key; `key`+`key_env` both/neither rejected;
   `daily_token_budget = 0` rejected; uncapped parses.
2. Accounting: reported usage charges the serving
   credential; streaming final usage charges; missing usage
   charges the flagged estimate and counts separately;
   restart preserves the day's total; UTC boundary resets.
3. Routing: exhausted credential skipped for a sibling;
   all-exhausted candidate fails over to the next combo
   member; nothing left → 429
   `credential_daily_budget_exceeded` + `Retry-After` to
   midnight; boundary at exactly budget; other providers
   and anonymous keys unaffected; affinity pin yields and
   survives.
4. Honesty: status shape fields; no metrics `credential`
   label; explanation names the reason without secrets.
5. Hot reload: add/remove/resize a budget live without
   dropping in-flight requests or resetting recorded spend;
   rotation under the same name keeps attribution.

## Open decisions (owner approval required)

1. **Config placement** — `[[providers.credentials]]` as
   proposed, or a top-level table keyed by provider?
2. **Token vs money first** — tokens-only v1 as designed,
   or micros alongside from day one?
3. **Reset timezone** — UTC day (consistent with the global
   cap) or per-credential reset hour for provider-local
   windows (later refinement either way)?
4. **Estimate charging** — charge flagged estimates as
   designed, or count only reported usage and surface the
   gap?
5. **Overshoot acceptance** — tripwire with in-flight
   overshoot, or a reservation model using estimated prompt
   + `max_tokens`?
6. **Sequencing vs named clients** — upstream credentials
   first (stronger demand signal), inbound named clients
   second, sharing the attribution column design?
