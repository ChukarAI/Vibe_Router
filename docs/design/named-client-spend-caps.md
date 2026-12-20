# Named-client spend caps — design

> **Status: design only. NOT implemented.** Nothing in this document
> ships today: there is no `[[server.clients]]` config, no per-client
> budget, and no client column in usage storage. This doc records the
> scout verdict (design-doc-only) and the shape an implementation
> should take if the owner approves the open decisions at the end.
> Until then, the only spend cap is the global
> `limits.daily_budget_micros`, and the only per-key caps are the
> fairness caps in `[limits.per_api_key]` (concurrency, in-flight
> body bytes, RPM).

## Problem

Client API keys (`server.api_keys` / `server.api_key_env`) are
anonymous slots. The fairness caps can key on slot identity because
they are ephemeral: a concurrency permit or an RPM window that resets
on reorder or restart is a shrug. Money is different. A per-key
*daily spend* cap needs an identity that survives the things operators
routinely do to a key list:

- **Reorder.** Keys are a list; identity today is effectively the
  slot index (or the key value). Reordering the list must not move
  one client's spent budget onto another client.
- **Rotation.** Replacing a leaked or aged key value must not reset
  the client's accumulated spend to zero — that would make rotation a
  budget-reset button.
- **Duplicates.** Today duplicate configured keys deliberately share
  one fairness identity. For money, two slots holding the same key
  value are indistinguishable at the wire; silently merging or
  silently splitting their budgets are both wrong answers to present
  as fact.

Spend attribution therefore needs a *named client* identity model
first. Approximating it on anonymous slots would produce numbers that
look precise and are not — the failure mode this project refuses
elsewhere (unpriced spend is "unknown", never $0).

## Rejected shortcut

Adding a uniform `daily_budget_micros` field to
`[limits.per_api_key]` — same cap for every key slot — was considered
and **rejected**. It inherits every identity problem above: the cap
would follow slot position or key value, rotation would reset it,
and duplicates would share it invisibly. The rejection is pinned by
test: `limits.per_api_key.daily_budget_micros` is an unknown-field
config error today (see the schema test constructing exactly that
TOML in `crates/vibe-router-config/src/schema.rs`). Any future
implementation must delete that pin deliberately, as part of landing
named clients — not relax it as a drive-by.

## Proposed config

```toml
[[server.clients]]
name = "assembly"                 # stable identity; the budget key
key_env = "VIBE_CLIENT_ASSEMBLY"  # or: key = "..." (literal)
daily_budget_micros = 2000000     # $2/day, UTC day; omit = uncapped

[[server.clients]]
name = "chat"
key_env = "VIBE_CLIENT_CHAT"
# no daily_budget_micros: attributed, not capped
```

- `name`: required, unique, stable across rotation and reorder. This
  is the identity spend is attributed to and the cap is enforced
  against. Renaming a client is a new identity (see open decisions).
- Exactly one of `key` (literal) or `key_env` (environment variable
  name), mirroring how provider secrets and `server.api_key_env`
  already work. The key value is a credential; the name is not.
- `daily_budget_micros`: optional, `> 0` when set (0 rejected, same
  as the global cap; omit to disable). Micro-dollars, UTC day,
  consistent with `limits.daily_budget_micros`.

### Coexistence with `api_keys`

`server.api_keys` / `server.api_key_env` keep working unchanged:
anonymous slots, fairness caps only, no spend attribution beyond the
global total. Named clients are additive — a deployment can mix both,
migrate key by key, or never adopt clients at all. Open mode (no
keys, no clients) is untouched.

### Duplicate keys are a config error

The same key value may not appear twice across the union of
`api_keys`, `api_key_env`, and all clients' `key`/`key_env` — whether
the duplicate is client-vs-client or client-vs-anonymous. At the wire
the two are indistinguishable, so attribution would be a coin flip;
the config loader rejects it with an error naming the colliding
entries (names/slots, never the key value). This is stricter than
today's duplicate-sharing fairness behaviour, and only applies once
any client is configured; pure-`api_keys` configs keep today's
semantics. Duplicate client *names* are likewise a config error.

## Identity threading

Authentication resolves a presented key to an identity enum —
`Anonymous(slot)`, `Client(name)`, or open-mode `None` — once, at the
auth extractor, alongside the existing per-key fairness permit. The
identity travels with the request context through routing into the
usage-recording path; it is never re-derived from headers downstream.
Admin keys remain a separate axis and never attribute spend.

## Storage: `UsageRecord.client`, next free schema version

- `UsageRecord` gains an additive `client: Option<String>` field
  (the client name; `None` for anonymous/open traffic).
- SQLite schema bumps to the next free version (v5 is `usage.operation`, v6 unit pricing) with an additive nullable `client`
  column on the usage table plus an index supporting the daily
  rollup below. Additive only: existing rows read back with
  `client = NULL` (pre-client history stays honestly unattributed —
  never backfilled by guesswork). The existing newer-schema refusal
  protects older binaries from a newer-schema database.
- **Attribution is always on** for named clients, capped or not:
  recording who spent is what makes a later cap meaningful from day
  one instead of starting blind. (Anonymous traffic stays
  unattributed by construction.)

## Spend query

