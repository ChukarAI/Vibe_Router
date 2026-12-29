# Vibe Router 1.0.0 — release rehearsal

> **Prep only.** Owner-approved version 1.0.0, introduction
> 1 Jan 2027. Nothing here has happened yet: no version bump, no
> tag, no publish until the release wave. This file is the rehearsal
> checklist, the user-facing notes draft, and the changelog move
> plan, kept in-repo so the release wave is mechanical.
>
> **Scope freeze (owner decision 2026-12-20):** from wave 75 the
> focus is proof and launch, not new features. No marginal
> features land before 1.0.0; waves close bugs (hostile hunt on
> first-touch surfaces) or launch-proof gaps, or they do not land.
> Deferred items stay deferred and labelled as such below and in
> the README, however small they look.
>
> Remote tag check (wave 34 batch C, 2026-12-19, read-only
> `git ls-remote --tags origin`): a **`v0.1.0` tag already exists
> on the remote** (annotated tag object `618db31…`, peeling to
> commit `ae6dc18…`). Correction (wave 99 batch C, verified
> against the GitHub API): it **is** a published release
> (2026-10-26, not draft/prerelease) with a single Windows zip
> asset in a pre-installer layout, so `releases/latest` resolves
> to v0.1.0, `update --check` reports it as the latest release,
> and the install scripts 404 on it (they now name that and the
> remedy). Whether to delete or mark that release before the
> 1.0.0 introduction is an owner decision; no wave has pushed,
> moved, or deleted any tag or release. The release wave must not
> reuse or force-move it; `v1.0.0` is a fresh tag. Note the
> workflow triggers on any `v*` tag push — pushing `v0.1.0` again
> is not a thing (it exists), but re-pushing/moving it would
> trigger a build whose version guard would compare 0.1.0 against
> the then-current manifests.

## Changelog move (release wave, mechanical)

- `CHANGELOG.md`: rename `## Unreleased` → `## 1.0.0 — 2027-01-01`,
  add a fresh empty `## Unreleased` above it, and update the pre-1.0
  preamble sentence (1.0.0 = config/wire stability commitment;
  breaking changes only in a major).
- Version bump 0.1.0 → 1.0.0 in **all 12 manifests** — there is no
  workspace version inheritance, so every file carries its own
  `version` and the release workflow's guard fails the build if
  any one disagrees with the tag:
  1. `Cargo.toml` (root, `vibe-router`)
  2. `crates/vibe-router-cache/Cargo.toml`
  3. `crates/vibe-router-cli/Cargo.toml`
  4. `crates/vibe-router-config/Cargo.toml`
  5. `crates/vibe-router-core/Cargo.toml`
  6. `crates/vibe-router-health/Cargo.toml`
  7. `crates/vibe-router-providers/Cargo.toml`
  8. `crates/vibe-router-routing/Cargo.toml`
  9. `crates/vibe-router-server/Cargo.toml`
  10. `crates/vibe-router-storage/Cargo.toml`
  11. `crates/vibe-router-translate/Cargo.toml`
  12. `crates/vibe-router-ui/Cargo.toml`
  Then refresh `Cargo.lock` (`cargo build --release --locked`
  must pass) and verify `--version`, `/api/status` version, and
  the dashboard badge all say 1.0.0. (The CLI `--version` comes
  from `vibe-router-cli`'s manifest via clap, the root binary
  from the root manifest — both are in the list above.)
