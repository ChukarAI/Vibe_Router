# Weighted combo strategy — design

> **Status: design only. NOT implemented.** Nothing here ships
> today: a combo states `strategy = "fallback"` (declared
> order is a priority ladder) or `strategy = "round_robin"`
> with a `sticky_limit` batch, and `strategy = "weighted"`
> is a loud config error. This doc records the decisions an
> implementation needs before any code lands, in the shape
> of `per-credential-daily-budget.md` and
> `named-client-spend-caps.md`. The per-combo budget twin is
> `per-combo-budget.md`.

## Problem

Round-robin spreads load evenly. Operators routinely want an
uneven split instead: 70% to a cheap-but-slower member, 30%
to a fast paid one; most traffic to a large free allowance,
a trickle to a second provider to keep it warm and measured.
Today the only spellings are a fallback ladder (first member
takes everything it can serve) or even rotation — neither
states a ratio, and approximating one by repeating a member
in the list is exactly the kind of silent hack the combo
surface refuses elsewhere (duplicate round-robin members
dedupe for rotation; a repeated name states nothing).

## Decision 1 — algorithm: smooth vs batch

Two deterministic candidates (random selection is rejected:
distribution must be reproducible in tests and explainable
from the route trail, not a dice roll nobody can audit).

- **Smooth weighted round-robin** (the nginx algorithm):
  each selection adds every member's weight to its current
  score, picks the highest, subtracts the total weight from
  the pick. Weights 3:1 yield A A B A A A B A…, interleaved
  as evenly as the ratio allows. Load spreads at request
  granularity; no member is hammered in a burst.
- **Batch (generalised sticky)**: each member serves a run
  proportional to its weight before rotation advances —
  3:1 yields A A A B A A A B…. This is today's
  `sticky_limit` semantics with per-member batch sizes.
  Bursty by construction, but cache-friendly: consecutive
  requests land on one member, which is what provider
  prompt caches and session locality want.

**Recommendation: smooth.** The stated purpose of a weighted
combo is load ratio, and batch bursts defeat it at exactly
the timescale providers rate-limit on. Batch remains the
right answer only if the owner's primary use is prompt-cache
locality — in which case round-robin with a sticky batch
already covers the even case and weighted-batch is a smaller
step. This choice drives Decision 4, so it comes first.

Counting point, whichever algorithm: today's rotation counts
**successes at completion** and orders at dispatch, so a
failed member never consumes its batch and the serving
member becomes current. Weighted should keep that contract —
the ratio describes who *served*, not who was tried — which
for smooth WRR means the score update applies to the serving
member on success, not to the dispatched head on selection.
That variant needs its distribution proven by test under
failover (a member that always fails must not accumulate
score debt that floods it when it recovers; cap or decay
the accumulated score — an implementation detail the test
must pin).

## Decision 2 — weight surface

Where the numbers live. Options:

- **Parallel array**: `models = ["a/x", "b/y"]`,
  `weights = [3, 1]` on the combo. Additive everywhere:
  config, runtime-combo API, dashboard editor, CLI, stored
  JSON all keep `models` as plain strings. Validation must
  reject a length mismatch loudly, and every edit surface
  must keep the two arrays in step (the dashboard editor
  edits one text field today — weights need their own
  input, and a models edit that changes the count without
  touching weights must error, not truncate).
- **Member objects**: `models = [{ model = "a/x", weight = 3 }, …]`.
  Cleaner long-term (a member can grow more stated
  properties), but it changes the shape of `models` on every
  surface at once — config, API, dashboard, CLI, identity
  fingerprint, stored runtime combos — and every consumer
  that treats members as strings.

**Recommendation: parallel array** for v1, `weights` valid
only with `strategy = "weighted"` (stated without it = loud
error, the `sticky_limit` rule), each weight an integer in
`1..=1000` (see Decision 3 for zero), absent `weights` under
weighted = error (a weighted combo with no weights states
nothing). Runtime API follows the preserve-on-omit /
explicit-null-clears contract the strategy fields already
have. The identity fingerprint includes strategy + weights,
so a ratio change purges the prompt cache like a member
change does.

## Decision 3 — zero weight

Is `weight = 0` a config error, or a **drain** spelling:
the member never starts a request but stays in the failover
tail behind every weighted member? Drain is operationally
real (deprecate a member without deleting it, keep it as
last resort), and round-robin has no equivalent today —
removing the member is the only drain, which also removes
the fallback. The risk is a silently dead member an operator
believes is serving.

**Recommendation: allow zero as drain**, with the dashboard
and `vibe-router combos` stating it (`weighted 3:1:0`,
zero-weight members badged drained), route explanation
naming the strategy, and all-zero weights rejected at load
(a combo that can never start is a typo, not a policy).
If the owner prefers zero-as-error, drain stays
remove-the-member and this decision collapses to validation.

