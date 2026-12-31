# Vibe Router

A single-binary, lightweight Rust LLM routing gateway (pre-1.0, v0.1.0) and dashboard with health-aware failover, rate-limit management, multi-key rotation, Claude Code compatibility, and portable zero-wear execution.

Vibe Router provides unified OpenAI (`/v1/chat/completions`), Anthropic (`/v1/messages`), and OpenAI Responses (`/v1/responses`) client compatibility, speaks native Gemini and Ollama upstream formats beside OpenAI/Anthropic ones, serves stated-capability-gated side endpoints (embeddings, rerank, moderations, speech, transcriptions, images), and routes requests across any combination of local and cloud providers with data-driven fallback chains (combos), automatic retries, exponential backoff, micro-dollar cost tracking, and an embedded Web UI.

**Repository:** [github.com/ChukarAI/Vibe_Router](https://github.com/ChukarAI/Vibe_Router) · **License:** Apache-2.0

---

## Try It With Zero Keys

No provider account handy? [`examples/demo/`](https://github.com/ChukarAI/Vibe_Router/tree/main/examples/demo) runs the
whole story against three loopback mock upstreams — a primary that
always answers 503, a healthy backup, and a healthy peer — so
failover, cache behavior, streaming, round-robin rotation, and the
Anthropic surface are all visible with no API keys
and nothing leaving 127.0.0.1.

**Prerequisites, before you run anything:**

- `git` (`git --version`), Rust 1.85+ (`rustc --version`), and a C
  compiler + linker (bundled SQLite is compiled from C): on macOS
  `xcode-select --install` provides it, on Debian/Ubuntu
  `sudo apt install build-essential`.
- Network access for the first build: cargo downloads the crates.io
  dependencies once (later builds work offline from the cargo cache).
- `bash`, `curl`, and `python3` on your `PATH` — the demo script is
  Bash, drives the router with `curl`, and runs the mock upstreams
  with `python3`. The script checks for the last two and fails with a
  named error if either is missing.
- A Unix-like shell environment (Linux or macOS). The demo script is
  **not** a native Windows script: on Windows it needs a Bash
  environment, and Git Bash / WSL runs are untested — the router
  itself builds on Windows (see Quick Start), but this demo path is
  only verified on Unix.
- A few minutes for the first release build, depending on your
  machine (a cold build on a small 1.5-CPU VM took about 9 minutes in
  our rehearsal; a typical desktop is faster).

```bash
git clone https://github.com/ChukarAI/Vibe_Router.git
cd Vibe_Router
cargo build --release
examples/demo/demo.sh
```

Run those from the repository root. The script validates the demo
config, starts the mocks and the router on spare ports, walks the
beats with assertions (combo failover to the backup, why a repeated
combo request is still a cache MISS while a direct repeat HITs, a
complete stream, `POST /v1/messages`, a round-robin combo alternating
the backup and peer per success, and a stated-capability
`POST /v1/embeddings` through the same combo; the mock models
are declared free, so its `usage.cost_micros` reads `0`), and
cleans up after itself — including its demo database. Success
is the final line `== Demo complete: failover, cache honesty,
streaming, Anthropic surface, round-robin, embeddings ==` and
exit code 0 (6.8 seconds once the binary is built, in our
wave-149 rehearsal on 2026-12-29; your machine will differ).
If a demo port is already taken on your machine,
the script fails naming it; pick spare ports with
`VIBE_DEMO_PORT` (router, default 20150),
`VIBE_DEMO_PRIMARY_PORT` / `VIBE_DEMO_BACKUP_PORT` /
`VIBE_DEMO_PEER_PORT` (mocks, default 20151/20152/20153), e.g.
`VIBE_DEMO_PORT=20250 examples/demo/demo.sh`, and use that port
for the dashboard below instead of 20150.

To keep the demo running afterwards and look at the dashboard, run
exactly:

```bash
DEMO_KEEP_RUNNING=1 examples/demo/demo.sh
```

Then open the dashboard at <http://127.0.0.1:20150/>. Press **Ctrl+C**
in the terminal running the script to stop the demo; that also cleans
up the mock upstreams and the demo database. While it is kept
running, the whole-path proof pass also runs against the demo
instance itself, with no keys and nothing leaving loopback:
`VIBE_ROUTER_URL=http://127.0.0.1:20150 scripts/proof.sh demo`
(the `demo` argument is the demo combo; if you moved the demo with
`VIBE_DEMO_PORT`, use that port in the URL instead of 20150).

![Vibe Router dashboard on a phone-width viewport, demo instance](https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/docs/assets/dashboard-portrait.png)

---

## Install

> **Install honesty, first:** the first release with installer
> assets is **1.0.0** (in preparation for the 1 January 2027
> introduction). An older v0.1.0 release exists on GitHub, but it
> publishes no installer assets in the layout the scripts below
> expect, so until 1.0.0 is published the one-line install
> scripts have **nothing to download** (they resolve v0.1.0 as
> "latest" and refuse it by name before downloading anything,
> rather than fetching an archive that is not there) — building
> from source (Quick Start, below) or the Docker image (built from a clone)
> is the way in today. The release pipeline, installers, and
> checksums are already in the repo and rehearsed locally
> (single-target archive, checksum, and installer simulation);
> the GitHub five-target `workflow_dispatch` dry run is still
> on the release checklist and must be green before the tag.
> The tag then builds a **draft** release a human reviews and
> publishes manually; this section flips to leading with the
> one-liner once 1.0.0 exists.

**Docker (works today, needs a clone):**

```bash
git clone https://github.com/ChukarAI/Vibe_Router.git
cd Vibe_Router
docker build -t vibe-router .
docker run -d --name vibe-router -p 127.0.0.1:20128:20128 \
  -v vibe-router-data:/data vibe-router
```

The container starts the server itself — open the dashboard at
<http://127.0.0.1:20128/> (no `vibe-router serve` step). This
needs a working Docker install (`docker --version`); the first
build downloads the base image and compiles the router, so it
takes minutes, not seconds. Day to day: `docker logs -f
vibe-router` follows the server log, `docker stop vibe-router`
stops it, `docker start vibe-router` restarts it with the same
volume, and `docker rm vibe-router` removes the container (the
`vibe-router-data` volume, with its config and database,
survives until you also run `docker volume rm
vibe-router-data`). With no
config mounted, the entrypoint creates `/data/vibe-router.toml`
in the volume on first start (zero providers, and the dashboard
shows the onboarding paths); it never overwrites an existing or
mounted config, so mounting your own file over
`/data/vibe-router.toml` replaces the default entirely. To edit
the config on the host instead of inside the volume, mount your
own file from the start - `-v "$PWD/vibe-router.toml:/data/vibe-router.toml"`
in place of the volume flag - then edit that host file and
`docker restart vibe-router` to apply it. The
created default binds `0.0.0.0` inside the container and opts in
explicitly with `server.allow_open_non_loopback = true`, because
serving open (no inference keys) on a non-loopback bind is
otherwise refused. **Warning: until you set `server.api_keys`
(and `server.admin_keys`) in that config, anyone who can reach
the published port can use the server** — keep the published
port on loopback exactly as above, and remove the
`allow_open_non_loopback` opt-in when you set keys. A config you
mount yourself gets no such default: it must set
`server.api_keys`, or the same explicit opt-in while the
published port stays on loopback. The image `HEALTHCHECK` curls
the unauthenticated readiness probe (`/health/ready`, see Health
Probes below), so it keeps working when keys are set; it follows
the configured bind (`--port`/`--host` on the container command,
else `server.port`/`server.host` in the config, else the
20128 default), so overriding the container port does not leave
a healthy gateway reporting unhealthy.

**Platform floor for the prebuilt binaries:** Linux needs
**glibc >= 2.39** (the binaries are built on ubuntu-24.04;
`install.sh` checks before downloading and refuses with the
remedy named rather than installing a binary that cannot
exec; musl systems such as Alpine are refused by name the
same way), macOS needs **macOS 15 or newer** (built on macOS 15
runners), and Windows is **x86_64 (AMD64) only** (`install.ps1`
warns on other architectures, where emulation is untested).
Below the floor, build from source (Quick Start) or use the
Docker image above — both work on older systems.

**One line (Linux/macOS, from 1.0.0)** — will download the prebuilt
binary for your platform from GitHub Releases, verify its SHA-256
checksum, and install it to `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.sh | sh
```

**Windows (PowerShell, from 1.0.0):**

```powershell
irm https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.ps1 | iex
```

Check for a newer release any time with `vibe-router update
--check` (read-only; it prints the update command instead of
replacing the binary).

---

## Quick Start

### 1. Get the Binary

Build from source (the one-line install above has nothing to
download until the 1.0.0 release is published — see Install):

Prerequisites: `git`, Rust 1.85+, a C compiler + linker (bundled
SQLite is compiled from C; macOS: `xcode-select --install`,
Debian/Ubuntu: `sudo apt install build-essential`), and network
access for the first build (cargo downloads the crates.io
dependencies once; later builds work offline from the cargo cache).
The commands below are POSIX shell; on Windows PowerShell the
equivalents are `$env:GROQ_API_KEY = "<your-groq-api-key>"` for the
export, `.\target\release\vibe-router.exe` for the binary path,
and no `chmod` step.

```bash
git clone https://github.com/ChukarAI/Vibe_Router.git
cd Vibe_Router
cargo build --release
```

The resulting binary will be at `target/release/vibe-router` (or `target/release/vibe-router.exe` on Windows).
The commands below run from the repository root; adjust the binary
path if you move it.

### 2. Configure Providers

Write `vibe-router.toml` in the directory you will run the binary
from (the repository root in these examples; the file is git-ignored).
Every command looks for `./vibe-router.toml` in the current working
directory by default — pass `-c <path>` / `--config <path>` to use a
config somewhere else. Relative paths inside the config (such as
`storage.sqlite_path`) resolve against the config file's directory,
not your working directory; a leading `~/` in
`storage.sqlite_path` expands against your home directory
(`HOME`). The fully commented reference is
`vibe-router.toml.example`.

One database, one serving instance: `serve` refuses to start when
another live vibe-router instance already serves the same
`storage.sqlite_path` (a pid lockfile beside the database), because
two instances split health/cache/registry state over shared rows.
Stop the other instance, point `storage.sqlite_path` elsewhere, or
opt in explicitly with `server.allow_shared_database = true` for an
intentional shared-database setup (serving then continues with a
warning). Read-only CLI commands never take the lock.

Start with **one provider** — Groq here; swap in any
OpenAI-compatible endpoint the same way. This is the whole config:

```toml
[server]
host = "127.0.0.1"
port = 20128
api_keys = [] # Optional local auth keys
# Both auto-discovery features default to true; they are off here so
# this quickstart serves exactly the provider(s) below. Delete a
# line to enable it: proxy discovery registers env/VPN proxies at
# startup, local discovery registers Vibe Local nodes found on
# this PC / the LAN as providers.
auto_discover_proxies = false
auto_discover_local = false

[[providers]]
id = "groq"
display_name = "Groq Cloud"
base_url = "https://api.groq.com/openai/v1/chat/completions"
auth = { scheme = "Bearer", secret = "env:GROQ_API_KEY" }
models = [{ id = "openai/gpt-oss-120b" }]

[[combos]]
name = "smart-fallback"
description = "Groq, with room for a backup below"
models = ["groq/openai/gpt-oss-120b"]
```

> **Open-auth warning:** as written, this config has **no auth at
> all** — `api_keys = []` and no admin keys means anyone who can
> reach the port can call the inference endpoints *and* the admin
> API/dashboard. That is only acceptable because `host` is
> `127.0.0.1` (loopback). Serving open on a non-loopback bind is
> refused at startup (and a hot reload that would land there is
> refused too): set `server.api_keys` (plus `server.admin_keys`
> for a distinct dashboard key) before binding to any other
> interface, or — only when something else bounds who can reach
> the port, such as a container port published on loopback only
> or an authenticating reverse proxy — opt in explicitly with
> `server.allow_open_non_loopback = true`.

**Add a local backup (optional).** Insert this second provider block
before the `[[combos]]` section and add `"ollama/llama3.2"` as the
second entry in the combo's `models` list, so a Groq failure falls
over to local Ollama:

```toml
[[providers]]
id = "ollama"
display_name = "Local Ollama"
# Native Ollama protocol: the full /api/chat endpoint.
base_url = "http://localhost:11434/api/chat"
format = "ollama"
auth = { secret = "" }
passthrough = true
```

**Ollama-only instead?** Use just the Ollama block above as your one
provider, set the combo's `models = ["ollama/llama3.2"]`, and skip
the Groq key export below entirely. (A combo entry pointing at a
provider that is not in the file will not validate.)

**Ollama prerequisites** (if you use it): Ollama must be installed,
running, and have the model pulled before the router can use it —
the router does not install or start it:

```bash
ollama pull llama3.2   # the model named in the combo above
ollama list            # confirm it is there; the Ollama app/service must be running
```

If you pulled a different model, change `ollama/llama3.2` in the
combo to match.

**Native Gemini instead?** Gemini and Ollama are also spoken
natively as upstreams (`format = "gemini"` / `"ollama"`), not only
through their OpenAI-compatible endpoints — any client surface
(OpenAI, Anthropic, Responses) can route to them. For Gemini,
`base_url` is a prefix and the router appends
`/models/{model}:generateContent` itself; the key header is
explicit:

```toml
[[providers]]
id = "gemini"
display_name = "Google Gemini"
base_url = "https://generativelanguage.googleapis.com/v1beta"
format = "gemini"
auth = { scheme = { Custom = { header_name = "x-goog-api-key" } }, secret = "env:GEMINI_API_KEY" }
models = [{ id = "gemini-3.6-flash", context = 1000000 }]
```

The key comes from Google AI Studio
(<https://aistudio.google.com/apikey>), exported as
`GEMINI_API_KEY` in the shell that runs `serve`, exactly like
the Groq export below; confirm the model id is still current
in AI Studio, as Gemini model ids retire on a schedule.

Get a Groq key from the Groq console
(<https://console.groq.com/keys>; creating one needs a Groq
account). The model above is Groq's recommended replacement
for the retired `llama-3.3-70b-versatile` (shut down for free
and developer tiers on 16 August 2026); provider model lists
move, so confirm the id is one your account can call, and if
Groq has renamed or retired it, substitute a current model id
from the console in both the provider's `models` list and the
combo. Then export the key the config references and validate
(skip the export if your config has no Groq provider). The export lives only in that shell session:
run `serve` from the same shell, or re-export in the new one,
or the provider secret will not resolve there. On Unix, also
restrict the config file once written (`chmod 600
vibe-router.toml`); without that, validate and serve warn that
the file is group-readable/writable — the warnings are not a
failure, but a config that later gains a literal key should
not be group-readable.

```bash
export GROQ_API_KEY="<your-groq-api-key>"
./target/release/vibe-router config validate
```

For the one-provider config above, success (exit code 0) reads:

```
✓ Configuration is valid (vibe-router.toml)
  Providers configured: 1
    - groq             (1 declared model)
  Combos configured:    1
    - smart-fallback   [groq/openai/gpt-oss-120b]
  Env secrets resolved: 1/1
```

(plus an `Error rules:` count and the resolved `Storage
SQLite:` path). `Env secrets resolved: 0/1` with a warning
naming `GROQ_API_KEY` means the export did not reach this
shell; validate still exits 0, but requests to Groq will fail
until it does.

> **Note:** `config validate` resolves every `env:`/`file:` secret in
> the file and mirrors `serve`: an unresolvable server/admin secret
> **hard-fails (exit 1)**, while an unresolvable provider or webhook
> secret prints a warning (a pooled key with a resolvable sibling is
> skipped/degraded; a provider with no resolvable credential, or a
> bad header secret, will fail requests; webhook alerts are dropped)
> and validate still exits 0, reporting honest resolved/total counts.
> `config validate --strict` hard-fails on every unresolvable secret
> instead. Validating the canonical `vibe-router.toml.example` as-is
> therefore succeeds with warnings until `OPENAI_API_KEY`,
> `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, and `OPENROUTER_API_KEY` are
> exported (or those providers are deleted); use `--strict` in CI to
> require them. Export only the keys for providers you actually keep.
> Validate the example itself with `./target/release/vibe-router
> config validate -c vibe-router.toml.example` (without `-c` the
> command reads `./vibe-router.toml`, not the example).

### 3. Run the Server

From the directory containing `vibe-router.toml` (or pass
`-c <path>`):

```bash
./target/release/vibe-router serve
```

Example startup banner (your profile, provider count, and storage
path will differ — `Providers: 2` below is the Groq + Ollama
variant; the one-provider config prints `Providers: 1`):

```
┌───────────────────────────────────────────────────┐
│                VIBE ROUTER v0.1.0                 │
├───────────────────────────────────────────────────┤
│ Endpoint:  http://127.0.0.1:20128/v1              │
│ Claude:    http://127.0.0.1:20128/v1/messages     │
│ Dashboard: http://127.0.0.1:20128/                │
│ Auth:      inference open (no API key required)   │
│            dashboard admin open (no key required) │
│ Profile:   workstation (RAM: 8192MB, Cores: 4)    │
│ Providers: 2                                      │
│ Storage:   vibe-router.db                         │
└───────────────────────────────────────────────────┘
```

The banner ends with `Press Ctrl+C to stop.` — the server runs
in the foreground of that terminal until you do. If startup
instead exits with `error: Server failed to bind to
127.0.0.1:20128: ... Address already in use`, something else
already serves that port (often an earlier Router): stop it,
change `server.port` in the config, or override for one run
with `./target/release/vibe-router serve --port 20129` (and use
20129 in every URL below).

Open `http://127.0.0.1:20128/` in your browser to access the dashboard.
With the open quickstart config above it needs no key. If you set
`server.admin_keys` (or only `server.api_keys`, which the dashboard
falls back to), the dashboard header shows an **Admin API key** field:
paste that key there and press **Unlock**; it is kept in the tab's
`sessionStorage` only, and **Lock** / **Change key** beside it drop or
replace it. The playground tester on the Combos tab additionally has
its own inference-key field for when your inference key
(`server.api_keys`) differs from the admin key.
To try a request from the dashboard itself, open the **Combos** tab:
the **Interactive Model / Combo Tester** (the API playground) lives
at the bottom of that page, next to the combo editor — type a model,
combo, or alias name and a prompt, or click **Select Test** on a
combo to fill the tester in. There is no separate Playground tab.

Smoke-test the combo from another terminal:

```bash
curl -i --max-time 60 http://127.0.0.1:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"smart-fallback","messages":[{"role":"user","content":"Say OK"}]}'
```

Success is `HTTP/1.1 200 OK` and a JSON body whose
`choices[0].message.content` is the model's reply (an `OK`, if
it followed the instruction). Check the
`x-vibe-router-provider:` response header: it names the
provider that actually served the request (`groq`, or `ollama` if
the combo failed over), alongside `x-vibe-router-cache:` and
`x-vibe-router-cost-micros:`. The `--max-time` bounds the wait:
a first request against a dead network path or an unresolvable
key can otherwise retry long enough to look hung. If it errors
or times out, check in order that `GROQ_API_KEY` was exported
in the shell running `serve` (not just the one that ran
validate), that the key is valid, and that your Groq account
can call the configured model id.

For a whole-path check instead of one curl, `scripts/proof.sh`
runs a bounded proof pass against a running router (health,
assignment, catalog counts, one completion, Responses, Anthropic,
streaming, usage row) and reports PASS/FAIL/SKIP per step:
`VIBE_ROUTER_URL=http://127.0.0.1:20128 scripts/proof.sh smart-fallback`.
It needs `bash`, `curl`, and `python3`; a client key, if your
router requires one, comes from `VIBE_ROUTER_API_KEY` in the
environment and is never printed. The model argument names a
model/combo your config serves (omitted, it defaults to
`daily-free`, which only proves anything if your config defines
that combo). The usage-row step reads the admin API: set
`VIBE_ROUTER_ADMIN_KEY` (it falls back to `VIBE_ROUTER_API_KEY`)
when your admin key differs, or that one step reports SKIP -
never PASS - and the proof still exits 0 on the other eight;
`9 pass, 0 fail, 0 skip` is the full proof.

---

## Key Features

- **Single Lightweight Binary**: One executable, 19.97 MB (19.05 MiB; 19,972,760 bytes) stripped on x86_64 Linux as measured on the current release build (wave 164, 2026-12-31) (dynamically linked against glibc, not a fully static binary; size varies by platform/toolchain). No Node.js runtime, no Python, no external database dependencies.
- **Tiny Memory Footprint**: ~15 MiB RSS typical in our live local deployment (mean 15.59 MiB across 6121 live one-minute sampler samples with `GET /v1/assignment` answering 200, spanning redeploys (89 further rows sampled a redeploy/VM-restart moment, assignment not 200; 6210 samples in total, frozen 2026-12-23); measure on your own workload, cache size dominates under load). On 1–2 GiB VPS instances, tune `cache.max_memory_mb` down (e.g. `16` or `32`) to bound the LRU cache; the `vps` runtime profile already caps it at 4 MB. `cache.max_memory_mb` and `cache.ttl_seconds` are restart-only: changing them in a hot reload warns and keeps the built values until the next restart.
- **Hardware-Aware Adaptive Runtime**:
  - **Disk-First VPS Mode**: Keeps RSS small (under ~30 MiB with the measured ~15 MiB typical baseline) and restricts cache to 4 MB for small $5/mo VPS instances.
  - **RAM-First Portable Mode**: Hydrates SQLite into host memory (`:memory:`) with a periodic atomic flush back to disk (temp snapshot fsynced, then renamed over the database), providing zero flash wear on USB drives. Run only one portable process per database file: if the file changes under a running portable process (a second portable process, or a direct CLI write while it runs), its next flush refuses to overwrite that state instead of clobbering it — stop the other process and restart portable mode to re-hydrate.
  - **Drive-Letter Independence**: Normalizes paths with `{{PORTABLE_ROOT}}` so changing USB drive letters on Windows never breaks the configuration.
- **Universal Client Compatibility**:
  - **OpenAI Compatible**: OpenAI-compatible endpoint for the OpenAI SDK and tools that speak the OpenAI chat API (Cline, OpenCode, local agents) at `http://localhost:20128/v1`. Unknown top-level chat fields pass through verbatim toward OpenAI-format candidates (a passthrough gateway: a newer OpenAI field must not `400` here; known fields are shape-validated loudly with `error.param` naming the field, and a field a native Anthropic/Gemini/Ollama candidate cannot express fails over or signals in `x-vibe-dropped-fields` instead of silently degrading) — deliberately unlike the Responses surface, whose unknown top-level fields are a loud `400`. Cursor is the exception: it proxies custom-endpoint requests through Cursor's own servers, so it cannot reach a loopback/LAN/plain-HTTP Router — it needs the Router exposed over public HTTPS (see Integration Guides).
  - **Claude Code (`/v1/messages`)**: Native Anthropic protocol adapter supporting both JSON completions and real-time SSE streaming. Claude Code's gateway spelling is accepted as sent: `POST /v1/messages?beta=true` (and `count_tokens?beta=true`) passes — any other query parameter or value stays a loud `400` — and the client's `anthropic-version` and `anthropic-beta` headers forward to Anthropic-format candidates only (a provider-config header pin wins over the client's value; the version rides the prompt-cache identity, since it can shape the answer; toward a non-Anthropic candidate, or under a differing pin, the dropped beta signals as `anthropic-beta` in `x-vibe-dropped-fields`, cache hits included; an invalid or conflicting beta/version header is a loud `400`; with no pin and no client version, `anthropic-version: 2023-06-01` is sent). `max_tokens` is required on `/v1/messages`: a missing/null cap is a loud `400` naming the field before any upstream contact, never a candidate-dependent cap (unbounded toward OpenAI shapes, a fabricated 4096 toward Anthropic); `max_tokens: 0` remains the cache pre-warm spelling, a lone `max_completion_tokens` states the cap in the other spelling, and `thinking.budget_tokens` must sit below the cap. `count_tokens` shares the shape validation but not the cap rules: the standard count shape states no `max_tokens`, and generating-only fields (`max_tokens`/`max_completion_tokens`/`stream`/sampling) are type-checked when present, never required, inert, and stripped before a native count forward. Run `vibe-router env claude-code` to connect Claude CLI in seconds.
  - **Token Counting (`POST /v1/messages/count_tokens`)**: Anthropic-shaped counting with the same auth and error envelope as `/v1/messages`. The head of the requested model/alias/combo's existing candidate chain is selected (after data-policy eligibility and the per-request provider preference — `only`/`ignore` bind who may receive a native count, unknown slugs are loud `400`s) without recording usage/cost, cooldowns, or budgets: an Anthropic-dialect candidate counts natively (body forwarded after the same shape validation as `/v1/messages`, minus the generating-only cap rules above — `tools: null` / `system: null` spell unset and drop, generating-only fields strip — model id rewritten, `anthropic-beta` and `anthropic-version` carried, config pin winning), and any other dialect answers a **local estimate** — the context estimator over `system` + `messages` + `tools`, base64 media at a flat allowance, no output reserve — which is an approximation, never a provider count. The response is Anthropic's `{"input_tokens": N}` either way; `x-vibe-count-tokens: native|estimate` says which and `x-vibe-router-served-model` names the selected candidate. A native count that fails for a non-client reason (unsupported endpoint, rate limit, upstream failure) falls back to the estimate; a native `400`/`413` passes through verbatim. Guardrails scan before the estimate exactly as on `/v1/messages` (a block is the Anthropic `400`, warn/redact report the guardrails headers and stats, and the estimate reads the redacted body) and force the local estimate, so a count never forwards an unscanned prompt; tool name presence/uniqueness and a forced `tool_choice` naming a declared tool are the identical local `400`s as `/v1/messages`. Caveman/RTK resolve and apply exactly as on `/v1/messages`, so the count matches the generating request (invalid header values are the same loud `400`).
  - **Codex (`/v1/responses`)**: OpenAI Responses API adapter (JSON + SSE streaming with `sequence_number` events, function and custom tools — Codex's `apply_patch` included) translated onto the same canonical routing as chat. Server-side state is not stored: `previous_response_id` / `conversation` / `prompt` / `background: true` / `item_reference`, built-in server tools (`web_search`, …), unknown top-level or nested (`reasoning` / `text` / `text.format`) fields, `reasoning.context`, a zero-message input, duplicate `call_id`s, unsupported `include` values, and `top_logprobs > 0` answer a loud `400` with `param` instead of silently degrading (`include: ["reasoning.encrypted_content"]` is handled: reasoning items carry `encrypted_content: null`); `store: true` is accepted for Codex compatibility and echoes `store: false` (nothing is stored; a later `previous_response_id` still answers the loud `400` above, so send the full history), and `truncation: "auto"` likewise echoes `truncation: "disabled"` (the Router never truncates input — an over-long prompt fails visibly at the upstream). Honesty note: a requested reasoning summary is the upstream's reasoning text **verbatim**, not a summary the Router produced — every reasoning item (JSON and stream) says so in-band with `x-vibe-reasoning-source: verbatim_upstream_reasoning`. Run `vibe-router env codex` for the `config.toml` provider block; it includes `web_search = "disabled"` because Codex's default built-in `web_search` is a server tool the Router cannot execute (sending it answers the loud `400` above), and Codex's `prompt_cache_key` is stripped before upstreams as described under Translation Fidelity.
  - **Translation Fidelity (loud, not lossy)**: conversions between client surfaces (OpenAI chat, Anthropic messages, Responses) and native Anthropic/Gemini/Ollama upstreams refuse what they cannot express instead of silently degrading it — the combo fails over, and a client error answers `400`. Unenumerated Anthropic top-level fields (`cache_control`, `inference_geo`, `speed`, `diagnostics`, future fields) are preserved verbatim and restored toward Anthropic upstreams (the request requires an Anthropic-format candidate, as do non-standard `thinking` types such as `between_tools`/`compaction`). Disagreeing output-cap spellings (`max_tokens` vs `max_completion_tokens`, on chat and Anthropic alike; equal or `null` passes) are a loud `400` naming both, never resolved by candidate. A `required`/`any`/named `tool_choice` with no declared tools — or naming an undeclared tool — is an error on every surface, never a silent `auto`; non-function tools, duplicate tool names, and non-object tool schemas likewise fail loudly toward native shapes. Non-text `modalities`, output `audio`, `prediction`, non-default `verbosity`, and non-`auto` `service_tier` (Anthropic also expresses `standard_only`) fail over toward native shapes. `prompt_cache_key` and `safety_identifier` are router-owned: stripped before every upstream (some OpenAI-shaped upstreams 400 on them; caching/affinity are the Router's) and signalled in `x-vibe-dropped-fields`; affinity still reads `prompt_cache_key` and the Responses response still echoes both. Declared known loss: `cache_control` breakpoints and tool `strict` toward Gemini/Ollama are dropped (no spelling there; rejecting them would block Claude Code failover — a cache breakpoint is a cost hint, not a semantic constraint). Usage extras survive: Anthropic `service_tier`/`inference_geo` reach Anthropic clients (JSON and stream), Gemini thought tokens report as `completion_tokens_details.reasoning_tokens`, and Responses usage carries `input_tokens_details.cache_write_tokens`. Anthropic `max_tokens: 0` cache pre-warm is served end-to-end on `/v1/messages` only: it requires an Anthropic-format candidate (non-Anthropic members are skipped pre-contact), emits exactly `0` upstream (never the 4096 default; a bare zero from an OpenAI-shaped client stays loud, and OpenAI/Responses zero handling is unchanged), and refuses locally — before any contact — combined with `stream: true`, non-disabled thinking, structured outputs (`output_config.format`), or a forced `tool_choice`. The empty-content `stop_reason: "max_tokens"` answer is a success with usage (cache creation/read included) preserved; absent usage stays unknown, never reported zero. A pre-warm bypasses the prompt cache get and put, disables judge retry, and otherwise follows the generating-request rules (affinity pin honoured/recorded, guardrails/transforms, daily budget gate). The table-driven conformance suite (`crates/vibe-router-translate/tests/conformance.rs`) pins every case per shape, including the known-loss declarations.
  - **Side Endpoints (stated-capability gated)**: `POST /v1/embeddings`, `POST /v1/rerank` (the Cohere/Jina shape — OpenAI has no rerank endpoint), `POST /v1/moderations`, `POST /v1/audio/speech`, `POST /v1/audio/transcriptions` and `POST /v1/audio/translations` (multipart, 26 MiB bound), `POST /v1/images/generations`, and `POST /v1/images/edits` (multipart: one `image` part or one or more `image[]` parts, a single spelling, optional `mask`, capped `prompt`, `n` 1–10; duplicate known singleton fields and bracket-index spellings of known fields (`model[0]`, `provider[max_price]`, `image[0]`) are a loud 400; only the exact `[]` spelling of genuine array fields stays) route through the same auth, permit, combo resolution, failover, and usage accounting as chat — but only to models whose declaration *states* the matching capability (`capabilities = ["embeddings"]` per model in config or the admin API, or a `capabilities` array in the catalog/discovery feed). Capability is never inferred from the model id: a chat-only model named `text-embedding-3` is not an embedding model, and when nothing states the capability the answer is an honest `404` before any upstream contact. Bodies forward verbatim to OpenAI-format providers (URL derived from `base_url`: `.../chat/completions` → `.../embeddings`), a 2xx without usable payload fails over instead of fabricating success, and `GET /v1/models` advertises each model's stated `capabilities` (a combo reports the member intersection).
  - **Side-Operation Pricing Honesty**: side rows price through the same rate table as chat (persisted operator rate, then declared `price_micros`, then frontier estimate), from token counts the upstream actually stated and/or a stated unit quantity priced by an optional persisted unit rate (`image_micros` per returned image, `speech_char_micros` per 1M speech input characters, `transcription_second_micros` per transcription second, `search_unit_micros` per rerank search unit — set via `POST /api/rates` or `vibe-router rates set --image-micros/--speech-char-micros/--transcription-second-micros/--search-unit-micros`; declared/frontier tiers never state unit rates). A mixed token + unit bill sums both components; either component unrated books **unpriced** (unknown cost: no cost header, no `usage.cost`, counted in the unpriced rows), never a fabricated `0` — as does a stated unit quantity with no stated unit rate, or a stated unit rate whose answer states no quantity. An explicit unit rate of `0` states the unit side free (e.g. token-billed images). Quantities price only what is stated/known: returned `data[]` length (not requested `n`), speech input Unicode scalars (the input sent upstream), stated `usage.seconds` (millis internally), stated `search_units` (fractional included). A model priced only by a unit rate still meter-bills: it does not read free to the daily-budget gate on side operations. The stated quantity rides the usage row (`images_returned` / `speech_input_chars` / `transcription_millis` / `search_units_micro`, `null` = absent, on `GET /api/usage/recent` and the export; schema v6 additive migration). Each usage row also records its `operation` (`chat` by default, else the side operation's name — `embeddings`, `rerank`, `moderations`, `audio/speech`, `audio/transcriptions`, `audio/translations`, `images/generations`, `images/edits`; schema v5 additive migration, pre-existing rows read `chat`), returned on every `GET /api/usage/recent` row.

    | Operation | Prices today when… | Always unpriced when… |
    |---|---|---|
    | Embeddings | the answer states `usage.prompt_tokens`/`total_tokens` and a rate is known | no usage stated, or no rate known |
    | Rerank | token usage is stated (`usage.*`, or Cohere-shape `meta.billed_units.input_tokens`/`output_tokens` preferred / `meta.tokens.*`; an explicit-zero `usage` object beside stated meta tokens prices the meta tokens, not $0) and/or `search_units` is stated (`meta.billed_units.search_units`, else `usage.search_units`; a `null` meta value states nothing and never shadows a stated usage bill; any spelling, fractional included) beside a stated `search_unit_micros` — mixed bills sum both | a stated `search_units` with no stated `search_unit_micros` (pricing tokens alone would silently drop the search charge), a stated `search_unit_micros` whose answer states no `search_units`, an unreadable stated quantity/token spelling, or no rate known |
    | Moderations | the answer states `usage.prompt_tokens`/`total_tokens` and a rate is known | no usage stated (the common shape), or no rate known |
    | Transcriptions | token usage is stated (`usage.input_tokens`/`output_tokens`) and/or duration is stated (`usage.seconds`) beside a stated `transcription_second_micros` — mixed bills sum both (translations share the duration shape) | stated seconds with no stated `transcription_second_micros`, a stated second rate whose answer states no seconds (incl. plain-text/SRT/VTT answers), or no rate known |
    | Speech (TTS) | a stated `speech_char_micros` prices the input's Unicode scalars (the answer is binary audio with no usage; any stated token component sums beside it) | no stated `speech_char_micros` — the character quantity is always known, so a token-only rate never prices speech |
    | Images | the returned `data[]` length prices beside a stated `image_micros` and/or stated token usage (`usage.input_tokens`/`output_tokens`) — mixed bills sum both | returned images with no stated `image_micros` (state `0` for token-billed images), a stated image rate whose answer returns no `data[]`, or no rate known |

  - **Route Explanation**: every routed request records why each candidate did or did not serve — combo, chain length, served candidate, `fell_back_past`, failover count, and a chronological attempt trail (candidate, chain index, outcome code — `served`, `failed`, `client_error`, `blocked_cooldown`, `blocked_rate_limited`, `demoted_capability`, `demoted_context`, `demoted_modality`, `context_overflow`, `skipped_budget`, `skipped_capability`, `skipped_data_policy`, `skipped_price_ceiling`, `skipped_provider_preference`, `skipped_require_parameters`, `malformed`, `format_mismatch`, `budget_blocked`, `not_tried_attempt_cap`, `not_tried_deadline` — plus HTTP status where one honestly exists, contacted flag, health verdict, classifier-stated cooldown, known blocked-for time, contacted sends including same-candidate retries, and `member_budget_exhausted: true` only on an attempt a per-member budget actually bound; a streamed attempt that merely opened books `outcome: served` with no verdict — the pump judges the stream when it ends, so the trail never claims `success` on a row that finishes 502/499), and the affinity disposition (`affinity {outcome, source, promoted_from_index}`) when session affinity engaged. Codes, statuses, and counts only: an explanation never carries an upstream detail string, URL, or credential. It is stored as byte-capped (8 KiB) versioned JSON (`{"v":1,...}`, trail capped at 32 entries with a `truncated` flag; counts stay exact) in the nullable `usage.route_explanation` column (schema v4, additive migration; older rows, direct-model cache hits, and disconnect rows read `null`; a combo cache hit carries the combo/strategy trail with no attempts, since no walk happened), returned as `route` (object or `null`, alongside `error_code` and `cached`) on each `GET /api/usage/recent` row, and shown in the dashboard's Recent Request Log as a failovers badge with an expandable attempt trail (English/Persian). Failed rows book the real failover count instead of `0`, early-committed streams book the trail when routing resolves, and a disconnect that aborts routing books its 499 row without one.
  - **Request-ID Correlation**: every inference request (chat, Anthropic messages, `count_tokens`, Responses, side endpoints) is minted a server-generated id at ingress (`vr_` + 32 lowercase hex chars) before auth or routing, and every outcome carries it on both `x-vibe-request-id` and the `x-request-id` alias — success, stream, early-commit, cache hit, routed error, pre-routing rejection (401/400/413/415/408/503), wrong method, even a caught panic `500`; both spellings are CORS-exposed for browser clients. The same value is stored on the request's usage row (schema v7 nullable `usage.request_id` with a partial index, additive migration; pre-v7 rows read `null`), cache-hit, routed-error, and 499 disconnect rows included, so a header can be matched to exactly its row: `request_id` rides every `GET /api/usage/recent` row, `GET /api/usage/recent?request_id=vr_…` filters exact-match (malformed or duplicate parameters are loud `400`s, a well-formed unknown id is an empty list), the usage export appends a `request_id` column, and the dashboard Recent Request Log shows the id with a copy button (English/Persian). An inbound `x-request-id` is never adopted, stored, or forwarded upstream, and the id is never part of the prompt-cache key — identical requests mint distinct ids and still hit each other's cache entry. `count_tokens` carries the headers but books no usage row, so its id correlates to nothing stored. Non-inference reads (`/v1/models`, `/v1/assignment`, dashboard, `/api/*`) mint nothing.
  - **W3C Trace-Context Propagation**: when a client sends a valid W3C `traceparent` header on an inference request (chat, Anthropic messages, `count_tokens`, Responses, side endpoints incl. multipart), the Router propagates the trace: every upstream attempt (key rotation, same-candidate retry, failover; OpenAI/Anthropic/Gemini/Ollama wire formats, proxy/relay hops as ordinary headers) carries `traceparent: 00-<trace-id>-<gateway-span-id>-<01|00>` with one gateway span id per client request and the sampled flag forwarded faithfully (reserved flag bits cleared, future versions normalized to `00`), plus the client's `tracestate` verbatim when it is a single value of at most 1024 visible-ASCII/tab characters (a bad `tracestate` drops alone). Every inference outcome echoes `x-vibe-trace-id: <trace-id>` and that same outbound `traceparent`, overwriting any handler/upstream value: success, stream, early-commit, cache hit, routed error, pre-routing rejection, wrong method, even a caught panic `500`; both are CORS-exposed and `traceparent`/`tracestate` are CORS-allowed request headers. The trace id is stored on the usage row (schema v9 nullable `usage.trace_id` with a partial index, additive migration; pre-v9 and untraced rows read `null`), cache-hit, routed-error, and 499 disconnect rows included: `trace_id` rides every `GET /api/usage/recent` row, `GET /api/usage/recent?trace_id=<32hex>` returns all rows of that trace (malformed or duplicate parameters are loud `400`s, a well-formed unknown trace is an empty list), the usage export appends a `trace_id` column, and the dashboard Recent Request Log shows it with a copy button (English/Persian). Validation is strict W3C (lowercase hex only, nonzero ids, version `ff` forbidden, exactly one `traceparent` value) and fail-silent: an absent, invalid, or multiple header is ignored entirely, never a `400`, and neither echo header is sent, a trace id is never fabricated. On by default (`[trace_context] enabled = true`, hot-reloadable; the client explicitly sent a standard propagation header); `enabled = false` strips `traceparent`/`tracestate`/`baggage` at ingress and forwards, echoes, and stores nothing. `baggage` is never forwarded or stored either way (deliberate non-goal: it routinely carries user/session identifiers), `tracestate` is never stored or echoed, the trace never enters the request body, prompt-cache key, or prompt log (a cache hit forwards nothing but still echoes and stores), a provider-configured static `traceparent`/`tracestate` header wins over propagation for that hop, and the trace id is never used for auth, rate limiting, affinity, or routing. `GET /api/status` reports `trace_context.{enabled,valid,invalid}` cumulative counters, scoped to authenticated inference outcomes (unauthenticated, wrong-method, and preflight presentations never move them; open mode passes auth and counts); no Prometheus metric ever carries a trace-id label. Honestly scoped: this propagates trace context and records the trace id, it does not create, store, or export spans, and the gateway span id is a hop identity only, so no span will appear in any tracing backend until OpenTelemetry export exists.
  - **Client Deadline Header**: `x-vibe-deadline-ms: <integer>` on any inference surface (chat, Anthropic messages, `count_tokens`, Responses, side endpoints incl. multipart) states how long the client is willing to wait for routing to produce an answer. The effective bound is `min(strategy.request_budget_ms, header)` with the same clock origin and scope as the operator budget — it bounds time-to-first-byte across attempts, same-candidate retry sleeps, blocked-candidate waits, and per-member caps (composing by `min()`), and non-streaming requests bound their total wait exactly as the attempt deadline already does. It is tighten-only: a value above the operator budget clamps instead of rejecting, and every inference outcome echoes `x-vibe-deadline-ms: <effective>` (success, stream, early-commit, cache hit, routed error, pre-routing rejection; CORS-allowed request header, CORS-exposed echo) so the client always reads the bound that actually applied. The echo is the effective cap, not remaining time. Zero, negative, non-integer, duplicate, or multiple values are a loud `400` in the surface envelope with zero upstream contact and no echo. There is no body-field spelling, the header never enters the prompt-cache key (deadline and no-deadline requests share entries, and a cache hit inside any deadline serves and echoes), and it is stripped at ingress, never forwarded upstream. Honestly scoped: this is a routing bound, not a completion guarantee — a stream that opens before the deadline is never killed by it (`strategy.stream_total_timeout_ms` stays operator-only) and may outlive it, and an attempt contacted before the deadline may still bill upstream after the client stops waiting; the deadline caps waiting, not spend. When the client bound is the binding one and no better upstream error exists, the terminal error keeps the request-budget-exhaustion shape with detail naming the client deadline, and the route explanation gains additive `deadline_source` (`client`/`operator`) and `deadline_ms` (present only when the client set it; `deadline_exhausted: true` only when the client bound ended the walk, with the existing `not_tried_deadline` trail for the untried remainder). On by default (`strategy.allow_client_deadline = true`, hot-reloadable; tightening needs no opt-in); `false` makes a request carrying the header a loud `400` naming the switch, never silently ignored. `GET /api/status` reports `deadline.{allow_client,client_set_total,client_clamped_total,client_deadline_exhausted_total}` cumulative counters (set/clamped scoped to authenticated inference outcomes, like the trace counters; the echo itself still rides every outcome), rendered as a dashboard status line (English/Persian).
  - **Gateway Rate-Limit Headers**: when `limits.per_api_key.requests_per_minute` is configured, every authenticated inference response tells the presenting key where it stands in its own fixed 60-second window, in the surface's conventional spelling — `x-ratelimit-limit-requests` / `x-ratelimit-remaining-requests` / `x-ratelimit-reset-requests` (a duration such as `42s`, OpenAI-style) on chat, Responses, and the side endpoints, `anthropic-ratelimit-requests-limit` / `-remaining` / `-reset` (an RFC 3339 instant) on `/v1/messages` and `count_tokens`; both spellings are CORS-exposed. The window is identified after this request is booked (cache hits and `count_tokens` count, as they already did against the cap) and its figures are read when the response headers are stamped, rides success, stream, early-commit, cache hit, routed error, and pre-routing rejections alike, reads `remaining: 0` on the RPM `429` itself beside `Retry-After`, and on a concurrency rejection shows the window as-is, proving nothing was burned. Honestly scoped: these numbers describe only this gateway's per-key cap — never a relayed upstream quota (shared with other clients, and under failover possibly a model your next request never touches), and there are no token headers because no per-key TPM cap exists to report. When no per-key RPM cap applies (open mode, cap unconfigured, unauthenticated, wrong method) the headers are absent — absence means no gateway cap, never zero and never infinite — and any upstream or handler value under these names is stripped or overwritten so the scope can never be misread. `remaining` is the state at response-header time (concurrent requests on the same key may consume more before you act) and the fixed window refills in full at the reset, not gradually; SDKs and pacing clients that already read OpenAI/Anthropic rate-limit headers work unchanged.
  - **Client-Stated Request Tags**: a client may label an inference request for cost/usage attribution, with the header spelling winning over the body spelling: `x-vibe-tags: feature=doc-summarizer, env=prod` (comma-separated; `x-litellm-tags` is accepted as a migration alias, and both spellings present must state the identical set or the request is a loud `400`), or body `metadata.tags: ["feature=doc-summarizer", "env=prod"]` on the JSON surfaces (chat, Anthropic messages, `count_tokens`, Responses, JSON side endpoints; multipart surfaces take the header only). At most 8 tags, each 1-64 characters of `[A-Za-z0-9._:/=-]` (no `@`, whitespace, or control characters, so a tag can never smuggle an email or a user id), deduplicated into a canonical sorted set. A malformed header, a malformed `metadata.tags` shape (validated even when the header wins), or tags while recording is off are a loud `400` in the surface envelope with zero upstream contact and no echo; absent means untagged, never a fabricated default. Every inference outcome that carried valid tags echoes `x-vibe-router-tags: <canonical>` (success, stream, early-commit, cache hit, routed error, pre-routing rejection after validation; both request spellings are CORS-allowed and the echo is CORS-exposed), overwriting any handler/upstream value. Header tags are stripped at ingress and never forwarded; body extraction is read-only and the body is forwarded exactly as it arrived, so body tags do reach the upstream inside `metadata` (choose the header spelling when that matters). Tags never enter the prompt-cache key in either spelling, so differently tagged requests share cache entries and each hit books its own set. The canonical set is stored on the usage row (schema v10: nullable `usage.tags` JSON array plus an indexed `usage_tag(usage_id, tag)` side table, additive migration; pre-v10 and untagged rows read `null`), cache-hit, routed-error, and 499 disconnect rows included; retention folding deletes side rows with their folded rows. `count_tokens` validates and echoes but books no row and stores nothing. Read surfaces: `tags` (array or `null`) rides every `GET /api/usage/recent` row, `?tag=<exact>` filters exact-match and repeats with AND semantics (malformed is a loud `400`, a well-formed unknown tag is an empty list, combining with `request_id`/`trace_id` is a loud `400`), the usage export appends a comma-joined `tags` column under the CSV formula guard, and `GET /api/costs` gains `breakdown.by_tag` (per-tag requests/succeeded/failed/tokens/`cost_micros`/`unpriced_rows` with `cost_is_floor`, an explicit untagged bucket, and `retention_truncated` when folded history exists). By-tag figures cover retained raw rows only and are not a partition: a multi-tag row counts its full cost under each tag, so per-tag sums exceed the total; unknown cost stays unpriced and makes the tag cost a floor. The dashboard shows tag chips in the Recent Request Log and a by-tag table on Costs with the overlap/floor caveats (English/Persian), and `vibe-router costs` gains the same by-tag section. On by default (`[usage] record_request_tags = true`, hot-reloadable); `false` makes a request stating tags a loud `400` naming the switch, never silently dropped. `GET /api/status` reports `usage_tags.{enabled,tagged_total}` (authenticated inference outcomes only) and Prometheus gains only the unlabelled `vibe_router_tagged_requests_total` counter: a tag value is never a metric label. Honestly scoped: tags are self-asserted and untrusted, an attribution label and not an identity; they are never used for auth, routing, affinity, rate limiting, budgets, or the cache key, and per-tag budgets are out of scope.
  - **Usage/Audit Export**: `GET /api/usage/export?format=csv|jsonl&from_ms=&to_ms=&limit=` (behind the `/api/*` admin guard: an admin key when `server.admin_keys` is configured — then an inference key is not enough — otherwise the inference key, and no key in open no-key mode) downloads chronological usage rows in the inclusive epoch-millisecond range (either bound open), bounded by `limit` (default 1,000, max 10,000; an over-cap limit clamps) with `x-vibe-export-rows` / `x-vibe-export-truncated` stating the cap honestly and `x-vibe-export-retention-truncated` stating whether retention-folded history sits inside the range (day-granular: a range touching a folded UTC day reports `true`), so a folded export never reads as the complete record. Columns are the existing usage fields only (models, provider, combo + strategy, status, tokens incl. cache subsets, estimated flag, latency, failovers, `cost_micros`, unpriced, role, cached, error code, operation, stated unit quantities, and the appended `request_id` correlation, `trace_id`, and comma-joined `tags` columns) — usage rows store no prompt/response content, so none can leak. Cache-hit rows state their combo (and, on a direct combo hit, its strategy) like routed rows; a client `models[]` hit states the combo with no strategy, since a list never rotates. CSV is RFC 4180-quoted with a spreadsheet-formula guard on client-stated names (leading whitespace/control characters do not smuggle a formula past it); unknown params, duplicate params, and malformed values are loud `400`s.
  - **Daily Usage Time Series**: `GET /api/usage/daily?days=N` (same `/api/*` admin guard) returns one entry per UTC day for the last `days` days (default 30, hard cap 366; an invalid, duplicate, or unknown parameter is a loud `400`, never a silently clamped window), zero-filled with no gaps and today flagged `partial`. Each day states `requests`, `succeeded` (status 200-299), `failed` (status >=400 except 499 client disconnects; 3xx/499 rows count only in `requests`), prompt/completion/total tokens as recorded (estimates included, counted in `estimated_rows`), the priced `cost_micros` sum, and `unpriced_rows` with `cost_is_floor` — the cost is a floor, not exact, whenever unpriced rows ride that day. Figures are exact across raw rows and the retention rollup (the rollup already stores every summed field per UTC day), so a day reads identically before and after it folds. The dashboard Costs tab charts the last 30 UTC days as request bars (today hatched as partial, exact numbers in each bar's tooltip, an honest empty state when nothing was recorded; English/Persian).
  - **Tool Connection Snippets**: `vibe-router env <tool>` (`claude-code`, `codex`, `cursor`, `cline`, `opencode`, `openai`) and the dashboard Connect tab (`GET /api/connect`, admin-guarded) render the same server-side snippet for your endpoint, key reference, and first combo/model. Keys are referenced by `$ENV_NAME` or placeholder — a literal configured key (and never the admin key) is never printed. Codex's snippet points `wire_api = "responses"` at the Router's `/v1/responses` endpoint.
  - **RTK Tool-Result Compression (opt-in)**: `[rtk] enabled = true` shrinks oversized tool results (over `min_bytes`, default 16384, and at least 50 lines) on every surface before the cache key: consecutive duplicate-line runs (≥4) collapse behind an exact-count marker, then the middle is omitted behind a marker stating exactly how many bytes/lines were dropped, keeping whole head/tail lines (`head_bytes`/`tail_bytes`, default 6144 each). Only `tool`/`function` text is touched; `cache_control`-bearing and already-marked results skip, and with `keep_latest` (default) the newest results after the last assistant message stay whole. A per-request `x-vibe-rtk: off|on` header overrides the config either way (invalid = 400); responses that saved bytes carry `x-vibe-router-rtk-saved-bytes` (alias `x-vr-rtk-saved-bytes`) on success, stream, and cache hit; `GET /api/status` reports the `[rtk]` config plus cumulative exact `saved_bytes_total`; hot reload applies live. Savings are exact bytes only — no token or dollar figure is derived.
  - **Guardrails (opt-in)**: `[guardrails] enabled = true` scans outbound request text on every surface (after Caveman/RTK, before the cache key) for PII/secret patterns — the model id included, PII-only, since a passthrough provider forwards its suffix verbatim (under `redact` a matching id refuses locally rather than being rewritten, which would break routing) — email, phone, Luhn-valid card-like numbers, well-known API-key prefixes (`sk-…`, `ghp_…`, `AKIA…`), mod-97 IBANs — and conservative prompt-injection override phrases in user/tool text and tool/function definitions (quoted or discussed phrases do not match). Side endpoints (embeddings, moderations, rerank, speech, images, transcription `prompt`) scan **PII only** over their outbound text — injection phrases there are data to classify/embed, and moderations input must reach the classifier — with the same header rules (invalid `x-vibe-guardrails` = 400) and transparency headers on success and error; binary side responses carry an allowlisted `Content-Type` (speech `audio/*`, transcription `text/plain`/`text/vtt`/SRT, else `application/octet-stream`) plus `X-Content-Type-Options: nosniff` on every side success. `pii_action = "warn"` (default; report only) `| "redact"` (replace with `[REDACTED:<kind>]`; the redacted form is cached and sent) `| "block"` (local 400, no upstream contact); `injection_action = "warn"` (default) `| "block"`. A per-request `x-vibe-guardrails: on` header opts a request in; `off` disables scanning only when the operator sets `allow_header_override = true` (default `false`) or every action is `warn` — an inference client cannot switch off operator block/redact (invalid value = 400); scanned responses carry `x-vibe-guardrails-action` / `-matches` / `-kinds` (plus `x-vr-` aliases) — counts and kinds only, a matched value is never logged or reported; `GET /api/status` and the dashboard report the config plus cumulative counters; hot reload applies live.
  - **Response Healing (opt-in)**: bounded, syntax-only repair of JSON answers on the way out, off by default. Precedence per request is header `x-vibe-response-healing: on|off` (every surface; duplicate/multiple values are a loud `400`, never first-wins) > body `plugins: [{"id": "response-healing"}]` (OpenRouter-compatible, chat/Anthropic/Responses; consumed by the Router and stripped before the cache key and any upstream send on every surface — inert where nothing can heal, count_tokens and side endpoints included — an unknown plugin id or a plugin entry carrying keys beside `id` is a loud `400` naming it, zero upstream contact) > `[response_healing] enabled` (hot-reloadable). Non-streaming only: healing with `stream: true` is a loud `400` naming the stating surface, never a silent no-op; healing requests bypass the prompt cache get and put (the cache header states `MISS`), so a healed answer is never replayed as if the model produced it. Eligible text is message string content only when JSON was requested (`response_format` / `text.format` `json_object|json_schema`, Anthropic `output_config.format`) plus tool-call argument strings whenever healing is on; content-part arrays, refusals, reasoning, and plain-text answers are never touched. The repair list is closed — strip one surrounding markdown fence, extract a single balanced top-level `{...}`/`[...]` from prose (two candidate values are unrepairable), remove trailing commas outside strings, escape raw control characters inside strings, append missing closers in stack order (never on a truncation finish, never mid-string/mid-number/mid-literal) — and nothing else: no single quotes, unquoted keys, comments, `NaN`/`Infinity`, coercion, or schema repair. A repair is accepted only when the result parses (top-level object for `json_object` and tool arguments); otherwise the original passes verbatim, valid JSON passes byte-identical, and healing never fails a request. Opted-in non-streaming answers carry `x-vibe-response-healed: true|false` plus `x-vibe-response-healed-kinds` when true (both CORS-exposed); `GET /api/status` reports cumulative `response_healing.{attempted,healed,unrepairable}` counters; usage/cost/health accounting is unchanged and content is never logged.
  - **Webhook Alerts (opt-in)**: `[alerts] webhook_url = "https://…"` posts operator events to your receiver: `budget.threshold_crossed` (once per UTC day at `budget_threshold_pct`, default 80, of `limits.daily_budget_micros`), `budget.exhausted` (once per UTC day at the cap), `provider.auth_failed` (a pooled key retired on an upstream 401/403; at most once per provider per 30 minutes), `provider.exhausted` (a key-pool mark — auth retirement, 429 cooldown, pacing — left zero healthy keys; paced until the earliest reopen, clamped to 60s–24h), `provider.secret_unresolvable` (a configured secret could not be resolved for one attempt — a pooled key rotating on, or a pool-less configured header secret; warning, at most once per provider per 30 minutes, no upstream status, never the env var name or file path), and `test.ping` via admin `POST /api/alerts/test`. Provider events are transitions observed where the pool mark (or unresolvable-secret attempt) happens, never per-request; other pool-less attempts emit nothing, and `alerts.provider_events = false` (default `true`) turns them off, hot-reload included. Payloads are operator facts only (event/severity/budget figures; for provider events: provider id, upstream status, healthy/total key counts, reopen seconds, timestamp) — never prompts, keys or key indices, models, or upstream bodies. Signed with HMAC-SHA256 over `{timestamp}.{raw_body}` (`X-Webhook-Id`/`-Event`/`-Timestamp`/`-Signature: sha256=<hex>`; secret is a literal or `env:`/`file:` reference, resolved at startup/reload and never read on the request path, unsigned only if omitted; blank literals are a config error; `config validate` warns when the reference cannot resolve (alerts then drop), and `--strict` hard-fails it). Delivery is at-least-once within the process: bounded queue (64, drop+count when full), 4 attempts with backoff (408/429/5xx/transport retry; other 4xx and redirects do not), 10s per attempt, queued alerts lost on restart — dedupe on the event id. Target policy: public `https` by default; loopback/private targets and plain `http` to them require `allow_private_targets = true`; cloud-metadata/link-local targets, URL credentials, and fragments are always rejected; DNS answers are checked and pinned at delivery so the checked address is the dialed address. `GET /api/status` reports `alerts` counters (never the URL or secret); hot reload applies live.
  - **Caveman Mode (opt-in)**: `[caveman] enabled = true` with `level = "light" | "medium" | "full"` appends a terse-style directive to the system prompt on every surface (before the cache key, so caveman and plain answers never share a cache entry); a per-request `x-vibe-caveman: off|light|medium|full` header overrides the config either way, and an invalid value is a 400. Applied responses carry `x-vibe-router-caveman: <level>` (plus `x-vr-caveman` alias) on success, stream, and cache hit; `GET /api/status` reports `caveman.{enabled,level}`; hot reload applies live. The directive keeps code, JSON, tool arguments, errors, and numbers exact — and no token-savings figure is claimed anywhere: compliance is the model's behaviour, not a measured Router property.
- **Native `Vibe-Link` Synergy Protocol (with Vibe Assembly)**:
  - Telemetry response headers: `x-vibe-request-id` + `x-request-id` (the server-minted correlation id on every inference outcome, stored on the usage row — see Request-ID Correlation), `x-vibe-trace-id` + `traceparent` when the client sent a valid W3C `traceparent` and propagation is on (the trace echo on every inference outcome, stored on the usage row — see W3C Trace-Context Propagation), `X-Vibe-Router-Cost-Micros`, `X-Vibe-Router-Latency-Ms`, `X-Vibe-Router-Cache`, and `X-Vibe-Router-Provider`, each also sent under a short alias (`x-vr-cost-micros`, `x-vr-latency-ms`, `x-vr-cache`, `x-vr-provider`) with the same value. Routed responses (success, stream, cache hit, and routed error, on chat and side endpoints) also carry `x-vibe-router-failovers` (alias `x-vr-failovers`): failover transitions — candidates passed over before the serving one, or on failure the distinct candidates passed over minus the terminal one (a single direct failure is `0`) — and, when something actually served, `x-vibe-router-served-model` (alias `x-vr-served-model`; `cache` on a cache hit, absent on errors rather than fabricated). Early-committed streams (`strategy.stream_early_commit_ms`) send headers before routing resolves, so both route headers are absent there; pre-routing rejections (auth/validation/guardrails) carry neither. The recorded per-request cost is also mirrored into every non-streaming response body that carries a `usage` object (chat, Anthropic messages, Responses, and JSON side endpoints such as embeddings): `usage.cost` in USD beside the exact integer `usage.cost_micros`, the same figure as the cost header and the stored usage row — cache hits state a true `0`, and an unknown cost (unpriced model, or the usage record failed) removes `cost`/`cost_micros`/`cost_details` instead of relaying an upstream-sent figure as the Router's own; a body with no `usage` object never gains one just to carry cost. OpenAI chat streams carry it too: the terminal usage chunk is held until `[DONE]`/EOF, the usage row is recorded, and the recorded cost is injected into that chunk before it is released (early-committed streams included; a stream-cache replay states the hit's true `0`, since recordings are kept pre-injection). An explicit `stream_options.include_usage: false` opts out — no usage chunk is synthesized and an upstream one relays cost-stripped — and an unknown cost leaves the fields absent, never `0`. Streams still carry no cost *header* (headers go out before the cost exists), and upstream-sent cost fields are stripped from every other relayed chunk. Anthropic/Responses streams carry it in their held terminal event (`message_delta` / `response.completed`), recorded and injected the same way, early-committed and JSON-after-commit included.
  - Inbound role tracking (`X-Vibe-Role: boss | code | debug | judge | chat | hermes`) with per-role token & spend accounting.
  - **Judge Retry Bypass (`X-Vibe-Retry: 1`)**: Bypasses the cache and rotates to the next healthy candidate in the chain so code rejected by evaluation judges is retried on an alternative model.
- **Multi-Key Pool Rotation, 429 Backoff & Auth-Fault Retirement**:
  - Supports `RoundRobin`, `LeastLoaded`, and `Weighted` selection strategies across multiple API keys per provider. Honesty note: `Weighted` is selectable (`key_strategy = "weighted"`) but currently a no-op — every key is built with weight 1 and there is no config/API surface to set per-key weights yet, so it behaves exactly as round-robin until that surface exists.
  - Upstream 429 rate-limit responses trigger automatic exponential backoff cooldowns and instantly retry the next available healthy key transparently.
  - A 401/403 on a pooled key is treated as a *key* fault, not a request fault: that key is retired for a long auth cooldown (`auth.auth_cooldown_ms`, default 30 minutes, cleared on successful use or config reload) and the request rotates to the next healthy key — on both non-streaming and streaming paths. Only when every key is exhausted does the last 401/403 surface, unchanged and without a candidate-level cooldown wait.
  - Request-scoped errors (400/422 and validation failures) fail fast: they neither rotate keys nor retry, and they stop the combo chain — the next provider would see the same bad request. An upstream **404 is a candidate fault, not a client fault**: the router chose that candidate from config/catalog, so a vanished model (JSON `model_not_found` or a bare non-JSON 404 page) fails over to the next chain member and cools briefly instead of stopping the chain as `invalid_request_error` (an explicit `[[error_rules]]` entry for 404 still wins). Same for a **400 whose wording/code clearly names an invalid/unknown model or alias** (e.g. `Invalid model or alias: …` from a stale catalog entry): fail over + cool; any other 400 stays terminal, and a single gone model surfaces as its honest 400.
- **High-Capacity In-Memory Prompt & Stream Cache**:
  - Bounded LRU cache (256 MB default; profile-tuned). The key is a SHA-256 over the effective model id plus the **whole request body** (canonicalised, so field order does not matter; absent fields hash differently from explicit `null`) minus a small denylist of non-response-shaping fields — `user`, `metadata`, `store`, `safety_identifier`, `prompt_cache_key`, `stream` (streaming and non-streaming entries live in separate maps; `stream_options` stays in the key), and the router-internal `_vibe_retry`. Anything else forwarded upstream, including fields this build does not know about, keys the entry, so an unknown field costs a miss, never a wrong replay. Cache hits skip the upstream call entirely. Measured-judged ordering skips the cache get and put entirely, like combo latency ordering: `provider.sort: "throughput"`, the `:nitro` model suffix, and `provider.preferred_min_throughput` reorder from measured stats the key cannot carry, so replaying would serve a stale member for the TTL (stated-data price/latency ordering caches as usual).
  - Opt-in stream caching (`cache.stream_cache`) buffers and replays only cleanly completed SSE streams — truncated, over-cap, or errored streams are never cached; cache hits are recorded as zero-cost usage rows.
  - Exact-match semantics, stated plainly (wave 52 audit, pinned by test): this is an exact-match cache, not a semantic one. Every routed answer states `x-vibe-router-cache: HIT|MISS` (alias `x-vr-cache`). An exact repeat replays verbatim — including a `temperature > 0` request (temperature keys the entry; absent temperature is also a sampling default upstream, so replay cannot key on it — force variation per request with `Cache-Control: no-cache`/`no-store`, which bypasses both replay and store, or disable the cache) and a tool-call answer (identical body means identical agent state, so a retry receives the same call instead of a second upstream generation). Weak 200s (empty/error-finished choices) and fallback-served answers are never stored, and identity changes (endpoint, members, combo strategy/sticky, routing metadata) purge. The cache is shared across client keys and roles by default — keys are anonymous slots in a single-operator deployment and the key carries no caller identity. Before any multi-tenant use, opt in to `cache.partition_by_client_key = true` (wave 57): entries then key per presenting client key (a truncated hash of the key material, never the raw key) on the chat, stream, Anthropic, and Responses surfaces, so one caller's answer never replays to another; the same caller still shares across surfaces. Default off is byte-identical keys and zero behaviour change, and the flag hot-reloads (a successful reload purges the cache as usual, so toggling starts cold; the partition itself needs no purge — other-partition entries simply miss). Open mode has no caller identity and stays shared even with the flag on, duplicate keys share one partition, a key-list reorder keeps partitions, and rotating a key cold-starts that caller's partition (key material is the interim identity until named clients land). The self-asserted `x-vibe-role` header is deliberately not a partition axis: any caller can claim any role.
- **Virtual Model Aliasing**:
  - Map arbitrary model names (e.g., `fast`, `coder`) to underlying combos or provider targets via REST, CLI, or Web UI.
- **Automatic `Vibe Local` Node Discovery**:
  - Discovers local worker nodes on this PC and across the LAN via a UDP probe (`VIBE_DISCOVER_V1` on port 20131, loopback + broadcast) with an HTTP fallback (`GET http://127.0.0.1:20129/v1/models`) for hosts that block UDP.
  - Responding nodes are registered as passthrough OpenAI providers (`vibe-local` for the canonical loopback node, `vibe-local-<host>` for LAN workers) and removed automatically when they stop responding.
  - Controlled by `server.auto_discover_local` (default `true`). Set `VIBE_LOCAL_TOKEN` in the environment to authenticate against the secured **loopback** node; the token is referenced as an `env:` secret and resolved at request time, never stored literally. It is sent only to loopback bases — never to a UDP-discovered LAN node (a UDP reply is unauthenticated, so any LAN host could claim the token by answering first). LAN discovery's trust boundary is the trusted LAN itself: a discovered LAN node is registered without auth and receives the prompts routed to it, so disable `auto_discover_local` on networks you do not trust.
- **Remote Catalog Sync & Auto-Combo (`daily-free`)**:
  - Point `server.remote_catalog_url` at Vibe Radar's `docs/catalog.json`; the router refreshes it every `server.remote_catalog_interval_secs` (default 900s, 30s floor) on a bounded 15s / 2 MB budget.
  - Both the legacy `providers` + `daily_free_chain` shape and Radar-native `generated_at` + `provider_models` + `keyless_endpoints` shape are accepted, including mixed documents.
  - Advertised models overlay existing providers **without touching configured endpoints or credentials**. Radar `provider_models` only augment an existing `openrouter`. The whole `daily-free` chain (legacy chain + OpenRouter models + keyless + auto-registered catalog models, deduplicated) is then ranked globally: stated tier first (strong → weak, unknown last), then stated quality score, then tool support (known tool-capable, then unknown, then known-incapable), then feed order. Free upstreams are unstable by nature: a stated free tier can rate-limit, shrink, change its terms, or disappear between syncs, and catalog counts / tier coverage are whatever the feed states at sync time, never a fixed inventory. `daily-free` is a best-effort failover chain over whatever currently resolves, not a guarantee of free capacity: when every member is cooling or exhausted it answers an honest `429`/`503` instead of inventing a success.
  - **Honest free-tiers view** (dashboard Free Tiers tab, `GET /api/free-tiers`, admin-guarded): per registered provider, the catalog-stated free-tier limits (`rpm`/`rpd`/`rpw`/`rpmo`/`tpm`/`tpd`/`tpw`/`tpmo`/`concurrency`, plus stated basis/reset/source) exactly as stated — a dimension no source stated is unknown / not stated, never unlimited or zero. Identical stated limit sets across a provider's models are shown once and never multiplied by model count (the catalog does not say whether quota is shared per account or per model). Monthly estimates derive only from stated daily limits (×30 days) and/or stated monthly limits (the smaller cap when both are stated); minute/weekly limits never scale to a month. Headline totals sum stated-only estimates from providers whose single stated set covers known-free models only, with the count of providers lacking a stated estimate beside them; duplicate registrations (identical endpoint + identical stated limits) count once.
  - **One-time credit, labelled as such** (wave 94 batch E): catalog billing/access statements (`free_credits`, `credits_only`, a stated `grant_tokens_total`) ingest as a stated offer on the model, with the grant size only where the catalog states one (unstated stays unknown, never invented), the source note verbatim, and the claim URL. A finite grant is never daily or recurring free: it is excluded from `daily-free`, `auto_free_only`, budget exemption, and known-free advertising even beside `free: true`, `truly_free`, a zero stated price, or subscription billing, while normal direct/combo/auto routing with the operator credential still works. `GET /api/free-tiers` carries the offer per limit set and the grant in stated limits, excludes grants from quota counts, monthly estimates, and headline totals, and lists unregistered credits-only catalog providers separately in `catalog_offers` (name, stated grant or size not stated, note, claim URL; no route until the operator registers them). Claiming a grant is the operator's own action at the provider: the router surfaces the claim URL, it does not claim grants for you, and an unclaimed or exhausted grant is not capacity. `/v1/models` and assignment roles carry additive `offer: {type, grant_tokens_total, note} | null`.
  - Public keyless endpoints become anonymous passthrough `radar-<kebab-name>` OpenAI providers; new catalog-only providers and keyless endpoints are SSRF-guarded. Candidates are deduplicated in feed order, and stale providers/overlays are removed on later syncs. A feed with no collections, or one generated before the last applied feed, is a sync error (fast retry), never a silent rollback; redirects from the feed host are not followed. The applied catalog persists as a snapshot in the local database and replays at startup before the first fetch (only while the feed URL still matches), so a restart does not start nearly empty while the mirror is down.
- **Auto Models (`auto` + four ladders)**: five generated models over every declared model — `auto` (known-free first), `auto/coding`, `auto/fast`, `auto/cheap`, and `auto/tiered` (subscription → priced → unknown → known-free cost ladder) — each a bounded failover chain (cap 64) ordered by stated metadata and measured reliability, demoting never dropping. Detail under Budgets, Ordering & Stated Model Metadata below.
- **Context-Window Eligibility & Overflow Retry**: a candidate whose *stated* `context_length` cannot hold the estimated request (serialized body bytes / 3, base64 media payloads by a flat allowance, plus the stated `max_tokens`/`max_completion_tokens` reserve) is demoted behind every candidate that can — demoted, never dropped; an unknown window is never demoted, and latency ordering and affinity promotion stay inside that context tier. If an upstream still answers 400/413 with wording that clearly names a context-window overflow, that is candidate-scoped, not terminal: the chain fails over preferring larger stated windows (largest first, unknown next, at-or-below the proven-too-small floor last resort), with no cooldown, bounded by the attempt cap and request deadline; with no larger or unknown window left the upstream's own 400 answers terminally, and genuine client errors stay terminal.
- **Session Affinity (opt-in, `[strategy.affinity]`)**: pins a session to the concrete model that last served it and promotes that model to the front of its capability tier next turn, so provider-side prompt/KV caches stay warm; identity is hashed server-side and never stored or logged, cost ladders and directly requested round-robin combos are exempt (a pin would defeat the stated rotation; no marker, no cache skip, stray affinity headers inert — a client `models[]` list naming the combo keeps affinity), and `x-vibe-affinity: off` always opts one request out. Detail under Budgets, Ordering & Stated Model Metadata below.
- **Data-Policy Routing (operator-declared, default off)**: route only to providers whose operator-declared data policy (no training, retention ceiling incl. zero data retention, processing regions) satisfies an operator floor (`[strategy.data_policy]`) or a per-request `x-vibe-data-policy` tightening header. Declarations are operator-declared, not verified, and never inferred; unknown is ineligible under any requirement needing the unstated field, and an empty eligible set is a loud `403`, never a silent fallback. Detail under Data-Policy Routing below.
- **Price Ceiling (hard, default off)**: failover never silently escalates cost — an operator floor (`strategy.max_price_input_per_mtok` / `max_price_output_per_mtok`) and/or a per-request ceiling (OpenRouter-compatible `provider.max_price` body field or `x-vibe-max-price` header, tighten-only) excludes over-ceiling and unknown-price candidates from every hop (judged price includes any persisted operator rate); known-free and subscription candidates pass unless a nonzero persisted rate prices them, and an empty eligible set is a loud `403`, never a silent fallback. Detail under Price Ceiling below.
- **Terminal-Error Fidelity & Dropped-Fields Signalling**: when a failover chain exhausts, the client-facing error is the most meaningful upstream refusal — 429 first, then auth (401/403), billing (402), timeout (504/408), then an explicit candidate-scoped 4xx (gone/unknown model, context overflow) — never masked by a later empty/generic/local fallback 502/503. An upstream-stated `Retry-After` (or rate-limit reset hint) is preserved as stated on the terminal response (earliest stated reopen across 429s; a sooner merely-blocked reopen still wins), not replaced by a shorter local cooldown. When translation toward a native Anthropic/Gemini/Ollama candidate drops or alters client fields it cannot express as stated — top-level fields, plus known nested losses (tool `strict` and `cache_control` breakpoints toward Gemini/Ollama, `image_url.detail` toward every native shape, unsigned `reasoning_content` toward Gemini, and a temperature clamped into Anthropic's 0..=1 range, signalled as `temperature`) — the success response names them in `x-vibe-dropped-fields` (names only, comma-separated, capped at 16; also on normally-committed streams, absent on early-committed streams, cache hits, and routed errors; a stripped `reasoning_effort` signals the same way). Fields that fail loudly and fail over are never reported as dropped.
- **Tool-Call Finish-Reason Normalization**: some free OpenAI-compatible providers return complete tool calls but end `finish_reason: "stop"`, and clients drop the call. On every egress surface (OpenAI chat streaming and non-streaming, Anthropic `stop_reason: "tool_use"`, Responses completed function-call items, and Anthropic/Gemini/Ollama upstream translation) a complete tool call (id and name seen, or a named legacy `function_call`) under a `stop`/`end_turn` terminal label is promoted to the tool-call label — only the label moves, no call is invented or repaired, malformed arguments are untouched, and `length`/`content_filter`/`error` finishes always win. Promotion is per choice, cached responses store and replay the normalized label, and non-streaming/cache-hit responses signal it with `x-vibe-finish-reason-normalized: tool_calls` (live streams log it instead — headers precede the terminal chunk). Usage, cost, affinity, and budget accounting are unchanged. The converse is locked, not promoted: a non-allowlisted terminal label mapped to `stop`/`end_turn`/`incomplete` (Gemini `OTHER`, Ollama `load`, an unknown Anthropic stop reason) beside a complete call is never re-promoted to callable `tool_calls` — the lock holds through Anthropic and Responses egress (JSON and stream, marker never emitted) and through the cache, whose entries carry the locked choice identities (explicit `index`, else chunk position, wave 61) as metadata reapplied on hit/replay, so interleaved choices sharing array position 0 neither suppress each other's promotion nor let a locked choice promote from a new position.
- **Provider Preference (per-request)**: OpenRouter-compatible `provider: {order, only, ignore, allow_fallbacks, sort, require_parameters, data_collection, zdr, quantizations, preferred_max_latency, preferred_min_throughput}` on chat, Anthropic, Responses, side endpoints, and `count_tokens`. Explicit `order` is a segment boundary — latency ordering and affinity promotion move candidates only inside their order rank. It can only narrow/reorder the resolved candidate chain — applied after the data-policy and price-ceiling hard gates, it never widens past them. Unknown `only`/`order` slugs, contradictory lists, and unsupported `provider.*` keys are loud `400`s naming the problem, never silently dropped; the routing keys are stripped before any upstream send. `sort: "price" | "latency" | "throughput"` (or `{"by": ..., "partition": "model" | "none"}`) orders each (demotion-tier, order-rank) segment by stated price (known-free/subscription state zero marginal price), catalog-stated `latency_p50`, or measured decode throughput (below) — with unknown price/latency/throughput last, never treated as free/fast; an explicit sort replaces measured-latency ordering for the request and affinity promotion/spill do not defeat it (a sort-blocked pin is kept). One documented divergence: the default partition is `none` (sort the whole segment), not OpenRouter's `model`, because this router's candidate chain spans models and a `model` default would silently no-op on a combo; `partition: "model"` groups by upstream model explicitly. `sort: "throughput"` sorts by the router's own measured decode throughput p50 descending (reported completion tokens over the post-first-token decode window; at least 5 throughput samples to move, unknown/below-floor last in chain order, known-bad demoted — no stated throughput figure exists or is fabricated; inert on side endpoints, which carry no TTFT/decode samples). `require_parameters: true` excludes (rather than demotes, or serves with the parameter dropped/coerced) a candidate that cannot honor a request parameter per stated metadata: tools/image content vs stated support, explicit reasoning effort vs the stated effort subset, stated context window vs the estimate, and a `response_format` the candidate's wire format cannot express; unknown metadata is kept (it is not stated incapability, and there is no supported-parameters list to consult), an empty remainder is a loud `400` counting exclusions by reason before any upstream contact, and side endpoints — already stated-capability strict, with no chat parameters to judge — are unaffected beyond the sort. Sort and `require_parameters` are part of the prompt-cache key, so different preferences never share a cached answer. `data_collection: "deny"` and `zdr: true` are the body-field spellings of the `x-vibe-data-policy: no-train,zdr` header tokens: they tighten the operator-declared data-policy gate for the request (`deny` requires a declared `training = false`, `zdr: true` declared zero retention; unknown declarations are ineligible, an empty remainder is the loud `403 data_policy`), merge with the header and the operator floor by tightening only (`"allow"` / `zdr: false` state no client restriction and never loosen either), and ride the canonical preference marker in the cache key; `deny` alone caps no retention and `zdr: true` alone states no training rule. A non-empty `quantizations` list is a loud `400` — no stated quantization data exists in the registry/catalog to filter by and none is guessed from a model id (`null`/`[]` spell unset, as do `null` `data_collection`/`zdr`). `preferred_max_latency` is a soft stated-p50 ceiling (a number of seconds, or `{"p50": seconds}`; millisecond precision): candidates catalog-stated at or under it are tried first, then candidates with no stated latency (unknown neither meets nor misses), then candidates stated over it — stable within each tier, inside the same (demotion-tier, order-rank, list-rank) segments as `sort` and after any sort/measured-latency ordering, so explicit `order`, demotions, and `models[]` rank are never defeated and nobody is excluded (it is a preference, not a timeout; affinity promotion does not defeat it, and the `count_tokens` head follows it). A stated `p75`/`p90`/`p99` latency cutoff is a loud `400` — no stated percentile beyond p50 exists to judge it by, and none is fabricated (`null`/`{}` spell unset). `preferred_min_throughput` is the measured twin: a soft decode-throughput floor in tokens/sec (a number, or `{"p50": n}`; milli-token precision) tiering each segment measured-at/above-floor (at least 5 throughput samples) first, unknown middle, measured-below last — nobody excluded, affinity does not defeat it, the `count_tokens` head follows it, inert on side endpoints; stated `p75`/`p90`/`p99` throughput cutoffs stay loud `400`s. Both ride the canonical preference marker in the prompt-cache key and are stripped before any upstream send.
- **Model Sort Suffixes (`:nitro` / `:floor`)**: OpenRouter-style slug shorthand on the requested model — `resilient:nitro` is exactly `resilient` plus `provider.sort: "throughput"`, `resilient:floor` exactly plus `provider.sort: "price"`, on chat, Anthropic, Responses, side endpoints (JSON and multipart), and `count_tokens`. The suffix sorts only the base model's own resolved chain (a combo, an `auto` ladder, a same-model group, an alias target, or a concrete `provider/model`, where it is inert on the single candidate); it never widens to other providers of the same model — address the same-model combo for that — and no priority/flex tier is invented. Judging is the sort's own: `:nitro` orders by measured decode throughput p50 (at least 5 samples to move, unknown last in chain order, known-bad demoted, inert on side endpoints, which carry no decode samples; TTFT is not the sort key), `:floor` by stated/judged price with known-free/subscription at zero marginal price and unknown price last, never free. With no qualifying data the order stands — never an error, never a fabricated figure. Every gate composes as it does with the spelled-out sort: data policy, price ceiling, daily budget, capability/context demotion, and `provider.order`/`only`/`ignore` still bind (explicit `order` remains a segment boundary), the soft latency/throughput preferences tier after it, and affinity promotion does not defeat it. An exact declared name wins over the suffix reading — a literal `provider/model:nitro`, a combo/alias named `x:floor`, or a passthrough provider's upstream id keeps its meaning (a passthrough `:nitro` reaches the upstream that defines it). An unknown base is a loud `404` naming the suffixed request and the base before any cache lookup or upstream contact; chained suffixes (`x:nitro:floor`) and a conflicting spelled-out `provider.sort` are loud `400`s (the identical sort is redundant and accepted). With `models[]` the suffix may ride `model`/`models[0]` and sorts inside each entry's segment like `provider.sort`; a suffix on a fallback entry is a loud `400` (no per-entry sort). The response echo and usage row keep the suffixed spelling as sent, the suffix rides the prompt-cache key (a suffixed request never replays the base spelling's answer), and suffixed variants are not listed on `/v1/models` — it is a request-time modifier, not a catalog entry, and not a config/combo-member/alias-target spelling.
- **Modality Proven-Capability Demotion**: a chat request carrying pdf, audio, or video evidence prefers candidates whose stated `capabilities` prove every required modality (`pdf` / `audio_input` / `video_input`). Detection is evidence-only over the whole history, mirroring image detection: an `input_audio` part with data, a `file`/`input_file`/`document` part with a `data:application/pdf` payload, a stated `application/pdf` media type, a `.pdf` filename, or a `url`/`file_url` whose path (query/fragment stripped) ends `.pdf` (a bare `file_id` claims nothing, and `.pdf` only in a query/fragment claims nothing), and a `video_url`/`input_video`/`video` part with a url or data. A candidate is proven only when its stated capabilities contain the whole required set; absence is unknown, never stated incapability, so unproven candidates demote behind proven ones and nobody is excluded — with none or all proven, or no modality evidence, the order is unchanged. The demotion is the least significant bit of the demotion tier (`too_small*4 + incapable*2 + modality_unproven`), so sort, measured-latency ordering, affinity promotion, and `provider.order` reorder only inside a tier and a pin is never promoted across the modality boundary; `require_parameters`, data-policy, price-ceiling, and budget gates are untouched, the prompt-cache key needs no new component (the required set is a function of the keyed body), side endpoints are inert (their strict stated-capability gate already binds), and the `count_tokens` head mirrors the walk. Demoted candidates carry the `demoted_modality` explanation (distinct from the tools/vision `demoted_capability`, so a candidate earning both demotions shows each reason once) and the usual `fell_back_past` accounting.
- **Client `models[]` Fallback List (opt-in, `strategy.allow_client_model_lists`, default off)**: OpenRouter-style ordered `models: ["a/model", "b/model"]` beside `model` (which must equal `models[0]`) or instead of it, on chat, Anthropic, Responses, JSON side endpoints, and `count_tokens` (multipart transcriptions carry no JSON list). Each entry resolves exactly like a direct request — combo, alias, auto, or concrete `provider/model` — chains concatenate in list order deduplicated by concrete candidate, and every operator gate (data policy, price ceiling, daily budget, capability/context demotion, provider preference) applies per candidate, so the list cannot widen past operator policy; it grants no new reach, but changes spend shape, hence the opt-in. While off, a request carrying `models` or `fallbacks` is a loud `400` naming the switch, never forwarded or silently dropped. Malformed lists (non-array, empty, over 16 entries, non-string/empty entries) and an entry that resolves to nothing are loud `400`s naming the entry — a typo'd fallback is never silently skipped. List order is a segment boundary: latency ordering, affinity promotion/spill, and `provider.sort` reorder only inside one entry's chain, never a later entry ahead of an earlier one (explicit `provider.order`, demotion gates, and judge-retry rotation keep their precedence). The list rides the prompt-cache key via an internal marker stripped before any upstream send, `models[0]` is the echo/usage/affinity identity, and the route explanation labels the chain `models[0] (+N fallback)`. The OpenRouter Messages spelling is the same list on every JSON surface (chat, Anthropic, Responses, JSON side endpoints, `count_tokens`): `model` plus `fallbacks: [{"model": "b/n"}]` (at most three entries, each carrying only `model`; `model` required, combining with `models` a loud `400`, `null`/`[]` unset) — same opt-in, gates, and cache marker, stripped at ingress and never forwarded; a multipart part named `fallbacks` (any bracket spelling) is a loud `400`, like `models`/`provider`, since routing fields have no multipart spelling. Design and decision record: `docs/design/models-fallback-list.md`.
- **Free Tiers View (honest, stated-only)**: the dashboard Free Tiers tab and `GET /api/free-tiers` show catalog-stated free-tier limits exactly as stated — an unstated dimension is unknown, never unlimited or zero, and identical stated sets are never multiplied by model count. Detail under Remote Catalog Sync & Auto-Combo below.
- **Circuit Breakers & Health Probes**:
  - Per-provider circuit breaker automatically trips to `OPEN` after repeated 5xx errors or timeouts, transitions to `HALF_OPEN` for probing, and resets to `CLOSED` on success. Model health on `GET /api/providers` (and the dashboard) is reported as observed, never assumed: `cooling` while a cooldown runs, `degraded` when the freshest verdict is a provider fault (5xx/timeout, 429, 401/402/403) with no success after it — including after the cooldown lapses with the circuit still closed — `healthy` only once a success has been observed, and `unknown` when nothing has been observed yet.
- **Tagged Proxy Pools & Cloudflare Worker Relay**:
  - Support proxy tier tags (`cf-worker`, `datacenter`, `residential`, `direct`).
  - Deterministic 64-bit FNV-1a sticky IP affinity ensures an API key consistently uses the same proxy to avoid anti-fraud bans.
  - **Proxy auto-discovery is on by default** (`server.auto_discover_proxies = true`): at startup the router registers the first set host proxy environment variable (`HTTPS_PROXY`/`https_proxy`, then `HTTP_PROXY`/`http_proxy`, then `ALL_PROXY`/`all_proxy`) and probes the common local VPN ports `127.0.0.1:10808`, `10809`, `7890`, and `2080` (50 ms TCP connect each), registering any that answer as `http://127.0.0.1:<port>` proxies. Discovered proxies join the same sticky pool as configured ones, so upstream traffic may route through your env/VPN proxy without any explicit proxy config — set `server.auto_discover_proxies = false` for hermetic or locked-down deployments. The setting is restart-only; a hot reload that changes it warns and keeps the built value.
  - Built-in Cloudflare Worker reverse-proxy script (`vibe-router relay worker-script`); it fails closed until you set its `RELAY_SECRET` Worker secret and export the same value as `VIBE_ROUTER_RELAY_SECRET` — never deploy it unauthenticated.
- **Interactive Terminal UI & MCP Server**:
  - `vibe-router tui` (or `top`): Live terminal dashboard displaying RAM profile, storage, request totals, spend, latencies, config-file providers (labelled config-only), and aliases. Width-aware, `--json` honored, `--interval` minimum 1s.
  - `vibe-router mcp`: Built-in stdio Model Context Protocol (MCP) server exposing tools to external AI assistants (`vibe_router_status`, `vibe_router_costs`, `vibe_router_health` — config-file providers only, no live health state in the stdio process — `vibe_router_set_alias`, `vibe_router_add_proxy`).
- **Embedded Web Dashboard**:
  - Vanilla HTML/CSS/JavaScript interface embedded via `rust-embed` with industrial yellow branding (`#F5B800`; theme follows your OS light/dark preference by default, with a persisted toggle in the header), live token counters (distinguishing reported vs. estimated), USD cost & p50/p95/p99 latency metrics, quota/health cards with reset countdowns, a Free Tiers tab (catalog-stated limits, unknown stays unknown), a Connect tab rendering the same per-tool snippets as `vibe-router env`, Persian/English i18n with RTL layout for Persian (text and layout mirror; numbers/ids stay LTR), and a combo editor with the API playground (Interactive Model / Combo Tester) on the Combos page. Usage totals count cache hits as requests (they are recorded as zero-cost rows) and are served from a 10-second TTL single-flight cache, so under traffic they can lag the live cache counters in the same payload by up to that window (longer only while storage reads keep failing and the stale snapshot stands); the daily usage series is cached the same way, keyed by its day count.
  - Session-key authenticated: the dashboard stores the admin key in `sessionStorage` and sends it as `Authorization: Bearer` on every `/api/*` call. All dynamic values are rendered with safe DOM APIs (no `innerHTML` interpolation) under a strict Content-Security-Policy.
- **Hardened Admin Boundary**:
  - Client keys are presented as `Authorization: Bearer <key>` or `x-api-key: <key>`; when both are sent, Bearer takes precedence. Duplicate `Authorization` or duplicate `x-api-key` headers are a loud `400` on every surface (never first-wins), like the `x-vibe-*` headers, and a present `Authorization` that does not state a non-empty Bearer token is likewise a loud `400` — only an absent `Authorization` falls through to `x-api-key`. `OpenAI-Organization` and `OpenAI-Project` headers are accepted and ignored (the Router has no organization/project scoping; both are CORS-allowlisted so SDK clients that always send them work cross-origin). Every `/api/*` route sits behind the admin auth check: set `server.admin_keys` / `server.admin_key_env` for a dashboard key distinct from the inference keys (`server.api_keys` / `server.api_key_env`); when no admin keys are configured, admin routes fall back to the inference keys; and when **no keys of either kind are configured the server is in open mode — no auth at all**, which is a loopback/trusted-network trust zone only, never expose it beyond that. A distinct admin key is also accepted on the read-only `GET /v1/models`, `GET /v1/models/{id}`, and `GET /v1/assignment`, but cannot spend inference quota — chat/messages/responses and the dashboard playground still require an inference key. `GET /api/assignment` serves the same assignment payload on the admin surface (admin key, or the inference-key fallback when no admin keys are set; admin error envelope), while `GET /v1/assignment` accepts either key kind. State-mutating requests must carry `Content-Type: application/json` or `X-Vibe-Admin: 1` (CSRF guard). Hot reload never silently opens a keyed server: removing all keys on a non-loopback bind is refused (previous config keeps serving; restart to open deliberately), and lesser downgrades warn loudly. Streaming responses emit an SSE keep-alive comment every 15s of upstream silence and carry `X-Accel-Buffering: no`, so proxies do not kill or buffer long-thinking streams. Request-body collection on the inference and admin surfaces runs under `server.body_read_timeout_ms` (default 60s, hot-reloadable, no off switch): a trickling or unfinished body answers `408` in the surface envelope instead of holding the connection indefinitely, while response streaming is never timed by it. Concurrent inference is capped globally by `server.max_concurrent_requests` (absent = hardware-profile default: VPS 32, Portable 128, Workstation 256; hot-reloadable, no off switch): per-request resources were already bounded, but the concurrent count was not (~84 KB RSS + 2 FDs per sleeping request, ~5.9 MB per 1 MiB-body request), so excess chat/messages/responses requests are rejected before their body is read with `503` (`overloaded`, Anthropic `overloaded_error`) + `Retry-After: 1` — never queued — and the slot is held until the response stream ends; dashboard, models, and admin routes are exempt, and `GET /api/status` reports `concurrency.{limit,in_flight,rejected_total}`. The same gate is byte-weighted by `server.max_concurrent_body_mb` (absent = hardware-profile default: VPS 64, Portable 256, Workstation 512 MiB; hot-reloadable, no off switch): a budget over the summed declared request-body sizes in flight, since the count cap alone admits 32 x 32 MiB = 1 GiB of bodies on the VPS profile — each request is charged its `Content-Length` (64 KiB rounding, capped at the 32 MiB body limit, the full 32 MiB when no usable length is declared, since a chunked body may be max-size) before its body is read, settling to the actual length once collected so small chunked bodies stay count-bound for the upstream wait, small requests stay count-bound exactly as before, a lone request is always admitted even over the whole budget, and byte saturation answers the same `503` + `Retry-After: 1`. Accepted connections are capped one layer below by `server.max_connections` (absent = hardware-profile default: VPS 128, Portable 256, Workstation 512; hot-reloadable, no off switch): pre-header connections sit pre-auth, held only by the 30s header-read timeout, at ~13 KiB RSS + 1 FD each, so ~1,014 of them exhaust a 1024 soft FD limit and starve legitimate clients and upstream connections alike — excess connections are now closed immediately at accept, never queued, and `GET /api/status` reports `connections.{limit,open,rejected_total}`. Uniform per-key fairness caps are available as `[limits.per_api_key]` (`max_concurrent_requests` / `max_concurrent_body_mb` / `requests_per_minute`, each optional, at least one required, zero rejected, and the table rejected when no client keys are configured): every configured inference key gets its own concurrency gate (count + declared-body bytes, lone-request rule included) and exact fixed-window RPM counter, bounded by the key count, so one noisy key cannot starve the others. Acquisition order is per-key concurrency, then the global gate, then per-key RPM — a concurrency rejection never burns RPM budget — and RPM is counted at the permit extractor, cache hits included (it bounds client request rate, not upstream spend). Per-key saturation answers `503` (`client_concurrency_limit`, Anthropic `overloaded_error`) + `Retry-After: 1`; RPM exhaustion answers `429` (`client_rate_limit_exceeded`, Anthropic `rate_limit_error`) + `Retry-After` to the window reset; other keys keep serving either way. Hot reload resizes in place, preserving held permits and the current RPM window; `GET /api/status` reports `per_api_key` caps plus aggregate `rejected_total` only (no per-key breakdown). There is deliberately no per-key spend cap yet: keys are anonymous slots, not named clients, and spend attribution needs a client identity model first. A handler panic likewise answers a clean `500` envelope (`internal_error`) instead of dropping the connection. Browser clients are opt-in: `server.cors_allowed_origins = ["https://app.example.com"]` allows exactly those origins to call `/v1/*` cross-origin (preflight `204`, exact echo, never `*` or credentials; default empty = CORS off, admin/dashboard always same-origin, auth unchanged, hot-reloadable). An allowlisted origin that preflights with `Access-Control-Request-Private-Network: true` (public page → loopback/LAN router) receives the Private Network Access grant; no other origin ever does. While CORS is configured, responses to Origin-bearing requests carry `Vary: Origin` whether or not a grant was issued (with CORS off, the response does not vary by origin and no `Vary` is added), and the exposed-header list covers the guardrails trio and the `x-vr-*` aliases.
  - Runtime-created providers cannot use `env:`/`file:` secret references or shadow config-file provider IDs, and their `base_url`/proxy URLs are SSRF-guarded (loopback, link-local, and RFC1918 targets blocked unless `server.allow_local_upstreams = true`). A stored provider seeded locally with preserved `env:`/`file:` references cannot be repointed through the admin API: changing `base_url`, `auth_scheme`, or `headers` while a reference is preserved is refused unless every reference-bearing field is re-supplied or cleared in the same request, and stored (admin-added) proxies never carry traffic for a provider whose secrets are `env:`/`file:` references (discovered host proxies and literal-key providers are unchanged; see SECURITY.md for the precise boundary).
- **Budgets, Ordering & Stated Model Metadata**:
  - `limits.daily_budget_micros` caps daily spend (UTC day, micro-dollars): once reached, routing restricts to known-free models or fails `429 daily_budget_exceeded`. Per-model requests-per-minute limits live under `limits.rate_limits."provider/model"` (the only rate-limit scope implemented).
  - `server.auto_combos` (default on) generates same-model combos across providers plus five auto models over every declared model — `auto` (known-free first, then stated tier/score and measured reliability), `auto/coding` (known tool-capable/strong first), `auto/fast` (lowest measured TTFT, then measured total, then stated latency first, known-unreliable last), `auto/cheap` (known-free/lowest stated price first), and `auto/tiered` (a cost ladder: providers the operator declares `billing = "subscription"` first — already paid, stated price ignored for ordering — then lowest stated price, then unknown/unpriced-paid, known-free last with up to 8 of the 64 cap slots reserved for the best free members) — each a failover chain capped at 64 members, advertised on `GET /v1/models` with its member list, and usable as a request model and a `[roles.*]` model (not as a combo member — members stay concrete `provider/model` ids). Orderings demote, never drop: unknown metadata ranks after known, measured figures need ≥5 samples, and the qualified id breaks ties. The name `auto` is reserved — a new provider/combo/alias named `auto` is rejected on every surface, and generation yields to a pre-existing owner of the name; provider ids `combo` and `alias` are likewise reserved (they are the `owned_by` values of virtual entries, so a real provider must never be filtered out as one) in config, runtime creation, catalog auto-registration, and discovery; set `server.auto_combos = false` to remove the generated combos and auto models alike. `server.auto_free_only = true` (opt-in, default off) restricts every generated chain to members that cannot meter-bill — known-free models plus providers declared `billing = "subscription"` — excluding known-paid and unknown-price members alike (unknown is not free), so generated failover can never silently spend; groups left under two providers and an all-ineligible auto set are omitted rather than advertised empty, each generated description states the excluded count, and direct `provider/model` requests, declared combos, and the model listing are unaffected. `server.combo_latency_ordering` (opt-in) orders combo candidates by measured TTFT p50 when a candidate has at least 5 TTFT samples (time to first content-bearing streamed chunk; reasoning/tool deltas count, role/usage-only chunks do not), falling back to measured total-duration p50 tiering behind TTFT-measured candidates — except `auto/cheap` and `auto/tiered`, whose price/billing ladder order it must not spend past (capability demotion and the daily-budget gate still apply to them). `strategy.stream_total_timeout_ms` optionally caps one stream's total lifetime. Streaming chat is held uncommitted until the first usable content chunk (text/reasoning/refusal/tool/audio; envelope role/ping/usage chunks buffer and replay in order): an upstream that answers `200` then errors, ends empty, or stalls before any content is an ordinary attempt failure — classified by its error payload (`overloaded_error` is 529, `rate_limit_error` 429, …), retried/failed over under the same attempt, budget, and per-member caps, and recorded in the attempt trail — instead of a committed `200` SSE stream carrying an error frame for content that never arrived. The trade-off is header delay: response headers wait for first content (bounded by the first-chunk/stall timeouts and the request budget), which header-timeout proxies may dislike. `strategy.stream_early_commit_ms` (opt-in, off by default) is the escape hatch: it commits a streaming response to `200` SSE with keep-alives when routing outlives the grace period, trading exact terminal status codes (failures after commit, gate failures included, arrive as in-stream error frames; the usage row keeps the real status) for bounded time-to-first-byte behind header-timeout proxies; a gate failure that resolves inside the grace still answers its real HTTP status. Symmetrically, a stream that ends after usable content with zero terminal evidence (`[DONE]` or a `finish_reason`; `message_stop`/`message_delta` stop_reason on Anthropic upstreams; `finishReason`/`done: true` on Gemini/Ollama) is a truncated failure, not a clean success: no `[DONE]`/end_turn/`response.completed` is synthesized, the client gets the surface error frame (OpenAI code `stream_truncated`), and the usage row books 502/`stream_truncated` with the partial usage; closing right after the finish chunk without `[DONE]` stays a success. `strategy.max_blocked_wait_ms` (default 2000) caps how long a request sleeps when every candidate is cooling down / rate-limited: a reopen inside the cap waits and retries, beyond it the request fails fast with 429/503 + `Retry-After` (0 = never wait). `[strategy.affinity]` (opt-in, default off) enables cache-aware session affinity: the session — identified by the `x-vibe-session` header, else `prompt_cache_key`, else a fingerprint of the stable prompt prefix (leading system/developer text + tools + first user message) — is pinned in memory to the concrete model that last served it, and that model is promoted to the front of its capability and context tier next turn (a context-demoted pin reports blocked and is kept for smaller requests) so the provider-side prompt cache stays warm. Promotion runs after the capability filter, the daily-budget gate, and latency ordering (a warm prompt cache beats a faster cold prefill; latency ordering still decides the order behind the pin); `auto/cheap`/`auto/tiered` are exempt (never spend past a cheaper tier), a judge retry disables it, a blocked pin fails over immediately and is kept rather than overwritten, and affinity-active multi-member combo requests skip the combo prompt cache. `x-vibe-affinity: off` always opts one request out, while `on` opts one in only when affinity is enabled or `strategy.affinity.allow_header_override = true` (default off, so a client cannot switch on an operator-off routing behaviour with one header; an unrecognized value is a 400 only when affinity would engage); responses carry `x-vibe-router-affinity: hit|promoted|failed|miss|blocked|spilled` (`failed` = the pin was contacted and failed, then overwritten by whoever served; `spilled` = a prefix-derived pin — never an explicit session/cache-key pin — was demoted one position behind an eligible same-tier, different-provider, same-free-class neighbour because the pinned model was herding at ≥8 in-flight and ≥4× the neighbour + 4, bounded to one request in four per pin, with the original pin kept and refreshed). The session identity is hashed server-side — salted by a truncated hash of the presenting client key's material (pins survive a key-list reorder; a rotated key re-pins, and open-auth requests share one namespace), the stated user, and the requested model/combo — and never stored or logged; pin total age is capped at 4× `ttl_seconds`, after which the session re-probes. **Failover is bounded two ways**: `strategy.max_attempts` (default 16) caps contacted upstream sends per client request across the whole chain, same-candidate retries included (blocked/malformed candidates never contacted do not count; multi-key rotation inside one send counts as that send), and `strategy.request_budget_ms` (default 180000; alias `strategy.max_elapsed_ms` — set one, not both) caps total wall-clock across all candidates, bounding time-to-first-byte and never killing an opened stream. Whichever bound hits first ends the walk with the best failure so far (the attempt cap is named in the terminal detail), so a 64-member auto chain of dead free endpoints fails bounded instead of walking every member. Non-retryable client errors (generic 400/409/422) still fail fast on the first candidate — except a 400/413 whose wording clearly names a context-window overflow, which fails over to larger stated windows (see Context-Window Eligibility & Overflow Retry above), and candidate-scoped upstream statuses (405/413/415/421/424/426/451: this endpoint's method/media-type/protocol/dependency/size/legal refusal), which fail over to the next member without cooling unless an operator error rule states otherwise. Two per-member bounds refine this: `strategy.max_member_elapsed_ms` (default 30000; `0` disables it) caps one member's attempt — sends plus same-candidate retry sleeps — at `min(request deadline, attempt start + cap)`, applied only while an untried candidate remains behind it (the sole/last member is never capped, so the cap only hastens failover to a real alternative and never manufactures a terminal timeout), and the opt-in `strategy.max_member_attempts` caps contacted sends to one member, first send included, validated `1..=strategy.max_attempts`. When a member bound is the constraint that ends an attempt, its route-explanation entry carries `member_budget_exhausted: true` (additive, present only when true). Independently, a same-candidate retry never fires before the upstream's stated `Retry-After`: the effective retry delay is `max(configured delay, stated wait)`, a stated wait longer than the configured delay with an untried alternative behind the member fails over immediately instead of sleeping inside the request, the sole/last member sleeps the stated wait, and a wait past the remaining (member, when capped) budget ends the attempt instead of sleeping into a deadline the retry could never beat.
  - Combo selection strategy: a declared combo is a fallback ladder by default (declared order, first preferred). `strategy = "round_robin"` on a `[[combos]]` entry instead rotates the starting member across requests so load spreads over the members: the current member serves a sticky batch of `sticky_limit` consecutive successes (default 3; `1` rotates per successful request), then rotation advances to the next member, wrapping. Only successes count, counted when a request completes (a non-streaming 2xx or an opened stream; prompt-cache hits and `count_tokens` never count) — concurrent in-flight requests share the same starting member, so under concurrency a member can serve past its batch before rotation takes effect for new dispatches. A failure never consumes the batch: the walk fails over to the next eligible member exactly as in fallback (cooldown/rate-limit blocks, capability/context demotion, and the data-policy/price/budget gates all still apply), each member is tried at most once per request, and whichever member actually serves becomes the current one. Rotation is the base order — an explicit client `provider.order`/`provider.sort` still reorders — but combo latency ordering and session affinity do not engage on a round-robin combo (they would silently defeat the stated rotation, like the `auto/cheap`/`auto/tiered` ladders), and a client `models[]` list never rotates. Generated auto combos always keep their generated ordering. Rotation state is in-memory only: a config reload keeps the cursor (by member id — reordering members keeps it, removing the cursor member restarts at the first), a restart starts again at the first declared member. Responses from a round-robin combo carry `x-vibe-router-combo-strategy: round_robin` beside `x-vibe-router-served-model`, and the route explanation gains additive `combo_strategy`/`sticky_limit`. Side operations (embeddings, rerank, moderations, images, audio) routed through a round-robin combo share the chat cursor: they start at the same current member and a served side operation counts toward the sticky batch exactly like a chat serve, because rotation is a property of the combo, not of the surface. Runtime combos accept the same `strategy`/`sticky_limit` fields via `POST /api/combos` (preserve-on-omit, explicit `null` clears; preserve falls back to the file combo being shadowed, and an explicit fallback/null strategy drops a merely-preserved sticky batch instead of erroring on a pair the client never stated). An unknown strategy, `sticky_limit = 0`, or a `sticky_limit` without `strategy = "round_robin"` is a loud config/API error, never a silent fallback. The dashboard combo editor states the same choice (fallback/round-robin picker with the sticky batch disabled under fallback, strategy/sticky badge in the combo list, Edit populating name/description/models/strategy/sticky — file combos included, with a shadows-file warning before saving over one), the usage log names each row's operation and combo strategy, and `vibe-router combos` shows a STRATEGY column.
  - Per-model stated metadata — `supports_vision`, `supports_tools`, `free`, `price_micros`, `tier`, `quality_score`, `quality_source` — is advertised on `GET /v1/models` (`null` when unknown, never guessed from the model id), together with live `rpm_used` / `rpm_limit` / `rpm_reset_after_ms` (ms until the RPM window resets; `null` when no finite limit's window is running). The listing accepts query filters, AND-combined, judging the advertised stated fields exactly (persisted rates, combo guarantee aggregation, and alias targets included): `capability=<name>` (repeatable, comma lists accepted; every named capability must be stated — `tools`/`vision` are also satisfied by a stated `supports_tools`/`supports_vision: true`), `min_context=<tokens>`, `max_price_micros=<micros>` (both price sides; `max_prompt_price_micros` / `max_completion_price_micros` cap one side), and `free` / `tools` / `vision` as `=true|false`. An unknown (`null`) field never satisfies a filter requiring a stated value in either direction — `free=false` means known-paid, `tools=false` means stated no-tools — and is excluded only by such a filter; no parameters is the unchanged full listing. An unknown parameter, duplicate single-value parameter, or malformed value is a loud `400`, never a silently ignored filter. The listing also pages Anthropic-style: `limit=<positive integer>` with exclusive `after_id`/`before_id` cursors over the filtered listing in listing order (both cursors may bound one window; a cursor the filtered listing does not contain is a loud `400`); a paginated response keeps the `{object, data}` shape and adds `has_more`/`first_id`/`last_id` (`null` on an empty page), while an unpaginated response is unchanged. `effort_levels` is the exception to the always-present shape: it is **absent when unknown** and present (possibly `[]`, known to accept no explicit effort) only when declared. Only an explicit `supports_vision = false` lets the capability filter skip a model for image requests. On `GET /v1/assignment` / `GET /api/assignment`, each role's `context_window_defaulted` flags whether `context_window` is a documented boss/code fallback default rather than a known model window. `GET /v1/models/{id}` (OpenAI models.retrieve; ids contain slashes, so the rest of the path is the id, and `p%2Fm` names the same model as `p/m`) returns exactly the entry the listing shows for that id, combos and auto models included, under the same read-only auth (inference or admin key); an id the listing does not show is an OpenAI-shaped `404` (`model_not_found`), never a fabricated entry.
- **Unified Storage**:
  - Relative `storage.sqlite_path` and `file:` secret references resolve against the config file's directory, not the process working directory, so MCP/TUI/CLI launches from elsewhere open the same database as the server. A single SQLite owner serves both the sync request path and the async admin API under one schema (`providers`, `combos`, `aliases`, `proxies`, `rates`, `usage`, `usage_rollup`, `catalog_snapshot`), so every request is recorded exactly once and priced by tier: a persisted operator rate (`POST /api/rates`, `vibe-router rates set|unset`; zero states free), then a declared `price_micros` (config/catalog/runtime, in-memory only — never seeded into the rates table), then an embedded frontier estimate. `GET /api/rates` / `vibe-router rates list` shows which tier prices each model, with frontier estimates flagged (`~frontier-estimate`) because they also gate the daily budget; they are never advertised as a stated price on `GET /v1/models`. Raw usage rows fold into the per-day rollup after `storage.usage_retention_days` (default 90; `0` keeps forever), keeping aggregates exact without unbounded growth.

---

## Workspace Architecture

Vibe Router is structured as a modular 11-crate Rust workspace with strictly downward, acyclic dependency flow:

```
vibe-router/
├── Cargo.toml                      # Workspace manifest
├── ARCHITECTURE.md                 # Architecture reference
├── vibe-router.toml.example        # The one canonical sample configuration (parse-tested)
├── src/main.rs                     # Minimal CLI driver entrypoint
└── crates/
    ├── vibe-router-core/           # Core traits, Model, Combo, Candidate, WireFormat, HardwareProfile
    ├── vibe-router-config/         # TOML parsing, validation, and error classification rule engine
    ├── vibe-router-health/         # Availability tracking: cooldowns, backoff levels, RPM limits, circuit breakers
    ├── vibe-router-routing/        # Fallback engine: candidate resolution, retry loop, failover driver
    ├── vibe-router-translate/      # Wire format translation (OpenAI, Anthropic /v1/messages, SSE decoders)
    ├── vibe-router-providers/      # HTTP transport, multi-key rotation pools, sticky proxies, CF relay
    ├── vibe-router-storage/        # Single SQLite owner (sync Store + async StorageBackend), WAL, portable hydration
    ├── vibe-router-cache/          # In-memory bounded LRU prompt & SSE stream cache with SHA-256 keys
    ├── vibe-router-ui/             # Embedded static Web UI assets (HTML/CSS/JS) via rust-embed
    ├── vibe-router-server/         # Axum server: /v1/*, /api/*, embedded dashboard, and Vibe-Link handlers
    └── vibe-router-cli/            # Command-line interface, TUI, and stdio MCP server
```

---

## Integration Guides

The commands below use the source-build path
`./target/release/vibe-router` from the repository root. If you
installed the binary (one-line installer, or copied it onto
your `PATH`), run plain `vibe-router ...` instead, from the
directory holding your `vibe-router.toml` (or pass `-c <path>`).

### Claude Code

Run Vibe Router, then let the `env` tool print the exact shell
variables for your config (endpoint, key, and model) and paste its
output into your shell — do not hand-write the exports, the tool
already knows your port, auth, and combo name:

```bash
./target/release/vibe-router env claude-code
# paste the printed export lines (POSIX shell) or $env: lines
# (PowerShell) into the shell you will launch claude from, then:
claude
```

The same snippets are on the dashboard's **Connect** tab
(server-rendered by `GET /api/connect`). Every `env` command
knows your port, auth mode, and first combo/model; keys print as
a `$ENV_NAME` reference or a `<your-configured-api-key>`
placeholder, never literally.

### Cline

```bash
./target/release/vibe-router env cline
# Settings -> API Provider -> "OpenAI Compatible", then paste the
# printed Base URL / API Key / Model ID fields. Cline runs
# locally, so a loopback Router endpoint works.
```

### OpenCode

```bash
./target/release/vibe-router env opencode
# merge the printed provider block into opencode.jsonc (v2 shape;
# a labelled v1 fallback is included for older installs), then
# select the model as vibe-router/<model>.
```

### Cursor

```bash
./target/release/vibe-router env cursor
```

Cursor sends custom-endpoint requests **through Cursor's own
servers**, so it cannot reach `localhost`, a LAN address, or a
plain-HTTP endpoint. Expose the Router over **public HTTPS with
a real API key** first, then follow the printed GUI steps
(Settings -> Models -> Override OpenAI Base URL, paste the key,
add the model name explicitly). Pointing Cursor at
`http://localhost:20128/v1` will not work, however the Router is
configured.

### Codex

Codex speaks the OpenAI **Responses API**; Vibe Router serves it
at `POST /v1/responses` beside `/v1/chat/completions` and
`/v1/messages`, translating onto the same canonical routing
(failover, cache, telemetry headers, Caveman). Function and
custom tools work — including Codex's `apply_patch` — in both
JSON and streaming shapes. What the Router cannot do, it refuses
loudly with a `400` + `param`: stored-response state
(`previous_response_id`, `conversation`, `prompt`,
`background: true`, `item_reference`) and built-in server tools
(`web_search`, `file_search`, …). `store` is accepted and echoes
`false` — nothing is stored, so clients must send full history,
as Codex does. Live proof (2026-12-21): Codex returned the exact expected `OK` through the Router via `gemini/gemini-3.5-flash-lite` with `web_search` disabled (a Groq attempt in the same proof hit an upstream `429`); a direct live `POST /v1/responses` returned `200` with exact `OK` in 0.95 s via Groq `gpt-oss-120b`.

```bash
./target/release/vibe-router env codex
# writes the ~/.codex/config.toml provider block to stdout:
# model + [model_providers.vibe-router] with base_url …/v1,
# env_key, and wire_api = "responses".
```

### OpenAI SDK

Needs the OpenAI Python package (`pip install openai`) and the
Router already serving. `api_key="none"` works only in open
mode (no `server.api_keys` configured, the quickstart shape);
if you set client keys, pass one of them instead.

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:20128/v1",
    api_key="none"
)

response = client.chat.completions.create(
    model="smart-fallback",  # Target a combo, alias, or provider/model
    messages=[{"role": "user", "content": "Explain Rust borrowing in one sentence."}],
    stream=True
)

for chunk in response:
    # The terminal usage chunk carries no choices; guard it
    # instead of indexing [0] blindly.
    if not chunk.choices:
        continue
    content = chunk.choices[0].delta.content or ""
    print(content, end="", flush=True)
```

### Model Context Protocol (MCP)

To connect Vibe Router as an MCP tool server for Claude Desktop, Cursor, or Hermes,
add this to that client's MCP server config (where that file
lives is the client's own convention). Both paths must be
absolute — MCP clients do not run from your repository root —
so substitute your real locations; for a source build in
`~/Vibe_Router` they are:

```json
{
  "mcpServers": {
    "vibe-router": {
      "command": "/home/you/Vibe_Router/target/release/vibe-router",
      "args": ["mcp", "--config", "/home/you/Vibe_Router/vibe-router.toml"]
    }
  }
}
```

No separate `serve` process is needed for MCP: the client
spawns `vibe-router mcp` itself and speaks stdio JSON-RPC to
it.

---

## Caveman Mode

Opt-in terse answers. Enable in config (hot-reloadable) or per
request:

```toml
[caveman]
enabled = true
level = "medium"   # light | medium | full
# prompt = "..."   # optional directive override (<= 2048 bytes)
```

```bash
curl http://localhost:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'x-vibe-caveman: full' \
  -d '{"model":"smart-fallback","messages":[{"role":"user","content":"Explain TCP."}]}'
```

The directive is appended to the last leading system/developer
message (inserted when there is none; Anthropic verbatim system
blocks get it too), before the cache key — caveman and plain
answers cache separately. User/tool messages, tool definitions,
and `response_format` are never touched, and the built-in
directives keep code, JSON, tool arguments, error messages, and
numbers exact. `x-vibe-caveman: off` disables it for one request
even when the config enables it; an invalid value is a 400 on
every surface. Responses that applied it carry
`x-vibe-router-caveman: <level>` (alias `x-vr-caveman`), and
`GET /api/status` reports `caveman.{enabled,level}`. No
token-savings percentage is claimed: how terse the output gets
is the model's compliance, not a measured Router property.

---

## RTK Compression

Opt-in shrinking of oversized tool results. Enable in config
(hot-reloadable) or per request:

```toml
[rtk]
enabled = true
min_bytes = 16384          # eligible only above this (and >= 50 lines)
head_bytes = 6144          # whole lines kept from the head
tail_bytes = 6144          # whole lines kept from the tail
dedupe_repeated_lines = true
keep_latest = true         # newest results (after last assistant) stay whole
```

```bash
curl http://localhost:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'x-vibe-rtk: on' \
  -d '{"model":"smart-fallback","messages":[{"role":"user","content":"Summarise the tool output above."}]}'
```

(That curl shows the header shape; compression itself applies
to the oversized tool results in real agent traffic, not to
that user message.) Only canonical `tool`/`function` text
compresses — user, system, and assistant text, tool calls, and tool definitions are never
touched. Duplicate-line runs collapse first (exact count in the
marker); if that is not enough, the middle is omitted behind
`[vibe-router rtk: omitted N bytes (M lines) from tool output;
head and tail preserved]`. Results carrying `cache_control` and
already-marked results are skipped, so compression is idempotent
and never moves a prompt-cache breakpoint. It runs before the
cache key on every surface, so compressed and uncompressed
answers cache separately, and a cache hit still reports the saved
bytes. `x-vibe-rtk: off` disables it for one request even when the
config enables it; an invalid value is a 400 on every surface.
Responses that saved bytes carry
`x-vibe-router-rtk-saved-bytes: <exact bytes>` (alias
`x-vr-rtk-saved-bytes`), and `GET /api/status` reports the `[rtk]`
config plus cumulative `saved_bytes_total` since start. Bytes
only — no token or dollar savings figure is claimed.

Declare a flat-subscription provider for `auto/tiered` with
`billing = "subscription"` on the provider (config or
`POST /api/providers`); it is an operator declaration only, never
inferred, and changes nothing else — stated prices still price
recorded usage and the daily budget.

---

## Guardrails

Opt-in PII/secret and prompt-injection scanning of outbound
request text. Enable in config (hot-reloadable) or per
request:

```toml
[guardrails]
enabled = true
scan_pii = true
pii_action = "warn"        # warn | redact | block
scan_injection = true
injection_action = "warn"  # warn | block
allow_header_override = false  # true lets clients send x-vibe-guardrails: off past block/redact
```

```bash
curl http://localhost:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'x-vibe-guardrails: on' \
  -d '{"model":"smart-fallback","messages":[{"role":"user","content":"..."}]}'
```

Every surface (OpenAI chat, Anthropic messages, Responses)
scans every forwarded text carrier after Caveman/RTK and
before the cache key, so what is scanned is exactly what
would go upstream and, under `redact`, the redacted form is
what is cached: message content and text parts, tool-call
arguments, tool definitions (descriptions and schema text
are instruction text the model reads), identifier fields
(names, ids), `metadata`/`user`/`response_format` and unknown
top-level fields (keys included), the Anthropic carriers
restored verbatim upstream (`mcp_servers`, `container`,
`thinking`, …), the `anthropic-beta`/`anthropic-version`/`openai-beta` header values (a value
outside the token charset is a loud `400` before the scan), and verbatim
Anthropic blocks — citation text, document titles, unknown
blocks, tool extra fields — deduplicated against exact
canonical twins so the same text is never double-counted.
Only the model id, router-internal fields, and opaque media
at exact known paths (data-URI `image_url.url`, base64
`source.data`, thinking signatures) are exempt — and a
base64 document stated `text/*` is not opaque: it is
bounded-decoded (8 MiB) and scanned/redacted/blocked like
plain text on every carrier (Anthropic document `source`,
chat `file.file_data`, Responses `input_file.file_data`;
redact re-encodes the rewritten text), while PDF/image
media stays opaque. A text document that cannot be decoded
within the bound reports `unscannable_text` in the kinds
and blocks under `redact`/`block` rather than forwarding
unscanned. Side
endpoints scan PII only over their whole forwarded body,
transcription multipart part names/filenames/content-types
and text-part data included (the `file` audio bytes and the
`model` field aside); redactions dual-write verbatim
Anthropic blocks so an Anthropic upstream cannot replay the
original.

PII/secret patterns are hand-rolled and conservative: email
(placeholder locals and example domains never match), phone
(international `+…`, formatted NANP, trunk-`0` grouped, `09…`
mobiles — a bare digit run is an id, not a phone),
credit-card-like (known issuer prefix/length **and** Luhn;
published test PANs never match), API-key-like (well-known
prefixes only: `sk-…`, `sk-ant-…`, `ghp_…`, `AKIA…`, `AIza…`,
`xoxb-…`, `glpat-…`, Stripe `sk_live_…`/`whsec_…`,
private-key headers; placeholder tails never match), and
IBAN-like (known country, exact length, mod-97; uppercase
only). Prompt-injection heuristics are a short list of
well-known override phrases (`ignore previous instructions`,
`reveal your system prompt`, …) matched only in user/tool
text — system/developer text is the operator's own and
assistant text is model history — and a phrase inside quotes,
backticks, a fenced code block, or meta context (a detector,
an example, a blocklist pattern) is discussion about
injection, not an attempt, and does not match. It is a
heuristic, not a security boundary: paraphrase evades it.

Actions: PII `warn` reports and lets the request proceed
unchanged; `redact` replaces each match with
`[REDACTED:<kind>]`; `block` refuses locally with a 400
naming counts/kinds only — no upstream contact, nothing
cached, no usage row. Injection is `warn` or `block` (never
redact: a mangled instruction is not a safe one).
`x-vibe-guardrails: on` opts one request in. `off` disables
scanning for one request only when the operator set
`allow_header_override = true` in `[guardrails]` (default
`false`), or when every action is `warn` (nothing enforced
to bypass) — otherwise the enabled config applies and the
header is ignored, so a client cannot bypass block/redact.
An invalid value is a 400 on every surface. Scanned responses — success, stream, cache
hit, routed error, and blocked alike — carry
`x-vibe-guardrails-action: none|warn|redact|block`,
`x-vibe-guardrails-matches: <count>`, and
`x-vibe-guardrails-kinds: email=1,api_key=2` (or `none`),
each with an `x-vr-` alias; a clean scan reports `0`/`none`
so scanned-clean never reads as unscanned. `GET /api/status`
reports the `[guardrails]` config plus cumulative counters
since start, and the dashboard Status page shows the same
toggle state and counters (Persian/English). Counts and
kinds are the only output anywhere: a matched value is never
logged, headed, counted by value, or shown.

---

## Response Healing

Opt-in, bounded, syntax-only repair of JSON text a model
was asked to produce. Enable per request or in config
(hot-reloadable):

```toml
[response_healing]
enabled = false  # operator default; header/body override either way
```

```bash
curl http://localhost:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"smart-fallback","response_format":{"type":"json_object"},
       "plugins":[{"id":"response-healing"}],
       "messages":[{"role":"user","content":"..."}]}'
# or: -H 'x-vibe-response-healing: on'  (every surface)
```

Precedence is header > body plugin > config. The body
`plugins` field is consumed by the Router on every
surface — honoured on chat, Anthropic, and Responses,
inert (parsed loud and stripped) on count_tokens and
side endpoints where nothing can heal — stripped before
the cache key and before any upstream send, never
forwarded verbatim; an unknown plugin id, a plugin entry
carrying keys beside `id`, and a malformed field are
loud `400`s naming the offender, all with zero upstream
contact. A `plugins` multipart part is likewise a loud
`400` (routing fields have no multipart spelling). Healing is non-streaming only:
combining it with `stream: true` is a loud `400` naming
the stating surface (`plugins`, the header, or the
config), never a silent no-op. Healing requests bypass
the prompt cache get and put, like a cache pre-warm, and
the cache header states `MISS`.

What heals: message string content only when JSON was
requested (chat `response_format.type`
`json_object|json_schema`, Responses `text.format.type`
likewise, Anthropic `output_config.format` present), and
tool-call argument strings whenever healing is on (chat
`tool_calls[].function.arguments` and legacy
`function_call.arguments`; Responses
`function_call.arguments` and Anthropic `tool_use.input`
derive from the healed canonical arguments — an
already-object `input` is never touched). Content-part
arrays, refusals, and reasoning are untouched, and
plain-text requests are never touched. Guardrails scan
the request as usual; healing applies to the egress body
after finish-reason normalization and before cost
injection.

The repair list is closed, exactly five repairs: strip
one surrounding markdown fence; extract a single balanced
top-level `{...}`/`[...]` when prose surrounds it (two
candidate values, an extra closer, or a comment in the
prose is unrepairable); remove trailing commas outside
strings; escape raw control characters (U+0000–U+001F)
inside strings; append missing closing `]`/`}` in stack
order, only when the finish is not truncation
(`length`/`max_tokens`/`incomplete`) and the text does
not end mid-string, mid-number, or mid-literal. Never
repaired: single quotes, unquoted keys, comments,
`NaN`/`Infinity`, type coercion, added or removed fields,
duplicate-key removal, schema or semantic repair. A
candidate is accepted only when the repaired text parses
and is a top-level object where `json_object` or tool
arguments require one; otherwise the original returns
unchanged. Valid JSON passes byte-identical (no
reserialization) and healed text is the repaired text
itself, so key order and number formatting survive.
Healing never fails a request, and truncated output is
never healed into apparent completeness.

Every opted-in non-streaming answer carries
`x-vibe-response-healed: true|false`, plus
`x-vibe-response-healed-kinds: fence,extract,trailing_comma,control_char,missing_close`
(the kinds that applied, closed vocabulary) when true;
both headers are CORS-exposed. `GET /api/status` reports
the config state plus cumulative
`response_healing.{attempted,healed,unrepairable}`
counters (per eligible string; valid strings are never
attempted, so `attempted == healed + unrepairable`).
Usage, cost, health, affinity, and budget accounting are
unchanged, and no content is logged — counts and kinds
only.

---

## W3C Trace-Context Propagation

On by default. A client that sends a valid W3C
`traceparent` header explicitly asked for propagation, so
the Router honors it (the LiteLLM/Portkey default) unless
the operator opts out, hot-reloadable:

```toml
[trace_context]
enabled = true  # default; false strips traceparent/tracestate/baggage at ingress
```

```bash
curl http://localhost:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' \
  -H 'tracestate: rojo=00f067aa0ba902b7' \
  -d '{"model":"smart-fallback","messages":[{"role":"user","content":"..."}]}'
# response: x-vibe-trace-id: 4bf92f3577b34da6a3ce929d0e0e4736
#           traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-<gateway-span>-01
```

The outbound `traceparent` (one gateway span id per
client request, derived from the minted request id) rides
every upstream attempt on every surface and wire format,
and echoes on every inference outcome; the sampled flag
is forwarded faithfully and reserved bits are cleared.
`tracestate` forwards verbatim when it validates (single
value, at most 1024 visible-ASCII/tab characters) and is
never stored or echoed. `baggage` is stripped at ingress
and never forwarded or stored, a deliberate non-goal.
An invalid, absent, or multiple `traceparent` is ignored
silently (never a `400`, no echo, `usage.trace_id` null);
a trace id is never fabricated. The trace id is stored
on the usage row (schema v9) and listed by
`GET /api/usage/recent?trace_id=<32hex>`; it never enters
the body, cache key, or routing decisions, and a
provider-pinned static `traceparent`/`tracestate` header
wins over propagation for that provider.

This is W3C trace-context propagation, not OpenTelemetry
tracing: the Router creates, stores, and exports no
spans, and the gateway span id is a hop identity only, so
nothing appears in a tracing backend until an exporter
exists.

---

## Data-Policy Routing (operator-declared)

Route only to providers whose **operator-declared** data
policy satisfies a requirement: no training on request data,
a retention ceiling (including zero data retention), and/or
allowed processing regions. Default off — with no requirement
configured and no header sent, routing is exactly as before.

Declare what you have verified about each upstream (its DPA,
terms, or contract), per provider, in config or via
`POST /api/providers` (`data_policy` object; omitted preserves,
explicit `null` clears to unknown):

```toml
[[providers]]
id = "zdrco"
base_url = "https://api.example.com/v1"
# ... auth, models ...

[providers.data_policy]
training = false          # true | false; omitted = unknown
retention = "zero"        # zero | safety_only | retained; omitted = unknown
# retention_days = 30     # only with retention = "retained"
regions = ["eu"]          # declared processing regions; omitted = unknown
source = "https://example.com/dpa"  # where you read it (provenance)
as_of = "2026-12-19"      # when you checked (YYYY-MM-DD)

# The operator floor: every request, every surface.
[strategy.data_policy]
require_no_training = true
max_retention = "safety_only"   # zero | safety_only | retained
regions = ["eu", "us"]          # candidate's declared regions must be a subset
```

A client can tighten one request — never loosen the operator
floor — with the `x-vibe-data-policy` header
(`no-train`, `zdr` = zero retention; comma-separated), or
with the OpenRouter body fields `provider.data_collection:
"deny"` (= `no-train`) and `provider.zdr: true` (= `zdr`);
the three merge by tightening only, and `"allow"` /
`zdr: false` never loosen the floor or the header. An
unknown header token or malformed body value is a loud
`400` naming it, on every surface
(chat, Anthropic messages, Responses, side endpoints).

Semantics are fail-closed, like the daily-budget gate:

- **Unknown is ineligible.** A provider with no declaration —
  or missing the field the requirement needs — never serves a
  constrained request. The catalog/discovery feeds carry no
  policy metadata, so catalog- and discovery-registered
  providers are always unknown until you declare otherwise.
  Policy is never inferred from a provider id, URL, model
  name, free/paid state, trust tier, or loopback-ness.
- The gate runs **first** — before capability demotion, the
  daily-budget gate, latency ordering, and affinity — on
  combos, direct `provider/model` requests, side endpoints,
  and cache pre-warms alike. An excluded affinity pin is
  blocked and kept, not overwritten. Exclusions appear in the
  route explanation as `skipped_data_policy`.
- An empty eligible set is a loud `403` with code
  `data_policy`, counting exclusions by reason
  (`unknown` / `trains` / `retention` / `region`) — never a
  silent fallback to an excluded provider.
- With an operator floor set, generated auto chains exclude
  ineligible members (like `server.auto_free_only`) and their
  descriptions state the excluded count; a per-request header
  tightening is handled by the driver gate alone.
- The effective requirement is part of the prompt-cache key:
  an answer cached from an ineligible provider never replays
  for a constrained request.
- `GET /v1/models` advertises `data_policy` per concrete model
  (null = unknown; combos carry the guarantee aggregation —
  no-train only if every member states it, worst-member
  retention, union of regions — present only when every member
  declares). `GET /api/status` reports the requirement plus
  declared/unknown provider counts, and startup/reload logs a
  loud warning when a requirement is set but zero providers
  satisfy it.

**Honesty caveats.** Declarations are *operator-declared, not
verified*: the router enforces what you wrote, it cannot check
what an upstream actually does — keep `source`/`as_of` current
and re-check terms when they change. Aggregators/gateways are
the sharp edge: a declaration describes the endpoint you
declared it on, but an aggregator may route onward to
sub-processors with different terms, so declare the policy
that actually governs the whole path or leave it unknown.
Differing plans on one upstream (a ZDR enterprise tier beside
a standard tier) are two provider entries with different
declarations and credentials. A declared provider is operator
authorship: catalog sync never overwrites or deregisters it.

## Price Ceiling (hard, fail-closed)

Failover must never silently escalate cost. A hard price
ceiling caps the **stated** per-million-token price of any
candidate that may serve a request — the primary, every
failover hop, auto combos, direct `provider/model`
requests, side endpoints, and cache pre-warms alike. This
generalizes `server.auto_free_only` (a ceiling of zero,
generation only) to an arbitrary ceiling enforced per
request. Default off — with no operator floor and no
client ceiling, routing is exactly as before.

Three sources, tightest wins per side:

```toml
[strategy]
# The operator floor: every request, every surface.
# Dollars per 1M tokens; either side may be omitted.
max_price_input_per_mtok = 1.5
max_price_output_per_mtok = 6
```

```json
{"model": "auto", "messages": ["..."],
 "provider": {"max_price": {"prompt": 1.5, "completion": 6}}}
```

or the header `x-vibe-max-price: input=1.5,output=6`
(`prompt`/`completion` spellings accepted in both). The
body field works on chat, Anthropic messages, Responses,
and JSON side endpoints; the header works everywhere,
including multipart bodies. A client ceiling can only
**tighten** the operator floor, never loosen it. Malformed
values — unknown keys, non-numeric, negative, non-finite,
or absurdly huge figures — are a loud `400` naming the
problem, never silently ignored. `provider.max_price` is
stripped before any upstream send (the router enforces it
itself), as are the other routing keys
(`order`/`only`/`ignore`/`allow_fallbacks`/`sort`/
`require_parameters`/`data_collection`/`zdr`/
`quantizations`/`preferred_max_latency`/
`preferred_min_throughput` — see Provider Preference
above);
any other `provider.*` key is a loud `400`, never passed
through or silently dropped.

Semantics are fail-closed, like the daily-budget gate:

- **Over-ceiling is excluded.** A candidate whose stated
  input or output price exceeds the cap on that side never
  serves, on any hop. An uncapped side is unrestricted.
- **Unknown price is ineligible** whenever a ceiling is
  set — unknown is not cheap. Passthrough/undeclared
  models state no price, so they cannot serve a capped
  request.
- **Unmetered passes any ceiling**, including zero:
  known-free models and operator-declared subscription
  providers (`billing = "subscription"`, flat already
  paid; their stated list price is ignored for this gate)
  — unless the operator persisted a nonzero rate for the
  model (`POST /api/rates`), in which case usage
  meter-bills at that rate and the ceiling judges it.
- **The judged price includes the persisted rate.** Per
  side, the higher of the declared stated price and the
  explicitly persisted operator rate judges (the rate
  usage pricing charges first), so a persisted-only price
  counts as known and a cheap declaration cannot hide an
  expensive persisted rate. The persisted rate's input
  side is its effective input: the highest of prompt,
  stated cache-read, and cache-creation (stated, or the
  documented 1.25x prompt multiplier) rates. Embedded
  frontier *estimates* are never judged — a frontier-only
  model stays unknown-priced.
- The gate runs beside the data-policy gate — before
  capability demotion, the daily-budget gate, latency
  ordering, and affinity. An excluded affinity pin is
  blocked and kept, not overwritten. Exclusions appear in
  the route explanation as `skipped_price_ceiling`, and
  eligibility is re-validated at execution against the
  provider generation that actually runs.
- An empty eligible set is a loud `403` with code
  `price_ceiling`, naming the ceiling and counting
  exclusions by reason (`over_ceiling` / `unknown_price`)
  — no upstream is contacted, never a silent fallback to
  an excluded candidate. (403 mirrors `data_policy`: the
  request is well-formed, a routing constraint excludes
  every candidate.)
- With an operator floor set, generated auto chains
  exclude over-ceiling/unknown-price members (like
  `server.auto_free_only`) and their descriptions state
  the excluded count; a per-request tightening is handled
  by the driver gate alone. `GET /v1/assignment` respects
  the floor the same way (`price_ceiling_ineligible`
  readiness basis), and `GET /api/status` advertises the
  floor as `price_ceiling` (null when unset). Startup and
  reload log a loud warning when a floor is set but no
  declared model can serve under it.
- The effective ceiling is part of the prompt-cache key:
  an answer cached from an over-ceiling provider never
  replays for a capped request.

**Honesty caveats.** The ceiling judges *stated* prices —
config/catalog declarations and explicitly persisted
operator rates, the same figures usage pricing charges
(persisted first). It cannot see a price an upstream
changes without telling the catalog or a per-request
surcharge. A declared-only price carries no cache terms,
so its stated input side judges as stated; persist a
rate for a model to have its cache-creation terms judged
(the persisted effective input above). Dollar figures
convert to micro-dollars per 1M tokens by flooring, so
the enforced ceiling never exceeds what was stated (a
figure stating a whole number of micros, like $1.005,
converts to exactly that many despite float
representation); sub-micro ceilings floor to zero
(free-only). Declare prices for the models you cap, or
the honest answer is `unknown_price`.

## Health Probes

Orchestrator health checks carry no API key, so the probes are
unauthenticated on every configuration, including a keyed server:

- `GET /health/live` (alias `GET /healthz`) is liveness: `200`
  with the fixed body `{"status":"ok"}` while the process serves
  HTTP. No dependency checks, and no inventory, config, or version
  detail. A storage failure or a shutdown drain does not flip
  liveness; the process is still alive, and killing it would fix
  neither.
- `GET /health/ready` (alias `GET /readyz`) is readiness: `200`
  `{"status":"ok"}` only when config is loaded, storage answers a
  cheap bounded ping, the shutdown drain (Ctrl-C / SIGTERM) has
  not begun, and no remote-catalog snapshot replay is pending
  inside its 60-second readiness cap. Otherwise `503` with a
  fixed-vocabulary reason:
  `{"status":"not_ready","reason":"storage_unavailable"}`,
  `{"status":"not_ready","reason":"draining"}`, or
  `{"status":"not_ready","reason":"catalog_replay_pending"}`.
  The catalog gate keeps an orchestrator from routing at a
  gateway whose catalog providers have not registered yet; it
  is bounded so a wedged replay cannot hold the probe red
  forever (past the cap readiness is green degraded, and
  unknown catalog models still answer a retryable `503`), an
  empty feed completes the replay attempt and clears it at
  once, and no catalog configured (including zero-provider
  onboarding) never sets it. With the image's `HEALTHCHECK`
  timings (start-period 10s, interval 30s, retries 3) this
  gate alone can never mark the container unhealthy: the
  first probe past the cap passes before three counted
  failures accumulate. Readiness still never claims any
  upstream or provider is healthy; a dead provider is a routing
  fact, not a reason to pull the gateway out of rotation. A
  green probe does not mean inference can serve: zero
  providers configured or every upstream down stays green by
  design. The storage verdict is shared
  between concurrent probes and cached for one second; a
  failing ping still answers ready for up to ten seconds
  after the last successful one, so a transiently busy store
  does not pull a healthy gateway out of rotation, while a
  store that stays down flips red once that grace expires.

On a loopback bind the probes keep the DNS-rebinding Host guard
(only loopback `Host` values are served), exactly because they
answer without a key; on a non-loopback bind they serve under any
Host, like every other surface there. Probe answers carry
`Cache-Control: no-store`.

Docker Compose (the image already declares this as its
`HEALTHCHECK`; repeat it only to override the timings):

```yaml
services:
  vibe-router:
    image: vibe-router
    ports:
      - "127.0.0.1:20128:20128"
    volumes:
      - vibe-router-data:/data
    healthcheck:
      test: ["CMD", "/usr/local/bin/docker-healthcheck.sh"]
      interval: 30s
      timeout: 5s
      start_period: 10s
      retries: 3
volumes:
  vibe-router-data:
```

Kubernetes:

```yaml
livenessProbe:
  httpGet:
    path: /health/live
    port: 20128
  periodSeconds: 10
  timeoutSeconds: 2
readinessProbe:
  httpGet:
    path: /health/ready
    port: 20128
  periodSeconds: 5
  timeoutSeconds: 3
```

---

## Prometheus Metrics

`GET /api/metrics` serves Prometheus text exposition
(`text/plain; version=0.0.4`) for scraping. It lives inside the
admin surface on purpose — there is no top-level `/metrics` — so
it inherits admin auth (`server.admin_keys`, falling back to the
inference keys when no admin keys are set) and the loopback
host guard, exactly like `GET /api/status`.

```yaml
# prometheus.yml
scrape_configs:
  - job_name: vibe-router
    metrics_path: /api/metrics
    authorization:
      type: Bearer
      credentials_file: /etc/prometheus/vibe-router-admin-key
    static_configs:
      - targets: ["localhost:20128"]
```

> **Open-mode warning:** with no keys configured, `/api/metrics`
> is as open as the rest of `/api/*` — anyone who can reach the
> port can read provider/model inventory and traffic totals (the
> loopback host guard still applies on loopback binds). Set
> `server.admin_keys` (or at least `server.api_keys`) before
> exposing the port beyond a trusted network.

What is exported:

- **Process counters** (reset on restart): auth failures by
  surface (`inference` / `anthropic` / `readonly` / `admin`; the
  sum is `auth.failed_total` on `/api/status`), prompt-cache
  lookups hit/miss plus stream hits counted separately and
  evictions, concurrency/connection gate rejections, RTK saved
  bytes, guardrails counters and matches by kind, and deferred
  usage records dropped at their bound.
- **Recorded counters** (`vibe_router_recorded_*`, persisted):
  requests by outcome (`succeeded` 2xx / `failed` 400+ except
  499 / `other`), prompt/completion/cache-read/cache-creation
  tokens as separate series, estimated-usage rows, streamed
  requests, failovers, latency/TTFT/decode-throughput sum+count
  pairs (`recorded_latency_milliseconds_total` over every
  recorded row, `recorded_ttft_milliseconds_total` +
  `recorded_ttft_samples_total`, and
  `recorded_throughput_milli_tps_total` +
  `recorded_throughput_samples_total` — unlabelled, so
  `rate(sum)/rate(count)` is the windowed mean; the throughput
  mean is a mean of per-request rates, not aggregate tok/s, and
  zero samples means unknown), priced cost in micro-dollars, and
  unpriced rows (whose cost is unknown, not zero — so the cost
  series is a floor while unpriced rows exist). These read the
  usage store (raw rows plus the retention rollup) over all
  retained history, through the same TTL-cached read as the
  dashboard costs view, so a scrape can lag the newest rows by
  that TTL. They count *recorded* rows: dropped deferred
  records and crashes can lose rows. If the store cannot answer,
  the scrape still succeeds with process metrics and gauges,
  `vibe_router_usage_metrics_available` reads `0`, and the
  `recorded_*` families are omitted — never rendered as zeros.
- **Gauges:** build info and process start time, registered
  model/provider counts, cache entries/memory/limit,
  gate in-flight/limit plus the inference byte budget, the
  daily budget (cap only when configured; spent/remaining
  omitted while the same-day total is unknown), per-model
  health state sets, and per-provider circuit state and
  healthy/cooling key counts.

Label discipline: labels are fixed vocabularies (surface, gate,
outcome, state, …), the build version, and registered identity
only — concrete `provider/model` ids and provider ids. Roles,
base URLs, keys, proxies, and error text never appear, and
client-minted passthrough model names are intersected out of
the per-model series (combos and aliases too), so scrape
cardinality is bounded by your registry, not by your clients.

Counter lifetimes in one line: process counters count since
this process started (`vibe_router_process_start_time_seconds`
says when); `recorded_*` counters count since the usage store
began retaining history and survive restarts. Prometheus
`rate()` handles the process-counter resets; do not sum the two
kinds together.

---

## Local Discovery & Remote Catalog

Both discovery features are configured under `[server]` and are
**on by default**; the remote catalog is **off until
`remote_catalog_url` is set** (uncommented below, as in the
dashboard onboarding snippet):

```toml
[server]
# Discover Vibe Local worker nodes on this PC and the LAN (UDP 20131 + HTTP 20129).
# Default true (shown explicitly); set false to disable.
auto_discover_local = true

# Register host env proxies ($HTTPS_PROXY/$HTTP_PROXY/$ALL_PROXY, first set
# wins) and probe local VPN ports 10808/10809/7890/2080 at startup.
# Default true (shown explicitly); set false for hermetic/locked-down
# deployments. Restart-only.
auto_discover_proxies = true

# Sync Vibe_Radar's docs/catalog.json and auto-build "daily-free" (alias "free").
# Disabled until this URL is set; both legacy and Radar-native feed
# shapes are accepted.
remote_catalog_url = "https://raw.githubusercontent.com/ChukarAI/Vibe_Radar/main/docs/catalog.json"
remote_catalog_interval_secs = 900   # 15 minutes; clamped to a 30s floor

# Auto-combos (default true): one generated same-model combo per model
# served by >=2 providers, an "others" combo for identity-unclear free
# entries, and five auto models over every declared model — `auto`
# (known-free first), `auto/coding` (tool-capable/strong first),
# `auto/fast` (lowest latency first), `auto/cheap` (known-free/lowest
# stated price first), `auto/tiered` (subscription providers first,
# then priced, then unknown/unpriced-paid, known-free last) — each
# capped at 64 members. Never shadows a
# config/runtime combo, alias, or provider; the name `auto` is
# reserved. Set false to keep only declared combos (+ daily-free).
# auto_combos = true
```

- **`VIBE_LOCAL_TOKEN`** (environment variable): when set, discovery attaches it as
  `Authorization: Bearer` and `X-Vibe-Local-Token` on the model probe **of a loopback
  base only**, and the loopback node's registration references it as an `env:` secret
  resolved at request time. It is never sent to a UDP-discovered LAN node (the probe
  reply is unauthenticated — any LAN host can answer it), never written to disk, and
  never stored literally in the registry. LAN nodes register without auth: discovery
  trusts the LAN, and prompts routed to a LAN node go to that node — set
  `server.auto_discover_local = false` on untrusted networks.
- **Catalog feed shapes** (`Vibe_Radar`):

  Legacy `RemoteCatalog` documents remain supported:

  ```json
  {
    "updated_at": "2026-11-24T00:00:00Z",
    "providers": [
      { "id": "catpub", "base_url": "https://api.catpub.example/v1/chat/completions",
        "models": [{ "id": "m1", "context": 8000 }] }
    ],
    "daily_free_chain": ["catpub/m1"]
  }
  ```

  Radar-native `docs/catalog.json` documents use numeric `generated_at` timestamps:

  ```json
  {
    "generated_at": 1795505461,
    "provider_models": [
      { "id": "inclusionai/ling-3.2-flash:free", "context_length": 131072,
        "supports_tools": true, "claim_url": "https://openrouter.ai/models/..." }
    ],
    "keyless_endpoints": [
      { "name": "Pollinations Text", "base_url": "https://text.pollinations.ai/openai",
        "models": ["openai", "mistral"] }
    ]
  }
  ```

  Existing providers keep their configured endpoint and credentials. `provider_models`
  are overlaid only when `openrouter` is already configured; they never create an
  anonymous OpenRouter provider. Keyless endpoint names become deterministic
  `radar-<kebab-name>` ids; `/v1` URLs gain `/chat/completions`, while direct
  endpoints are preserved. New providers must use a public `http(s)` host
  (loopback, link-local, and RFC1918 targets are rejected). Legacy chain entries,
  OpenRouter models, keyless models, and auto-registered catalog models are
  combined in that feed order, deduplicated, filtered to resolvable targets, then
  ranked globally — stated tier, then stated quality score, then tool support
  (known tool-capable first), then feed order — and upserted as `daily-free`
  (alias `free` when unset).

---

## CLI Commands

`vibe-router --help` (this list), `vibe-router <command>
--help` for a command's own options and subcommands, and
`vibe-router --version` are the authoritative spellings:

```
Commands:
  serve      Start the OpenAI/Anthropic/Responses proxy server and dashboard (default)
  config     Validate configuration
  providers  Inspect upstream providers
  models     List addressable models: live from the running server when reachable, otherwise a labelled config-only view (runtime, catalog, and alias entries are live-only)
  combos     List combos with origin/auto/shadowed provenance: live from the running server when reachable, otherwise a labelled config-only view (file + auto combos)
  rates      Inspect and edit persisted pricing rates (admin API of the running server; frontier estimates are flagged)
  status     Display usage and storage status
  costs      Display USD cost breakdown and latency metrics
  alias      Manage virtual model aliases
  proxy      Manage tagged proxies
  relay      Cloudflare Worker Reverse-Proxy Relay utilities
  env        Print a client connection snippet (claude-code, codex, cursor, cline, opencode, openai)
  tui        Live terminal status dashboard (alias: top)
  mcp        Model Context Protocol (MCP) stdio JSON-RPC 2.0 server
  cache      Inspect and manage the in-memory prompt cache
  update     Check whether a newer release is available (never installs)
  help       Print this message or the help of the given subcommand(s)
```

---

## Testing & Quality

Vibe Router maintains a test suite across all crates. As of the
wave-164 run (2026-12-31) it lists 3179 tests (batch subsets
green across the touched crates; the one known remaining
failure is a sandbox UDP-loopback test that cannot run in
that environment, and timing tests that flaked under load
passed on isolated rerun), with `clippy -D warnings`
(touched crates) and `fmt --check` clean:

```bash
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
cargo build --release --workspace
```

On Windows under Git-Bash, `source scripts/env.sh` first: it puts cargo and the MSVC linker (ahead of Git's coreutils `link.exe`) plus the Windows SDK `LIB`/`INCLUDE` on the environment. Note the script pins one machine's MSVC/SDK versions — if those directories do not exist on yours, edit its versioned paths to your installed Build Tools/SDK, or set `PATH`/`LIB`/`INCLUDE` by hand the same way. Integration tests use an in-process TCP mock upstream (real HTTP sockets, chunked SSE streaming, timeouts, disconnects, failover chains, rate limits, error classification) and need no live accounts; a small number of SSRF-guard tests resolve real hostnames, so the suite is not fully offline-hermetic.

---

## Ecosystem (ChukarAI)

Vibe Router is the gateway of the ChukarAI local-first AI stack:

- **Vibe Local** — zero-cloud GGUF inference nodes; auto-discovered at `127.0.0.1:20129` / UDP `:20131` and registered as `vibe-local` passthrough providers.
- **Vibe Radar** — free-tier model radar; its catalog feed drives RemoteCatalog sync and the auto-built `daily-free` combo.
- **Vibe Assembly** — multi-agent coding workspace that targets this gateway via Vibe-Link (`X-Vibe-Role` inbound, `x-vibe-router-*` telemetry outbound).

---

## License

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