Per-client daily spend is a `GROUP BY client` rollup over today's
(UTC) usage rows, summed in micro-dollars with the same saturating
arithmetic as the global aggregate. The gate reads the rollup for the
request's client only; the status surface reads all clients. No
separate counter table — usage rows are the single source of truth,
so a restart cannot lose or double-count spend.

## Gate

- The budget gate becomes an enum over scope — `Global` vs
  `Client(name)` — sharing one evaluation path (known-free
  restriction, then rejection) rather than two parallel
  implementations that can drift.
- Evaluation is **request-scoped**: the client's spent-so-far is read
  once per request (not per attempt), so failover within a request
  cannot re-trip or un-trip the gate mid-chain.
- **Tripwire semantics:** the cap is checked against spend recorded
  *before* the request. A request that crosses the cap in flight
  completes and is recorded in full; the *next* request is the one
  restricted/rejected. There is no mid-stream cutoff and no
  pre-authorisation hold — the overshoot bound is one request's
  cost, stated plainly rather than hidden. (Same semantics as the
  global cap today.)

## Error surface

When a capped client is over budget and no known-free candidate is
available (mirroring the global cap's free-only restriction first):

- HTTP 429, error code `client_daily_budget_exceeded` (Anthropic
  surface: `rate_limit_error`), distinct from the global
  `daily_budget_exceeded` so clients and dashboards can tell "you
  are capped" from "the deployment is capped".
- `Retry-After` set to the seconds until the next UTC midnight —
  the moment the window actually resets, not a nominal backoff.
- **Precedence:** if both the global and the client cap are tripped,
  the global error wins (it is the binding constraint for everyone;
  the client error would imply waiting for a reset that does not
  unblock them if the global window differs — today both are UTC
  days, but the precedence rule is stated so it survives any future
  window change).

## Unpriced honesty

Unpriced models have unknown cost, and unknown is never $0 — that
rule does not bend for clients. A client's recorded spend is a
*floor*: unpriced rows attributed to the client are counted
separately and surfaced, exactly as the global
`unknown_spend_rows_today` does today. The cap enforces against the
known floor; it cannot enforce against cost nobody stated, and the
status shape says so instead of implying otherwise:

```jsonc
"clients": [
  {
    "name": "assembly",
    "daily_budget_micros": 2000000,   // null when uncapped
    "spent_today_micros": 1234567,    // known-cost floor
    "unknown_spend_rows_today": 3,    // unpriced rows: floor caveat
    "capped": false                   // gate currently tripped
  }
]
```

## Visibility

- **`/api/status`: yes** — per-client name, cap, spent floor,
  unknown-row count, capped flag (shape above). Names are operator
  chosen labels, safe to show on the admin surface.
- **Prometheus metrics label: no (v1).** A `client` label multiplies
  series cardinality by client count on every spend/request metric
  and publishes operator-chosen names to whatever scrapes metrics.
  Aggregate counters (rejections by error code) still count client
  cap trips; per-client series wait for a deliberate decision.

## Tests an implementation must bring

1. Config: valid clients parse; duplicate name rejected; duplicate
   key value (client/client and client/`api_keys`) rejected without
   echoing the key; `key`+`key_env` both set rejected; neither set
   rejected; `daily_budget_micros = 0` rejected; uncapped client
   parses; the pinned `per_api_key.daily_budget_micros` rejection
   still holds.
2. Auth/identity: client key resolves to `Client(name)`; anonymous
   key still resolves to its slot; rotation (same name, new key
   value) keeps prior spend attributed; reorder changes nothing.
3. Storage: a pre-bump database migrates additively (old rows
   `client NULL`); new rows round-trip the client name;
   newer-schema refusal intact.
4. Gate: under cap serves; crossing request completes, next request
   restricted to known-free, then 429 `client_daily_budget_exceeded`
   with `Retry-After` to UTC midnight; other clients and anonymous
   keys unaffected; global+client both tripped → global error;
   uncapped client never gated but always attributed.
5. Honesty: unpriced rows increment the client's
   `unknown_spend_rows_today` and never the spent floor; status
   shape matches the documented fields; metrics expose no `client`
   label.
6. Hot reload: adding/removing a client or resizing a cap takes
   effect without dropping in-flight requests or resetting recorded
   spend.

## Open decisions (owner approval required before implementing)

1. **Config placement** — `[[server.clients]]` as proposed, or a
   top-level `[[clients]]` table?
2. **Multi-key per client** — one key per client (v1 as designed),
   or several keys (e.g. per-device) sharing one name and budget?
3. **Rename/rotation policy** — rename = new identity with fresh
   budget (as designed), or a supported rename that carries history?
   Is key rotation under the same name sufficient?
4. **Visibility** — status-only as designed, or also a Prometheus
   `client` label despite cardinality/name exposure?
5. **Precedence and code name** — global-over-client precedence and
   `client_daily_budget_exceeded` as the wire code: approved?
6. **Rollup history** — daily `GROUP BY` over usage rows only, or
   retained per-client daily rollups for history beyond raw-row
   retention?
7. **Tripwire acceptance** — one-request overshoot with no
   pre-authorisation hold: acceptable, or is a stricter reservation
   model required?
8. **CLI snippets** — should `vibe-router env …` gain per-client
   snippet generation (name-aware), or stay key-only?
