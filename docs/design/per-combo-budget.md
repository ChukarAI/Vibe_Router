# Per-combo daily budget — design

> **Status: design only. NOT implemented.** Nothing here ships
> today: the only spend cap is the global
> `limits.daily_budget_micros`. This doc records the
> decisions an implementation needs before any code lands,
> in the shape of `named-client-spend-caps.md` and
> `per-credential-daily-budget.md`. The weighted-strategy
> twin is `weighted-combo-strategy.md`; the three budget
> scopes (global, per-client, per-credential, per-combo)
> must not be conflated — each has its own identity and,
> where it fails a request, its own error code.

## Problem

A combo is a named routing policy — often a named *purpose*
(`boss`, `cheap`, `daily-free`). The global daily cap
protects the wallet as a whole, but one purpose can eat the
whole day: an agent loop on the `code` combo starves the
`chat` combo by noon, and the operator's only lever is
lowering the global cap for everyone. A per-combo daily
budget states the allowance where the purpose is named.

Unlike named clients and named credentials, the identity
already exists: combos are named, usage rows already record
the combo that served (`usage.combo`, and the rollup carries
it), and the dashboard/CLI already list combos by name. No
new identity model is needed — which is why this is the
cheapest of the budget scopes to land, and why its open
decisions are about semantics, not attribution plumbing.

## Recommendation in one line

Mirror the global cap per combo: **`daily_budget_micros` on
the combo, UTC day, recorded-cost accounting, restrict to
known-free members once exhausted, 429 only when no
known-free member remains** — with a distinct error code.
The decisions below are the points where mirroring is a
choice rather than a given.

## Decision 1 — unit and accounting (mirror global)

- `daily_budget_micros`: micro-dollars, `> 0` when set
  (0 is a config error, omit to disable — the global rule),
  over the UTC day.
- Charge = the usage row's recorded `cost_micros` for rows
  attributed to the combo. Pricing is whatever priced the
  row (operator rate, declared `price_micros`, frontier
  estimate); **unpriced rows accrue nothing and the spend
  figure is a floor**, stated wherever the number is shown
  (the `unknown_spend_rows_today` honesty rule, per combo).
  Cache hits cost a true 0 and charge 0.
- **Tripwire semantics**, as global: the gate reads spend
  recorded before the send; concurrent in-flight requests
  can overshoot by their combined cost. No reservation hold
  in v1; the bound is documented, not marketed as a hard
  financial wall.
- Counter is a rollup over today's usage rows (single
  source of truth; restart neither resets nor
  double-counts), with the same in-memory refresh pattern
  as the global gate. The spend query gains a combo
  dimension (`get_spend_micros_since` grows a sibling, not
  a signature break for existing callers).

Tokens instead of micros was considered and rejected for
v1: the global cap, the cost column, and the dashboard all
speak micros, and a combo budget that cannot be compared
with the global one invites arithmetic errors. (Per-
credential budgets argue tokens-first because free-tier
allowances are stated in tokens; combo purposes are stated
in money.)

## Decision 2 — exhausted behaviour: restrict-to-free vs hard-fail

- **Restrict to known-free** (the global behaviour): once
  the combo's recorded spend reaches its cap, candidates
  narrow to members stated free (unknown is not free);
  the request still serves if a free member can, and fails
  only when none remains. Degraded, not dead.
- **Hard-fail**: every request to an exhausted combo 429s
  until UTC midnight, free members included. Predictable,
  and the right answer when the combo's purpose *is* the
  spend (a paid-only quality ladder whose free member
  answering silently would be a quality lie).

**Recommendation: mirror global (restrict-to-free) as the
only v1 behaviour.** One gate semantics across scopes is
worth more than the extra knob; if hard-fail demand appears,
it arrives as an explicit per-combo
`on_exhausted = "free_only" | "fail"` field, never as a
changed default. Note the interaction either way: when both
global and combo caps are exhausted, the restriction is the
union (known-free only) and the error code names the combo
cap when the combo is the binding one (Decision 4).

## Decision 3 — placement

- **On the combo** (`[[combos]] daily_budget_micros = …`,
  runtime-combo API field of the same name): the budget
  travels with the purpose, the dashboard editor edits it
  beside strategy/sticky, preserve-on-omit /
  explicit-null-clears like the other combo fields, and a
  runtime combo shadowing a file combo inherits the file
  budget on omit (the wave-52 preserve rule).
- **In `[limits]`** (`[limits.combo_budgets] code = …`):
  keeps money policy in one table, but splits a combo's
  definition across two places, cannot budget a runtime
  combo created from the dashboard, and a budget naming a
  nonexistent combo is a dangling policy that must error
  or silently do nothing.

**Recommendation: on the combo.** Runtime combos are
first-class purposes; their budget must be stateable where
they are created. The dashboard editor gains a budget field
(micros in, dollars displayed — never a float round-trip
through the API).

## Decision 4 — error code and explanation

