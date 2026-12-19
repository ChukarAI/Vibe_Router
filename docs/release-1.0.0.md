# Vibe Router 1.0.0 — release rehearsal

> **Prep only.** Owner-approved version 1.0.0, introduction
> 1 Jan 2027. Nothing here has happened yet: no version bump, no
> tag, no publish until the release wave. This file is the rehearsal
> checklist, the user-facing notes draft, and the changelog move
> plan, kept in-repo so the release wave is mechanical.

## Changelog move (release wave, mechanical)

- `CHANGELOG.md`: rename `## Unreleased` → `## 1.0.0 — 2027-01-01`,
  add a fresh empty `## Unreleased` above it, and update the pre-1.0
  preamble sentence (1.0.0 = config/wire stability commitment;
  breaking changes only in a major).
- `Cargo.toml` workspace version 0.1.0 → 1.0.0 (+ `Cargo.lock`
  refresh); verify `--version`, `/api/status` version, and the
  dashboard badge all say 1.0.0 from the single source.
- Tag `v1.0.0` triggers `.github/workflows/release.yml` (5 targets:
  linux x86_64/arm64, macOS x86_64/arm64, windows x86_64) → GitHub
  Release with checksums. Install scripts go live against it.

## Release notes draft (user-facing, honest)

Vibe Router 1.0.0 — one small binary (~12 MB, ~14 MB RAM) that sits
between your AI tools and every model you can reach:

- OpenAI + Anthropic + Gemini + Ollama + Responses surfaces on one
  port; Claude Code, Codex, Cursor, Cline point at it unchanged.
- Free-first routing from the live Radar catalog: `daily-free`,
  `auto`, `auto/coding|fast|cheap|tiered`, combos with health-aware
  failover — a dead model, stale alias, or exhausted quota fails
  over, never silently returns empty success.
- Honest numbers: stated tier/quality (never guessed), measured
  latency/success, quota cards with reset countdowns, spend that
  says "unknown (unpriced)" instead of $0, route explanation on
  every request (`x-vibe-router-failovers` + dashboard trail).
- Guardrails (opt-in PII/injection), RTK tool-output compression
  with reported savings, Caveman mode, per-API-key fairness caps,
  daily budget cap, Prometheus metrics, MCP server, TUI, fa/en
  dashboard.
- Zero-key demo in the repo; install one line; Docker image.

Known limits, stated plainly: free upstreams are flaky by nature
(failover is the answer, not a promise), no OAuth subscription
pooling, Anthropic `max_tokens: 0` pre-warm not yet expressible.

## Dry-run checklist (before tag)

1. `workflow_dispatch` dry run green on all 5 targets; artifacts +
   checksums downloaded and verified on a clean machine/VM.
2. `install.sh` + `install.ps1` against dry-run artifacts; first
   request < 3 min from download (stranger test, portrait dashboard
   check).
3. Docker image builds, runs non-root, healthcheck green.
4. Full gates: fmt, clippy `-D warnings`, test `--all-features`
   (expect only the sandbox UDP-loopback failure in this
   environment), release build; binary size + RSS recorded.
5. Live deploy smoke: assignment 200, model/tier counts, one bounded
   completion with the owner key, Responses 200, Codex smoke.
6. Intro brief + demo script numbers re-frozen (tests, waves, size,
   sampler window, catalog counts) on rehearsal day.
7. Rollback plan: previous binary kept in the deploy dir; the tag is
   additive, no force-push ever.
