# Security

Vibe Router is pre-1.0 software. Please report vulnerabilities privately
to the ChukarAI maintainers via GitHub (Security tab → Report a
vulnerability) rather than opening a public issue.

Deployment notes:

- Bind to loopback or a trusted private network unless you terminate TLS
  in front of it; the router itself serves plain HTTP.
- Serving open (no inference keys) on a non-loopback bind is refused
  at startup, and a hot reload that would land in that state is
  refused too. The only override is the explicit
  `server.allow_open_non_loopback = true` opt-in, for deployments
  where something else bounds who can reach the port (a container
  port published on loopback only, an authenticating reverse
  proxy). Admin keys alone do not count as inference auth.
- Set `server.api_keys` (inference) and distinct `server.admin_keys`
  (dashboard/`/api/*`) before exposing it beyond loopback. Without
  distinct `admin_keys`, the inference keys are also full admin keys:
  anyone holding one can use the whole `/api/*` surface, including
  editing providers, pricing rates, and anything else that can
  tamper with spend accounting and the daily-budget gate. Treat an
  inference key as an admin credential until `admin_keys` is set.
- Route explanations (the `usage.route_explanation` trail,
  `GET /api/usage/recent` `route`, dashboard attempt trail, and
  the failovers/served-model headers) carry outcome codes,
  statuses, and counts only — never upstream error detail
  strings, URLs, or credential material — so a provider error
  body echoing a key or internal URL cannot leak into stored
  usage rows or the dashboard through them. Candidate/combo
  names are operator-configured identifiers and do appear.
- Never commit `vibe-router.toml` with literal keys — it is git-ignored;
  prefer `env:` secret references.
- The Cloudflare Worker relay requires a `RELAY_SECRET` Worker secret;
  never deploy it unauthenticated. The router side must present the
  same value: export it as `VIBE_ROUTER_RELAY_SECRET` in the router's
  environment — the two must match or relayed requests are rejected.

- Client auth headers: `Authorization: Bearer <key>` takes precedence
  over `x-api-key` when both are sent. Duplicate `Authorization` or
  duplicate `x-api-key` headers are a loud `400` on every surface,
  never first-wins, and a present `Authorization` without a
  non-empty Bearer token is likewise a loud `400` (only an absent
  `Authorization` falls through to `x-api-key`). `OpenAI-Organization` / `OpenAI-Project` are
  accepted and ignored (no organization/project scoping exists);
  both are CORS-allowlisted for SDK compatibility.
- Env/file secret boundary: `env:`/`file:` references are trusted
  only where the operator seeded them (config file, or a stored
  provider seeded locally). The admin API cannot supply new
  references, and it cannot repoint a stored provider that carries
  preserved references: changing `base_url`, `auth_scheme`, or
  `headers` while a reference is preserved is refused unless every
  reference-bearing field (`auth_secret`, `api_keys`, `headers`) is
  re-supplied with literals or cleared in the same request, so the
  resolved host secret is never delivered to an admin-chosen
  destination or header. Stored (runtime/admin-added) proxies,
  including relay proxies, likewise never carry traffic for a
  provider whose secrets are `env:`/`file:` references; such
  providers use discovered host proxies or direct egress.
  Discovered proxies (host environment / local VPN probes) are
  operator-environment configuration and are unchanged. Literal
  stored keys are deliberately outside this boundary (owner
  decision): an admin who can edit a provider can already replace
  a literal key, so repointing a literal-key provider through the
  admin API remains allowed — protect the admin key accordingly
  (distinct `admin_keys`, above).