- Pre-1.0 wording flips in the same bump commit (re-grep
  `pre-1.0` / `v0.1.0` before editing; no line pointers,
  they go stale every wave):
  - `README.md` opening line — "(pre-1.0, v0.1.0)" → "(v1.0.0)";
    also the Install section's honesty note flips to leading
    with the one-line install, Quick Start step 1 stops saying
    the installer has nothing to download, and the example
    startup banner (`VIBE ROUTER v0.1.0`) → `v1.0.0`.
  - `CONTRIBUTING.md` opening line — "Thanks for helping with
    Vibe Router (pre-1.0)." → drop "(pre-1.0)".
  - `SECURITY.md` opening line — "Vibe Router is pre-1.0 software." →
    state the supported-version policy for 1.x instead.
  - `CHANGELOG.md` preamble (see above) and
    `ARCHITECTURE.md` status line ("v0.1, pre-1.0; 1.0.0 in
    preparation").
  - `install.sh` / `install.ps1` usage note: drop the
    "until 1.0.0 is published, build from source" sentence
    once 1.0.0 is published. The runtime refusal of the
    old v0.1.0 on the default GitHub base (wave 149 batch
    B: resolving "latest" to it, or pinning it, is refused
    by name before any download instead of a 404 that
    reads like a stall; a mirror/local rehearsal archive
    labelled 0.1.0 still installs via
    `VIBE_ROUTER_BASE_URL`) is timeless and stays.
- Tag `v1.0.0` triggers `.github/workflows/release.yml` (5 targets:
  linux x86_64 on pinned `ubuntu-24.04` — glibc 2.39 floor — and
  arm64, macOS x86_64 on `macos-15-intel` and arm64, windows
  x86_64). The workflow's version guard fails loud if the tag
  version differs from any manifest; each build artifact carries
  its own `checksums.txt`; the release job collects the five
  archives, regenerates a combined `checksums.txt`, extracts the
  notes draft below, and creates a **draft** GitHub Release —
  a human reviews notes/assets and publishes it. Install scripts
  go live against the published release, not the draft.

## Release notes draft (user-facing, honest)

Vibe Router 1.0.0 — one small binary (~16.5 MB, ~15 MiB RAM) that sits
between your AI tools and every model you can reach:

- OpenAI + Anthropic + Responses client surfaces on one port, with
  native Gemini and Ollama upstreams beside OpenAI/Anthropic ones;
  Claude Code, Codex, Cline, and OpenCode point at it unchanged.
  Cursor is the exception: it proxies custom-endpoint requests
  through Cursor's own servers, so it needs the Router exposed
  over public HTTPS with a real API key — loopback/LAN/plain-HTTP
  will not work for Cursor.
- Free-first routing from the live Radar catalog: `daily-free`,
  the five auto models (`auto`, `auto/coding|fast|cheap|tiered`),
  combos with health-aware, attempt-bounded failover — a dead
  model, stale alias, or exhausted quota fails over, never
  silently returns empty success.
- Cache-aware session affinity (opt-in): a session stays pinned
  to the model that last served it so provider-side prompt caches
  stay warm, without ever spending past a cheaper cost ladder.
- Honest numbers: stated tier/quality (never guessed), measured
  latency/success, quota cards with reset countdowns, a Free
  Tiers view that shows catalog-stated limits exactly as stated
  (unknown stays unknown), spend that says "unknown (unpriced)"
  instead of $0, and a route explanation on every request
  (`x-vibe-router-failovers` + dashboard trail).
- Translation fidelity, loud not lossy: what a surface conversion
  cannot express refuses or fails over instead of silently
  degrading; side endpoints (embeddings, rerank, moderations,
  speech, transcriptions, images) route only to models whose
  declaration states the capability.
- Side operations price honestly too: optional persisted unit
  rates (per image, per speech character, per transcription
  second, per rerank search unit) beside token rates; a stated
  quantity with no stated rate books "unknown", never $0.
  Webhook alerts cover budget thresholds and provider
  transitions, including a configured secret that cannot be
  resolved (`provider.secret_unresolvable`).
- Guardrails (opt-in PII/injection), RTK tool-output compression
  with reported savings, Caveman mode, per-API-key fairness caps,
  daily budget cap, Prometheus metrics, MCP server, TUI, fa/en
  dashboard with RTL.
- Install in one line (checksum-verified), or build from source.
  Docker is build-from-clone only — there is no published image
  to pull. The zero-key demo lives in the repo
  (`examples/demo/`); it is not inside the release tarball, which
  carries the binary, README, LICENSE, CHANGELOG, and the example
  config.

Known limits, stated plainly: free upstreams are flaky by nature
(failover is the answer, not a promise), no OAuth subscription
pooling, Anthropic `max_tokens: 0` pre-warm only toward
Anthropic-format upstreams (other shapes refuse it locally),
per-key spend caps not yet (fairness caps yes; named-client spend
caps are designed, not shipped).

## Dry-run checklist (before tag)

1. `workflow_dispatch` dry run green on all 5 targets. Dispatch
   with **no version input** to package the tree's actual Cargo
   version, or with the exact Cargo version — an explicit version
   that differs from the manifests fails the guard by design
   (that failure is the guard working, not a broken dry run).
   Before the bump commit that means dry-run artifacts are
   labeled with the pre-bump version (0.1.0); after the bump,
   dispatch with `1.0.0` (or empty) on the bump commit before
   tagging it. Each target artifact contains its archive **and**
   its own `checksums.txt`; download and verify on a clean
   machine/VM (`sha256sum -c checksums.txt`).
2. `install.sh` against the dry-run artifacts: serve the artifact
   directory over HTTP (or use a `file://` base URL — curl
   accepts it) with `VIBE_ROUTER_BASE_URL=<base>` and
   `VIBE_ROUTER_VERSION=<dry-run version>`; the installer must
   verify the checksum and refuse a deliberately corrupted
   archive. `install.ps1` needs an **HTTP(S) base URL** —
   `Invoke-WebRequest` does not do `file://` — so serve the
   Windows artifact directory over local HTTP for the PowerShell
   dry run. First request < 3 min from download (stranger test,
   portrait dashboard check).
3. Docker image builds **from a clone**, runs non-root,
   healthcheck green. No published image exists to pull; do not
   write pull instructions anywhere.
4. Full gates: fmt, clippy `-D warnings`, test `--all-features`
   (expect only the sandbox UDP-loopback failure in this
   environment), release build; binary size + RSS recorded.
5. Live deploy smoke: assignment 200, model/tier counts, one bounded
   completion with the owner key, Responses 200, Codex smoke.
   Scripted as `scripts/proof.sh` (wave 75): health probes,
   assignment roles/readiness, catalog counts, one completion, one
   Responses call, one Anthropic call, one stream, and the usage
   row for the completion's request-id, each PASS/FAIL/SKIP with a
   non-zero exit on any failure. Keys come from the environment
   (`VIBE_ROUTER_API_KEY` / `VIBE_ROUTER_ADMIN_KEY`) and are never
   printed. Dry-exercised 9/9 PASS against the zero-key demo
   instance; the live run waits for owner keys.
6. Intro brief + demo script numbers re-frozen (tests, waves, size,
   sampler window, catalog counts) on rehearsal day.
7. Tag `v1.0.0` on the bump commit → workflow creates a **draft**
   release with these notes; review assets + combined
   `checksums.txt`, then publish the draft manually. Rollback
   plan: previous binary kept in the deploy dir; the tag is
   additive, no force-push ever, and the pre-existing remote
   `v0.1.0` tag is left exactly as found.

## Rehearsal record — wave 76 batch C (2026-12-20)

Everything locally possible was dry-run on main `5f75e5f`
(batches A+B landed) with **no version bump, no tag, no
publish**. Results, with the exact commands:

- Release build from the clean tree:
  `cargo build --release --locked` — clean; binary
  14,064,536 bytes (14.06 MB / 13.41 MiB), `--version` prints
  `vibe-router 0.1.0`. Full gates: `cargo test --workspace
  --all-features --no-fail-fast` = 2153 tests, 2152 pass,
  sole failure the known sandbox UDP-loopback test
  (`discovery_tests::udp_probe_discovers_node_and_ingests_models`).
- Artifact + installer, workflow-shaped: packaged
  `vibe-router-0.1.0-x86_64-unknown-linux-gnu.tar.gz` exactly
  as the workflow's unix package step does (binary, README,
  LICENSE, CHANGELOG, example config) with its own
  `checksums.txt` (`sha256sum -c` OK), then
  `VIBE_ROUTER_VERSION=0.1.0 VIBE_ROUTER_BASE_URL=file://<dist>
  VIBE_ROUTER_INSTALL_DIR=<tmp>/bin sh install.sh` installed
  and printed `vibe-router 0.1.0`, exit 0. The same run
  against a one-byte-appended archive was **refused**:
  `checksum mismatch ... refusing to install`, exit 1, no
  install directory created.
