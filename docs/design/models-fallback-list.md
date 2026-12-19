# `models[]` fallback list — design

> **Status: design only. NOT implemented.** A client-sent
> top-level `models` array today is not interpreted: toward an
> OpenAI-shaped upstream it forwards verbatim (the upstream
> may reject it), and toward a native Anthropic/Gemini/Ollama
> candidate it is dropped and named in
> `x-vibe-dropped-fields`. This doc records the shape an
> implementation should take once the open decisions at the
> end are approved. Half-implementing it (interpreting the
> list on one surface, or without the gate interactions
> below) would be worse than the current loud signal.

## Demand

OpenRouter-style clients send `models: ["a/model", "b/model"]`
as an ordered fallback list beside (or instead of) `model`.
It is the remaining client-compatibility gap next to provider
preference (`provider.order/only/ignore/allow_fallbacks`,
shipped wave 45): preference reorders *providers of one
model*; `models[]` chains *different models*, which only the
client can rank for its own quality/cost trade-off.

## Proposed semantics

- **Ingress (all surfaces):** parse `models` at the same
  place provider preference is parsed. It must be a non-empty
  array of non-empty strings, capped (proposed: 16 entries,
  matching the dropped-fields cap discipline); anything else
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

## Caller-access question (the blocker)

There is no per-client-key model ACL today: any authenticated
client can already address any `provider/model` directly, so
`models[]` grants no *new* reach. What it changes is spend
shape: a client-defined chain can fall through to a paid
model an operator-curated combo would never have included,
bounded only by the daily budget gate and price ceiling.
Whether that needs an operator opt-in
(`strategy.allow_client_model_lists`, proposed default off
for parity with other client-routing controls, or on for
OpenRouter compatibility) is an owner decision, as is
whether list entries may name combos/auto (proposed: yes,
resolution is uniform) or only concrete models.

## Open decisions

1. Operator opt-in default (off vs on).
2. Entry cap (16 proposed) and whether combos/auto entries
   are allowed.
3. Unknown entry: loud 400 (proposed) vs skip-and-signal.
4. Affinity vs list order (list order wins, proposed).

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
