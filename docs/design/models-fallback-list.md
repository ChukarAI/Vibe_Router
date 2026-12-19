# `models[]` fallback list — design

> **Status: implemented (wave 48 batch B), operator opt-in
> default off.** `strategy.allow_client_model_lists = true`
> enables it; while off, a request carrying `models` is a
> loud 400 naming the switch (never forwarded verbatim,
> never dropped-and-signalled as before). The four open
> decisions below were taken as the conservative/proposed
> defaults and are recorded under "Decisions taken" — the
> owner can flip the opt-in default (or the switch in a
> deployment config) without further code. Multipart
> transcriptions are the one surface exception: a form
> carries no JSON list (the `provider.max_price`
> precedent), so a `models` form part still forwards
> verbatim there.

## Demand

OpenRouter-style clients send `models: ["a/model", "b/model"]`
as an ordered fallback list beside (or instead of) `model`.
It is the remaining client-compatibility gap next to provider
preference (`provider.order/only/ignore/allow_fallbacks`,
shipped wave 45): preference reorders *providers of one
model*; `models[]` chains *different models*, which only the
client can rank for its own quality/cost trade-off.

## Semantics (as implemented)

- **Ingress (all JSON surfaces):** parse `models` at the same
  place provider preference is parsed. It must be a non-empty
  array of non-empty strings, capped at 16 entries
  (matching the dropped-fields cap discipline); anything else
  is a loud 400 in the surface envelope, never silently
  ignored. Duplicates collapse to first occurrence.
- **Relation to `model`:** if both are present, `model` must
  equal `models[0]` or the request is a loud 400 (two
  different primaries is a client bug, not a merge rule). If
  only `models` is present, `models[0]` is the requested
  model for echo, usage attribution, and affinity identity.
- **Resolution:** each entry resolves exactly like a direct
  `model` request (combo, alias, auto, or concrete
  `provider/model`), and the chains concatenate in order,
  deduplicated by concrete candidate (first occurrence wins).
  An entry that resolves to nothing is a loud 400 naming it —
  silently skipping a typo'd fallback would hide exactly the
  failure the list exists to survive. (Alternative considered:
  skip-and-signal; rejected for the same reason unknown
  `provider.only` slugs are loud.)
- **Gates unchanged:** data-policy, price-ceiling, daily
  budget, capability, context, and provider-preference gates
  apply per candidate after concatenation, exactly as for a
  combo. Preference can only narrow/reorder; `models[]` must
  not widen past operator policy either.
- **Affinity/cache:** the requested-model identity is
  `models[0]`; the full list is part of the prompt-cache key
  (a different fallback list is a different routing request),
  carried in an internal marker like `_vibe_provider_pref`,
  stripped before any upstream send. Affinity promotion stays
  inside its capability/context tier and must not promote a
  later list entry ahead of an earlier entry's tier — list
  order is the client's stated ranking, stronger than a warm
  cache. (This is the one place list order differs from combo
  order, where affinity promotion is the point.)
- **Explanation/telemetry:** route explanation gains the list
  as the combo label (`models[0]` + count), served model and
  failovers report as today. `x-vibe-dropped-fields` no
  longer names `models` once interpreted.

## Caller-access question

There is no per-client-key model ACL today: any authenticated
client can already address any `provider/model` directly, so
`models[]` grants no *new* reach. What it changes is spend
shape: a client-defined chain can fall through to a paid
model an operator-curated combo would never have included,
bounded only by the daily budget gate and price ceiling.
That is why honouring it is an operator opt-in
(`strategy.allow_client_model_lists`), default off for
parity with other client-routing controls — see
"Decisions taken" below.

## Decisions taken (wave 48, conservative defaults)

1. **Operator opt-in default: off**
   (`strategy.allow_client_model_lists = false`). The
   proposed default, kept pending the owner's call: the
   implementation is complete and tested with the switch
   on, but no deployment honours client lists until the
   operator enables it. While off the refusal is loud and
   names the switch, checked before the prompt cache (a
   cached list answer must not outlive the opt-in being
   turned off) and again in the driver.
2. **Entry cap 16; combos/auto entries allowed.**
   Resolution is uniform, as proposed. Entries are
   trimmed, duplicates collapse to first occurrence,
   per-entry cap 512 bytes (the `model` cap).
3. **Unknown entry: loud 400 naming it** (including an
   entry resolving to an empty combo), as proposed —
   never skip-and-signal, no upstream contacted.
4. **Affinity vs list order: list order wins**, as
   proposed — and the same segment boundary binds
   measured-latency ordering, prefix spill, and
   `provider.sort` (sort orders inside one entry's chain,
   never a cheaper later entry ahead of the primary).
   Explicit whole-chain instructions keep their existing
   precedence: `provider.order`/`only`/`ignore`,
   capability/context demotion, the budget gate, and
   judge-retry rotation. Affinity-active multi-entry lists
   skip the prompt cache get+put, like multi-member
   combos.

Left for the owner: only decision 1's default (flip the
config switch per deployment, or change the default in
code). Nothing else in this design is unimplemented.

## Related deferral: prompt-cache key provider opt-in

`prompt_cache_key` already works where it can: it is an
affinity identity (header > `prompt_cache_key` > prefix
fingerprint), forwards verbatim to OpenAI-shaped upstreams,
and is a loud failover toward native shapes that cannot
express it. The remaining piece is per-provider opt-in
stripping for OpenAI-shaped providers that reject the unknown
field — that needs a provider capability declaration
(`supports_prompt_cache_key` or similar) so stripping is an
operator statement, not a guess; once it exists, a stripped
key signals via `x-vibe-dropped-fields` like any other drop.
Deferred until a real provider is known to reject it:
stripping by default would silently lose the cache benefit
the field exists for.