- HTTP 429, code **`combo_daily_budget_exceeded`**,
  `Retry-After` to the next UTC midnight, Anthropic
  envelope `rate_limit_error`. Distinct from global
  `daily_budget_exceeded` (and the proposed client/
  credential codes): four scopes, four codes, one shared
  gate evaluation path. The message names the combo and
  the reset, never a spend figure a client could probe
  (the figure is admin-surface information).
- Route explanation: members skipped by the restriction
  carry the existing `skipped_budget` outcome; the trail
  head states the combo budget bound the walk (additive v1
  field, like `member_budget_exhausted` — which is a
  different thing: per-member elapsed/send caps, not
  money; the naming collision is noted here so the
  implementation does not reuse the flag).
- Usage row for the refusal records
  `error_code = "combo_daily_budget_exceeded"` and charges
  nothing (a refused request is not spend, and must not
  demote members in measured aggregates).

## Decision 5 — name identity and attribution scope

The combo **name** is the budget identity. Consequences to
approve explicitly:

- **Rename = new budget.** Spend stays with the old name's
  rows; the renamed combo starts the day at zero. There is
  no rename operation today (delete + create), so this is
  the delete/create rule stated plainly.
- **Delete + recreate same name inherits today's spend.**
  Rows are keyed by name; recreating `code` at 18:00 does
  not refund the morning. This is the anti-reset property
  budgets need (rotation must not reset, per the named-
  client doc) — and it must be stated in the dashboard
  delete confirmation once budgets exist.
- **Runtime shadow of a file combo shares the budget**:
  same name, same rows, same cap (the effective combo's
  stated budget wins, preserve-on-omit per Decision 3).
- **Alias to a combo charges the combo**: the alias is a
  spelling of the purpose, not a separate one.
- **Client `models[]` list entries**: a list naming a
  budgeted combo must not be a bypass. Recommendation:
  the gate and the charge follow the *serving candidate's
  originating combo* wherever it was reached — direct,
  alias, or list entry — and the usage row's combo
  attribution must record that origin (today a multi-entry
  list row labels the list, so attribution needs the
  originating combo recorded additively, or the charge
  silently lands nowhere). The alternative (budget binds
  only direct requests) is simpler and is a documented
  hole; not recommended.
- **Nested combos** (a member naming another combo, where
  expansion allows it): charge the innermost named combo
  that stated a budget, or every budgeted ancestor?
  Recommendation: innermost only — double-charging one
  request against two purposes makes both figures lie
  about what that purpose spent. Pin by test either way.
- **Generated auto-combos** (`auto`, `auto/cheap`, …)
  cannot carry a budget in v1: they regenerate, their
  names are reserved, and the global cap already bounds
  them. Stating one is a config error, not a no-op.

## Visibility

- `/api/combos` + dashboard combo list + `vibe-router
  combos`: budget (null when uncapped), spent today,
  exhausted flag, unpriced-rows-today floor caveat. The
  editor edits the cap; the list badges an exhausted combo
  like it badges strategy.
- `/api/status`: aggregate exhausted-combo count beside the
  global budget block; no per-combo metrics label
  (cardinality rule, same call as named clients).
- Usage export already carries `combo` + `cost_micros`, so
  an operator can audit a combo's day from the export
  without a new surface.

## Tests an implementation must bring

1. Config/API: budget parses on file and runtime combos;
   0 rejected; budget on a generated auto-combo rejected;
   preserve-on-omit / explicit-null-clear; shadow inherits
   on omit; dashboard editor round-trips micros exactly.
2. Accounting: served rows charge the combo (direct, alias,
   list entry, nested-innermost); cache hits charge 0;
   unpriced rows charge 0 and count toward the floor
   caveat; restart preserves the day; UTC boundary resets;
   delete + recreate same name inherits spend, rename does
   not.
3. Routing: at cap, paid members skip and a known-free
   member serves; no free member → 429
   `combo_daily_budget_exceeded` + `Retry-After` to
   midnight; boundary at exactly the cap; global and combo
   caps compose (union restriction, binding code named);
   other combos and direct models unaffected; affinity pin
   yields to the restriction and survives it.
4. Honesty: status/combos shapes state spent + floor
   caveat; explanation names the binding budget without a
   spend figure; refusal row charges nothing and does not
   demote members.
5. Hot reload: add/remove/resize a budget live without
   resetting recorded spend or dropping in-flight requests.

## Open decisions (owner approval required)

1. **Exhausted behaviour** — restrict-to-known-free
   mirroring global (recommended), hard-fail, or the
   `on_exhausted` knob from day one?
2. **Placement** — on the combo (recommended) or
   `[limits.combo_budgets]`?
3. **Error code** — `combo_daily_budget_exceeded`
   (recommended) as its own code, or reuse
   `daily_budget_exceeded` with the combo named in the
   message?
4. **Attribution scope** — gate+charge follow the serving
   candidate's originating combo including `models[]`
   entries (recommended), or direct/alias requests only?
5. **Nested combos** — innermost budgeted combo charges
   (recommended) or every budgeted ancestor?
6. **Sequencing** — before or after weighted strategy
   (`weighted-combo-strategy.md`)? Shared combo surface
   and dashboard editor; also relative to named-client /
   per-credential budgets, which need identity work this
   scope does not.