## Decision 4 — sticky interaction

Does `sticky_limit` mean anything under weighted?

- Under **smooth** (recommended): no. Interleaving is the
  point; a batch multiplier reintroduces bursts. Reject
  `sticky_limit` with `strategy = "weighted"` loudly, like
  fallback today.
- Under **batch**: `sticky_limit` is the batch unit —
  member run length is `weight × sticky_limit` successes.
  That gives a second knob (ratio × burst size) whose
  interaction operators will misjudge; if batch wins
  Decision 1, consider fixing the unit at 1 and letting
  weights carry the whole statement.

**Recommendation: reject under smooth**, revisit only with
evidence someone needs burst control on a weighted combo.

## Semantics that follow existing rules (not open)

- **Affinity exempt**, exactly like round-robin: a session
  pin would defeat the stated ratio. Server-side exemption
  for a directly requested weighted combo (no marker, no
  cache skip, stray affinity headers inert); a client
  `models[]` list naming it keeps affinity, as today.
- **Latency ordering exempt**, like round-robin: measured
  latency must not silently override the stated ratio.
  Explicit client `provider.order` / `provider.sort` still
  reorder, as they do over rotation.
- **Client `models[]` lists never rotate**: list order is
  the client's ranking; a weighted entry serves in declared
  order inside its segment.
- **Failover**: the picked member starts; the declared order
  wraps behind it (zero-weight members last, in declared
  order), each member tried once per pass under the existing
  attempt caps. Gates (cooldown, capability, data policy,
  price ceiling, budget) skip members exactly as over
  rotation, and the serving member is what counting records.
- **Prompt cache**: cache hits replay without consuming
  distribution state (the round-robin rule); identity
  changes purge. A hit therefore skews the served ratio
  toward whoever answered first — stated, not hidden.
- **count_tokens**: the count head is the member the next
  request would start on, read without advancing state;
  the combo-strategy header states `weighted`.
- **State**: in-memory only, keyed by combo name + member
  id (identity, not index — reorder keeps scores on their
  members, removal clamps), bounded entries with eviction
  restarting distribution like a restart does. Hot reload
  keeps state; a weight change rescales rather than resets
  (pin by test).
- **Visibility**: `x-vibe-router-combo-strategy: weighted`
  (+ `x-vr-` alias, CORS-exposed), route explanation
  `combo_strategy: "weighted"` with the weights stated,
  `/api/combos` + dashboard badge + CLI column show the
  ratio. No metrics label per combo (cardinality rule).
- **Duplicate members** under weighted: reject at load
  (two entries for one member with different weights state
  a contradiction; same weight is a typo). Fallback and
  round-robin keep today's dedupe behaviour.

## Tests an implementation must bring

1. Config/API: weighted parses; weights without weighted,
   weighted without weights, length mismatch, weight
   `> 1000`, all-zero, duplicate members, and
   `sticky_limit` under weighted all reject loudly;
   preserve-on-omit / explicit-null-clear on the runtime
   API; dashboard editor round-trips the ratio.
2. Distribution: 3:1 over 400 successes lands within one
   request of 300:100 and interleaves (no run longer than
   the smooth bound); 1:1 equals round-robin sticky 1;
   zero-weight member never starts, serves only on
   failover; failure of the head does not consume ratio
   and a recovered member is not flooded.
3. Exemptions: affinity does not engage on a direct
   weighted combo (no marker, cache HIT on repeat, stray
   headers inert) and does engage via `models[]`; latency
   ordering does not reorder; count_tokens head follows
   the next pick without advancing it.
4. Identity/state: reorder keeps scores, removal clamps,
   weight change purges cache and rescales state, restart
   restarts distribution, eviction bound holds.
5. Honesty: strategy header + explanation + combos
   surfaces state the ratio; cache-hit skew is documented
   behaviour, pinned by test.

## Open decisions (owner approval required)

1. **Algorithm** — smooth WRR (recommended) or batch?
2. **Weight surface** — parallel `weights` array
   (recommended) or member objects?
3. **Zero weight** — drain spelling (recommended) or
   config error?
4. **Sticky under weighted** — reject (recommended under
   smooth) or batch unit?
5. **Weight bounds** — `1..=1000` (0 = drain) or a
   different range; are fractional ratios (0.7/0.3) wanted
   as floats instead of integer ratios?
6. **Sequencing** — before or after per-combo budget
   (`per-combo-budget.md`)? They share the combo surface
   and the dashboard editor; landing one first sets the
   editor pattern for the other.