- Version guard, simulated with the workflow's own logic over
  all 12 manifests (all still `0.1.0`): empty input (dry run)
  passes packaging 0.1.0; explicit `0.1.0` passes; explicit
  `1.0.0` before the bump fails; a single manifest drifted to
  1.0.0 in a temp copy fails naming that manifest. The guard
  catches drift as designed.
- Zero-key demo: `examples/demo/demo.sh` — 12 beats, exit 0.
  `DEMO_KEEP_RUNNING=1 examples/demo/demo.sh` plus
  `VIBE_ROUTER_URL=http://127.0.0.1:20150 scripts/proof.sh demo`
  — **9/9 PASS**, exit 0; dashboard 200.
- Stranger test from README only, in a temp dir: Quick Start
  config verbatim; `config validate` without the key
  hard-fails exit 1 naming `GROQ_API_KEY` (as documented),
  passes with it set; `env claude-code` names the combo;
  `serve` banner matches the README example (Providers: 1);
  dashboard 200; one bounded request with a dummy key failed
  honestly (`503`, `x-vibe-router-failovers: 0`, named
  upstream connect failure — no empty success). A bind
  failure on an occupied port created no database file
  (batch B fix, verified live). No forced guesses found;
  README numbers were the only stale part and are synced.
  Not tested here: `install.ps1` (no PowerShell/Windows in
  this VM) and the Docker image (no Docker in this VM) —
  both remain launch-day checks on a suitable machine.
