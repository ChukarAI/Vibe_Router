# Changelog

All notable changes to Vibe Router are documented here. The project is
pre-1.0 (0.x): minor versions may change config or wire behavior, and every
such change is called out below.

## Unreleased

- Usage history is retention-bounded: raw rows older than
  `storage.usage_retention_days` (default 90; `0` keeps forever)
  fold into a per-day rollup, so the database stops growing
  without limit while totals, cost breakdowns, and mean latency
  stay exact. Latency percentiles become histogram bucket bounds
  once folded rows contribute. Rows younger than 48 hours and the
  newest 5,000 rows are never folded.

- HTML upstream error bodies are sanitized in client-facing errors.
- `config validate` now reports the full error chain and rejects invalid
  `server.host`, provider `base_url`, and `key_strategy` values.
- The Cloudflare Worker relay script fails closed without a `RELAY_SECRET`.
- Catalog ingestion tolerates numeric `price_micros` and stated latency
  fields (`latency_p50_ms`, `samples`, `success_rate`).
- `env claude-code` emits `ANTHROPIC_MODEL` for the first configured combo.

## 0.1.0

- Initial public release: OpenAI + Anthropic compatible routing gateway,
  health-aware failover, combos and same-model auto-combos, multi-key
  rotation, prompt/stream cache, remote catalog sync, stated model
  metadata (tier/quality/latency) on `/v1/models`, ranked `/v1/assignment`,
  capability filtering, daily budget cap, dashboard, TUI, and MCP server.