- Numbers re-frozen (checklist item 6): 76 waves, 2153 tests
  (2152 pass / 1 sandbox UDP fail), binary 14,064,536 bytes,
  live catalog 50 entries all free (tier 15: strong 4 /
  standard 8 / weak 3; 42 latency), recorded totals
  10 succeeded of 183, sampler 2969 assignment-200 samples
  (27 non-200 rows; 2026-12-18T15:05Z to
  2026-12-20T19:27Z; RSS mean 14.24 MiB, median 13.80 MiB,
  range 7.6-22.5 MiB, rss_kb/1024 over assignment=200 rows).
  README/ARCHITECTURE/CHANGELOG and the intro brief/demo
  script carry these; the release-notes draft above now says
  ~16.5 MB. The CHANGELOG `## Unreleased` section is the
  1.0.0 section in waiting — not dated as released; the
  rename above stays a release-wave step.

Wave 149 batch B stranger rehearsal (2026-12-29, queue
item 4): every surface that can name the old v0.1.0 was
re-checked without deleting or marking the release
(owner gate). README leads with the install-honesty note
and "(from 1.0.0)" one-liner headings; the opening
"(pre-1.0, v0.1.0)" and example banner match the current
pre-bump binary; `update --check` against v0.1.0 says
"no newer release (latest published release 0.1.0)",
never "up to date" (batch D now also names that the
old release carries no installer assets and that the
first installer-asset release is 1.0.0). The
installers were the weak surface:
help said only "default: latest release" and a resolved
or pinned v0.1.0 printed "Downloading Vibe Router
0.1.0" before a 404 blaming unpublished assets or a
stall; both scripts now state the old release in help
and refuse it by name before any download on the
default GitHub base (mirror/local rehearsal unaffected).
Installer dry paths re-verified locally (checksum
install, tampered archive refused, staged-version guard
refused); `install.ps1` and Docker remain suitable-
machine checks (neither runtime exists in this VM).

Still owner-gated, in order: (1) live proof with owner keys
(`scripts/proof.sh` against the live instance + Codex
smoke); (2) GitHub `workflow_dispatch` cross-target dry run
(all 5 targets, download + verify one artifact per OS,
`install.ps1` over local HTTP on Windows, Docker build from
clone); (3) the bump commit (12 manifests 0.1.0 → 1.0.0,
CHANGELOG rename + date, pre-1.0 wording flips listed
above); (4) tag `v1.0.0`, review the draft release assets +
combined `checksums.txt`, publish manually.
