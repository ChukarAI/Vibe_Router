# Changelog

All notable changes to Vibe Router are documented here. The project is
pre-1.0 (0.x): minor versions may change config or wire behavior, and every
such change is called out below.

## Unreleased

- **Wave 150 launch rehearsal, docs batch** (owner queue
  item 5, final 1.0.0 rehearsal without bump/tag/publish):
  every stranger-facing number re-checked against the
  wave-149 measurements — 3071 tests listed (adjusted
  3070 pass, 1 sandbox UDP-loopback environmental fail),
  binary 19,630,328 bytes (19.63 MB / 18.72 MiB, x86_64
  Linux), catalog at deploy 63 entries (tier 23, strong
  7; latency 53, offer 54; feed-dependent, never a fixed
  inventory), zero-key demo 12 beats in 6.8s, honest
  proof 9/9. The release-notes draft's stale ~16.5 MB
  figure is corrected to the measured size, the README
  install note now matches the installers' refuse-by-name
  behaviour for the old v0.1.0 (no installer assets) and
  the draft-then-manual-publish flow, and one-time
  credits are labelled not-recurring with grant claiming
  stated as the operator's own action, not done by the
  router. `docs/release-1.0.0.md` carries the ordered
  launch checklist, the exact remaining owner gates, and
  rollback/abort criteria. No version bump, no tag, no
  publish; old v0.1.0 untouched.
- **Wave 149 numbers** (owner queue item 4,
  stranger rehearsal): binary 19,630,328 bytes
  (19.63 MB / 18.72 MiB, sha256
  `192f0c87...22ad1`), 3071 tests listed
  (batch D full run 3069 pass, 2 fail: sandbox
  UDP-loopback environmental and one held-terminal
  heartbeat timing flake green isolated; adjusted
  3070 pass, 1 environmental fail), Rust 334,995
  lines (crates .rs). The quickstart's retired Groq
  model is replaced and every forced guess in the
  README/example/integration path is answered; the
  installers refuse the old asset-less v0.1.0 by
  name and `update --check` names the missing
  installer assets; proof/demo judge the
  always-stated identity fields, padded ids,
  provenance-only data policies, figure-less
  observed limits, and alias/combo contradictions
  (batch D regression pins every mode red pre-fix,
  green post-fix; honest demo 12 beats, honest
  proof 9/9 against the demo instance); a locked
  dashboard reads locked, never stale, with its
  editors disabled. Deploy, push, and VM sync are
  the coordinator's step for this wave.
- **Wave 148 numbers/deploy** (owner queue item 3,
  upstream instability proof): binary 19,630,200 bytes
  (19.63 MB / 18.72 MiB, sha256
  `737d9f48...e2a4b`), 3068 tests listed
  (batch D full run 3067 pass, 1 fail: sandbox
  UDP-loopback environmental only, no flakes;
  adjusted 3067 pass, 1 environmental fail), local
  models 62 entries (22 stated tier: strong 7; 52
  latency p50, 53 offer), Rust 334,657 lines
  (crates .rs). Pooled HTML auth-wall 404/410 now
  skips siblings in-walk at provider scope (BOM HTML
  stripped); cooling proven yields to ready proven
  and credential-dead yields to cooling proven and
  in the heuristic fallback; catalog tier-only
  changes bump the assignment generation; README,
  example config, and dashboard (en/fa) state plainly
  that free upstreams are not stable capacity.
  Local deploy runs the wave-148 binary (sha256
  verified): assignment 200, models 200, all roles
  ready `observed_success`, readiness 200; one
  bounded `daily-free` completion answered exact OK
  in 2.34s. External VM sync in the wave-148 delta.
- **Wave 147 numbers/deploy** (owner queue item 2,
  deferred decisions): binary 19,624,952 bytes
  (19.62 MB / 18.71 MiB, sha256
  `fc08fe25...39936`), 3056 tests listed
  (batch C full run 3047 pass, 9 fail: sandbox
  UDP-loopback environmental and eight timing
  flakes green isolated; adjusted 3055 pass, 1
  environmental fail), local models 62 entries
  (22 stated tier: strong 7; 52 latency p50,
  53 offer), Rust 333,646 lines (crates .rs).
  Landed safe defaults: all-keys-cooling pooled
  siblings skip pre-reserve; second serve on a
  live-held database lock refuses unless
  `server.allow_shared_database = true`;
  `/health/ready` reports `catalog_replay_pending`
  inside a 60s cap; 4s cold poll cap kept and
  pinned. Rotate-on-bare/ambiguous-pooled-402
  stays an owner policy decision with options in
  the wave-147 delta. Local deploy runs the
  wave-147 binary (sha256 verified): assignment
  200, models 200, all roles ready
  `observed_success`, readiness 200; one bounded
  `daily-free` completion answered exact OK in
  4.47s. External VM sync in the wave-147 delta.
- **Wave 146 numbers/deploy**: binary
  19,622,040 bytes (19.62 MB / 18.71 MiB, sha256
  `7d45362a...a3af7`), 3049 tests listed
  (batch C full run 3045 pass, 4 fail: sandbox
  UDP-loopback environmental, deadline and
  unresolvable-host flakes green isolated, and a
  metrics cardinality fixture fixed in a follow-up
  and green isolated; adjusted 3048 pass, 1
  environmental fail), local models 62 entries
  (22 stated tier: strong 7; 52 latency p50,
  53 offer), Rust 332,991 lines (crates .rs).
  Local deploy runs the wave-146 binary (sha256
  verified): assignment 200, models 200, all
  roles ready `observed_success`; one bounded
  `daily-free` completion answered exact OK in
  2.19s. External VM sync in the wave-146 delta.
- **Wave 145 numbers/deploy**: binary
  18,810,840 bytes (18.81 MB / 17.94 MiB, sha256
  `6c933f7d...8ab3f`), 3043 tests listed
  (coordinator full run on the final tree
  3040 pass, 3 fail: sandbox UDP-loopback
  environmental, transport unresolvable-host
  flake and a twin-fixture e2e, both passing
  isolated after the fixture fix; adjusted
  3042 pass, 1 environmental fail),
  local models 62 entries
  (22 stated tier: strong 7; 52 latency p50,
  53 offer), Rust
  323,943 lines (crates .rs). Local deploy runs
  the wave-145 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.17s.
  External VM sync in the wave-145 delta.
- **Wave 144 numbers/deploy**: binary
  18,377,080 bytes (18.38 MB / 17.53 MiB, sha256
  `102a5f6e...7223c2`), 3037 tests listed
  (coordinator full run on the final tree
  3036 pass, only failure the sandbox UDP-loopback
  environmental test),
  local models 62 entries
  (22 stated tier: strong 7; 50 latency p50,
  51 offer), Rust
  316,559 lines (crates .rs). Local deploy runs
  the wave-144 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.60s.
  External VM sync in the wave-144 delta.
- **Wave 143 numbers/deploy**: binary
  18,094,872 bytes (18.09 MB / 17.26 MiB, sha256
  `ce03e42d...04a18`), 3032 tests listed (batch C
  full run 3028 pass, 4 fail: sandbox UDP-loopback
  environmental test, one timing flake passing
  isolated, and two batch-A classifier regressions
  fixed in the wave-143 follow-up and passing
  isolated; adjusted 3031 pass, only the UDP
  environmental failure),
  local models 62 entries
  (22 stated tier: strong 7; 50 latency p50,
  51 offer), Rust
  311,876 lines (crates .rs). Local deploy runs
  the wave-143 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.79s.
  External VM sync in the wave-143 delta.
- **Wave 142 numbers/deploy**: binary
  18,011,320 bytes (18.01 MB / 17.18 MiB, sha256
  `e268075a...2876f`), 3028 tests listed (batch C
  full run 3027 pass, only failure the sandbox
  UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  310,128 lines (crates .rs). Local deploy runs
  the wave-142 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.96s.
  External VM sync in the wave-142 delta.
- **Wave 141 numbers/deploy**: binary
  17,943,672 bytes (17.94 MB / 17.11 MiB, sha256
  `a9844410...5d617`), 3024 tests listed (batch C
  full run 3023 pass, only failure the sandbox
  UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  308,254 lines (crates .rs). Local deploy runs
  the wave-141 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.32s.
  External VM sync in the wave-141 delta.
- **Wave 140 numbers/deploy**: binary
  17,907,960 bytes (17.91 MB / 17.08 MiB, sha256
  `375e9633...16940`), 3020 tests listed (batch C
  full run 3018 pass in-run; adjusted 3019 pass,
  only failure the sandbox UDP-loopback
  environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  306,714 lines (crates .rs). Local deploy runs
  the wave-140 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 1.11s.
  External VM sync in the wave-140 delta.
- **Wave 139 numbers/deploy**: binary
  17,878,744 bytes (17.88 MB / 17.05 MiB, sha256
  `f18f5ac0...f3be5`), 3014 tests listed (batch C
  full run 3010 pass in-run; adjusted 3013 pass,
  only failure the sandbox UDP-loopback
  environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  305,375 lines (crates .rs). Local deploy runs
  the wave-139 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.37s.
  External VM sync in the wave-139 delta.
- **Wave 138 numbers/deploy**: binary
  17,866,456 bytes (17.87 MB / 17.04 MiB, sha256
  `cf6fa1c4...ffa59`), 3009 tests listed (batch C
  full run 3008 pass; only failure the sandbox
  UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  304,374 lines (crates .rs). Local deploy runs
  the wave-138 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.19s.
  External VM sync in the wave-138 delta.
- **Wave 137 numbers/deploy**: binary
  17,858,776 bytes (17.86 MB / 17.03 MiB, sha256
  `d0fc8c3d...fc72`), 3004 tests listed (batch C
  full run 3003 pass; only failure the sandbox
  UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  303,381 lines (crates .rs). Local deploy runs
  the wave-137 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.32s.
  External VM sync in the wave-137 delta.
- **Wave 136 numbers/deploy**: binary
  17,836,280 bytes (17.84 MB / 17.01 MiB, sha256
  `16f9fa84...2bde`), 3000 tests listed (batch C
  full run 2998 pass; failures the sandbox
  UDP-loopback environmental test and the
  wave-134 proof test against batch C's first
  affinity draft, corrected and passing
  isolated rerun; adjusted 2999 pass),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  302,307 lines (crates .rs). Local deploy runs
  the wave-136 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 1.39s.
  External VM sync in the wave-136 delta.
- **Wave 135 numbers/deploy**: binary
  17,810,104 bytes (17.81 MB / 16.99 MiB, sha256
  `dab5f461...fa4ac`), 2996 tests listed (batch C
  full run 2991 pass; failures the sandbox
  UDP-loopback environmental test, two driver
  tests batch A broke and the follow-up fixed
  and re-verified, and two timing flakes passing
  isolated reruns; adjusted 2995 pass),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  300,890 lines (crates .rs). Local deploy runs
  the wave-135 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 3.22s.
  External VM sync in the wave-135 delta.
- **Wave 134 numbers/deploy**: binary
  17,796,664 bytes (17.80 MB / 16.97 MiB, sha256
  `23237a6a...40bf`), 2992 tests listed (2991
  pass in the full run; only failure the sandbox
  UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  300,002 lines (crates .rs). Local deploy runs
  the wave-134 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 4.96s.
  External VM sync in the wave-134 delta.
- **Wave 133 numbers/deploy**: binary
  17,783,992 bytes (17.78 MB / 16.96 MiB, sha256
  `08c4ddc3...b09b`), 2988 tests listed (2985
  pass in the full run; failures the sandbox
  UDP-loopback environmental test plus two load
  timing flakes passing isolated reruns),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  299,085 lines (crates .rs). Local deploy runs
  the wave-133 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.29s.
  External VM sync in the wave-133 delta.
- **Wave 132 numbers/deploy**: binary
  17,766,200 bytes (17.77 MB / 16.94 MiB, sha256
  `b0829d7c...96e7f`), 2984 tests listed (2983
  pass in the full run; sole failure the
  sandbox UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  297,995 lines (crates .rs). Local deploy runs
  the wave-132 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.48s.
  External VM runs the wave-132 binary too
  (fs/uploads, sha256 verified; assignment
  with key 200, without key 401, groq exact OK).
- **Wave 131 numbers/deploy**: binary
  17,752,824 bytes (17.75 MB / 16.93 MiB, sha256
  `8bed1f99...1ec7`), 2978 tests listed (2977
  pass in the full run; sole failure the
  sandbox UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  297,006 lines (crates .rs). Local deploy runs
  the wave-131 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 3.36s.
  External VM sync in the wave-131 delta.
- **Wave 130 numbers/deploy**: binary
  17,736,856 bytes (17.74 MB / 16.92 MiB, sha256
  `7171c5f1...65ba`), 2973 tests listed (2972
  pass in the full run; sole failure the
  sandbox UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  295,912 lines (crates .rs). Local deploy runs
  the wave-130 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 2.61s.
  External VM sync in the wave-130 delta.
- **Wave 129 numbers/deploy**: binary
  17,721,176 bytes (17.72 MB / 16.90 MiB, sha256
  `c9e74c65...1b49`), 2967 tests listed (2966
  pass in the full run; sole failure the
  sandbox UDP-loopback environmental test),
  local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  294,768 lines (crates .rs). Local deploy runs
  the wave-129 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 3.17s.
  External VM sync in the wave-129 delta.
- **Wave 128 numbers/deploy**: binary
  17,704,984 bytes (17.70 MB / 16.89 MiB, sha256
  `30814487...f939`), 2961 tests listed (2959
  pass in the full run; failures were the
  sandbox UDP-loopback environmental and a
  stale wave-101 static needle for the old
  latency spelling, updated and isolated-pass,
  so 2960 adjusted), local models 63 entries
  (23 stated tier: strong 7, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust
  293,664 lines (crates .rs). Local deploy runs
  the wave-128 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered fast 429 quota (free
  allowance exhausted upstream, no hang).
  External VM sync in the wave-128 delta.
- **Wave 128 batch A quota/key**: overdue/
  unpaid/outstanding payment, has-been-exceeded
  quota, no-quota-left, plan-limit-reached,
  frequency/too-frequent pacing, servers-busy/
  engine-overloaded/at-capacity/maintenance,
  socket-hang-up/service-interrupted/retry-
  later, bad/unknown/unrecognized credential,
  ip-address/model-access permission, and
  response-filtered sentences and the monthly/
  token/quota/free/plan/hourly/weekly named-
  quota, frequency/burst/concurrent/parallel/
  minute named-limit, spend/budget-cap,
  billing/payment-issue, promo-expired, and
  maintenance typed codes stated no verdict or
  only the in-stream generic 502 beside their
  twins, so a 400 envelope stopped terminal
  with no key rotation and siblings re-burned
  the account; bounded code needles, in-stream
  vocabulary arms, and clear-account/provider-
  scope entries now book both surfaces alike
  while named-limit parameter complaints and
  spaced generic error prose stay prose.
  Diagnostics/violations/reasons/messages
  containers and the payload/body wrappers and
  a `reason_text` field are read like their
  twins. Refill/replenish wait verbs, seconds
  stated-wait fields in message text, and the
  `throttle_delay` body field pace as stated.
  The secret scrub covers the remaining spaced
  credential labels and every single-word label
  in the is form under a long-value floor.
  Bare `limit_reached`, too-many-tokens, the
  service_unavailable 502/503 split, bare
  capacity-exceeded wording, bare revoked/
  suspended/disabled/expired codes, and 402
  multi-key stay deferred/untouched.
- **Wave 128 batch B load/assignment**: the
  count_tokens head selection was the remaining
  catalog replay-pending provider-preference
  terminal verdict: an only/order slug naming
  a provider the snapshot replay had not
  registered yet, or an ignore covering every
  standing member, answered terminal 400 on
  the count surface while the generating walk
  answers retryable 503 + Retry-After while
  pending; the count verdict now matches, with
  zero upstream contact either way. Every
  admin payload surface (status/connect/
  providers/combos/rates/health/free-tiers)
  and the metrics scrape discarded its
  dedicated-thread build error into a generic
  terminal 500, including thread-spawn failure
  under load; a typed transient verdict now
  answers 503 + Retry-After for spawn failures
  on all eight surfaces, a panicking segment
  keeps 500 `internal_error`, and real storage
  failures keep the persistence envelope.
  Instance lock, catalog readiness gate, cold
  cap, and 402 multi-key stay deferred.
- **Wave 128 batch C first-touch**: proof.sh
  judged terminal labels by denylist, so a
  stub stating finish_reason/stop_reason
  "banana" beside plausible content scored a
  full 9/9 on chat, messages, and the stream;
  only the clean labels each surface emits
  (stop/tool_calls/function_call,
  end_turn/stop_sequence/tool_use) count now,
  in proof.sh and the demo.sh twins. The
  catalog latency figure accepted Infinity,
  counting a junk figure as stated; latency
  must be finite. An Anthropic error block
  beside a text block and a Responses error/
  refusal output item beside top-level
  output_text passed; no error block/item may
  ride beside the text. An assignment stating
  offline_fallback_recommended true beside
  four ready roles passed, a combination the
  router never emits. Honest proof still 9/9,
  demo all 12 beats exit 0. Old v0.1.0,
  install.ps1/Docker suitable-machine proof,
  and intro rehearsal stay deferred.

- **Wave 127 numbers/deploy**: binary
  17,681,016 bytes (17.68 MB / 16.86 MiB, sha256
  `758bed52...af7`), 2954 tests listed (2951
  pass in the full run; failures were the
  sandbox UDP-loopback environmental, a
  guardrails timing bound exceeded under shared
  load with that code untouched since wave 88,
  and a member-elapsed-cap timing flake that
  passed isolated), local models 63 entries (23
  stated tier: strong 7, standard 12, weak 4;
  51 latency p50, 52 offer), Rust 292,335 lines
  (crates .rs). Local deploy runs the wave-127
  binary (sha256 verified): assignment 200,
  models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 3.72s.
  External VM sync in the wave-127 delta.
- **Wave 127 batch A quota/key**: used-up
  quota/credits, no-quota-remaining,
  per-day-exceeded, and cap sentences and the
  named-limit (daily/monthly/usage/request/
  free), spend/credit-limit, low-balance,
  overload/capacity, and auth typed codes
  stated no verdict or only the in-stream
  generic 502 beside their exhausted/
  per-minute/spending-limit/overloaded/
  authentication twins, so a 400 envelope
  stopped terminal with no key rotation or
  cooling; bounded code needles, in-stream
  vocabulary arms, and clear-account/
  provider-scope entries now book both
  surfaces alike while named-limit parameter
  complaints stay prose. Credits-have-expired,
  not-enough-credits/balance, low-balance,
  account-is-banned, no-capacity, queue-is-
  full, currently-busy, key/token-is-invalid,
  has-been-revoked, signature-expired,
  unauthorised, lacks/no-permission, and
  network-error sentences and the
  `service_error` code book their canonical
  twins' verdicts. Plural error containers
  (exceptions/failures/problems/issues/faults)
  and numeric `status_text` are read like
  `errors`/`statusText`. Details-entry waits
  read the full field families
  (`available_in`, `retry_after_minutes`,
  `throttle_ms`, `estimated_time`), and
  throttle/available-after/wait-for/reset-in/
  cooldown-for/next-available fields,
  unlocks/reopens/resumes/refreshes-after
  verbs, spaced compound word counts, and the
  trailing-plus unit pace as stated. The
  secret scrub covers spaced credential labels
  beyond api key (private/secret/access/
  subscription/master/signing/auth key,
  verification/recovery code, pass phrase,
  app/shared secret, and kin) in colon and is
  forms. Bare `limit_reached`, too-many-
  tokens, the service_unavailable 502/503
  split, bare capacity-exceeded wording, bare
  revoked/suspended/disabled/expired codes, and
  402 multi-key stay deferred/untouched.
- **Wave 127 batch B load/assignment**: the
  provider-preference gate was the remaining
  catalog replay-pending terminal verdict: an
  only/order slug naming a provider the
  snapshot replay had not registered yet, or
  an ignore covering every standing member,
  answered terminal 400 while the unknown
  model, side-endpoint capability, and unknown
  price/free verdicts answer retryable 503 +
  Retry-After while pending; the preference
  verdict now answers the same retryable 503
  while pending and the terminal 400 returns
  once the replay lands. The models
  listing/retrieve error arm flattened every
  build failure to terminal 500
  `persistence_failed`, including a rates read
  wedged behind the storage lock or saturated
  blocking pool and a dedicated-thread spawn
  failure under load; both now answer
  retryable 503 + Retry-After, a panicking
  build segment answers 500 `internal_error`,
  and a real storage failure keeps the
  `persistence_failed` envelope. Instance
  lock, catalog readiness gate, cold cap, and
  402 multi-key stay deferred/untouched.
- **Wave 127 batch C first-touch**: proof.sh
  counted junk catalog figures as stated (tier
  false/{}/empty and latency fast/-5/true,
  duplicate ids inflating the model count),
  let a fifth invented ready role ride beside
  the exact four, judged only choices[0] so a
  second error choice scored 9/9, skipped a
  BOM-glued SSE error frame and a non-list
  choices frame, and SKIPped the usage step
  with exit 0 when a 200 completion carried no
  `x-vibe-request-id`; counts now require a
  real tier name and a non-negative numeric
  latency, duplicate ids and stated-but-
  invalid figures fail the catalog, assignment
  is exactly boss/code/debug/chat, every
  stated choice must finish clean, one leading
  BOM is stripped before SSE judging in
  proof.sh and demo.sh (malformed demo
  choices/delta/content shapes earn named
  assertions instead of tracebacks), and a
  missing request-id on a served completion
  fails while the admin-unreachable SKIP stays
  honest. install.sh chmodded through a
  symlinked staged binary, rewriting the link
  target's permissions (600 came out 755), and
  its archive download had no size cap; the
  staged binary is copied bounded to a fresh
  file before chmod/test-run/install, the
  archive download is capped at 256 MiB, and
  install.ps1 gains matching archive/checksums
  size refusals plus a staged-leaf and
  unpacked-size check. The env endpoint
  validator stripped a trailing /v1 suffix
  from a host literally named v1, printing
  http:/v1 in every snippet, and the Cursor
  warning missed router.lan/.internal and
  single-label intranet names over HTTPS; only
  a /v1 path segment strips now and
  LAN/reserved names warn. Composed endpoint
  slips (/model, /completions,
  /chat/completion, /v1/v1/models.json,
  /v1beta/models, /v1/openai/chat/completions)
  earned bare 404s while either slip alone
  earned the hint; `endpoint_hint` now undoes
  up to three composed slips in the
  single-slip precedence order, routing stays
  exact, and genuinely unknown paths earn no
  suggestion. The Docker healthcheck mapped
  only the exact :: wildcard to loopback, so
  an expanded unspecified bind timed out
  against a healthy gateway; every all-zero
  group spelling now probes loopback and a
  malformed all-zero spelling does not.
- **Wave 126 numbers/deploy**: binary
  17,657,304 bytes (17.66 MB / 16.84 MiB, sha256
  `5ae497d4...bc0`), 2944 tests listed (2941
  pass in the full run; failures were the
  sandbox UDP-loopback environmental, a
  guardrails timing bound exceeded under shared
  load with that code untouched since wave 88,
  and a demo guard needle batch C updated and
  reran green), local models 62 entries (23
  stated tier: strong 7, standard 12, weak 4;
  51 latency p50, 52 offer), Rust 290,954 lines
  (crates .rs). Local deploy runs the wave-126
  binary (sha256 verified): assignment 200,
  models 200, all roles ready
  `observed_success`; one bounded `daily-free`
  completion answered exact OK in 3.76s.
  External VM sync in the wave-126 delta.
- **Wave 126 batch A quota/key**: bare typed
  codes (quota, allowance, overloaded,
  permission, billing, deadline, timeout and
  kin) booked their verdict in-stream while the
  pre-stream detail twin stopped terminal with
  no key rotation, cooling, or sibling skip;
  bounded code needles now book both surfaces
  alike while the bare words stay prose.
  Per-minute/concurrent/request-rate and
  tier-limit codes, reversed quota sentences,
  is-form balance/suspended, has-expired auth,
  is-busy overload, and the internal-server-
  error/bad-gateway reason phrases now book the
  same fallback verdicts as their canonical
  twins. The missed `info` error container,
  stated waits in `*_ms` body/message fields and
  after delay/wait-time/window-opens verbs, and
  the secret scrub's spaced api-key label and
  Alibaba LTAI prefix are covered. Bare
  `limit_reached`, too-many-tokens, the
  service_unavailable 502/503 split, and 402
  multi-key stay deferred/untouched.
- **Wave 126 batch B load/assignment**: the
  wedged-writer enqueue drop, reported once by
  the first flush after it in words the
  still-computing classifier matched in no arm,
  answered terminal 500 once the writer
  recovered enough to report it, while the same
  wedge answered retryable 503 when the flush
  itself timed out; the classifier now
  recognises the shape, so poll and persistence
  surfaces alike answer retryable 503 +
  Retry-After and the next poll is the retry it
  invites, while a dead writer and a real
  insert failure keep the 500 envelope.
  Instance lock, catalog readiness gate, cold
  cap, and 402 multi-key stay
  deferred/untouched.
- **Wave 126 batch C first-touch**: proof.sh
  judged SSE lines, not events, so an error
  object split across two `data:` lines scored
  a hostile stub a full 9/9 PASS, and demo.sh
  died on the same split frame as a bare
  traceback; both now accumulate SSE events and
  judge the joined payload, with non-JSON data,
  a second `[DONE]`, or data after `[DONE]`
  named errors. The installers carried no
  download timeout, so a stalled mirror hung
  install.sh indefinitely; install.sh bounds by
  total time/stall speed, install.ps1 gains
  matching `-TimeoutSec` bounds, and the Docker
  healthcheck probe is bounded inside Docker's
  own timeout. A 120k-char CLI typo no longer
  builds a quadratic edit-distance table, and
  the doubled `/v1` prefix and `.json` suffix
  spellings earn the did-you-mean 404 hint
  their twins already had.
- **Wave 125 numbers/deploy**: binary
  17,646,200 bytes (17.65 MB / 16.83 MiB, sha256
  `7514aaf8...31e`), 2937 tests listed (2936
  pass, sole failure the sandbox UDP-loopback
  environmental), local models 62 entries (22
  stated tier: strong 7; 50 latency p50, 51
  offer), Rust 290,295 lines (crates .rs). Local
  deploy runs the wave-125 binary (sha256
  verified): assignment 200, models 200, all
  roles ready `observed_success`; one bounded
  `daily-free` completion answered 429
  quota_exceeded in 2.62s (upstream free-token
  allowance reached, no hang). External VM sync
  in the wave-125 delta.
- **Wave 125 batch A quota/key**: camelCase
  and snake_case message, typed-field,
  container, and stated-wait spellings one error
  reader judged and another missed now book the
  same verdict everywhere, so a quota stated
  only under `detailMessage` or inside
  `error_chain` no longer reads as a generic 502
  and a camelCase retry wait floors the
  cooldown; the underscore and rpm/tpm
  spellings of a stated per-model scope win over
  the clear-account and provider readings as
  their spaced twins do, so one model pacing
  window no longer skips siblings, floors the
  key at quota scale, or cools the whole
  provider; bare typed `not_found`,
  `resource_not_found`, and
  `ResourceNotFoundException` fail over as dead
  candidates pre-stream while keeping the
  in-stream 404, and bounded gRPC `CANCELLED`,
  `INTERNAL`, and `UNKNOWN` plus
  `ConflictException` book the transient
  candidate fault without swallowing
  `unknown_model` or `unknown_model_parameter`;
  camelCase scrub labels that could never match
  the lowercased text leaked whole and now
  redact, with the remaining standard key
  prefixes covered. Bare `limit_reached`,
  too-many-tokens, the service_unavailable
  502/503 split, and 402 multi-key stay
  deferred/untouched.
- **Wave 125 batch B load/assignment**: an
  admin store call timed out behind a wedged
  storage lock or saturated blocking pool
  answered terminal 500 `persistence_failed` on
  every mutation surface, while the poll
  surfaces answered the same wedge retryable
  503 + Retry-After; the persistence envelope
  now answers the still-computing verdict
  retryable and the classifier recognises the
  caller-bound timed-out shape, while a real
  storage failure keeps the 500 envelope.
  Regression test
  `admin_store_timeout_retryable_wave125`
  proven pre-fix (500 where 503 was owed).
- **Wave 125 batch C first-touch**: proof.sh
  and demo.sh judged completion content without
  the message role, so a stub echoing the prompt
  as a user-role completion (or Responses
  output, Anthropic message, or stream delta)
  scored a full pass; only assistant text counts
  now. The Docker healthcheck deleted every
  space in the ready body, so a spaced status
  string compacted into the exact ready body;
  whitespace now strips only outside JSON
  strings. The installers' loopback-mirror proxy
  bypass missed the numeric forms curl resolves
  to loopback and zero-padded IPv6; numeric
  hosts are now judged by parsed value. A
  percent-encoded known endpoint earned the 404
  did-you-mean hint on GET but a bare 404 on
  POST; the hint now decodes per segment while
  routing stays exact.
- **Wave 124 numbers/deploy**: binary
  17,636,568 bytes (17.64 MB / 16.82 MiB, sha256
  `8c8c9567...686`), 2927 tests listed (2926
  pass, sole failure the sandbox UDP-loopback
  environmental), local models 62 entries (22
  stated tier: strong 7; 50 latency p50, 51
  offer), Rust 289,244 lines (crates .rs), demo
  12 beats exit 0. Local deploy runs the
  wave-124 binary (sha256 verified): assignment
  200, models 200, all roles ready
  `observed_success`, bounded `daily-free` exact
  OK in 2.48s. External VM sync in the wave-124
  delta.
- **Wave 124 batch A quota/key**: message
  spellings of verdicts whose typed codes
  already booked them stopped terminal on a 400
  envelope so no key rotated, cooled, or skipped
  siblings while the in-stream twin booked the
  verdict (rate-limit sentences, quota
  is-exhausted/resets, billing-is-not-active,
  organization-has-been-restricted,
  card-was-declined, trial-period-has-ended,
  api-key-has-expired, use-a-valid-api-key,
  model-is-warming-up); no-providers-available,
  capacity_limit, upstream-connection-error,
  engine-dead, service-degraded,
  try-again-later, Bedrock
  ProvisionedThroughputExceededException,
  LiteLLM ContentPolicyViolationError, and the
  gRPC UNAVAILABLE/ABORTED typed names stated no
  verdict in any layer; restricted-account
  typed codes and billing/card/trial spellings
  joined the clear-account sibling-skip list;
  the Baidu `error_msg` message field is now
  judged beside its `err_msg`/`errorMsg` twins;
  wait-time/retry-wait/wait-for/block/reset
  seconds, retry-ms, and not-before stated
  waits pace; the `secret_access` label plus
  Tencent AKID, Volcengine AKLT, and Baidu
  ALTAK/bce-v3 key shapes are scrubbed. Bare
  `limit_reached`, too-many-tokens, the
  service_unavailable 502/503 split, and 402
  multi-key stay deferred/untouched.
- **Wave 124 batch B load/assignment**: a
  landed payload error evicted the last good
  payload, turning a warm admin surface cold
  after one transient failure; the last good
  payload is now kept and served stale at the
  wait bound while a rebuild runs.
- **Wave 124 batch C first-touch**: a Docker
  CMD override naming no config (bare serve,
  bare flags, or no arguments) planted no
  default, so the binary served its minimal
  empty config on loopback with the published
  port dead, the healthcheck green, and a
  mounted /data config ignored from any other
  working directory; proof.sh judged assignment
  by some-roles-all-ready, so a single ready
  boss role scored all roles ready and a full
  9/9; and a first serve in a clone left an
  untracked vibe-router.db.lock that neither
  .gitignore nor .dockerignore covered. All
  three closed.
- **Wave 123 numbers/deploy**: binary
  17,624,664 bytes (17.62 MB / 16.81 MiB, sha256
  `6d79ea53...592`), 2923 tests listed (batch C
  full run 2922 pass, sole failure the sandbox
  UDP-loopback environmental), local models 62
  entries (22 stated tier: strong 7; 50 latency
  p50, 51 offer), Rust 288,543 lines (crates
  .rs), demo 12 beats exit 0. Local deploy runs
  the wave-123 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`, bounded `daily-free` exact
  OK in 2.41s. External VM sync in the wave-123
  delta.
- **Wave 123 batch A quota/key**: parity breaks
  where the in-stream vocabulary already booked a
  verdict (`quota_reached`, `*_unavailable`,
  timeout family, billing/payment-limit) stopped
  terminal pre-stream with no key rotation,
  cooldown, or sibling skip; the reverse
  transient verdict stated only in an in-stream
  message booked generic 502 instead of 504/502.
  Remaining standard pacing, quota, account/
  billing, auth, permission, overload, transient,
  and content codes now classify in every layer
  with all spelling twins and clear-account
  sibling-skip twins; problem/failure/wrapped
  envelope containers and kind/result typed
  fields read by every reader; stated-wait and
  secret-scrub gaps closed, including short
  one-time codes stated with a colon. Bare
  `upgrade_required`, bare `limit_exceeded`,
  gRPC FAILED_PRECONDITION, `stream_error`, and
  bare `policy_blocked` stay deferred.
- **Wave 123 batch B load/assignment**: the
  uncached usage reads (recent/export) answered
  their own flush and scan timeouts as terminal
  500 while the gate collision ahead of the scan
  answers retryable 503 for the same wedged
  store; inside the storage flight a
  cap-abandoned wedged scan landed as a Failed
  verdict, so polls inside the armed error
  backoff read a transient wedge as a broken
  store. Flush, scan, flight-cap abandonment,
  and fetch-internal deadline errors now carry
  the typed still-computing verdict (503 +
  Retry-After); real storage failures keep the
  500 persistence envelope.
- **Wave 123 batch C first-touch**: proof.sh
  scored 9/9 against a stub answering a
  terminal/error state beside a plausible
  payload on every surface, demo.sh completed
  all 12 beats the same way, and
  docker-healthcheck.sh judged status only.
  Every surface now refuses the error/terminal
  verdict beside the payload: clean finish/stop
  labels only, completed Responses only,
  successful usage row only, type-exact priced
  zero, exact dashboard title, exact ready
  body. The honest proof still passes 9/9.
- **Wave 122 numbers/deploy**: binary
  17,438,552 bytes (17.44 MB / 16.63 MiB, sha256
  `ed24ae93...0cc`), 2918 tests listed (batch C
  full run 2916 pass, failures the sandbox
  UDP-loopback environmental plus the wave-118
  stub-shape test passing isolated after its stub
  fix; adjusted 2917 pass), local models 62
  entries (22 stated tier: strong 7; 50 latency
  p50, 51 offer; catalog feed shrank from 64
  since wave 121), Rust 283,645 lines (crates
  .rs), demo 12 beats exit 0. Local deploy runs
  the wave-122 binary (sha256 verified):
  assignment 200, models 200, all roles ready
  `observed_success`, bounded `daily-free` exact
  OK in 1.19s. External VM sync in the wave-122
  delta.
- **Wave 122 batch A quota/key**: standard typed
  codes the in-stream vocabulary already booked
  (bare `throttle`, overloaded, capacity
  unavailable, timeout family, `out_of_quota`)
  stated no verdict pre-stream, so the walk
  stopped terminal and no key rotated or cooled;
  the reverse `timed_out` booked 504 pre-stream
  and generic 502 in-stream. Remaining standard
  concurrency/minute-limit, free/trial-limit,
  spend-limit/budget/funds/no-credits,
  queue-overflow/cold-start, invalid-key/auth,
  location/IP/access/verification, and
  connection/certificate/DNS/network transient
  codes, plus harmful/flagged content codes, now
  classify in every layer with all spelling twins
  and clear-account sibling-skip twins.
  `error_response`/`inner_exception`/
  `gateway_error`/`downstream_error` containers,
  err-type/upstream-status typed fields, and
  detail/display/user/developer message fields
  read by every error reader; try-again/wait-time
  and limit/window-reset stated waits; Stripe
  `pk_live_`/`pk_test_` and pass-phrase/
  consumer-key/auth-code/license-key labels
  scrubbed. Bare `upgrade_required`, bare
  `limit_exceeded`, HTTP-name candidate codes,
  and `stream_error` stay deferred; 402
  multi-key untouched.
- **Wave 122 batch B load/assignment**: a
  stored-provider list permit holder wedged past
  the bounded wait landed the `/api/providers`
  flight as terminal 500 `persistence_failed`, so
  the waiting poll read a transient scan
  collision as a broken store while the cold poll
  ahead answered retryable 503. The gated list
  now carries a typed still-computing verdict
  across permit-busy, caller timeout, and the
  in-task lock-wait deadline, answering retryable
  503 + Retry-After; real storage failures keep
  the 500 persistence envelope.
- **Wave 122 batch C first-touch**: proof.sh
  judged only HTTP 200 plus non-blank text, so a
  stub answering an error envelope beside
  content, a failed Responses status, an
  Anthropic `type:error` body, numeric content,
  or a health body stating an error scored a
  full PASS; health now requires the stated ok
  body, every surface refuses an error envelope,
  content/text must be strings, and catalog
  entries must all carry real ids. Config and
  CLI value echoes carried control characters raw
  into the startup log; config errors sanitise
  at construction and id-like fields refuse
  control/bidi characters. Both installers'
  mapped-loopback proxy bypass missed the
  zero-padded mapped-unspecified and mapped 0.x
  spellings (ps1 static parity). demo.sh printed
  completion content without asserting it; every
  completion beat now asserts the serving mock's
  stated text.
- **Wave 121 numbers/deploy**: binary
  17,395,608 bytes (17.40 MB / 16.59 MiB, sha256
  `6e85c6df...733`), 2914 tests listed (batch C
  full run 2912 pass, failures the sandbox
  UDP-loopback environmental plus one timing flake
  passing isolated; adjusted 2913 pass), local
  models 64 entries (24 stated tier: strong 8,
  standard 12, weak 4; 52 latency p50, 53 offer),
  Rust 282,073 lines (crates .rs), demo 12 beats
  exit 0. Local deploy runs the wave-121 binary
  (sha256 verified): assignment 200, models 200,
  all roles ready `observed_success`, bounded
  `daily-free` exact OK in 2.71s. External VM sync
  in the wave-121 delta.
- **Wave 121 batch A quota/key**: a typed candidate
  numeric code beside a quota/auth verdict no
  longer governs the generating walk, count_tokens,
  or transport key accounting; the wording verdict
  books 429/401 and rotates/marks the tried key as
  the in-stream twin does, clear-account keeps
  mark-without-rotation. Standard missing-scope,
  operation-not-allowed, consumer-suspended,
  gateway/tls/ssl-error, queue/concurrent-limit,
  token-balance, expired-card, authorization/login/
  key-revoked, geo-restricted, model-forbidden,
  timeout, capacity and connection-failure codes;
  suffixed dead-model/overflow/content codes;
  Responses `response.error` and gateway
  `upstream_error`/`provider_error` containers,
  string containers, exception-type fields and the
  OData message object across every error reader;
  cooldown-until/retry-after-at stated waits;
  wider secret scrub prefixes.
- **Wave 121 batch B load/assignment**: cold
  totals/costs/daily polls bounded at the settled
  4s cold bound with retryable 503 + Retry-After
  instead of hanging the 10s storage bound into a
  terminal 500 for a scan still computing behind a
  wedged lock; usage recent/export scan-gate busy
  is the same retryable verdict; real storage
  failures keep the 500 persistence envelope.
- **Wave 121 batch C first-touch**: clap error
  rendering no longer echoes control-carrying argv
  raw (fake-line/terminal-escape injection), config
  path echoes sanitized alike; did-you-mean is
  unique-closest only and case-slip short flags
  earn a tip; proof.sh loopback proxy bypass
  covers every loopback spelling and whitespace-
  only answers no longer score PASS; installers
  judge mapped-loopback mirrors and repeated `././`
  checksum entries; 405 body names GET or HEAD.
- **Wave 120 numbers/deploy**: binary
  17,356,856 bytes (17.36 MB / 16.55 MiB, sha256
  `4795fa44...5ae`), 2906 tests listed (batch C
  full run 2905 pass, sole failure the sandbox
  UDP-loopback environmental), local models 64
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 52 latency p50, 53 offer), Rust 280,281
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-120 binary (sha256 verified,
  wave-119 kept bak-pre-wave120): assignment 200,
  models 200, all roles ready `observed_success`,
  bounded `daily-free` exact OK in 2.78s. External
  VM sync in the wave-120 delta.
- **Wave 120 batch A quota/key**: clearly-correct
  deferred verdicts (typed capacity_exceeded
  overload, bandwidth/connection-limit pacing,
  plan-required account state, typed
  model_deprecated/sunset/end-of-life and
  repository-not-found dead-candidate codes);
  quota/billing verdicts on client/candidate
  envelopes book 429/402 pre-stream as the
  in-stream twin does and rotate/mark the tried
  key, clear-account wording keeps
  mark-without-rotation; standard service-quota/
  free-quota, content-filtered and Gemini
  finishReason content, insufficient-access,
  not-authed/OAuth-exception, too-many-connections
  and model-loading codes; HubSpot category and
  Stripe decline_code envelope fields across every
  error reader; day-unit and estimated-time/
  available/next-retry stated waits; wider secret
  scrub prefixes.
- **Wave 120 batch B load/assignment**: cold admin
  payload polls bounded at the settled 4s cold
  bound with retryable 503 + Retry-After instead
  of hanging short of the 60s cap then panicking
  into a 500; price-ceiling unknown-price and
  daily-budget unknown-free verdicts retryable 503
  while catalog replay pending instead of terminal
  403/429 (stated verdicts stay terminal);
  deploy-script cmdline reads bounded.
- **Wave 120 batch C first-touch**: unknown-path
  404 no longer advertises axum's method-router
  Allow on an unregistered verb; one-slip endpoint
  typos earn did-you-mean; install.sh names every
  required tool before any download; both
  installers read the combined `*./name` checksum
  spelling; install.ps1 refuses a file:// mirror
  by name; proof/demo merge uppercase NO_PROXY;
  proof.sh refuses a control-carrying API key at
  setup.
- **Wave 119 numbers/deploy**: binary
  17,311,992 bytes (17.31 MB / 16.51 MiB, sha256
  `c7cbc85e...468`), 2898 tests listed (batch C
  full run 2896 pass, sole failures the sandbox
  UDP-loopback environmental and a resolver flake
  passing isolated, so 2897 pass adjusted), local
  models 64 entries (24 stated tier: strong 8,
  standard 12, weak 4; 52 latency p50, 53 offer),
  Rust 278,666 lines (crates .rs), demo 12 beats
  exit 0. Local deploy runs the wave-119 binary
  (sha256 verified, wave-118 kept bak-pre-wave119):
  assignment 200, models 200, all roles ready
  `observed_success`, bounded `daily-free` exact
  OK in 2.36s. External VM sync in the wave-119
  delta.
- **Wave 119 batch A quota/key**: standard typed
  verdict codes (DashScope bare throttling and
  allocation quota, Moonshot
  exceeded_current_quota_error with clear-account
  and provider scope, DashScope arrearage billing
  with clear-account sibling scope, OpenAI
  project_archived, Google
  api_key_http_referrer/android_app/ios_app_blocked
  restriction reasons plus service_disabled and
  api_not_enabled project state, gated repo/model
  permission, out-of-capacity overload, Bedrock
  model_stream_error, unknown_error and Cloudflare
  origin transient verdicts, connection
  reset/refused/closed transport shapes with Node
  errno spellings, timed-out spelling with pool and
  write timeouts as 504, DashScope
  data_inspection_failed content plus Gemini SPII
  and image-recitation block reasons) across core
  needle lists, clear/provider scope, config
  pacing, in-stream, transport key marks, terminal
  rank, and count_tokens; capitalised Tencent and
  Alibaba `Response.Error.Code`/`Message` envelope
  across every error reader; hour-unit stated-wait
  fields beside the minute twins and
  check-again/try-back/hold-on wait verbs; secret
  scrub for further key prefixes (ElevenLabs and
  Cartesia `sk_`, Linear, Notion, Figma, Docker,
  Grafana, Sentry, Postman, Tavily, Atlassian).
- **Wave 119 batch B load/assignment**: cold
  assignment/models polls (no landed payload to
  answer stale, exactly the window after a watchdog
  recovery restart) bounded at 4s with retryable
  503 and Retry-After instead of hanging for the
  whole flight compute short of the 60s cap; the
  flight keeps owning the compute and lands it for
  the next poll, warm polls still answer stale at
  the 500ms wait bound. Side-endpoint capability
  gate answers retryable 503 while catalog replay
  is pending instead of terminal 404 for a
  candidate whose capability only the catalog
  states, and admin rate create for a
  not-yet-registered catalog model answers
  retryable 503 while pending instead of terminal
  400, with permanent validation verdicts staying
  400. Honest terminal verdicts return unchanged
  once the replay lands.
- **Wave 119 batch C first-touch**: 405 bodies
  name the allowed method(s) on every surface
  instead of leaving the remedy in the Allow
  header alone; CLI typos earn a did-you-mean tip
  computed from clap's error context and command
  tree with a hand-rolled edit distance, no new
  dependency; install.ps1 PATH note resolves
  junction and symlink targets before comparing;
  installers refuse arguments by name with
  `--help` printing usage instead of silently
  ignoring them and downloading; the startup
  banner title centres over the final box width.
- **Wave 118 numbers/deploy**: binary
  17,273,720 bytes (17.27 MB / 16.47 MiB, sha256
  `5fb125a3...e4e`), 2887 tests listed (batch C
  full run 2885 pass, sole failures the sandbox
  UDP-loopback environmental and a guardrails
  timing flake passing isolated, so 2886 pass
  adjusted), local models 64 entries (24 stated
  tier: strong 8, standard 12, weak 4; 52 latency
  p50, 53 offer), Rust 277,072 lines (crates .rs),
  demo 12 beats exit 0. Local deploy runs the
  wave-118 binary (sha256 verified, wave-117 kept
  bak-pre-wave118): assignment 200, models 200,
  all roles ready `observed_success`, bounded
  `daily-free` exact OK in 2.47s. External VM sync
  in the wave-118 delta.
- **Wave 118 batch A quota/key**: standard typed
  verdict codes (Azure request/parallel/inflight
  limit pacing, hourly/weekly allowance quota,
  session-expired auth, Google
  api_key_service_blocked plus model-access, IP,
  region, country, and location permission,
  restricted/terminated account, declined/expired
  payment method, missing/required subscription
  or billing, expired credits/balance and exceeded
  cost/usage/spend/budget caps with clear-account
  sibling scope, maintenance/down and no-endpoints
  overload, provider/model transient errors,
  moderation/flagged-input content) across core
  needle lists, clear/provider scope, config
  pacing, in-stream, transport key marks, terminal
  rank, and count_tokens; SOAP faultcode and
  further container/field parity across every
  error reader; stated waits in unit-carrying
  range, stacked-softener, next-attempt/resend/
  reset, and minute-field forms plus no-x windowed
  and hour-window ratelimit headers; secret scrub
  for further key prefixes, Twilio SK keys, and
  subscription-key/auth-key/api-token query
  credentials.
- **Wave 118 batch B load/assignment**: unknown
  names while catalog replay is pending answer
  retryable 503 with Retry-After on the remaining
  surfaces instead of terminal verdicts (suffixed
  model names like `daily-free:nitro`, chained
  suffixes, and suffixed `models[]` fallback
  entries were terminal 404/400 on every inference
  surface while the same name unsuffixed answered
  503; admin combo create with a not-yet-registered
  catalog member and alias create targeting
  `daily-free` were terminal 400; deleting a
  not-yet-registered catalog provider/combo/alias
  was a terminal no-such 404 for an entity landing
  moments later as managed 409). Honest terminal
  verdicts return unchanged once the replay lands;
  permanent validation verdicts stay 400 even while
  pending.
- **Wave 118 batch C first-touch**: the installer
  PATH note no longer falsely says the install dir
  is not on PATH for equivalent spellings (doubled
  slash or interior `/.` in the install dir, `..`
  segment, symlink, or relative/empty PATH entry;
  physical-directory comparison in install.sh,
  full-path comparison in install.ps1), a mirror
  checksums.txt saved with a UTF-8 BOM or a
  `.\archive` filename installs instead of reading
  as malformed/no entry (leading-space lines too in
  install.ps1), proof.sh sanitises the health/ready
  body it prints (a newline injected fake PASS
  lines, the wave-117 twin it missed), an
  IPv6-loopback (`[::1]`) proof base or installer
  mirror bypasses the environment proxy instead of
  failing every step / blaming unpublished assets,
  install.ps1 redacts a userinfo password carrying
  an `@` in full, and the 404 hint names the real
  endpoint for `/livez`, `/live`, `/ready`,
  `/v1/health`, a `/v2` version slip, a
  provider-name base-URL prefix
  (`/openai/v1/models`), and the bare `/api/usage`
  root.
- **Wave 117 numbers/deploy**: binary
  17,221,176 bytes (17.22 MB / 16.42 MiB, sha256
  `6c2b2314...779`), 2881 tests listed (batch C
  full run plus CLI rerun 2880 pass, sole failure
  the sandbox UDP-loopback environmental), local
  models 64 entries (24 stated tier: strong 8,
  standard 12, weak 4; 52 latency p50, 53 offer),
  Rust 275,065 lines (crates .rs), demo 12 beats
  exit 0. Local deploy runs the wave-117 binary
  (sha256 verified, wave-116 kept bak-pre-wave117):
  assignment 200, models 200, all roles ready
  `observed_success`, bounded `daily-free` exact
  OK in 2.58s. External VM sync in the wave-117
  delta.
- **Wave 117 batch A quota/key**: standard typed
  verdict codes (tpm/rpm per-minute pacing,
  invalid_x_api_key/invalid_grant auth,
  model_not_allowed/insufficient_privileges
  permission, billing-hard-limit/no-active-
  subscription account with clear-account sibling
  scope, OpenRouter key-limit quota at model scope
  so sibling keys keep their own limit,
  engine_not_found dead model) and typed transient
  upstream codes (server/api/internal/upstream
  error as 502, deadline/timeout as 504) booking
  the candidate fault on generic envelopes instead
  of a terminal client error, across pre-stream,
  in-stream, transport key marks, terminal rank,
  and count_tokens; Apigee faultstring and further
  container/field parity across every error reader;
  stated waits in range, half/quarter,
  spelled-count, and retrying-after forms; secret
  scrub for query-form compound credentials,
  further key prefixes, webhook paths, and
  Telegram bot tokens.
- **Wave 117 batch B load/assignment**: catalog
  snapshot late save/delete can no longer clobber a
  fresher snapshot (a save/delete stalled inside its
  SQLite execute past the caller bound landed after
  the catalog loop moved on: the older save overwrote
  the newer row and the late delete erased it, so a
  restart replayed delisted providers or started
  empty; supersede guard like the wave-113 evidence
  seed, equal stamp still lands), and filtered/
  paginated `/v1/models` polls serialize the landed
  entries by reference instead of deep-cloning the
  whole listing on a tokio worker per poll
  (`?limit=1` cloned every entry to answer one;
  wire bytes unchanged).
- **Wave 117 batch C first-touch**: installer
  destination that already exists as a directory
  refused by name before download (the rename/copy
  landed the binary inside it, printed "Installed:",
  and died on the version test-run); PATH entries
  spelled with a trailing separator or `/.` no
  longer make the installers falsely say the install
  dir is not on PATH; a non-hex mirror checksum
  digest is a named malformed-entry refusal instead
  of being echoed (escape sequences included) in
  the mismatch message; install.ps1 keeps a
  drive-root install dir spelled `C:\.` rooted
  instead of turning it drive-relative; proof.sh
  sanitises server-derived error codes, assignment
  model names, headers, and content before printing
  (a newline injected fake PASS lines); the admin
  401 hint and the example config now name the
  `x-api-key` spelling the admin surface accepts.
  Dashboard rechecked at a true 390x844 viewport,
  English and Persian, all tabs: zero page-level
  horizontal overflow.
- **Wave 116 numbers/deploy**: binary
  17,190,232 bytes (17.19 MB / 16.39 MiB, sha256
  `de6db3ff...36d`), 2875 tests listed (batch C
  full run 2874 pass, sole failure the sandbox
  UDP-loopback environmental), local models 64
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 52 latency p50, 53 offer), Rust 273,541
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-116 binary (sha256 verified,
  wave-115 kept bak-pre-wave116): assignment 200,
  models 200, all roles ready `observed_success`.
  Honest: bounded `daily-free` exact OK not
  obtained, free chain exhausted upstream (429
  quota). External VM sync in the wave-116 delta.
- **Wave 116 batch A quota/key**: standard typed
  verdict codes (throttling/concurrency pacing,
  login/missing-credentials/revoked-key auth,
  permission, gateway-overloaded/no-capacity
  overload, account-expired/trial-exhausted/
  payment-method account with clear-account sibling
  scope, free-tier-exhausted quota, dead-model,
  overflow, content) and container/field parity
  across every error reader, stated waits in
  softened/negated/field/ISO-8601/protobuf forms,
  secret scrub shapes, terminal rank judging the
  stated wording verdict, count_tokens 409/422
  parity.
- **Wave 116 batch C first-touch**: all-numeric dotted
  hosts judged as URL IPv4 spellings in installer and
  proof base URLs (`999.1.1.1`, `1.2.3.4.5`, `08.1.1.1`,
  `256.1`, `1.2.65536`, `4294967296` refused by name
  before download/request instead of reaching curl and
  blaming unpublished assets or status=000; shorthand,
  octal, and trailing-dot spellings still reach
  download/proof, install.ps1 parity) and semver-valid
  hyphen-ending prerelease/build identifiers
  (`1.0.0-alpha-`, `1.0.0--`, `1.0.0+-`) accepted by
  install.sh as install.ps1 already did (empty
  prerelease `1.0.0-` stays refused).
- **Wave 116 batch B load/assignment**: payload
  flight panic verdict answers the standing stale
  payload instead of panicking the herd into a 500
  (only a cold herd re-panics); models retrieve
  unknown id answers retryable 503 + Retry-After
  while catalog replay is pending, as resolution
  already did, instead of terminal 404. Deploy
  scripts: canonical pid judgement (pid 0 and
  leading-zero pids no longer read as already
  running or kill unverified), wedged `ss` reads
  port-held instead of spawning beside the holder,
  supervisor quick-death counted once per spawn
  (backoff no longer stacks on itself) and pre-bind
  alive clock reset on respawn, watchdog test-clock
  knob sanitized like the other knobs.
- **Wave 115 numbers/deploy**: binary
  17,144,984 bytes (17.14 MB / 16.35 MiB, sha256
  `bd109d97...2222`), 2868 tests listed (batch C
  full run 2867 pass, sole failure the sandbox
  UDP-loopback environmental), local models 64
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 52 latency p50, 53 offer), Rust 271,907
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-115 binary (sha256 verified,
  wave-114 kept bak-pre-wave115): assignment 200,
  models 200, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.43 s.
  External VM sync in the wave-115 delta.
- **Wave 115 batch C first-touch**: strict
  bracket-IPv6 grammar in installer and proof base
  URLs (short, nine-group, five-hex-digit,
  doubled-compression, lone-colon and garbage
  IPv4-tail literals refused by name before
  download/request; install.ps1 TryParse parity)
  and leading-zero numeric prerelease versions
  refused by name (build-metadata leading zeros
  stay valid).
- **Wave 115 batch B load/assignment**: bounded
  stale assignment/models under saturation (landed
  payload always retained as the stale answer with
  fresh-ok generation judgement, 500 ms
  assignment/models flight wait bound, credential
  prefetch 250 ms grace after evidence, known
  verdicts judge inline past deadline), daily-free
  unknown-model retryable 503 while catalog replay
  is pending instead of terminal 404, daily scan
  deadline from fetch start, usage export render
  judges the caller deadline, catalog URL
  prevalidation 60 s total deadline fail-closed.
- **Wave 115 batch A quota/key**: deferred
  unambiguous verdict codes and in-stream
  vocabulary parity (`slow_down`/throttle/
  concurrency pacing, `server_busy`/
  `insufficient_capacity`/`model_unavailable`
  overload, subscription/trial/plan expired and
  budget/spending-limit account verdicts with
  clear-account sibling scope,
  `usage_exceeded`/`allowance_exceeded` quota,
  `safety_violation` content, wrong/revoked/
  disabled key auth, `insufficient_scope`
  permission, not-deployed/disabled/retired dead
  model, context/message too-long overflow);
  in-stream arms judge the shared wording helpers
  instead of a narrower substring list.
- **Wave 114 numbers/deploy**: binary
  17,090,424 bytes (17.09 MB / 16.30 MiB, sha256
  `ceea0995...8c0c`), 2859 tests listed (batch C
  full run 2858 pass, sole failure the sandbox
  UDP-loopback environmental), local models 64
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 52 latency p50, 53 offer), Rust 269,780
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-114 binary (sha256 verified,
  wave-113 kept bak-pre-wave114): assignment 200
  in 5 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.48 s.
  External VM sync in the wave-114 delta.
- **Wave 114 batch C first-touch**: installer
  mirror base URL authority (bad/oversized/+
  port, port 0, empty or garbage host, unbalanced
  or doubled bracket, `file://host`) refused by
  name pre-download in install.sh and install.ps1
  instead of curl verbatim blaming unpublished
  assets; proof.sh host twin refused at setup.
- **Wave 114 batch B load/assignment**: payload
  flight waiter never accepts the pre-generation
  payload it arrived behind by re-waiting the
  landed-but-not-cleared flight. Deploy scripts:
  lock-path directory no longer silences watchdog
  or supervisor forever; supervisor never spawns
  a second router beside a live pre-bind own pid.
- **Wave 114 batch A quota/key**: standard typed
  verdict codes the needle lists never learned
  (bare `rate-limit`/`throttling_error` pacing,
  `authorization_error` and OAuth
  `invalid_token`/`token_expired` auth,
  `insufficient_permissions` permission, bare
  organisation/workspace/project/user blocked
  forms and depleted credits/quota/allowance
  account verdicts, `model_not_supported`,
  `prompt_too_long`, `content_moderation`)
  judged in every layer; typed allowance
  verdicts book 429 in-stream.
- **Wave 113 numbers/deploy**: binary
  17,038,456 bytes (17.04 MB / 16.25 MiB, sha256
  `96086c80...95dc`), 2855 tests listed (batch C
  full run 2853 pass, failures the sandbox
  UDP-loopback environmental plus 1 timing flake
  passing isolated), local models 64
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 52 latency p50, 53 offer), Rust 268,958
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-113 binary (sha256 verified,
  wave-112 kept bak-pre-wave113): assignment 200
  in 8 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.67 s.
  External VM sync in the wave-113 delta.
- **Wave 113 batch C first-touch**: Docker
  entrypoint and healthcheck accept the
  `--port +NNNNN` spelling the binary serves;
  proof.sh refuses userinfo in `VIBE_ROUTER_URL`
  by name at setup; one leading UTF-8 BOM is
  ignored on every JSON ingress surface and on
  MCP stdin lines, double BOM stays an error.
- **Wave 113 batch B load/assignment**: final
  shutdown snapshot bounds its flush and lock
  waits at the snapshot deadline; an evidence
  seed save that lands late never overwrites a
  fresher standing row. Deploy scripts: FIFO
  lock/log/pid targets no longer wedge watchdog
  or supervisor.
- **Wave 113 batch A quota/key**: squashed
  camelCase typed twins of the quota/auth/
  billing/rate/overload/permission/dead-model/
  overflow/content codes judged in every layer;
  candidate-scoped 406/407/414/417/431 fail
  over instead of stopping the chain, 425 Too
  Early cools transiently so a stated wait
  floors it, and wording verdicts on those
  envelopes rotate/pace/retire keys.
- **Wave 112 numbers/deploy**: binary
  17,024,504 bytes (17.02 MB / 16.24 MiB, sha256
  `78c59765...47ce`), 2849 tests listed (batch C
  full run 2847 pass, failures the sandbox
  UDP-loopback environmental plus 1 timing flake
  passing isolated), local models 62
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust 267,892
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-112 binary (sha256 verified,
  wave-111 kept bak-pre-wave112): assignment 200
  in 5 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.48 s.
  External VM sync in the wave-112 delta.
- **Wave 112 batch C first-touch**: Docker
  healthcheck follows TOML-escaped and multiline
  host/key/table spellings, multiline content
  consumed and never parsed as keys; script
  refusals never echo control-carrying operator
  values (proof/demo/installer/healthcheck, ps1
  parity); entrypoint recognises the relative
  default-config spelling from the working
  directory and refuses to plant for
  trailing-slash spellings the binary cannot open.
- **Wave 112 batch B load/assignment**: deadline
  at fetch start for flight-owned backend scans
  and the readiness ping, so no obsolete scan
  runs past the flight cap holding the connection
  mutex; costs pair shares one deadline; a DNS
  lookup queued past its deadline never runs
  holding the gate permit; a superseded
  measured-stats feed skips instead of
  overwriting newer stats.
- **Wave 112 batch A quota/key**: dotted slug
  twins of the quota/auth/billing/rate/overload/
  permission/dead-model/overflow/content codes
  across core needle lists, config scope/billing
  lists, and in-stream vocabulary
  canonicalization; per-model dotted scope still
  wins; a dot parameter suffix is a client
  parameter error.
- **Wave 111 numbers/deploy**: binary
  16,993,144 bytes (16.99 MB / 16.21 MiB, sha256
  `01cb6293...3e9a`), 2843 tests listed (batch C
  full run 2839 pass, failures the sandbox
  UDP-loopback environmental plus 3 timing flakes
  each passing isolated), local models 62
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust 266,842
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-111 binary (sha256 verified,
  wave-110 kept bak-pre-wave111): assignment 200
  in 5 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.34 s.
  External VM sync in the wave-111 delta.
- **Wave 111 batch C first-touch**: `--endpoint`
  port 0 refused by name (env snippets and
  live/admin commands, parity with config/serve/
  proof); installers refuse control-carrying
  install dir and mirror base URL pre-download;
  duplicate `checksums.txt` entries refused by
  name in both installers (fail-closed kept);
  `INSTALL_DIR=.` no longer false PATH note; bare
  `v` version refused under its own spelling.
- **Wave 111 batch B load/storage**: deadline at
  enqueue for uncached usage scans and the gated
  provider list, so no obsolete scan runs past
  its caller bound holding the scan/list permit
  and the SQLite lock; lock wait bounded in the
  storage `*_by` forms; totals/daily flight-cap
  deadline; health cold bound governs its gated
  list permit.
- **Wave 111 batch A quota/key**: a second fault
  beside a content verdict books its own verdict
  on every envelope (in-stream typed/message,
  pre-stream effective status, config builtin,
  transport rotation, stream-pump key marks);
  account/quota wording beside a dead model keeps
  the provider verdict on 400/409/422; hyphenated
  slug twins of the quota/auth/billing/rate/
  overload/permission/dead-model/overflow codes
  classify; a hyphen parameter suffix is a client
  parameter error, not the verdict it prefixes.
- **Wave 110 numbers/deploy**: binary
  16,972,248 bytes (16.97 MB / 16.18 MiB, sha256
  `d3bc0d45...5958`), 2836 tests listed (batch C
  full run 2835 pass, sole failure the sandbox
  UDP-loopback environmental), local models 62
  entries (24 stated tier: strong 8, standard 12,
  weak 4; 51 latency p50, 52 offer), Rust 265,828
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-110 binary (sha256 verified,
  wave-109 kept bak-pre-wave110): assignment 200
  in 6 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.42 s.
  External VM sync in the wave-110 delta.
- **Wave 110 batch C first-touch**: `--endpoint`
  path prefix ending in `/v1` stripped exactly
  once (env/admin/live) instead of two or three
  times losing the reverse-proxy prefix; 404 hint
  for percent-encoded and dot-segment spellings;
  proof.sh refuses whitespace/control model before
  any request; installers expand `~/` install dir,
  strip trailing separator, absolutize relative
  dir, install.sh accepts capital `V` version.
- **Wave 110 batch B load/assignment**: admin CRUD
  bounded behind a saturated blocking pool (caller
  bound plus enqueue deadline), so no late
  unpublished write lands after a disconnected
  caller and `admin_mutations`/hot-reload cannot
  park forever behind wedged scans/DNS.
- **Wave 110 batch A quota/key**: dead-model /
  context-overflow verdict alone on
  401/402/403/429/5xx envelopes books the
  candidate verdict (no key rotation/retirement/
  pacing, no provider billing cooldown, no
  same-candidate retry, count_tokens records it);
  usage/daily/monthly limit quota phrasings;
  uppercase and semicolon-less HTML entity exact
  scrub.
- **Wave 109 numbers/deploy**: binary
  16,914,776 bytes (16.91 MB / 16.13 MiB, sha256
  `120864ba...0fcf`), 2829 tests listed (batch C
  full run 2827 pass, sole real failure the
  sandbox UDP-loopback environmental, one timing
  flake isolated-pass), local models 60 entries
  (23 stated tier: strong 7, standard 12, weak 4;
  49 latency p50, 50 offer), Rust 264,774 lines
  (crates .rs), demo 12 beats exit 0. Local deploy
  runs the wave-109 binary (sha256 verified,
  wave-108 kept bak-pre-wave109): assignment 200
  in 7 ms, all roles ready `observed_success`.
  Bounded `daily-free` honestly 429 quota in
  2.73 s (free candidates exhausted/cooling, fast
  bounded, no hang). External VM sync in the
  wave-109 delta.
- **Wave 108 batch D numbers/deploy**: binary
  16,900,888 bytes (16.90 MB / 16.12 MiB, sha256
  `fe26a8e6...1f3f`), 2818 tests listed (full run
  2817 pass, sole failure the sandbox UDP-loopback
  environmental), local models 60 entries (23
  stated tier: strong 7, standard 12, weak 4; 49
  latency p50, 50 offer), Rust 263,829 lines
  (crates .rs), demo 12 beats exit 0. Local deploy
  runs the wave-108 binary (sha256 verified,
  wave-107 kept bak-pre-wave108): assignment 200
  in 5 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.49 s.
  External VM sync in the wave-108 delta.
- **Wave 108 batch C first-touch**: `config
  validate` bind-host DNS bounded like serve
  (10 s, named remedy) instead of an unbounded
  synchronous lookup; invalid `RUST_LOG` warns and
  names the fallback instead of silently using
  info; proof.sh refuses a garbage base URL by
  name before any request; Docker healthcheck
  reads glued TOML comments; installers refuse
  an install-dir that is a file before download;
  404 hints cover missing-`/api` spellings.
- **Wave 108 batch B load/assignment**: catalog
  snapshot save/load/delete no longer queue a
  detached write behind a wedged storage lock and
  land it late over a newer snapshot (lock wait
  bounded inside the task); portable snapshot
  ticks single-flight instead of piling up behind
  a wedged backup; admin-guard and webhook DNS
  ride the shared bounded resolver gate; deploy
  watchdog/supervisor `bounded()` now kills after
  TERM (`timeout -k 2`) so a TERM-ignoring client
  cannot hold the flock forever.
- **Wave 108 batch A quota/key**: `error`-array,
  double-nested `error.error`, GraphQL
  `extensions.code` and top-level error-array
  envelopes judged everywhere; `http_code`/
  `httpCode`/`err_code`, reason-phrase status
  strings and JS-style `name` typed verdicts;
  Google invalid/missing-key, DeepSeek/OpenRouter/
  Bedrock invalid-model, xAI/OpenRouter credit
  wording and squashed camelCase typed tokens
  classified with sibling skip; signed-URL, SAS,
  credential-id and `AQ.` credential scrub plus
  encoded exact-secret spellings; camelCase and
  available-at stated waits, colon TimeSpan and
  compound durations, window-suffixed rate
  headers; a 2xx `error: [...]`/`errors` verdict
  beside a usable choice now fails over and marks
  the tried key instead of booking cached success.

- **Wave 107 batch D numbers/deploy**: binary
  16,853,176 bytes (16.85 MB / 16.07 MiB, sha256
  `dc490368...56b2`), 2803 tests listed (full run:
  sole failing target providers, the sandbox
  UDP-loopback environmental), local models 60
  entries (23 stated tier: strong 7, standard 12,
  weak 4; 49 latency p50, 50 offer), Rust 261,991
  lines (crates .rs), demo 12 beats exit 0. Local
  deploy runs the wave-107 binary (sha256 verified,
  wave-106 kept bak-pre-wave107): assignment 200
  in 4 ms, all roles ready `observed_success`.
  Bounded `daily-free` exact `OK` in 2.17 s.
  External VM sync in the wave-107 delta.
- **Wave 107 batch C first-touch**: install.sh
  refuses below-floor macOS (needs 15+) by name
  before any download, like below-floor Linux;
  older macOS previously downloaded first and the
  failure blamed unpublished release assets.
- **Wave 107 batch B load/assignment**: evidence
  snapshot save/load skip a contended storage lock
  instead of queueing 10 s behind it and landing a
  late upsert (the 2026-12-25 10:15 Tehran
  assignment timeout root); readiness flight and
  secret-verdict refresh claim capped at 60 s with
  abandoned bounds; storage `flush()` bounded at
  the layer and the periodic portable snapshot
  time-boxed. Deploy watchdog/supervisor
  `systemctl`/`ss` calls bounded so wedged dbus
  cannot hang the watchdog holding its flock.
- **Wave 107 batch A quota/key**: `errors`-object
  and `detail`-array envelope containers and
  `status_code`/`http_status`/float typed codes
  judged everywhere; Anthropic credit-balance and
  OpenAI current-quota wording, has-been
  suspended/disabled and expired-key wording
  classified with sibling skip; stream-pump
  408/5xx auth/rate verdicts mark the serving
  key; a typed code merely restating the envelope
  no longer masks the wording verdict; quoted,
  ya29, PEM and access-key-id credential scrub
  plus encoded exact-secret spellings;
  `retry-after-ms` epoch/duration waits;
  percent-encoded endpoint derivation and
  empty-query twin identity.

- **Wave 106 batch D numbers/deploy**: binary
  16,781,784 bytes (16.78 MB / 16.00 MiB, sha256
  `93d6e281...f2e6`), 2789 tests listed (full run:
  providers sole failure the sandbox UDP-loopback
  environmental; server e2e target failed under VM
  load in the full run and passed isolated 364/364),
  local models 60 entries (23 stated tier: strong 7,
  standard 12, weak 4; 49 latency p50, 50 offer),
  Rust 260,328 lines (crates .rs), demo 12 beats
  exit 0 on the final binary. Local deploy runs the
  wave-106 binary (sha256 verified, wave-105 kept
  bak-pre-wave106): assignment 200, tier/ready/
  `observed_success` on all roles. Bounded
  `daily-free` answered exact `OK` in 2.15 s.
  External VM sync recorded in the wave-106 delta.
- **Wave 106 batch C first-touch**: honest no-bug
  sweep, no commit. Startup/config/CLI errors,
  HTTP envelopes, demo/proof, installers, Docker
  healthcheck simulation, dashboard 390x844 en/fa
  and README fences all probed; everything already
  names file/field/remedy or labels itself honestly.
- **Wave 106 batch B load/assignment**: usage-record
  enqueue bounded at 5 s behind a wedged writer (row
  drops through the loud accounting instead of every
  later success response hanging forever); per-send
  and catalog SSRF DNS lookups share a 64-live gate
  so a wedged resolver herd cannot starve the
  blocking pool, verdict semantics unchanged.
  Deploy watchdog/supervisor loopback probes bypass
  proxy env, aux-unit activating state judged, and
  port-held checks match any bind address.
- **Wave 106 batch A quota/key**: envelope typed
  containers/spellings (`errors[]`/`detail`/`__type`/
  `error_code`, Google QuotaFailure/API_KEY_INVALID)
  judged by stream/typed/terminal readers; auth
  wording on a 429 envelope retires the dead key;
  "add a payment method" is provider-scope; Azure
  credential scrub names and `@`-tail values; epoch
  and RFC 3339 stated-wait spellings; percent-encoded
  endpoint twins share identity; terminal 529
  overload no longer masked by a later generic;
  terminal error fields read every container.

- **Wave 105 batch D numbers/deploy**: binary
  16,757,016 bytes (16.76 MB / 15.98 MiB, sha256
  `cf445659...eaff1`), 2778 tests listed (full run
  2777 pass; sole failure the sandbox UDP-loopback
  environmental in providers), local models 60
  entries (23 stated tier: strong 7, standard 12,
  weak 4; 49 latency p50, 50 offer), Rust 259,232
  lines (crates .rs), demo 12 beats exit 0 on the
  final binary. Local deploy runs the wave-105
  binary (sha256 verified, wave-104 kept
  bak-pre-wave105): assignment 200, tier/ready/
  `observed_success` on all roles. Bounded
  `daily-free` answered exact `OK` in 4.38 s.
  External VM sync recorded in the wave-105 delta.
- **Wave 105 batch B load/assignment**: payload
  flights (assignment, models, admin surfaces) gain
  the 60 s supervisor cap and abandoned-pile bound
  the storage flights already had, so a hung
  compute no longer holds its flight forever (cold
  polls unbounded, warm polls stale forever); the
  readiness ping is flight-owned past the claimer
  timeout, so probes no longer pile stale pings
  behind a saturated blocking pool.
- **Wave 105 batch A quota/key**: typed
  account/auth/throttle vocabulary
  (`unauthorized`, `access_denied`,
  `ThrottlingException`, underscore account codes)
  judged instead of generic 502; `errors[]`/
  `detail` verdict containers read by the
  classifier and content verdict, not only the
  stated-wait reader; camelCase credential scrub
  twins and pipe-joined tokens scrubbed; RFC 3339
  `Retry-After` stated waits parsed;
  `retry-after-seconds` terminal wait unclamped;
  fragment/trailing-dot endpoint twins share
  pool/health/fingerprint identity; count_tokens
  records a contacted transport failure so later
  counts stop re-contacting the known-dead head.
- **Wave 105 batch C first-touch**: a proxy in the
  environment with no `no_proxy` no longer breaks
  loopback first-touch paths — `scripts/proof.sh`
  exports loopback `no_proxy` (like the demo) and the
  Docker HEALTHCHECK probes with `--noproxy`, so a
  healthy loopback router/container stops reporting
  status=000/unhealthy; `install.sh` refuses the
  version spellings `install.ps1` already refused
  (`1.0.0.4`, `1a.0.0`, `1.0.0-+build`, `vv1.0.0`) by
  name before download and refuses musl systems by
  name instead of downloading a glibc binary that
  cannot exec; `examples/demo/demo.sh` resolves a
  bare `vibe-router` on PATH; 404 hints cover the
  case slip (`/V1/models`, `/v1/Chat/Completions`),
  the bare `/api` root, and the guessed
  `/dashboard`; a corrupt installer archive with a
  matching checksum is named instead of a bare
  tar/Expand-Archive error, `install.ps1` reads the
  real architecture under WOW64, and `scripts/env.sh`
  warns at source time when its pinned MSVC directory
  does not exist; `.dockerignore` excludes
  `*.pem`/`*.key`/`*.p12` key material beside the
  clone from the build context.
- **Wave 104 batch D numbers/deploy**: binary
  16,635,448 bytes (16.64 MB / 15.87 MiB, sha256
  `5013bf3a...83b4ea`), 2767 tests listed (full run
  2765 pass; failures the sandbox UDP-loopback
  environmental in providers and one stale
  healthcheck test updated to the batch C probe
  script, isolated pass, so 2766 pass expected),
  local models 60 entries (23 stated tier: strong
  7, standard 12, weak 4; 49 latency p50, 50
  offer), Rust 257,924 lines (crates .rs), demo 12
  beats exit 0 on the final binary. Catalog shrink
  63 to 60 diagnosed as real Radar feed removals
  (three OpenRouter `:free` ids dropped upstream;
  mirror byte-identical to feed), not Router
  filtering. Local deploy runs the wave-104 binary
  (sha256 verified, wave-103 kept
  bak-pre-wave104): assignment 200 in 33 ms,
  tier/ready/`observed_success` on all roles.
  Bounded `daily-free` answered 429
  quota_exceeded in 2.32 s, no hang; no success
  claimed. External VM sync recorded in the
  wave-104 delta.
- **Wave 104 batch C first-touch**: Docker
  HEALTHCHECK follows the configured bind via
  `docker-healthcheck.sh` instead of hardcoding
  port 20128 (static/script validation only, no
  Docker here); 401 hints name the header spelling
  and config field per surface; installers refuse
  non-release versions and query/fragment mirror
  bases by name before download; demo refuses a
  directory passed as the binary. Dashboard
  390x844 en/fa verified, no horizontal overflow.
- **Wave 104 batch B load/assignment**:
  credential judging is inline for known verdicts
  with a bounded judge-thread herd (64 to 16), so
  assignment compute no longer feeds CPU
  saturation (22:55 Tehran incident); payload
  panic verdict survives generation churn;
  catalog/evidence snapshot storage calls are
  time-bounded behind a wedged lock. Deploy
  scripts: supervisor respawn backoff, mirror
  probe and refresh validation hardened.
- **Wave 104 batch A quota/key**:
  auth-presentation twins (Bearer vs raw
  `Authorization: Bearer ...`) share pool and
  health; identity fingerprint ignores
  endpoint/auth respelling; content-only verdicts
  on candidate envelopes no longer bench healthy
  models; hyphen-compound credential scrub;
  stated-wait dialect parity widened (hyphen
  fields, `errors[]`, structured RateLimit
  header).
- **Wave 103 batch D numbers/deploy**: binary
  16,615,512 bytes (16.62 MB / 15.85 MiB, sha256
  `06541b14...a9daf`), 2755 tests listed (2754 pass;
  sole failure the sandbox UDP-loopback
  environmental in providers), local models 61
  entries (24 stated tier, 50 latency p50, 51
  offer), Rust 256,712 lines (crates .rs), demo 12
  beats exit 0 on the final binary. Local deploy
  runs the wave-103 binary (sha256 verified,
  wave-102 kept bak-pre-wave103): assignment 200
  tier/ready/`observed_success` on all roles,
  `offline_fallback_recommended` false,
  `catalog_replay_pending` false. Bounded
  `daily-free` completion succeeded: exact `OK` in
  2.37 s. External VM sync recorded in the wave-103
  delta.
- **Wave 103 batch C first-touch**: example config
  and README name only live, evidence-backed model
  ids (dead ids replaced; replacements not
  live-probed); 404 hints cover doubled-slash and
  singular endpoint spellings; install.sh refuses
  empty-component versions. Flagged, not changed:
  Docker HEALTHCHECK hardcodes port 20128 (static
  observation); install.ps1/Docker unverified on
  this machine.
- **Wave 103 batch B load/assignment**: abandoned
  storage-scan threads are pile-bounded so wedged
  scans cannot accumulate without limit;
  healthy-keys judging never parks workers. Deploy
  scripts hardened outside the repo (watchdog and
  supervisor treat an activating unit correctly,
  SIGKILL recovery, atomic catalog mirror).
- **Wave 103 batch A quota/key**: candidate-fault
  wording on odd envelopes now rotates/marks by
  its verdict; in-stream message verdicts judged;
  endpoint-spelling twins share pool and health;
  compound credential shapes scrubbed; stated-wait
  dialect parity widened. Flagged: an
  auth-presentation twin; identity-fingerprint
  spelling deferred.
- **Wave 102 batch D numbers/deploy**: binary
  16,483,224 bytes (16.48 MB / 15.72 MiB, sha256
  `1cd87578...5569f`), 2745 tests listed (full run
  one failing target: sandbox UDP-loopback
  environmental in providers, rerun confirms it is
  the sole failure), local models 61 entries (24
  stated tier, 50 latency p50, 51 offer), Rust
  255,484 lines (crates .rs), demo 12 beats exit 0
  on the final binary. Local deploy runs the
  wave-102 binary (sha256 verified, wave-101 kept
  bak-pre-wave102): assignment 200 tier/ready/
  `observed_success` on all roles,
  `offline_fallback_recommended` false,
  `catalog_replay_pending` false. Bounded
  `daily-free` completion succeeded: exact `OK` in
  2.51 s. External VM sync recorded in the wave-102
  delta.
- **Wave 102 batch C first-touch**: every 401 now
  carries a `WWW-Authenticate: Bearer` challenge;
  the dashboard Providers tab waits bounded for the
  one-list permit instead of sitting on a stale 500
  from a transient collision with the Status poll;
  installers normalise uppercase/`./`-prefixed
  checksum entries, trim and name a non-release
  version before downloading, and refuse a staged
  binary whose own `--version` disagrees with the
  requested one (install.ps1 also forces TLS 1.2
  and names the locked-exe remedy; static review
  only here).
- **Wave 102 batch B load/assignment**:
  flight-owned storage scans are capped (60 s
  supervisor cap in the flight cache and the daily
  budget refresh), so one wedged fetch can no
  longer hold evidence/budget flights forever and
  keep the budget gate fail-closed after the store
  recovers; the abandoned blocking thread itself
  cannot be cancelled, stated in code. Deploy
  scripts hardened outside the repo (watchdog
  probes before catalog refresh, bounded fetch,
  validated thresholds, flock-fd inheritance
  closed; supervisor flock and pid-reuse checks).
- **Wave 102 batch A quota/key**: static-header
  secret spelling twins (`env:NAME` vs literal)
  share pool and health identity, closing the
  wave-101 deferred bypass; a typed numeric
  verdict governs rotation/marking on any envelope
  (503/408/500 wrapping a downstream 401/429/402/
  529), with driver and count_tokens judging the
  typed status; env-assignment and more field
  credential shapes scrubbed from upstream error
  text, including percent-encoded/JSON-escaped
  echoes; stated-wait dialects widened (message
  verbs, word numbers, `*_ms` body fields,
  long-unit and ISO-8601 durations, `x-rate-limit-*`
  headers). 402 multi-key general scope unchanged
  (owner decision).
- **Wave 101 batch D numbers/deploy**: binary
  16,465,592 bytes (16.47 MB / 15.70 MiB, sha256
  `e17eeb88...62338`), 2734 tests listed (full run
  2732 pass, 2 fail: sandbox UDP-loopback
  environmental, and the wave-89 first-touch numbers
  needle this batch re-froze to the current size),
  local models 61 entries (24 stated tier, 50
  latency p50, 51 offer), Rust 254,256 lines
  (crates .rs), demo 12 beats exit 0 on the final
  binary. Local deploy runs the wave-101 binary
  (sha256 verified, wave-100 kept bak-pre-wave101):
  assignment 200 tier/ready/`observed_success` on
  all roles, `offline_fallback_recommended` false,
  `catalog_replay_pending` false. Bounded
  `daily-free` completion honestly failed this wave:
  every free candidate quota-exhausted or cooling
  (terminal llm7 429 with stated retry), answered
  in 2.78 s, no hang. External VM sync recorded in
  the wave-101 delta.
- **Wave 101 batch B load/assignment**: the
  member-cap alternative check and the count_tokens
  head walk no longer park a tokio worker on a cold
  file-secret credential verdict (up to 2 s per
  distinct provider, serially, before the primary
  attempt); the non-parking verdict form claims the
  background refresh and answers not-proven-servable
  once, assignment/readiness keep the bounded-wait
  true verdict. `GET /api/metrics` renders its
  synchronous segment on a dedicated thread, never
  a worker or the blocking pool.
- **Wave 101 batch A quota/key**: overload wording
  on a 401/403 envelope cools hinted instead of
  retiring every tried key for the 1800 s auth
  cooldown (auth wording beside it still retires);
  content-plus-pacing on 401/403 rotates and marks
  instead of returning unrotated while the
  classifier cooled the model; hyphenated
  credential names and `Set-Cookie` scrubbed from
  upstream error text; millisecond stated waits
  parse (`retry in 90000ms`); the same credential
  spelled `env:NAME` under one provider id and
  literally under a second shares pool and health
  identity, so a retirement cannot be bypassed
  through the twin id.

- **Wave 101 batch C first-touch**: unknown-endpoint
  404s name the spelling plainly meant (trailing slash,
  missing `/v1`, legacy `/v1/completions`, bare `/v1`
  and `/health` roots) instead of leaving the base-URL
  mistake to guesswork, routing stays exact;
  `GET /v1/models/` names the listing instead of a model
  named ``; a wrong-typed Anthropic `model` says it must
  be a string, not "missing"; config validation for an
  unknown combo/role/rate-limit model states which typo
  it is (bare id, undeclared provider, undeclared model)
  with the bounded declared names; both installers
  strip a trailing slash from a mirror
  `VIBE_ROUTER_BASE_URL` instead of doubling the
  download separator; `DEMO_KEEP_RUNNING=true` (and
  yes/on) keeps the demo up and an invalid value is a
  named error instead of a silent cleanup; proof.sh
  counts a present 0 ms latency as stated (unknown is
  null, never zero); the README OpenAI SDK stream
  snippet guards the terminal usage chunk's empty
  choices; dashboard Enter submits the tester/alias/
  proxy/combo fields (datalist field excluded), the
  onboarding snippet says to comment the catalog line
  when switching paths, and a no-JavaScript notice
  replaces eternal loading skeletons.
- **Wave 100 batch D numbers/deploy**: binary
  16,440,984 bytes (16.44 MB / 15.68 MiB, sha256
  `9f6eb12b...c172d9`), 2723 tests listed (full run
  2722 pass, 1 fail: sandbox UDP-loopback
  environmental only), 100 waves, local models 61
  entries (24 stated tier, 50 latency p50, 51
  offer), Rust 253,221 lines (crates .rs), demo 12
  beats exit 0 on the final binary. Local deploy
  runs the wave-100 binary (sha256 verified,
  wave-99 kept bak-pre-wave100): assignment 200
  tier/ready/`observed_success` on all roles,
  `offline_fallback_recommended` false,
  `catalog_replay_pending` false, bounded
  `daily-free` completion exact `OK` in 2.55 s.
  External VM `vibe-router1` runs the same binary
  (sha256 verified, wave-99 kept bak-pre-wave100,
  auth on, no public address mapping; router down
  on arrival, deploy restarted it; first upload to
  VM /tmp degraded exec to 502 during decompress
  and the VM restarted clearing /tmp, re-upload to
  /root verified clean): assignment with key 200
  tier ready `observed_success`, 401 without key,
  groq completion exact `OK`.
- **Wave 100 batch C first-touch**: Docker build and
  runtime pinned to the same Debian suite
  (`rust:1-slim-bookworm` + `debian:bookworm-slim`;
  the floating `rust:1-slim` had moved to a newer
  glibc than the runtime shipped); installer Next
  line paste-runs with spaces in the path (quoted
  sh / PowerShell call-operator) and labels the
  dashboard port as the serve default; missing curl
  and uncreatable install dir named with remedies;
  README stops claiming the five-target dry run is
  done (local rehearsal done, GitHub dispatch still
  on the release checklist); `update --check` says
  "no newer release" instead of "up to date" against
  the asset-less old v0.1.0 and names a remedy on
  network failure; dashboard onboarding snippet has
  exactly one live path (Groq block commented);
  locked dashboard disables the combo editor and
  labels never-loaded combos locked, not stale;
  combo stated-offer label on `/api/combos`, CLI
  `combos`, and dashboard Combos (worst-case over
  members, same shape as `/v1/models`).
- **Wave 100 batch B load/assignment**: seeded
  evidence snapshot arms error backoff instead of
  rescanning a failing store every poll; daily-scan
  gate queue bounded (obsolete distinct-day flights
  drop instead of scanning serially later); payload
  compute panic herd bounded (waiters stop
  re-claiming after repeated panics); a landed
  admin/models error never answers stale past the
  wait bound; `/api/providers` list bounded by
  permit + timeout; startup warm sequences evidence
  before dashboard caches. Deploy-only: supervisor
  treats assignment 401/403 as responsive (no
  auth restart loop); watchdog clamps future state
  stamps and a failed restart no longer consumes
  the cooldown/streak.
- **Wave 100 batch A quota/key**: specific
  quota/account wording beats generic pacing in the
  default error rules (a 429 naming
  `insufficient_quota` cools at the quota floor, not
  2 s; a 403 naming account suspension cools 30
  min); typed numeric 401/403/429 on a 400/409/422
  envelope marks/rotates pooled keys; mid-stream
  read errors scrub the upstream URL; camelCase
  credential fields scrubbed; colon stated waits
  (`retry in 1:30` = 90 s); duplicate-credential
  twins share success reset; stated wait beside a
  choice error preserved.

- **Wave 99 batch D numbers/deploy**: binary
  16,438,552 bytes (16.44 MB / 15.68 MiB, sha256
  `a19ced81...332a0`), 2716 tests listed (full run
  2715 pass, 1 fail: sandbox UDP-loopback
  environmental only), 99 waves, sampler frozen
  2026-12-23 at 6210 one-minute samples (6121
  assignment 200, 89 non-200 rows; current log at
  batch D 8035 samples, 7880 assignment 200, 155
  non-200, mean RSS 17.44 MiB over assignment-200
  rows, re-freeze before 1 Jan), frozen RSS mean
  15.59 MiB, local models 61 entries (24 stated
  tier, 50 latency p50, 51 offer), Rust 252,672
  lines (crates .rs), demo 12 beats exit 0 on the
  final binary. Local deploy and external VM
  `vibe-router1` both run the wave-99 binary
  (sha256 verified, wave-98 kept bak-pre-wave99,
  auth state unchanged, no public address mapping;
  VM router was down on arrival and the deploy
  restarted it): local assignment 200 with
  tier/ready/`observed_success` on all roles,
  `offline_fallback_recommended` false,
  `catalog_replay_pending` false; the bounded local
  `daily-free` completion answered exact `OK` in
  2.79 s at wave 99 (wave 98 did not answer). VM
  assignment with key 200 tier ready
  `observed_success`, 401 without key, groq
  completion exact `OK` in 0.44 s.
- **Wave 99 batch C first-touch**: installers name
  the pre-1.0.0 asset gap and remedy on download
  404 instead of a bare curl error, the Next line
  uses the full path when the install dir is off
  PATH, and README/release doc stop claiming no
  v0.1.0 release exists (the old v0.1.0 release
  asset gap is an owner decision: delete or mark
  it); alias/proxy/keys positional help describes
  every argument instead of blank lines, and
  `keys add` warns a literal argv key is visible
  in ps and shell history.
- **Wave 99 batch B load/assignment**: admin
  payloads single-flight per surface
  (status/health/free-tiers/providers/combos/
  rates/connect) so a dashboard herd shares one
  build, sequential polls still rebuild for live
  counters; the storage flight claimer serves
  stale at the waiter bound instead of holding the
  first dashboard poll past the TTL; totals and
  costs flights warm at serve start beside the
  evidence warm; metrics scrapes single-flight
  the exposition render.
- **Wave 99 batch A quota/key**: `count_tokens`
  marks the tried pooled key on a key verdict
  (generic auth/429/402 account) instead of
  re-contacting the known-dead head every count,
  still rotating nothing; duplicate resolved
  credentials share key marks so rotation never
  re-sends the same dead credential through its
  twin slot; stated-wait verbs (wait/available
  after/come back in/try in) and FastAPI
  detail-object waits pace the cooldown; bare JWT
  shape scrubbed from upstream error messages.
- **Wave 98 batch D numbers/deploy**: binary
  16,137,880 bytes (16.14 MB / 15.39 MiB, sha256
  `9e679e70...621f0`), 2709 tests listed (full run
  2707 pass, 2 fail: sandbox UDP-loopback
  environmental plus one DNS/timing flake,
  `unresolvable_host_maps_to_connect_error`, passing
  in isolation), 98 waves, sampler frozen 2026-12-23
  at 6210 one-minute samples (6121 assignment 200, 89
  non-200 rows; current log at batch D 7913 samples,
  7760 assignment 200, 153 non-200, mean RSS
  17.25 MiB over assignment-200 rows, re-freeze
  before 1 Jan), frozen RSS mean 15.59 MiB, local
  models 62 entries (24 stated tier, 51 latency p50,
  52 offer), Rust 251,730 lines (crates .rs), demo
  12 beats exit 0 on the final binary, load harness
  (demo-scale, batch B): 48 workers 61 s, 34,984
  requests, 573.7 rps, 0 non-200, assignment p50
  4.23 ms p95 78.77 ms (host saturated), RSS max
  28.9 MiB; 16-worker repro 818.9 rps, 0 non-200
  (demo registry 3 providers vs live 62 models, chat
  tail mock/host-bound). Local deploy and external
  VM `vibe-router1` both run the wave-98 binary
  (sha256 verified, wave-97 kept bak-pre-wave98,
  auth state unchanged, no public address mapping;
  VM router was down on arrival and the deploy
  restarted it): local assignment 200 in 6.7 ms
  with tier/ready/`observed_success` on all roles,
  `offline_fallback_recommended` false,
  `catalog_replay_pending` false; the bounded local
  `daily-free` completion did NOT answer at wave 98
  (429 quota_exceeded after failover across dead/
  cooling free candidates, then 503 all cooling;
  stated honestly, not a success claim). VM
  assignment with key 200 tier ready
  `observed_success`, 401 without key, groq
  completion exact `OK`.
- **Wave 98 batch C first-touch**: README quickstart
  key export is a quoted replaceable placeholder,
  `providers list` AUTH cell reads none when no
  credential is stated, secret-permission warnings
  emit once on the operator channel (dashboard 390px
  en/fa verified no overflow).
- **Wave 98 batch B load/assignment**: native
  `count_tokens` forward obeys the per-member cap
  and falls back to the local estimate, routine
  success/non-extending pacing no longer bump the
  readiness generation (transition-only), filtered
  `/v1/models` polls share the listing flight.
- **Wave 98 batch A quota/key**: content wording
  beside a quota/auth verdict on 401/403 rotates and
  marks the tried key (content-only exemption),
  clear-account 408 marks and skips siblings, secret
  scrub covers JSON/quoted fields, non-Bearer
  schemes, cookies and URL fragments (scrub before
  truncate), `count_tokens` records stated
  overload/rate verdicts on any 5xx envelope,
  stated-wait header dialects and body fields/verbs
  pace the cooldown.
- **Wave 97 batch D numbers/deploy**: binary
  16,132,344 bytes (16.13 MB / 15.39 MiB, sha256
  `d3dcb9ab...79e2b`), 2698 tests listed (full run
  2697 pass, 1 fail: sandbox UDP-loopback
  environmental; first full run also caught a real
  regression, fixed in batch D: configured RPM limits
  now canonicalize through the exact-twin map so a
  limit named on either twin binds), 97 waves, sampler
  frozen 2026-12-23 at 6210 one-minute samples (6121
  assignment 200, 89 non-200 rows; current log at
  batch D 7783 samples, 7631 assignment 200, 152
  non-200, mean RSS 17.11 MiB over assignment-200
  rows, re-freeze before 1 Jan), frozen RSS mean
  15.59 MiB, local models 62 entries (24 stated tier,
  51 latency p50, 52 offer), Rust 250,784 lines
  (crates .rs), zero-key demo 12 beats exit 0 on the
  final binary. Local deploy and external VM
  `vibe-router1` both run the wave-97 binary (sha256
  verified, wave-96 kept bak-pre-wave97, auth state
  unchanged, no public address mapping; VM router was
  down on arrival and the deploy restarted it): local
  assignment 200 in 6-10 ms with tier/ready/
  `observed_success` on all roles,
  `offline_fallback_recommended` false and
  `catalog_replay_pending` false after replay, one
  bounded `daily-free` completion exact `OK` in
  2.49 s; VM assignment with key 200 tier ready
  `observed_success`, 401 without key, groq
  completion exact `OK`.
- **Wave 97 batch C first-touch**: `count_tokens`
  estimate signals unread body fields instead of
  silently dropping them, dashboard badges catalog
  replay pending instead of green ready (390px en/fa),
  costs tables label succeeded counts and unattributed
  rows, installer accepts CRLF checksums and names
  archive layout errors.
- **Wave 97 batch B load/assignment**: pre-serialized
  assignment/models bodies, worker floor 8, dashboard
  builds off async workers, health provider-list gate,
  persisted evidence seed (aggregates/proven snapshot
  seeds restart caches stale, age-capped, throttled
  save), assignment `catalog_replay_pending` label
  until first replay completes, watchdog
  sustained-unresponsive restart policy in deploy
  copy (stub-tested 12/12).
- **Wave 97 batch A quota/key**: exact-twin health
  identity (cooling/circuit/provider verdicts key on
  the canonical twin id across routing, transport,
  assignment, dashboard), content-only 429/402/5xx no
  key rotation or cooldown, stated-wait spellings
  (HTTP-date forms, camelCase instants, choice/detail,
  reset verbs), Basic/header/token secret scrub.
- **Wave 96 batch D numbers/deploy**: binary
  15,998,104 bytes (16.00 MB / 15.26 MiB, sha256
  `03c160a0...fd81a`), 2686 tests listed (full run
  2683 pass, 3 fail: sandbox UDP-loopback
  environmental plus 2 timing flakes passing in
  isolation), 96 waves, sampler frozen 2026-12-23 at
  6210 one-minute samples (6121 assignment 200, 89
  non-200 rows; current log at batch D 7488 samples,
  7406 assignment 200, 82 non-200, mean RSS
  16.76 MiB over assignment-200 rows, re-freeze before
  1 Jan), frozen RSS mean 15.59 MiB, local models
  63 entries (25 stated tier, 52 latency p50), Rust
  248,771 lines (crates .rs), zero-key demo 12 beats
  exit 0 on the final binary (beat-12 dashboard grep
  no longer races curl under pipefail). Local deploy
  and external VM `vibe-router1` both run the wave-96
  binary (sha256 verified, wave-95 kept
  bak-pre-wave96, auth state unchanged, no public
  address mapping): local assignment 200 fast with
  tier/ready/`observed_success` on all roles and
  `offline_fallback_recommended` false, one bounded
  `daily-free` completion exact `OK` in 3.19 s,
  `/api/free-tiers` `catalog_offers` one-time labels
  unchanged; VM assignment with key 200 tier ready
  `observed_success`, 401 without key, groq
  completion exact `OK`.
- **Wave 96 batch C first-touch**: unknown-offer
  dashboard label fail-closed (en/fa), demo config
  chmod 600, member-cap default docs corrected.
- **Wave 96 batch B load/assignment**: assignment and
  models payload flights own their work with a 2s
  stale-answer bound, dedicated threads off the
  blocking pool, models single-flight, credential
  judging role-models-first.
- **Wave 96 batch A quota/key**: per-member elapsed
  cap defaults to 30s (explicit 0 disables, last
  member uncapped) so hung daily-free members fail
  over instead of hanging, TimedOut cooldown floors
  at the hang duration, exact-twin pool sharing,
  duplicate remaining-requests most-constrained, bare
  Retry-After phrases, `count_tokens` 503-overloaded
  verdict, session/signature header scrub.
- **Wave 95 batch D numbers/deploy**: binary
  15,875,960 bytes (15.88 MB / 15.14 MiB, sha256
  `cbe4fd78...a46db`), 2674 tests listed (full run
  2673 pass, 1 fail: sandbox UDP-loopback,
  environmental), 95 waves, sampler frozen 2026-12-23 at
  6210 one-minute samples (6121 assignment 200, 89
  non-200 rows; current log at batch D 7302 samples,
  7228 assignment 200, 74 non-200, mean RSS
  16.54 MiB over assignment-200 rows, re-freeze before
  1 Jan), frozen RSS mean 15.59 MiB, local models
  63 entries (25 stated tier, 52 latency p50), Rust
  247,351 lines (crates .rs), zero-key demo 12 beats
  exit 0 on the final binary. Local deploy and external
  VM `vibe-router1` both run the wave-95 binary (sha256
  verified, wave-94 kept bak-pre-wave95, auth state
  unchanged, no public address mapping): local
  assignment 200 with tier/ready/`observed_success` on
  all roles, `/api/free-tiers` `catalog_offers` shows
  APMix as one-time credit, grant 5,000,000 tokens, no
  recurring free tier, unregistered and absent from
  `daily-free`; VM assignment with key 200 tier ready
  `observed_success`, 401 without key, groq completion
  exact `OK`.
- **Wave 95 batch C first-touch**: fail-closed offer
  vocabulary, worst-case combo offers, role/CLI offer
  labels, empty text parts, proof.sh base URL.
- **Wave 95 batch B load/assignment**: admin CRUD off
  async workers, assignment TTL generation hardening,
  readiness ping on blocking pool.
- **Wave 95 batch A quota/key**: `count_tokens`
  pooled-quota/408/529/invalid-model verdicts,
  token-window rate headers and pacing, longest
  duplicate stated wait, cosmetic pool identity on
  reload.

- **Wave 94 batch D numbers/deploy**: binary
  15,799,096 bytes (15.80 MB / 15.07 MiB, sha256
  `de4d6419...95f0b`), 2656 tests listed (full run
  2655 pass, 1 fail: sandbox UDP-loopback,
  environmental, fails isolated too; an earlier full
  run under load also flaked 3 timing tests, all
  passing isolated, and exposed a stale wave-93 e2e
  expectation that `count_tokens` requires
  `max_tokens`, fixed here to the batch C standard
  shape), 94 waves, sampler frozen 2026-12-23 at
  6210 one-minute samples (6121 assignment 200, 89
  non-200 rows; current log has since grown past the
  frozen snapshot), RSS mean 15.59 MiB, local models
  63 entries (25 stated tier, 52 latency p50), Rust
  245,166 lines (crates .rs), zero-key demo 12 beats
  exit 0 on the final binary. Local deploy runs the
  wave-94 binary (sha256 verified, wave-93 kept
  bak-pre-wave94, auth state unchanged): assignment
  200 in 209ms on the first poll after restart with
  tier/ready/`observed_success` on all roles,
  `/api/free-tiers` `catalog_offers` shows APMix as
  one-time credit, grant 5,000,000 tokens, no
  recurring free tier, unregistered and absent from
  `daily-free`.
- **Wave 94 batch E one-time credit surfacing**:
  catalog `free_credits` / `credits_only` / stated
  `grant_tokens_total` derives a stated offer (grant
  wins over `free: true` / zero price); a finite
  grant is never known-free or unmetered (excluded
  from `daily-free`, `auto_free_only`, budget
  exemption, known-free advertising) while normal
  routing with the operator credential is unchanged;
  free-tiers labels the grant outside quota, monthly
  estimates and totals, unregistered credits-only
  catalog providers list in `catalog_offers`, and
  `/v1/models` + assignment roles carry additive
  `offer`. Grant size only where stated; notes and
  claim URLs verbatim.
- **Wave 94 batch C first-touch**: `count_tokens`
  standard shape (no `max_tokens` required,
  generating-only fields type-checked, inert,
  stripped before a native count forward), shapeless
  stream error frame, empty content, proof.sh base
  URL.
- **Wave 94 batch B load/assignment**: parallel
  catalog prevalidation, rate writes off worker, one
  credential deadline, assignment payload TTL,
  readiness age cap.
- **Wave 94 batch A quota/key**: post-content
  auth/rate key marks, longest stated wait,
  `count_tokens` 402/account record, secret-scheme
  dedupe.
- **Wave 93 batch D numbers/deploy**: binary
  15,686,040 bytes (15.69 MB / 14.96 MiB, sha256
  `dcb2bd3b...f00079`), 2635 tests listed (full run
  2633 pass, 2 fail: sandbox UDP-loopback and a
  guardrails timing test under load that passed
  isolated), 93 waves, sampler frozen 2026-12-23 at
  6210 one-minute samples (6121 assignment 200, 89
  non-200 rows; current log has since grown past the
  frozen snapshot), RSS mean 15.59 MiB, local models
  63 entries (24 stated tier, 52 latency p50), Rust
  242,220 lines (crates .rs), zero-key demo 12 beats
  exit 0 on the final binary. Local deploy and
  external VM `vibe-router1` both run the wave-93
  binary (sha256 verified, wave-92 kept
  bak-pre-wave93, auth state unchanged, no public
  address mapping); restart cold proof: first
  assignment poll 253ms, real tier/ready/
  `observed_success` by the next poll (~0.56s),
  warm polls 6-15ms.
- **Wave 93 batch C first-touch**: combos at 390px,
  locked dashboard state, Anthropic `max_tokens`
  required, validation gaps closed, `error.param`
  populated, stream terminators exact.
- **Wave 93 batch B assignment load**: parallel
  evidence under a shared 2s cold bound, startup
  warm, re-list tier, credential stale-while-
  revalidate, health batching, herd single-flight
  with spawn_blocking, CRUD spawn_blocking, daily
  scan gate, phase timing. Fixes the 40.08s
  tier-null `evidence_unavailable` incident (cold
  sequential 10+10s evidence, sync segment, catalog
  tear, load amplifier).
- **Wave 93 batch A quota/key**: typed 400 verdicts
  fail over, false-proven minting closed, bare 402
  marks the key, retry wording exact, secret scrub
  covers literal/base_url, fractional Retry-After,
  count_tokens failure verdicts.

- **Wave 92 batch D numbers/deploy**: binary
  15,466,808 bytes (15.47 MB / 14.75 MiB, sha256
  `79367810...5c642`), 2610 tests listed (full run
  2608 pass, 2 fail: sandbox UDP-loopback and a stale
  e2e expectation that a pool-less 401 must not cool,
  superseded by batch A pool-less model-scope cooling;
  e2e reproduced isolated, UDP failed in both full runs), 92 waves, sampler frozen
  2026-12-23 at 6210 one-minute samples (6121
  assignment 200, 89 non-200 rows), RSS mean
  15.59 MiB, local models 62 entries (23 stated tier,
  47 latency p50), Rust 238,586 lines (crates .rs),
  zero-key demo 12 beats exit 0 on the final binary.
  Local deploy and external VM `vibe-router1` both run
  the wave-92 binary (sha256 verified, wave-91 kept
  bak-pre-wave92, auth on, no public address mapping);
  assignment all roles ready `observed_success`
  (proven-history fix: evidence no longer evaporates
  with the trailing-24h aggregate window), VM
  assignment with key `200`, `401` without key,
  completions via groq and via
  `nararouter/mistral-5-0-nano` returned exact `OK`.
- **Wave 92 batch C first-touch**: candidate-scoped
  failover for upstream 405/413/415/421/424/426/451
  (bare 413; overflow-worded 413 keeps the
  larger-window verdict, operator status rule wins),
  dashboard tester empty/textless honesty (en/fa) and
  tab back/forward, demo/proof/install argument and
  atomic-install hardening.
- **Wave 92 batch B load/SQLite**: writer retention
  prune yields and time-boxes, daily-series cache
  eviction never drops an active flight, hostname
  AddrInUse fails startup, measured-stats feed
  claimed atomically, listings snapshot only shown
  health, readiness shares one ping per verdict
  window, assignment augmentation bounded to the top
  512 observed candidates, and all-history proven
  keys (raw plus retention-rollup successes) union
  into assignment proven class, readiness basis and
  augmentation so proven evidence survives the 24h
  aggregate window and restarts.
- **Wave 92 batch A quota/key**: generated free-only
  chains revalidate known-free/subscription plus
  persisted rate at transport, assignment binds
  daily-budget exhaustion, advisory count_tokens
  contacts at most one pooled key without moving
  rotation, pool-less generic 401/403 cools the model
  scope (content-filter exempt), key marks floor at
  classifier cooldowns, quota 429 long stated waits
  honoured, has_alternative requires a
  credential-servable tail.

- **Wave 91 batch D numbers/deploy**: binary
  15,345,272 bytes (15.35 MB / 14.63 MiB, sha256
  `06882ade...274bf`), 2588 tests listed (batch C full
  run 2582+ pass, 4 fail: sandbox UDP, timing and
  prewarm-expectation classes), 91 waves, sampler 6210
  one-minute samples (6121 assignment 200, 89 non-200
  rows, frozen 2026-12-23), RSS mean 15.59 MiB, local
  models 59 entries (23 stated tier, 47 latency p50),
  Rust 235,569 lines (crates .rs), zero-key demo 12
  beats exit 0 on the final binary. Local deploy and
  external VM `vibe-router1` both run the wave-91
  binary (sha256 verified, wave-90 kept
  bak-pre-wave91, auth on, no public address mapping);
  VM assignment with key `200` tier standard ready
  observed_success, `401` without key, completions via
  groq and via `nararouter/mistral-5-0-nano` returned
  exact `OK`.
- **Wave 91 batch C first-touch**: exact secret scrub,
  format-refusal terminal, zero-cap and known-field
  validation, demo/proof hardening, dashboard tab hash.
- **Wave 91 batch A quota/key**: typed error detail,
  clear-account key mark and sibling skip,
  rotation-exhaustion evidence, quota auth stated
  waits, assignment and daily-free free-only re-judge.
- **Wave 91 batch B load/SQLite**: an abandoned writer
  flush no longer consumes the one-shot dropped-row
  error; usage totals serve their 10s TTL snapshot
  despite recorded rows (bounded lag, stated in the
  README) with key-independent error backoff and stale
  serving for waiters; the daily usage series is
  single-flight/TTL-cached keyed by day count;
  recent/export reads run on the blocking pool behind a
  one-scan gate with a bounded flush; the spend scan and
  catalog snapshot load/save run on the blocking pool;
  assignment ranking precomputes candidate keys and
  lowercased ids once; file-secret resolvability
  verdicts (never values) cache ~1s per path, so a
  rotation flips readiness at most that late while
  requests still resolve fresh values; single-flight
  storage reads and the daily-budget refresh own their
  work past a caller timeout, so abandoned scans cannot
  pile up obsolete duplicates; model aggregates are
  stale-while-revalidate, so the assignment read serves
  the standing snapshot immediately under load instead
  of waiting the bounded scan. Deferred: a second read
  connection, blanket CRUD spawn_blocking, a secret
  value cache, unbounded assignment spawn_blocking, and
  a fail-closed instance lock (owner decision).
- **Wave 90 quota/key class + count/assignment honesty +
  incident single-flight + first-touch** (batches A, B,
  D, C, E). Content-filter 401/403 is not a key fault
  (no rotation or retirement; generic 403 unchanged),
  content-filter wording on 400/409/422 fails over,
  single-key pools are single-account for provider-scope
  quota cooling, and body stated-wait fields
  (retry_after variants, Gemini retryDelay, reset
  timestamps) floor cooldowns pre-stream and in-stream.
  `count_tokens` skips known-dead heads with zero
  contact when all are blocked; assignment readiness is
  credential-aware (dead key pool reads cooling or
  unavailable, never ready). Incident fix: aggregates,
  costs, and totals reads are single-flight with bounded
  waiters and shared failure backoff, models degrade to
  a 200 listing with measured fields null on stats
  failure, assignment reports `evidence_unavailable`
  instead of a false `never_observed`, runtime worker
  count is explicit, and tracing writes are non-blocking.
  First-touch: typeless Anthropic/chat blocks are loud,
  bare `/v1` base URLs derive the chat endpoint, runtime
  provider URL validation matches config, alias-to-combo
  RPM reads null, count-tokens error relay is a clean
  envelope, proof.sh stream verdict is honest, dashboard
  wraps at 390px, whitespace image prompt parity.
- **Wave 89 provider-scope quota + audit + first-touch +
  VM deploy** (batches B, A, C, B2, D). Batch B (owner
  priority): clear account-quota wording cools at
  provider scope (bounded provider-keyed health
  cooldown, success never erases it), the driver skips
  quota-dead provider siblings in-walk as
  `blocked_cooldown` with no send or cap charge (pooled
  429/403 rotation-exhausted included, pooled 402
  siblings still contacted), and quota/billing/account/
  invalid-model/context wording on 400/409/422 fails
  over while generic stays terminal. Daily-free final
  assembly re-judges members against the current spec
  and drops stated-paid entries from any source (the
  paid leak); `auto_free_only` also drops unknown-price
  in daily-free and assignment picks. Batch A closes
  the wave-88 deferred API items: upstream error
  credential scrub, `tracestate` guardrails, embeddings
  dimensions/encoding gate, `user` vs
  `metadata.user_id` conflict, lone-cap prewarm,
  anthropic-version and Responses encrypted-only
  reasoning dropped-field signals. Batch C first-touch
  contracts: `.dockerignore` mirrors the private
  `.gitignore` set, installer platform floor stated and
  enforced, proof/demo/entrypoint hardening, README
  links absolute (tarball-safe) with banner auth lines
  and RSS freeze, dashboard wrap, example config
  sections. Batch B2 live follow-up: llm7
  free-token-allowance wording is provider scope with
  the 10-minute quota floor (a stated wait still floors
  above, capped; per-model allowance wording still wins
  model scope), and a non-JSON 404/410 dead gateway
  (HTML auth wall) cools at provider scope while JSON
  model-not-found and plain 404/410 stay model scope.
  Live daily-free walks: the first walk contacted 5
  distinct providers, then 0 contacted with every
  candidate cooling; daily-free still answered 429/503
  because every free candidate was genuinely
  dead/quota at that moment, stated honestly, with no
  sibling attempt burn. Numbers (wave 89): binary
  15,024,280 bytes (15.02 MB / 14.33 MiB, sha256
  `f4e55371...f2598b`), 2560 tests (2558 pass, 1 timing flake isolated pass, 1
  expected sandbox UDP fail), 90 waves, sampler 5542
  one-minute samples (5514 assignment 200, 28 non-200
  rows), RSS mean 15.36 MiB, catalog 62 entries (25
  stated tier, 49 latency), Rust 232,167 lines (crates
  .rs), zero-key demo 12 beats exit 0. External VM
  `vibe-router1`: wave-90 binary deployed 2026-12-22
  (sha256 verified), assignment with key `200` with
  tier ready, `401` without key, completions through
  the VM Router via groq and via `mistral-5-0-nano`
  returned exact `OK` (a gemini attempt answered `503`
  high demand, transient upstream, not a Router
  success).
- **Wave 88 audit + quota-failover + VM deploy** (batches
  A-C, B2, D). Batch A: invalid env names rejected at
  load naming the field and never looked up (no panic),
  padded `storage.sqlite_path` normalized at load, CLI
  admin key refuses a broken named env before sending,
  permission warnings cover write bits and group-writable
  parents, entrypoint trims profile and recognises the
  dotted default config path. Batch B/B2 quota-failover
  (owner priority): stated text wait floors cooldown,
  account-blocked 403 (incl. probed "Inference is
  blocked on this account") cools the candidate,
  quota/free-allowance verdicts floor at 10 minutes,
  dead-catalog 404/410/invalid-model cool at least
  10 minutes, guardrails scan `models[]`/`fallbacks`
  secret-shaped entries. Live daily-free: two walks
  covered the whole 30-candidate chain (all free
  candidates genuinely quota/blocked/404), third request
  answered in 53ms with earliest reopen, no attempt
  burn. Batch C: split combo no longer outranks a
  proven-ready single, combo own-name aggregate does
  not prove the ready member, auth-fault cooldown capped
  at operator max, id-only tool call not usable,
  unreadable usage keeps the readable side flagged
  unpriced, combo context from eligible members only,
  held chunk does not reset heartbeat, bounded
  aggregates/costs/totals reads with stale fallback,
  one-snapshot assignment and health evidence.
  Numbers (wave 88): binary 14,843,224 bytes (14.84 MB /
  14.15 MiB, sha256 `b2c46abf...d3b131a3`), 2499 tests
  (2498 pass, 1 expected sandbox UDP fail), 88 waves,
  catalog 61 entries (25 stated tier strong 8/standard
  13/weak 4, 48 latency), Rust 225,557 lines, zero-key
  demo 12 beats exit 0. External VM `vibe-router1`:
  wave-88 binary deployed 2026-12-22 (sha256-verified
  chunked upload, staged validate exit 0, wave-87 kept
  as `vibe-router.bak-pre-wave88`, auth on),
  assignment with key `200` real tier, `401` without,
  real completion through the VM Router returned exact
  `OK`, assignment then all roles
  `gemini/gemini-3.1-flash-lite` observed_success.
  Deferred API items: tracestate guardrails bypass,
  anthropic-version dropped signal, user vs
  metadata.user_id conflict, lone
  max_completion_tokens:0 messages parity, embeddings
  dimensions/encoding gate, Responses encrypted-only
  reasoning signal. Owner-decision list unchanged.
- **Wave 88 quota-failover live follow-up** (batch B2):
  the account-blocked wording actually probed upstream
  ("Inference is blocked on this account...", no machine
  code) matched no batch-B needle and kept classifying
  `failover_no_cooldown`; the narrow needles
  `inference is blocked` and `blocked on this account`
  now cool the candidate long (30m, capped at
  `limits.cooldown.max_ms`) in both the default text
  rules and the classifier builtin, generic dead-key
  and content-filter 403 unchanged. Quota/free-allowance
  verdicts floor at a 10-minute cooldown (capped at
  `max_ms`) even when the wording states no wait (the
  60s twin row reopened inside the exhausted window),
  carried as the default quota rules' `cooldown_ms`,
  which a backoff verdict now treats as its floor, so
  an operator rule for the same needle still wins; the
  builtin quota arm also covers the canonical 429.
- **Wave 88 quota-failover** (batch B, owner priority):
  a stated wait in error message text ("retry in 19618
  seconds", no `Retry-After` header/field) now floors
  the candidate cooldown, the key-pool cooldown and the
  terminal `Retry-After`, capped at
  `limits.cooldown.max_ms`; quota/free-allowance wording
  (`quota_exceeded`, `insufficient_quota`, ...) backs
  off; narrow account-blocked 401/402/403 wording
  (`inference_blocked`, account suspended, insufficient
  credits, ...) and bare 402 cool the candidate long
  instead of `failover_no_cooldown` (generic dead-key
  and content-filter 403 unchanged, pooled-key rotation
  still first); dead-catalog 404/410 and invalid-model
  400 cool at least 10 minutes. Guardrails scan
  `models[]`/`fallbacks` entries for secret-shaped
  values (api_key kind only; email-shaped routing ids
  stay exempt).
- **Wave 87 audit fixes + external VM deploy** (batches A-D).
  Proof-and-launch focus continues: no marginal features.
  Batch A: beta dropped-field signals + loud beta/version
  validation, `openai-beta` forwarding, `count_tokens`
  guardrails/tool parity + nested marker strip, malformed
  `Authorization` loud `400`, `anthropic-version` default,
  role validated before the guardrails scan. Batch B:
  stream deadlines anchor to usable output not transport
  bytes, Anthropic/Responses heartbeat resets only on sent
  frames, usage estimate counts all output carriers,
  `healthy_keys` resolves secrets outside the pool lock.
  Batch C: FIFO-safe regular-file opens, readiness
  identity + ping connection, symlink config anchor,
  watcher chmod/secret-mode poll, instance-lock races,
  permission wording + parent-dir warning, entrypoint
  noclobber, dashboard header 390 + page-age label.
  Batch D: numbers/docs sync, local + external VM
  redeploy, demo re-run, delta. Suspicion verdicts:
  anthropic-beta signal CLOSED, count_tokens guardrails
  parity CLOSED, auth fallthrough CLOSED (malformed
  header is a loud `400`), readiness ping within-scope
  CLOSED (zero-provider owner), FIFO race CLOSED, header
  390 CLOSED, symlink anchor CLOSED, watcher chmod
  CLOSED, unknown message/block keys CLOSED per audit
  (no reachable loss). Deferred owner-decision list
  unchanged (failed-attempt usage booking, 402/content-
  filter key fault scope, literal-key admin repoint,
  shared prompt cache default, auto-discovery default,
  credential/named-client budgets, weighted combos +
  per-combo budgets, per-model TPM pacing, failure-rate
  webhook definition).
  External VM `vibe-router1`: wave-87 binary deployed
  2026-12-22 (sha256-verified chunked upload to
  `/root/vibe-router.staged-wave87`, in-guest `sha256sum`
  matched, staged config validate passed via the guest
  loader before swap, wave-86 binary kept as
  `vibe-router.bak-pre-wave87`, auth stayed on),
  authenticated assignment `200` with tier in the role
  view (boss/debug strong `gemini/gemini-3.8-flash`
  0.635, code strong `nararouter/glm-5.3-flash-free`
  0.605, chat standard `gemini/gemini-3.1-flash-lite`
  0.548, all ready, readiness basis `never_observed`
  after the restart, no traffic through the VM yet this
  wave), unauthenticated `401`; no bounded completion
  was run this wave. Local redeploy: assignment `200`,
  catalog 61 entries (25 stated tier strong 8/standard
  13/weak 4, 48 latency), all roles strong
  `gemma-4-31b` 0.575, all `observed_success`, all
  ready (wave-86 binary kept as
  `vibe-router.bak-pre-wave87` in the deploy directory).
  Numbers (wave 87): binary 14,836,216 bytes (14.84 MB /
  14.15 MiB, sha256 `0429089e...80bb376`), 2469 tests
  (2468 pass, 1 expected sandbox UDP fail), 87 waves,
  sampler 4936 one-minute samples (4892 assignment 200,
  44 non-200 rows), RSS mean 15.14 MiB, live catalog 61
  entries (25 stated tier strong 8/standard 13/weak 4,
  48 latency; feed-dependent, wave 86 was 61/25/47),
  Rust 223,355 lines, zero-key demo 12 beats exit 0.

- **Wave 86 audit fixes + external VM deploy** (batches A-D).
  Proof-and-launch focus continues: no marginal features.
  Batch A: multi-choice stream mixed verdict (one shared
  verdict aligned with non-streaming: a usable non-error
  choice by terminal means success for health, key state,
  booking and cache on chat, Anthropic and Responses in any
  order; the error-choice frame still relays and `[DONE]`
  is still sent; all-choices-error still rotates/cools),
  split typed choice errors, per-choice terminal lock, and
  disconnect verdict snapshot; this closes the wave-85
  deferred mixed-choice stream fault amplifier. Batch B:
  Anthropic thinking/format fidelity (extra `thinking` /
  `output_config.format` keys require an Anthropic-format
  candidate), preserved-field types loud `400`,
  `count_tokens` role validation, unit-price honesty
  (`unit_price_micros` advertised explicitly, no bare 0/0
  for a unit-only rate, sample counts null when unsampled),
  content/embeddings/side shape gates, unknown `/v1/*`
  JSON `404` for every method, and reasoning replay
  preferring `content` over `summary`; speech `voice`
  stays optional, the upstream-default reading deliberate
  and pinned by test. Batch C: dashboard lock clears the
  tester key, readiness not-ready-member basis, reload
  warnings, cursor loopback forms, live shape gate,
  terminal sanitize, root DB validate, zero-traffic badge,
  secret read bits, stale-page banner, and validate empty
  dir. Batch D: numbers/docs sync, local verify, external
  VM redeploy, delta. Suspicions verdicts: mixed-choice
  amplifier CLOSED (batch A); TTS voice deliberate;
  anthropic-beta signal, count_tokens guardrails parity,
  auth fallthrough, readiness ping scope, FIFO race,
  header 390 render, symlink anchor, and watcher chmod
  stamp are deferred/policy items, not proven bugs.
  External VM `vibe-router1`: wave-86 binary deployed
  2026-12-22 (sha256-verified chunked upload to
  `/root/vibe-router.staged-wave86`, staged config validate
  passed via the guest loader before swap, wave-85 binary
  kept as `vibe-router.bak-pre-wave86`, auth stayed on),
  authenticated assignment `200` with tier in the role
  view (all roles standard Groq `gpt-oss-120b` 0.431, all
  `observed_success`, all ready), unauthenticated `401`;
  no bounded completion was run this wave. Local
  assignment verified `200`, catalog 61 entries (25 stated
  tier strong 8/standard 13/weak 4, 47 latency), all roles
  strong `gemini/gemini-3.5-flash-lite` 0.579, all
  `observed_success`.
  Numbers (wave 86): binary 14,748,664 bytes (14.75 MB /
  14.06 MiB, sha256 `7dff853e...722d2c65`), 2441 tests
  (2439 pass in the batch C full-suite run; 2 fail there:
  1 expected sandbox UDP fail and 1 guardrail timing flake
  that passes isolated, so no single run is claimed at
  2440 pass), 86 waves, sampler 4793 one-minute samples
  (4750 assignment 200, 43 non-200 rows), RSS mean
  15.09 MiB, live catalog 61 entries (25 stated tier
  strong 8/standard 13/weak 4, 47 latency; feed-dependent,
  wave 85 was 62/24/50), Rust 220,123 lines, zero-key
  demo 12 beats exit 0.

- **Wave 85 audit fixes + external VM deploy** (batches A-C).
  Proof-and-launch focus continues: no marginal features.
  Batch A: disconnect usage honesty, citations extras,
  `service_tier` auto, split terminal usage, dropped
  sentinel merge, and cache-hit unreadable. Batch B:
  entrypoint valid-serve gate, secret tilde home, validate
  sqlite + bindable, update OS installer, dashboard
  tester/copy/stale loaders, env warning, `localhost.`,
  and fa prompt. Batch C: numbers/docs sync, local +
  external VM redeploy, delta. Suspicions closed honestly:
  affinity/round-robin stream-open is NOT a bug (success
  is commit-gated on the first usable chunk; the residual
  is deliberate and documented); 402/content-filter key
  fault scope is an owner decision (a 402's sibling keys
  are never tried and the model cooldown locks siblings;
  the content-filter 502 model cooldown is deliberate);
  the mixed-choice stream fault amplifier is deferred to
  a dedicated wave; failed-attempt usage booking remains
  an owner decision. External VM `vibe-router1`: wave-85
  binary deployed 2026-12-22 (sha256-verified chunked
  upload to a staged path, staged config validate passed
  before swap, wave-84 binary kept as
  `vibe-router.bak-pre-wave85`, auth stayed on),
  authenticated assignment `200` with tier in the role
  view (boss/code/debug strong
  `nararouter/glm-5.3-flash-free` 0.605, chat standard
  Groq `gpt-oss-120b` 0.431, all `observed_success`),
  unauthenticated `401`; no bounded completion was run
  this wave. Local assignment verified `200`, catalog 62
  entries (24 stated tier strong 8/standard 12/weak 4, 50
  latency), boss/code/debug strong
  `gemini/gemini-3.5-flash-lite` 0.579, chat standard
  Groq `gpt-oss-120b` 0.431, all `observed_success`.
  Numbers (wave 85): binary 14,669,624 bytes (14.67 MB /
  13.99 MiB), 2411 tests (2410 pass / 1 sandbox UDP fail,
  batch B run), 85 waves, sampler 4556 one-minute samples
  (4515 assignment 200, 41 non-200 rows), RSS mean
  15.01 MiB, live catalog 62 entries (24 stated tier
  strong 8/standard 12/weak 4, 50 latency; unchanged from
  wave 84), Rust 216,371 lines, zero-key demo 12 beats
  exit 0.

- **Wave 84 audit fixes + external VM deploy** (batches A-E).
  Proof-and-launch focus continues: no marginal features.
  Batch A: `max_completion_tokens` mapping, `count_tokens`
  forward strip, unknown Anthropic blocks, dual-spelling
  conflicts, `output_text` converters, wrong-typed field
  ring, dropped-fields sentinel, and side endpoint shapes.
  Batch B: choice tracking overflow bound, choice-level
  typed stream errors, truncation booking precedence, and
  one-sided streaming usage. Batch C: reference-shaped
  server keys, parse-error secret redaction, secret-file
  permissions, validate startability, rates/cache shapes,
  provider key pool, dashboard 401 race, entrypoint serve
  gate, alias validate-first, and discovery banner.
  Batch D: dropped-field signalling completion and MCP
  alias validate-first. Batch E: numbers/docs sync, local
  + external VM redeploy, delta. External VM
  `vibe-router1`: wave-84 binary deployed 2026-12-21
  (sha256-verified chunked upload to a staged path,
  staged config validate passed before swap, wave-83
  binary kept as `vibe-router.bak-pre-wave84`, auth stayed
  on), authenticated assignment `200` with tier in the
  role view (boss/code/debug strong
  `nararouter/glm-5.3-flash-free` 0.605, chat standard
  Groq `gpt-oss-120b` 0.431, all `observed_success`),
  unauthenticated `401`; no bounded completion was run
  this wave. Local assignment verified `200`, catalog 62
  entries (24 stated tier strong 8/standard 12/weak 4, 50
  latency), boss/code/debug strong
  `gemini/gemini-3.5-flash-lite` 0.579, chat standard
  Groq `gpt-oss-120b` 0.431, all `observed_success`.
  Numbers (wave 84): binary 14,651,768 bytes (14.65 MB /
  13.97 MiB), 2393 tests (2391 pass / 1 sandbox UDP fail /
  1 guardrail timing flake under load, batch D run), 84
  waves, sampler 4452 one-minute samples (4412 assignment
  200, 40 non-200 rows), RSS mean 14.96 MiB, live catalog
  62 entries (24 stated tier strong 8/standard 12/weak 4,
  50 latency; feed-dependent, vs wave-83 62/25/49 is
  catalog sync, not code), Rust 215,013 lines, zero-key
  demo 12 beats exit 0.

- **Wave 83 audit fixes + external VM deploy** (batches A-E).
  Proof-and-launch focus continues: no marginal features.
  Batch A (Claude Code gateway):
  `POST /v1/messages?beta=true` and
  `count_tokens?beta=true` are accepted (any other query
  parameter/value stays a loud `400`), `GET /v1/models`
  honours `limit`/`after_id`/`before_id` pagination over
  the filtered listing (`has_more`/`first_id`/`last_id`
  added only when paginating), and the client's
  `anthropic-version` forwards to Anthropic-format
  candidates (provider-config pin wins; the version is
  part of the prompt-cache identity). Guardrails: a
  base64 document stated `text/*` is bounded-decoded
  and scanned/redacted/blocked like plain text on every
  carrier (Anthropic document source, chat
  `file.file_data`, Responses `input_file.file_data`;
  redact re-encodes), PDF/image stays opaque, and an
  undecodable text document blocks under `redact`/`block`
  (`unscannable_text` in the kinds) instead of forwarding
  unscanned. Disagreeing `max_tokens` /
  `max_completion_tokens` is a loud `400` naming both
  (chat and Anthropic; equal/`null` passes). Batch B:
  post-terminal stream bound, judged auto ordering,
  all-error-finished failover, live-owner canary retry,
  ephemeral in-flight ownership, and bounded affinity
  prune. Batch C: endpoint validation, duration
  ceilings, implicit fallback, banner auth, dashboard
  key lock, `log_dir` warning, stderr logs, and json
  rejection. Batch D: citations/tool-extras/name
  dropped signalling, cache-hit dropped recompute,
  wrong-typed field rejection, and impossible usage
  normalization. External VM `vibe-router1`: wave-83
  binary deployed 2026-12-21 (sha256-verified upload,
  staged config validate passed before swap, wave-82
  binary kept as backup), authenticated assignment
  `200` with tier in the role view (boss/code/debug
  strong `nararouter/glm-5.3-flash-free` 0.605, chat
  standard Groq `gpt-oss-120b` 0.431, all
  `observed_success`), unauthenticated `401`; no
  bounded completion was run this wave. Local
  assignment verified `200`, catalog 62 entries (25
  stated tier, 49 latency), all roles
  `observed_success`. Numbers (wave 83): binary
  14,563,896 bytes (14.56 MB / 13.89 MiB), 2357 tests
  (2355 pass / 1 sandbox UDP fail / 1 timing flake
  under load, passing alone), 83 waves, sampler 4267
  one-minute samples (4228 assignment 200, 39 non-200
  rows), RSS mean 14.87 MiB, live catalog 62 entries
  (25 stated tier strong 9/standard 12/weak 4, 49
  latency), Rust 210,112 lines, zero-key demo 12
  beats exit 0.

- **Wave 82 audit fixes + external VM deploy** (batches A-D).
  Proof-and-launch focus continues: no marginal features.
  Batch A: `config validate` mirrors serve secret handling
  with `--strict`, pooled-key warning wording, and the
  catalog header-value fingerprint is a digest. Batch B:
  usage rows book the stated upstream error code prefixed,
  typed stream rows are non-null, local refusals are
  excluded from aggregates, and a capped member reserves
  the alternative send. Batch C: ranked passthrough is
  visible in assignment/models, absurd usage books
  unpriced, a passthrough badge sits beside declared, and
  costs latency is null when fresh. The five wave-81
  deferred-from-audit items (validate divergence, catalog
  fingerprint, `error_code`, member-cap residual,
  passthrough ranking) are closed. External VM
  `vibe-router1`: wave-82 binary deployed 2026-12-21
  (sha256-verified upload, wave-81 binary kept as backup),
  authenticated assignment `200` with tier in the role
  view (boss/code/debug strong
  `nararouter/glm-5.3-flash-free` 0.605, chat standard
  Groq `gpt-oss-120b` 0.431, all `observed_success`),
  unauthenticated `401`; no bounded completion was run
  this wave. Local assignment verified `200`, catalog 61
  entries (24 stated tier, 48 latency), all roles
  `observed_success`. Numbers (wave 82): binary
  14,434,904 bytes (14.43 MB / 13.77 MiB), 2322 tests
  (2320 pass / 1 sandbox UDP fail / 1 guardrails-rename
  timing flake under load), 82 waves, sampler 4039
  one-minute samples (4002 assignment 200, 37 non-200
  rows), RSS mean 14.76 MiB, live catalog 61 entries
  (24 stated tier strong 9/standard 11/weak 4, 48
  latency), zero-key demo 12 beats exit 0.

- **Wave 81 audit fixes + external VM deploy** (batches A-D).
  Proof-and-launch focus continues: no marginal features.
  Batch A: upstream error `code`/`param`/`type` are
  preserved terminally, and converter refusals are format
  mismatches (`400`). Batch B: the host guard uses the
  recorded actual listeners, assignment data-policy
  passthrough covers stored alias/combo members, the
  member-cap check requires an eligible alternative,
  health reopen takes the max of blockers, and a stream
  disconnect on `[DONE]` is booked. Batch C: provider
  secret presentability is judged by position, wildcard
  binds warn in endpoint snippets, chat nested fields are
  validated, nested dropped fields are signalled, and the
  dashboard tab bar scrolls. External VM `vibe-router1`:
  wave-81 binary deployed 2026-12-21 (sha256-verified
  upload), authenticated assignment `200` with tier in
  the role view (boss/code/debug strong
  `nararouter/glm-5.3-flash-free` 0.605, chat standard
  Groq `gpt-oss-120b` 0.431, all `observed_success`),
  unauthenticated `401`; no bounded completion was run
  this wave. Local assignment verified `200`, catalog 61
  entries (23 stated tier, 49 latency). Numbers (wave
  81): binary 14,390,488 bytes (14.39 MB / 13.72 MiB),
  2311 tests (2310 pass / 1 sandbox UDP fail), 81 waves,
  sampler 3818 one-minute samples (3784 assignment 200,
  34 non-200 rows), RSS mean 14.64 MiB, live catalog 61
  entries (23 stated tier strong 8/standard 11/weak 4,
  49 latency), zero-key demo 12 beats exit 0.

- **Wave 80 audit fixes + external VM deploy** (batches A-D).
  Proof-and-launch focus continues: no marginal features.
  Batch A: interleaved `n>1` stream gate tracks seen/finished
  choices (an error finish is never dropped), a blank
  `finish_reason` no longer promotes mid-stream, round-robin
  combos skip the prompt cache, operator cooldowns clamp to
  their stated maximum including key-pool hints, and the
  key-rotation send budget counts truthful sends against
  `max_attempts` / `max_member_attempts`. Batch B: images
  answers with more entries than requested `n` are gated
  (short-`n` documented policy kept), rerank answers over
  `top_n` are gated with `top_n`/speech/embeddings field
  validation, unknown usage stays honest (Responses
  `usage: null` and partial sides, Anthropic omitted sides,
  stated zeros stay stated), Responses tool/`tool_choice`
  keys are allowlisted with a loud `400`, Anthropic
  `input_examples` / `eager_input_streaming` require an
  Anthropic candidate, `tool_use.caller` is preserved, a
  wrong-typed `custom_tool_call.input` is loud, and
  conflicting reasoning spellings are loud. Batch C: Docker
  fresh-start entrypoint writes a default config only when
  the `/data` config is absent, with the explicit open-bind
  opt-in inside that file and a README warning (Docker
  static-validated only, no Docker in the build VM);
  `anthropic-beta` is handled on chat and Responses
  including cache identity; a shared reader refuses FIFO
  secret files; `config validate` checks startability (open
  bind and unresolvable host fail nonzero); `base_url`
  authority parsing and scheme casing, broken-symlink config
  loud, bind-host trailing-dot/underscore spellings,
  `sqlite_path` tilde expansion, and macOS pid liveness via
  sysinfo. External VM `vibe-router1`: wave-80 binary
  deployed 2026-12-21 (sha256-verified upload), remote
  catalog sync enabled there, authenticated assignment `200`
  with tier in the role view (boss/code/debug strong
  `nararouter/glm-5.3-flash-free` 0.605, chat standard Groq
  `gpt-oss-120b` 0.431, all `observed_success`),
  unauthenticated `401`, and one bounded completion through
  the VM answered HTTP `200` with empty content because
  reasoning consumed the 10-token cap, stated as such.
  Local redeploy verified assignment `200`, catalog 61
  entries (23 stated tier, 49 latency), roles
  `observed_success`. Numbers (wave 80): binary
  14,354,936 bytes (14.35 MB / 13.69 MiB), 2281 tests
  (2280 pass / 1 sandbox UDP fail), 80 waves, sampler
  3636 one-minute samples (3604 assignment 200, 32
  non-200 rows), RSS mean 14.43 MiB, live catalog 61
  entries (23 stated tier strong 8/standard 11/weak 4,
  49 latency), zero-key demo 12 beats exit 0.

- **Wave 79 audit fixes + live Codex/Responses proof** (batches A-D). Codex namespace tools and
  `client_metadata`, native usage honesty, post-terminal stream
  gate, cache-hit dropped-fields, named Anthropic-only refusal,
  side cardinality/index gate, HTML side answers unusable,
  upstream 408 failover. Batch C: `prompt_cache_key` /
  `safety_identifier` stripped before every upstream (live Codex
  blocker: Groq 400ed the forwarded key) and signalled via
  `x-vibe-dropped-fields`, Codex snippet disables the built-in
  `web_search` server tool; admin repointing and stored relay
  proxies can no longer deliver resolved `env:`/`file:` host
  secrets to admin-chosen destinations (literal keys unchanged,
  boundary in SECURITY.md); measured-throughput ordering
  (`sort: "throughput"` / `:nitro` / `preferred_min_throughput`)
  skips the prompt cache like combo latency ordering; duplicate
  `Authorization` / `x-api-key` headers are a loud `400`
  (Bearer-first precedence documented), `OpenAI-Organization` /
  `OpenAI-Project` documented ignored with `openai-project`
  CORS-allowlisted; zero-provider banner/validate wording is
  honest about local discovery and names its opt-outs; hot
  reload warns on unresolvable provider secrets like startup;
  `config validate` rejects a `sqlite_path` that is a directory
  or whose parent is a file; dashboard unlock reloads the
  current view, not only status. Live proof
  (2026-12-21): Codex returned exact `OK` through the
  Router via `gemini/gemini-3.5-flash-lite` with
  `web_search` disabled (a Groq attempt hit an upstream
  `429`); direct live `POST /v1/responses` returned
  `200` with exact `OK` in 0.95 s via Groq
  `gpt-oss-120b`. External VM `vibe-router1`:
  `server.api_keys` set inside the VM on 2026-12-21
  (key in a root-only file on the VM, never in chat or
  repo), unauthenticated requests answer `401`,
  authenticated assignment answers `200`; its binary
  is still pre-wave-78 (no tier in the role view,
  `never_observed` readiness) until the new build is
  deployed there. Numbers (wave 79): binary
  14,330,040 bytes (14.33 MB / 13.67 MiB), 2257 tests
  (2256 pass / 1 sandbox UDP fail), 79 waves, sampler
  3514 one-minute samples (3483 assignment 200, 31
  non-200 rows), RSS mean 14.46 MiB, live catalog 61
  entries (23 stated tier strong 8/standard 11/weak 4,
  49 latency), zero-key demo 12 beats exit 0.

- **Wave 78 audit fixes + assignment proof** (batches A-F).
  Proof-and-launch focus continues: no marginal features.
  Canonical input/output usage spelling shared by the stream
  accumulator and Anthropic/Responses translators (cache-subset
  invariant kept), unreadable stream token fields book unpriced,
  native converters preserve known usage and typed error fields
  (code/status/retry_after) on error and truncation, one
  shapeless-error predicate across stream and non-stream (bare
  `type:"error"` no longer fake-succeeds or poisons the stream
  cache, empty/false/blank `error` beside usable payload
  succeeds), first-usable-choice conversion on Anthropic/Responses,
  bounded Responses retained items and Anthropic start-input
  retention. `x-vibe-retry` and carrier discipline honoured on
  side endpoints and `count_tokens`, sampling ranges and chat
  `n` validated at ingress, multipart duplicate headers/params
  loud with RFC 5987 `filename*`/`name*` decoded, duplicate
  top-level Content-Type loud, non-identity part
  Content-Transfer-Encoding refused, null means unset across
  surfaces, moderations bare-number entries refused. Key-hygiene
  warnings at serve and reload (validate backslash fixed),
  instance pid lockfile warns on split-brain DB sharing,
  dashboard tester inference-key field, hostname binds all
  resolved addresses, wildcard banner loopback mapping, DB and
  config errors name the file, non-regular config refused,
  proxy mutations purge cache. Assignment ranks proven models
  (observed success, health or persisted aggregates) ahead of
  never-observed catalog picks for every role, tier/quality in
  the role view, readiness basis grounded in persisted measured
  success, measured-latency tiebreak for boss/code/debug, and
  auth before public exposure: open serve on a non-loopback
  bind is refused unless `server.allow_open_non_loopback = true`
  (Docker configs must set `server.api_keys` or the opt-in).
  Numbers (wave 78): binary 14,262,392 bytes (14.26 MB /
  13.60 MiB), 2227 tests (2226 pass / 1 sandbox UDP fail),
  78 waves, sampler 3304 one-minute samples
  (3275 assignment 200, 29 non-200 rows, VM reaps
  recovered by watchdog; 2026-12-18T15:05Z to
  2026-12-21T00:41Z), RSS mean 14.29 MiB, median
  13.84 MiB, range 3.6-22.5 MiB, live catalog 61 entries
  (23 stated tier strong 8/standard 11/weak 4, 49 latency),
  owner-key full-path proof landed, assignment all roles
  ready/observed_success on proven models, zero-key demo
  12 beats exit 0.

- **Wave 77 audit fixes + numbers sync** (batches A-D).
  Proof-and-launch focus continues: no new features.
  Anthropic media `source` shapes, chat role allowlist,
  known part/`function_call`/`input_audio` wrong types,
  `stop`/`response_format` shapes, and scalar tool
  arguments are loud instead of tolerated; garbage query
  parameters on POST inference endpoints, Responses nested
  unknown keys, `reasoning.context`, zero-message bodies,
  and duplicate `call_id`s are loud `400`s; `count_tokens`
  shape parity, moderations multimodal input accepted,
  embeddings token-id validation, duplicate-header
  merge/loudness, and capped error echoes. Mid-stream
  typed errors now classify with full parity to the
  pre-stream verdict (closing the wave-75 deferred item),
  a stated `Retry-After` floors the health cooldown,
  unpresentable server keys and invalid DNS bind labels
  fail validation, reload refusal logs once per file
  content, `config validate` mirrors serve warnings with
  env/file secrets counted separately, Anthropic
  `thinking`/`tool_choice`/`service_tier`/`allowed_callers`
  shapes are loud or Anthropic-gated, and duplicate JSON
  keys in request bodies are a loud `400` at any level.
  Numbers (wave 77): binary 14,169,304 bytes (14.17 MB /
  13.51 MiB), 2183 tests (2182 pass / 1 sandbox UDP fail),
  77 waves, sampler 3115 one-minute samples
  (3087 assignment 200, 28 non-200 rows, VM reaps
  recovered by watchdog; 2026-12-18T15:05Z to
  2026-12-20T21:31Z), RSS mean 14.27 MiB, median
  13.82 MiB, range 7.6-22.5 MiB, live catalog 50 entries
  (15 stated tier strong 4/standard 8/weak 3, 42 latency),
  zero-key demo 12 beats exit 0.

- **Wave 76 audit fixes + release rehearsal** (batches A-C).
  Proof-and-launch focus continues: no new features. Typed
  mid-stream upstream errors now classify for health, key
  retirement, and the usage row (a key dying mid-stream is
  retired, not booked a generic 502); Anthropic/Responses
  held-terminal heartbeat parity; error-after-finish and the
  committed Anthropic error type are honest. Garbage query
  parameters on no-parameter GETs are loud `400`s; the server
  binds before opening/mutating the database (a failed bind
  creates no DB file); `count_tokens` resolves caveman/RTK
  like the messages surface; nested wrong-typed fields on the
  Anthropic/Responses/chat surfaces are loud instead of
  defaulted; known dashboard assets answer wrong-method with
  `405`; CLI minors fixed (including install.sh/install.ps1
  HOME-unset handling). Batch C rehearsed the 1.0.0 release
  locally without bumping, tagging, or publishing: release
  build, workflow-shaped artifact + checksums, `install.sh`
  install and tampered-checksum refusal, version guard over
  all 12 manifests (empty/0.1.0 pass, 1.0.0-before-bump and
  single-manifest drift fail), zero-key demo 12 beats exit 0,
  `scripts/proof.sh` 9/9 PASS against the demo instance, and a
  README-only stranger pass (see `docs/release-1.0.0.md`).
  Numbers (wave 76): binary 14,064,536 bytes (14.06 MB /
  13.41 MiB), 2153 tests (2152 pass / 1 sandbox UDP fail),
  76 waves, sampler 2969 live samples assignment 200
  (27 further non-200 rows, VM reaps recovered by watchdog;
  2026-12-18T15:05Z to 2026-12-20T19:27Z), RSS mean
  14.24 MiB, median 13.80 MiB, range 7.6-22.5 MiB, live
  catalog 50 entries (15 stated tier strong 4/standard 8/
  weak 3, 42 latency, all 50 free), recorded live totals
  10 succeeded of 183 requests.

- **Wave 75 hostile bug hunt** (batch A). Proof-and-launch focus:
  no new features, first-touch surfaces audited hostilely.
  Clean SIGTERM shutdown no longer intermittently exits 1; a
  `stream: true` request answered with plain JSON is replayed as
  SSE on all three surfaces; wrong-typed consumed chat fields
  (`max_tokens: "10"`, `tools: "bogus"`, ...) are loud `400`s
  instead of silently vanishing toward native upstreams;
  malformed Anthropic nested message/system shapes are loud
  `400`s naming the entry (also on `count_tokens`); a 2xx body
  carrying a top-level `error` beside a usable payload is no
  longer booked success, cached, or kept from failing over;
  `serve` warns at startup about unresolvable provider
  `env:`/`file:` secrets and `healthy_keys` excludes them; CSRF
  content-type essence must be exactly `application/json`;
  duplicate `x-vibe-caveman`/`x-vibe-rtk`/`x-vibe-guardrails`
  headers are loud `400`s; control characters in plain `model`
  are rejected; Responses `input: []` is a loud `400`.
- **Full-path proof script** (wave 75 batch B).
  `scripts/proof.sh` runs one bounded pass (health, assignment,
  catalog counts, completion, Responses, Anthropic, streaming,
  usage row) with PASS/FAIL/SKIP per step, ready for the moment
  real keys land; dry-exercised 9/9 against the zero-key demo.
  Scope freeze for 1.0.0 recorded in `docs/release-1.0.0.md`;
  README startup banner corrected to the real output.
- **Wave 75 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced. Numbers (wave 75,
  batches A-B): binary 14,006,520 bytes (14.01 MB /
  13.36 MiB), 2135 tests (2134 pass / 1 sandbox UDP fail),
  75 waves, sampler 2895 live samples assignment 200
  (26 further non-200 rows, VM reaps recovered by
  watchdog), RSS mean 14.23 MiB, median 13.77 MiB, demo
  12 beats exit 0, proof script 9/9 PASS against the
  zero-key demo instance, live catalog 50 entries (15
  stated tier strong 4/standard 8/weak 3, 43 latency,
  all 50 free), recorded live totals 10 succeeded of 179
  requests (cost_micros 0 with 90 unpriced rows),
  TTFT/throughput still null/0 samples live.
- **Client-stated request tags** (wave 74 batch B).
  `x-vibe-tags: feature=doc-summarizer, env=prod` (with
  `x-litellm-tags` as a migration alias; both present and
  differing is a loud `400`) or body `metadata.tags` on
  the JSON surfaces labels a request for cost/usage
  attribution, header winning over body. At most 8 tags,
  each 1-64 characters of `[A-Za-z0-9._:/=-]`,
  deduplicated to a canonical sorted set; malformed tags
  are a loud `400` in the surface envelope with zero
  upstream contact and no echo, and absent means
  untagged. Valid tags echo on `x-vibe-router-tags` on
  every inference outcome (success, stream, early-commit,
  cache hit, routed error, pre-routing rejection after
  validation; CORS allow + expose). Header tags are
  stripped at ingress and never forwarded; the body is
  forwarded exactly as it arrived, so body tags reach
  the upstream inside `metadata`. Tags never enter the
  prompt-cache key. Storage schema v10 (additive):
  nullable `usage.tags` canonical JSON array plus an
  indexed `usage_tag` side table, deleted with folded
  rows at retention; cache-hit, routed-error, and 499
  rows carry tags, and `count_tokens` validates and
  echoes but books no row. `GET /api/usage/recent` rows
  gain `tags` (array or null) and a repeatable AND
  `?tag=` filter, the usage export appends a
  comma-joined `tags` column under the CSV formula
  guard, and `GET /api/costs` gains `breakdown.by_tag`
  over retained raw rows: not a partition (a multi-tag
  row counts its full cost under each tag), explicit
  untagged bucket, `cost_is_floor` per tag with unpriced
  rows, `retention_truncated` when folded history
  exists. Dashboard tag chips plus a by-tag Costs table
  with overlap/floor caveats (fa/en); CLI costs gains
  the by-tag section. `[usage] record_request_tags`
  defaults on and is hot-reloadable; off refuses stated
  tags with a loud `400` naming the switch. `GET
  /api/status` gains `usage_tags.{enabled,tagged_total}`
  and Prometheus only the unlabelled
  `vibe_router_tagged_requests_total`: tags are
  self-asserted and untrusted, not identity, never used
  for auth, routing, affinity, rate limiting, budgets,
  or the cache key; per-tag budgets are out of scope,
  and unknown cost stays unpriced.

- **Wave 74 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 74, batches A-B): binary
  13,986,424 bytes (13.99 MB / 13.34 MiB), 2120 tests
  (2119 pass / 1 sandbox UDP fail), 74 waves, sampler
  2851 live samples assignment 200, RSS mean
  14.21 MiB, median 13.74 MiB, demo 12 beats exit 0
  in 4.3 s, live catalog 50 entries (15 stated tier,
  44 latency, all 50 free), recorded live totals 10
  succeeded of 177 requests (daily series sums agree:
  177/10/167; cost_micros 0 with 90 unpriced rows),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet), `/api/status`
  `deadline` allow_client true with client_set 0 /
  clamped 0 / exhausted 0, `trace_context` enabled
  with valid 0 / invalid 0, `usage_tags` enabled with
  tagged_total 1 and `by_tag` still empty (all 177
  recorded requests in the untagged bucket),
  `per_api_key` null (no per-key cap configured live,
  so no rate-limit headers are emitted there). Batch A
  audit fixes: multi-choice error finish scans all
  choices; padded/blank finish labels trimmed and
  promoted; rate-limit headers report stamp-time
  truth; a duplicate healing header is a loud `400`;
  deadline/trace counters scoped to authenticated
  requests.

- **Wave 73 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 73, batches A-B): binary
  13,861,048 bytes (13.86 MB / 13.22 MiB), 2102 tests
  (2101 pass / 1 sandbox UDP fail), 73 waves, sampler
  2782 live samples assignment 200, RSS mean
  14.13 MiB, median 13.69 MiB, demo 12 beats exit 0
  in 1.8 s, live catalog 49 entries (17 stated tier,
  41 latency, all 49 free), recorded live totals 10
  succeeded of 176 requests (daily series sums agree:
  176/10/166; cost_micros 0 with 90 unpriced rows),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet), `/api/status`
  `deadline` allow_client true with client_set 0 /
  clamped 0 / exhausted 0 and `trace_context` enabled
  with valid 0 / invalid 0 (counters reset on the
  wave-73 redeploy), `per_api_key` null (no per-key
  cap configured live, so no rate-limit headers are
  emitted there).

- **Gateway-own rate-limit headers** (wave 73 batch B).
  With `limits.per_api_key.requests_per_minute`
  configured, authenticated inference responses carry
  the presenting key's exact fixed-window state in the
  surface spelling: `x-ratelimit-limit-requests` /
  `-remaining-requests` / `-reset-requests` (duration)
  on the OpenAI surfaces,
  `anthropic-ratelimit-requests-limit` / `-remaining` /
  `-reset` (RFC 3339) on `/v1/messages` and
  `count_tokens`, CORS-exposed. Snapshot after booking
  (success, stream, early-commit, cache hit, routed
  error, pre-routing rejection; `remaining` 0 on the
  RPM 429, unburned figures on a concurrency
  rejection). Absent when no per-key RPM cap applies
  (open mode, unconfigured, unauthenticated) — never
  zero/infinite; no token headers (no per-key TPM cap
  exists); upstream/handler values under any
  rate-limit name are stripped or overwritten so the
  numbers always describe the gateway's own per-key
  cap, never a relayed upstream quota.

- **Wave 72 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 72, batches A-B): binary
  13,851,640 bytes (13.85 MB / 13.21 MiB), 2089 tests
  (2088 pass / 1 sandbox UDP fail), 72 waves, sampler
  2757 live samples assignment 200, RSS mean
  14.11 MiB, median 13.68 MiB, demo 12 beats exit 0
  in 1.6 s, live catalog 49 entries (17 stated tier,
  41 latency, all 49 free), recorded live totals 10
  succeeded of 176 requests (daily series sums agree:
  176/10/166; cost_micros 0 with 90 unpriced rows),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet), `/api/status`
  `deadline` allow_client true with client_set 1 /
  clamped 0 / exhausted 0 and `trace_context` enabled
  with valid 0 / invalid 0 (counters reset on the
  wave-72 redeploy).

- **Client deadline header** (wave 72 batch B).
  `x-vibe-deadline-ms: <integer>` on every inference
  surface (chat, Anthropic messages, `count_tokens`,
  Responses, JSON + multipart side endpoints) tightens
  the routing bound to
  `min(strategy.request_budget_ms, header)` — same clock
  origin and scope as the operator budget (attempts,
  retry sleeps, blocked-candidate waits, per-member caps
  by `min()`), never killing an opened stream
  (`stream_total_timeout_ms` stays operator-only). A
  value above the operator budget clamps, and every
  inference outcome echoes `x-vibe-deadline-ms:
  <effective>` (success, stream, early-commit, cache
  hit, routed error, pre-routing rejection; CORS allow +
  expose). Zero/negative/non-integer/duplicate/multiple
  values are a loud `400` in the surface envelope with
  zero upstream contact and no echo. No body-field
  spelling; the header never enters the prompt-cache key
  (deadline/no-deadline requests share entries) and is
  never forwarded upstream. Honestly scoped: a routing
  bound, not a completion guarantee — an opened stream
  may outlive it, an attempt contacted before it may
  still bill upstream (it caps waiting, not spend), and
  the echo is the effective cap, not remaining time.
  Terminal errors keep their fidelity; when the client
  bound is binding and no better upstream error exists,
  the detail names the client deadline in the existing
  budget-exhaustion shape, and the route explanation
  gains additive `deadline_source`/`deadline_ms` (only
  when the client set it) and `deadline_exhausted`.
  `strategy.allow_client_deadline` defaults on and is
  hot-reloadable; off makes the header a loud `400`
  naming the switch. `GET /api/status` gains
  `deadline.{allow_client,client_set_total,client_clamped_total,client_deadline_exhausted_total}`,
  with a dashboard status line (fa/en).

- **Wave 72 audit fixes** (batch A). Padded finish labels
  are now trimmed at every non-streaming consumer, as the
  streaming consumers already did (wave 71): a
  `" length "` finish no longer lets response healing
  fabricate completeness, `" error "` / `" length "` beside
  a complete tool call no longer converts to a callable
  Anthropic `tool_use` or a completed Responses
  `function_call`, and a `" error "` answer is no longer
  pinned in the prompt cache. Content then
  `finish_reason: "error"` then EOF on the Anthropic and
  Responses stream surfaces is labelled the error it
  states (error event / `response.failed`, 502 row with no
  `stream_truncated` code) instead of truncation, and
  `[DONE]` after an error finish keeps that label and
  never completes. Whitespace-only text, reasoning, and
  refusal no longer count as usable payload (tool-call,
  audio, and verbatim carriers keep the non-empty rule),
  so a blank answer fails over instead of committing the
  stream gate and booking a clean success. The stream
  pump's usable verdict now judges the converted canonical
  chunks, the same chunks and predicate the commit gate
  releases on, ending gate/pump disagreement in both
  directions (an Anthropic citations-only block start,
  whose citations now ride canonical form instead of being
  dropped, gate-failed while the pump booked success; a
  Gemini unknown part's placeholder text committed the
  gate while its EOF failure booked no health); a
  converter-minted error payload likewise books the pump
  failure it already showed the client. Ten regression
  tests, each proven failing pre-fix.

- **Wave 71 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 71, batches A-B): binary
  13,816,248 bytes (13.82 MB / 13.18 MiB), 2060 tests
  (2059 pass / 1 sandbox UDP fail), 71 waves, sampler
  2710 live samples assignment 200, RSS mean
  14.05 MiB, median 13.65 MiB, demo 12 beats exit 0
  in 2.3 s, live catalog 49 entries (17 stated tier,
  41 latency), recorded live totals 10 succeeded of
  175 requests (daily series sums agree: 175/10/165;
  cost_micros 0 with 90 unpriced rows),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet), `/api/status`
  `trace_context` enabled with valid 1 / invalid 0.

- **W3C trace-context propagation** (wave 71 batch B).
  A valid inbound `traceparent` on any inference surface
  (chat, Anthropic messages, `count_tokens`, Responses,
  side endpoints incl. multipart) now propagates: every
  upstream attempt (key rotation, retry, failover; all
  wire formats) carries `00-<trace-id>-<gateway-span>-<01|00>`
  with one gateway span id per client request, the sampled
  flag forwarded faithfully, reserved bits cleared, future
  versions normalized to `00`, and `tracestate` verbatim
  when it validates (single value, at most 1024
  visible-ASCII/tab characters; a bad one drops alone,
  never stored or echoed). Every inference outcome echoes
  `x-vibe-trace-id` plus that outbound `traceparent`
  (success, stream, early-commit, cache hit, routed error,
  pre-routing rejection, wrong method, caught panic `500`),
  overwriting handler/upstream values; both join the CORS
  expose list, `traceparent`/`tracestate` the allow list.
  Strict W3C validation, fail-silent: absent, invalid, or
  multiple headers are ignored, never a `400`, and no
  trace id is ever fabricated. The trace id is stored on
  the usage row (schema v9 nullable `usage.trace_id`,
  additive migration, partial index; cache-hit,
  routed-error, and 499 rows included, `count_tokens`
  books none), returned as `trace_id` on
  `GET /api/usage/recent` rows with an exact-match
  `?trace_id=` filter (malformed/duplicate/combined loud
  `400`s, well-formed unknown empty), appended to the usage
  export, and shown with a copy button in the dashboard
  Recent Request Log (en/fa). Default on
  (`[trace_context] enabled = true`, hot-reloadable;
  `false` strips `traceparent`/`tracestate`/`baggage` at
  ingress and forwards/echoes/stores nothing); `baggage`
  is never forwarded or stored either way (deliberate
  non-goal), the trace never enters the body, cache key,
  prompt log, auth, rate limiting, affinity, or routing,
  and a provider-pinned static header wins per header.
  `/api/status` gains `trace_context.{enabled,valid,invalid}`
  counters; no Prometheus trace-id label. This propagates
  trace context and records the trace id; it does not
  create, store, or export spans, so no span appears in
  any backend until OpenTelemetry export exists.

- **Wave 71 audit fixes** (batch A). `plugins` is now
  enforced on every surface: only chat/Responses
  consumed it, so on Anthropic it rode the unknown-field
  bag (restricting routing to Anthropic candidates and
  forwarding verbatim with healing never running), on
  count_tokens and JSON side endpoints it forwarded
  verbatim, and as a multipart part it forwarded too.
  It is honoured on Anthropic exactly like chat/Responses,
  parsed loud and stripped inert where nothing can heal,
  a multipart `plugins` part is a loud 400, an unknown
  plugin id is loud everywhere, and a plugin entry
  carrying keys beside `id` (e.g. `enabled: false`) is a
  loud 400 instead of silently healing anyway; the
  healing header is likewise validated loud on
  count_tokens and side surfaces. A whitespace-only
  `finish_reason` / `finishReason` / `stop_reason` no
  longer counts as terminal evidence (the wave-70
  empty-string rule's padded sibling masked
  content-then-EOF truncation as a clean success), and
  a padded `"error "` finish reads as the error it
  states. Three regression tests, each proven failing
  pre-fix.

- **Wave 70 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 70, batches A-B): binary
  13,750,072 bytes (13.75 MB / 13.11 MiB), 2035 tests
  (2034 pass / 1 sandbox UDP fail), 70 waves, sampler
  2670 live samples assignment 200, RSS mean
  14.03 MiB, median 13.64 MiB, demo 12 beats exit 0
  in 4.4 s, live catalog 49 entries (17 stated tier,
  41 latency), recorded live totals 10 succeeded of
  174 requests (daily series sums agree: 174/10/164),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet).

- **Bounded response healing** (wave 70 batch B). Opt-in,
  syntax-only, non-streaming-only repair of JSON answers,
  off by default: precedence header
  `x-vibe-response-healing: on|off` (every surface) >
  OpenRouter-compatible body
  `plugins: [{"id": "response-healing"}]` (chat/Responses;
  consumed and stripped before the cache key and any
  upstream send, unknown plugin ids a loud 400 naming the
  id with zero upstream contact) > `[response_healing]
  enabled` (hot-reloadable). Healing with `stream: true`
  is a loud 400 naming the stating surface; healing
  requests bypass the prompt cache get and put (cache
  header `MISS`). Eligible: message string content only
  when JSON was requested (`response_format` /
  `text.format` `json_object|json_schema`, Anthropic
  `output_config.format`) and tool-call argument strings;
  plain text, content-part arrays, refusals, and reasoning
  untouched. Closed repair list only: strip one markdown
  fence, extract one balanced top-level value from prose
  (two candidates unrepairable), remove trailing commas
  outside strings, escape raw control characters inside
  strings, append missing closers (never on a truncation
  finish, never mid-string/mid-number/mid-literal). No
  single quotes, unquoted keys, comments, `NaN`/
  `Infinity`, coercion, or schema repair; a repair is
  accepted only when the result parses (top-level object
  for `json_object` and tool arguments), otherwise the
  original passes verbatim and valid JSON passes
  byte-identical. Opted-in answers carry
  `x-vibe-response-healed: true|false` plus
  `-kinds` when true (CORS-exposed); `/api/status` gains
  cumulative `response_healing.{attempted,healed,
  unrepairable}` counters. Accounting unchanged, no
  content logged, no storage schema change.

- **Wave 69 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 69, batches A-B): binary
  13,703,032 bytes (13.70 MB / 13.07 MiB), 2013 tests
  (2012 pass / 1 sandbox UDP fail), 69 waves, sampler
  2640 live samples assignment 200, RSS mean
  14.03 MiB, median 13.63 MiB, demo 12 beats exit 0
  in 1.9 s, live catalog 49 entries (17 stated tier,
  37 latency), recorded live totals 10 succeeded of
  174 requests (daily series sums agree: 174/10/164),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet).

- **Truncation honesty** (wave 69 batch B, part 2). A
  stream that delivers usable content then EOFs with zero
  terminal evidence is now a truncated failure on every
  surface and upstream format, not a masked clean success:
  terminal evidence is `[DONE]` or any non-null
  `finish_reason` (OpenAI), `message_stop` or a
  `message_delta` stop_reason (Anthropic), `finishReason`
  (Gemini) / `done: true` (Ollama, already truncation
  failures since wave 31). No `[DONE]`, stop/end_turn, or
  `response.completed` is synthesized (the Anthropic
  converter no longer fabricates `finish_reason: "stop"`;
  its reported usage still survives as a usage-only
  chunk); the client gets the surface error frame
  (OpenAI error payload with code `stream_truncated`,
  Anthropic `error` event, Responses `response.failed`),
  the usage row books 502 with error code
  `stream_truncated` and the partial reported/estimated
  usage, health books the pump failure verdict, and the
  stream is never cacheable. Providers closing right
  after their finish chunk (finish_reason, no `[DONE]`)
  remain clean successes.

- **Stream commit gate** (wave 69 batch B, part 1).
  Streaming chat (all three client surfaces, every upstream
  wire format) is now held uncommitted until the first
  usable content chunk: envelope chunks buffer (bounded)
  and replay in order, and a refusal commits as the answer
  it is. An upstream `200` followed by an in-stream error,
  an empty stream, or a stall before any content is an
  ordinary attempt failure instead of a committed `200`
  SSE stream carrying an error frame: the error payload is
  classified by its derived status (`overloaded_error`
  529, `rate_limit_error` 429, auth/permission/not-found/
  invalid-request and Gemini status vocabulary likewise),
  same-candidate retry, key rotation, failover,
  `max_attempts`, request budget, and per-member caps all
  apply unchanged, the attempt trail records it, health is
  booked exactly once (the driver's classifier verdict;
  the pump suppresses its generic verdict for a gated-out
  stream), no usage row is written for the gated attempt
  (the terminal row's failover count includes it), and a
  gated-out attempt neither records nor overwrites a
  session-affinity pin. After the first usable chunk,
  behaviour is unchanged: mid-stream failure is terminal
  with an error frame, no continuation. Client disconnect
  during the gate abandons the attempt (499, no failover,
  no health failure). Caveat: response headers now wait
  for first content, bounded by the first-chunk/stall
  timeouts and the request budget;
  `strategy.stream_early_commit_ms` remains the escape
  hatch for header-timeout proxies — grace expiry commits
  `200` + keep-alives as before (forfeiting gate failover
  after commit), while a gate failure inside the grace
  answers its real HTTP status. No new config knob; side
  operations, cache replays, and pre-warms are not gated.

- **Wave 69 audit fixes** (batch A). Four proven
  findings: (1) Modality PDF detection copied and
  lowercased whole payload strings (up to the body cap)
  to judge a prefix/suffix; it now checks the first
  bytes for a case-insensitive `data:application/pdf`
  prefix plus delimiter and the last four bytes for
  `.pdf`, with identical detection semantics. (2) A
  candidate both modality-unproven and stated
  tool/vision-incapable carried two indistinguishable
  `demoted_capability` explanation entries; modality
  demotion now carries its own `demoted_modality` code
  (dashboard labels in English/Persian included), so
  each demotion reason appears once per candidate.
  (3) PDF-by-URL is now modality evidence: an Anthropic
  document `url` source or an OpenAI `file_url` whose
  path (query/fragment stripped) ends `.pdf` counts at
  the same strength as a `.pdf` filename — `.pdf` only
  in the query/fragment, or a non-pdf path, claims
  nothing. The evidence enumeration is now:
  `input_audio` with data; a
  `file`/`input_file`/`document` part with a
  `data:application/pdf` payload, a stated
  `application/pdf` media type, a `.pdf` filename, or a
  `.pdf`-path `url`/`file_url` (a bare `file_id` claims
  nothing); `video_url`/`input_video`/`video` with a
  url or data. (4) A comment in the assignment ranking
  claimed TTFT samples were streamed successes; the
  predicate deliberately also includes streams that
  failed or disconnected after the first token, and
  the comment now says so (semantics unchanged).

- **Wave 68 numbers sync** (batch C).
  README/ARCHITECTURE and the introduction brief/demo
  synced. Numbers (wave 68, batches A-B): binary
  13,657,528 bytes (13.66 MB / 13.02 MiB), 1996 tests
  (1995 pass / 1 sandbox UDP fail), 68 waves, sampler
  2570 live samples assignment 200, RSS mean
  14.00 MiB, median 13.58 MiB, demo 12 beats exit 0
  in 5.0 s, live catalog 49 entries (17 stated tier,
  37 latency), recorded live totals 10 succeeded of
  173 requests (daily series sums agree: 173/10/163),
  TTFT/throughput still null/0 samples live (no
  qualifying streamed sample yet).

- **Modality proven-capability demotion** (wave 68
  batch B). A chat request carrying pdf, audio, or
  video evidence now prefers candidates whose stated
  `capabilities` prove every required modality
  (`pdf` / `audio_input` / `video_input`). Detection
  is evidence-only over the whole history, mirroring
  image detection: `input_audio` with data; a
  `file`/`input_file`/`document` part with a
  `data:application/pdf` payload, a stated
  `application/pdf` media type, or a `.pdf` filename
  (a bare `file_id` claims nothing);
  `video_url`/`input_video`/`video` with a url or
  data. Proven means the stated set contains the
  whole required set; absence is unknown, never
  stated incapability, so unproven candidates demote
  behind proven ones and nobody is excluded — none
  or all proven, or no evidence, leaves the order
  unchanged. The demotion is the least significant
  bit of the demotion tier (`too_small*4 +
  incapable*2 + modality_unproven`): sort, latency
  ordering, affinity, and `provider.order` stay
  inside tiers, a pin never crosses the modality
  boundary, `require_parameters`/data-policy/price/
  budget/cache key are untouched, side endpoints are
  inert, and the `count_tokens` head mirrors the
  walk (`demoted_capability` explanation and
  `fell_back_past` accounting as for the other
  demotions). This closes the postponed
  PDF/audio/video filtering line in ARCHITECTURE.

- **Wave 68 audit fixes** (batch A). Three proven
  findings: (1) RTK compression scanned every message
  for a verbatim Anthropic counterpart per tool result
  before checking eligibility — many-tiny-tool histories
  were quadratic; eligibility is now decided first and
  the verbatim lookup is one index built per request,
  with identical compression output. (2) `fallbacks`
  (wave 67) was parsed only on the Anthropic surfaces
  and forwarded verbatim on chat, Responses, and JSON
  side endpoints, bypassing the
  `allow_client_model_lists` opt-in; it is now a router
  routing field on every JSON surface — parsed and
  enforced exactly like `models[]` under the same
  opt-in, stripped at ingress, guardrails-exempt like
  `models`/`provider` — and a multipart `fallbacks`
  part is a loud `400`. (3) The SSE decoder re-summed
  every assembled `data:` line for its buffer-cap check
  per line, and both SSE and NDJSON rescanned an
  incomplete line per chunk; the cap charge is now
  incremental and the scanned offset remembered
  (trailing `\r` excluded), cap semantics unchanged.

- **Anthropic `fallbacks` fallback list** (wave 67
  batch B). The OpenRouter Messages spelling —
  `model` plus `fallbacks: [{"model": "b/n"}]`, at most
  three entries carrying only `model` — is now exactly
  the `models[]` list `[model, ...fallbacks]` on
  `/v1/messages` and `/v1/messages/count_tokens`: same
  resolution, gates, cache marker, suffix rules, and
  the same operator opt-in
  (`strategy.allow_client_model_lists`, default off —
  while off a loud `400` naming the switch, nobody
  contacted). It cannot combine with `models`, requires
  `model`, and malformed entries are loud `400`s in the
  Anthropic envelope; `null`/`[]` spell unset. Before,
  `fallbacks` rode the preserved unknown-fields
  carrier: Anthropic-format candidates only, forwarded
  verbatim toward upstreams that define no such field —
  the client's fallback ask was neither honoured nor
  refused. The field is now stripped at ingress and
  never forwarded.

- **Wave 67 audit: discovery trailing-dot / mapped-host
  canonicalization** (batch A). Wave 66 canonicalized
  claimed node bases through URL parsing, but a trailing
  dot (`localhost.`, `pocket.lan.` — insignificant in
  DNS) and an IPv4-mapped IPv6 literal
  (`[::ffff:127.0.0.1]`) still serialized as distinct
  hosts: the same node registered twice under a second
  provider id, `localhost.` was not judged loopback (the
  node token was withheld and its UDP claim rejected),
  and duplicate spellings filled discovery cap slots.
  Claimed bases now fold both spellings to the one
  canonical host, and base selection dedupes on that
  canonical form before the cap.

- **Wave 67 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced. Numbers
  (wave 67, batches A-B): binary 13,630,328 bytes
  (13.63 MB / 13.00 MiB), 1985 tests (1984 pass / 1
  sandbox UDP fail), 67 waves, sampler 2523 live
  samples assignment 200, RSS mean 14.01 MiB, median
  13.58 MiB, demo 12 beats exit 0 in 2.0 s, live catalog
  49 entries (17 stated tier, 37 latency), recorded live
  totals 10 succeeded of 172 requests (daily series sums
  agree: 172/10/162), TTFT/throughput still null/0
  samples live (no qualifying streamed sample yet).

- **Model sort suffixes `:nitro` / `:floor`** (wave 66
  batch B). A trailing `:nitro` or `:floor` on the
  requested model is the OpenRouter slug shorthand for
  `provider.sort: "throughput"` / `"price"` — exactly
  that sort over the base model's own resolved chain
  (combo, `auto` ladder, same-model group, alias target,
  or concrete `provider/model`, inert on a single
  candidate), on chat, Anthropic, Responses, side
  endpoints (JSON and multipart), and `count_tokens`.
  No priority/flex tier is invented and the suffix never
  widens to other providers of the same model. Judging
  is the sort's own evidence discipline: measured decode
  throughput p50 (at least 5 samples to move, unknown
  last, known-bad demoted, inert on side endpoints) for
  `:nitro`, stated/judged price (known-free/subscription
  zero marginal, unknown last, never free) for `:floor`;
  no qualifying data leaves the order standing. Data
  policy, price ceiling, daily budget,
  capability/context demotion, and
  `order`/`only`/`ignore` compose exactly as with the
  spelled-out sort. An exact declared name wins over the
  suffix reading (literal `provider/model:nitro`,
  combo/alias `x:floor`, passthrough upstream ids);
  an unknown base is a loud `404` naming the suffixed
  request and the base before any cache lookup or
  upstream contact; chained suffixes and a conflicting
  spelled-out `provider.sort` are loud `400`s (the
  identical sort is redundant and accepted). With
  `models[]` the suffix may ride `model`/`models[0]` and
  sorts inside each entry's segment; a fallback-entry
  suffix is a loud `400`. Echo, usage, and cache
  identity keep the suffixed spelling; suffixed variants
  are not listed on `/v1/models`.

- **Wave 66 audit: discovery base canonicalization**
  (batch A). Claimed node bases were validated as parsed
  URLs but registered under the raw claim string, so one
  Vibe Local node answering under two spellings (`127.1`
  beside `127.0.0.1`, `LOCALHOST` beside `localhost`)
  registered twice under two provider ids with its models
  duplicated, and the canonical-loopback dedupe never saw
  them as the same node. Discovered bases are now stored
  in the parsed URL's canonical serialization (scheme/host
  lowercased, IPv4 shorthand/hex and IPv6 spellings
  normalized, stated default port dropped), the provider
  id derives from that normalized form, and identical
  canonical bases dedupe to one registration.

- **Wave 66 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced. Numbers
  (wave 66, batches A-B): binary 13,613,112 bytes
  (13.61 MB / 12.98 MiB), 1979 tests (1978 pass / 1
  sandbox UDP fail), 66 waves, sampler 2486 live
  samples assignment 200, RSS mean 13.99 MiB, median
  13.57 MiB, demo 12 beats exit 0 in 3.0 s, live catalog
  52 entries (17 stated tier, 39 latency), recorded live
  totals 10 succeeded of 171 requests (daily series sums
  agree: 171/10/161), TTFT/throughput still null/0
  samples live (no qualifying streamed sample yet).

- **Wave 65 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced; optional
  wave-65 daily-usage-chart demo beat added. Numbers
  (wave 65, batches A-B): binary 13,601,752 bytes
  (13.60 MB / 12.97 MiB), 1972 tests (1971 pass / 1
  sandbox UDP fail), 65 waves, sampler 2446 live
  samples assignment 200, RSS mean 13.96 MiB, median
  13.54 MiB, demo 12 beats exit 0 in 1.7 s, live catalog
  52 entries (17 stated tier, 39 latency), recorded live
  totals 10 succeeded of 170 requests (daily series sums
  agree: 170/10/160), TTFT/throughput still null/0
  samples live (no qualifying streamed sample yet).

- **Daily usage time-series API + dashboard chart** (wave
  65 batch B). `GET /api/usage/daily?days=N` behind the
  `/api/*` admin guard returns one zero-filled entry per
  UTC day for the last `days` days (default 30, hard cap
  366; invalid/duplicate/unknown parameters are loud
  `400`s), today flagged `partial`. Per day: requests,
  succeeded (200-299), failed (>=400 except 499, the
  `totals` classification), prompt/completion/total
  tokens as recorded with `estimated_rows`, priced
  `cost_micros`, and `unpriced_rows` with `cost_is_floor`
  (cost is a floor, not exact, when unpriced rows ride
  the day). Exact across raw rows and the retention
  rollup, which already stored every summed field per
  UTC day, so no schema change and a folded day reads
  identically. The dashboard Costs tab charts the last
  30 UTC days as recorded-request bars (today hatched as
  partial, exact numbers in bar tooltips, honest empty
  state with no fake bars, English/Persian).

- **Wave 65 audit: CLI zero-evidence honesty** (batch A).
  `vibe-router costs` on an empty database printed
  `avg 0ms | p50: 0ms | p95: 0ms | p99: 0ms` (and JSON
  latency zeros) and omitted the TTFT line entirely,
  while the TUI, MCP costs tool, and dashboard all say
  n/a for the same state. Costs text now reads
  `Latency: n/a (no requests yet)`, `--json` latency
  fields are null until a request is recorded, and the
  TTFT/decode line always shows with sample counts
  (`avg n/a (0 samples)` when unmeasured). The CLI cache
  stats likewise read `Hit rate: n/a (no cache traffic
  yet)` instead of a measured-looking 0.0% on zero
  lookups.

- **Wave 64 numbers sync** (batch D). README/ARCHITECTURE
  and the introduction brief/demo synced; dashboard
  TTFT/decode display and assignment chat TTFT ranking
  stated (no longer deferred), recorded latency/TTFT/
  throughput series enumerated in ARCHITECTURE, optional
  wave-64 demo beat added. Numbers (wave 64, batches
  B-C): binary 13,556,504 bytes (13.56 MB / 12.93 MiB),
  1965 tests (1964 pass / 1 sandbox UDP fail; recount:
  `cargo test -- --list` lists 1965 and the batch C full
  run sums to the same, so the wave-63 1963 total was a
  one-test undercount), 64 waves, sampler 2411 live
  samples assignment 200, RSS mean 13.95 MiB, median
  13.52 MiB, demo 12 beats exit 0 in 3.7 s, live catalog
  52 entries (17 stated tier, 39 latency), recorded live
  totals 10 succeeded of 170 requests, TTFT/throughput
  still null/0 samples live (no qualifying streamed
  sample yet). Batch A audit found no proven bug, no
  commit.

- **Dashboard TTFT/decode-speed display, assignment chat
  TTFT ranking** (wave 64 batch B). The dashboard gains
  Avg TTFT and Avg Decode Speed cards (Status and Costs,
  English/Persian) fed by the all-history means, always
  showing the sample count behind each average and
  `n/a` with 0 samples when unknown, never zero; the
  model list shows per-model 24h TTFT/decode (or an
  honest no-samples line) and the usage log shows
  per-request TTFT when stamped. Assignment chat ranking
  now orders by proven TTFT p50 first (at least 5 TTFT
  samples), total-duration p50 behind every
  TTFT-measured candidate, unknown last — the wave-63
  `auto/fast` tiering; TTFT evidence alone activates
  chat ranking, and known-bad demotion is unchanged.
  This closes the wave-63 deferral of both surfaces.

- **Prometheus recorded latency/TTFT/throughput series**
  (wave 64 batch C). `/api/metrics` gains unlabelled
  sum+count counters over retained recorded history:
  `vibe_router_recorded_latency_milliseconds_total` (count is
  `recorded_requests_total` summed over outcomes),
  `vibe_router_recorded_ttft_milliseconds_total` +
  `vibe_router_recorded_ttft_samples_total`, and
  `vibe_router_recorded_throughput_milli_tps_total` +
  `vibe_router_recorded_throughput_samples_total`, so
  `rate(sum)/rate(count)` alerts on windowed mean TTFT or
  decode speed. Sums are exact after retention folding
  (raw + rollup, the same sums behind the summary means);
  throughput is a mean of per-request rates, not aggregate
  tok/s, and zero samples emit 0 + 0 (unknown, never
  fabricated). Recorded-rows-only and TTL-cached like the
  sibling `recorded_*` counters.

- **Wave 63 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced; measured TTFT +
  decode throughput and throughput sort/preference stated,
  stale wave-47/61 throughput-refusal beats corrected.
  Numbers (wave 63, batches A-B): binary 13,551,608 bytes
  (13.55 MB / 12.92 MiB), 1963 tests (1962 pass / 1 sandbox
  UDP fail), 63 waves, sampler 2372 live samples
  assignment 200, RSS mean 13.92 MiB, median 13.50 MiB,
  demo 12 beats exit 0 in 2.1 s, live catalog 52 entries
  (17 stated tier, 39 latency), TTFT/throughput fields
  null/0 samples (rows predate schema v8).

- **Wave 63 audit fixes** (batch A). `models[]` candidate
  indices and side-gate restamp corrected; loopback bind
  spellings `localhost.` and `::ffff:127.0.0.1` keep the
  Host guard; persisted-rate listing honesty for
  `free`/`effective_input`; readiness storage ping fails
  fast.

- **Measured TTFT + decode throughput, throughput
  sort/preference** (wave 63 batch B). Usage rows gain a
  nullable `ttft_ms` (schema v8, additive migration):
  time from the serving send's dispatch to its first
  content-bearing streamed chunk (content/reasoning/tool
  deltas count; role-only, keep-alive, and usage-only
  chunks do not; a reasoning-only stream's first reasoning
  delta is its TTFT). Non-streaming serves, cache hits,
  and failed attempts book null, never zero or total
  latency dressed as TTFT; a client disconnect after the
  first token keeps its TTFT sample. Trailing-24h measured
  aggregates gain `ttft_p50_ms`/`ttft_samples` and
  `throughput_p50_tps_milli`/`throughput_samples`:
  throughput samples come only from streamed serves with
  reported (non-estimated) completion tokens, at least 16
  tokens over a decode window (`latency_ms - ttft_ms`) of
  at least 500 ms, completed serves only (a disconnect
  with reported usage counts; estimated usage never
  does). Rollups keep TTFT/throughput sum/count so
  all-history means stay exact after folding. Combo
  latency ordering and `auto/fast` order by TTFT p50 when
  a candidate has at least 5 TTFT samples, falling back
  to total-duration tiering behind TTFT-measured
  candidates; known-bad demotion unchanged.
  `provider.sort: "throughput"` and
  `provider.preferred_min_throughput` (number or
  `{"p50": n}` tokens/sec) are no longer loud 400s: they
  judge measured decode p50 inside the existing
  (demotion-tier, order-rank, list-rank) segments, at
  least 5 throughput samples to move, unknown last/middle,
  nobody excluded, affinity never defeating them, inert
  on side endpoints; stated p75/p90/p99 throughput
  cutoffs stay loud 400. The measured-stats feed now runs
  always so the per-request throughput surfaces work
  without anyone listing models. `/v1/models` entries and
  the health measured block expose the four measured
  fields (null for stated figures); usage rows/export
  carry `ttft_ms`; costs JSON/human output carries TTFT/
  throughput sample counts and means. Dashboard display
  of the new figures is deferred; assignment chat ranking
  still orders by total latency.

- **Wave 62 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced; unauthenticated
  health probes (`/health/live`+`/healthz`,
  `/health/ready`+`/readyz`, readiness never claiming
  upstream health) and `GET /v1/models/{id}` retrieve
  under the same read-only auth stated, wave 62 audit
  fixes stated (empty rerank `billed_units` no longer
  shadowing a stated bill, guardrails routing-field
  exemption, speaker multipart mixing, `count_tokens`
  malformed-ceiling carrier loud, null
  `preferred_max_latency` percentiles spell unset,
  refused preflight mints no request-id, filename
  singletons rejected). Numbers (wave 62, batches A-B):
  binary 13,424,952 bytes (13.42 MB / 12.80 MiB), 1943
  tests (1942 pass / 1 sandbox UDP fail), 62 waves,
  sampler 2310 live samples assignment 200, RSS mean
  13.91 MiB, median 13.50 MiB, demo 12 beats exit 0 in
  3.7 s, live catalog 52 entries (17 stated tier, 39
  latency).

- **Unauthenticated health probes, models retrieve**
  (wave 62 batch B). `GET /health/live` (alias
  `/healthz`) answers `200 {"status":"ok"}` while the
  process serves, with no auth, no dependency checks,
  and no inventory/config/version detail;
  `GET /health/ready` (alias `/readyz`) answers `200`
  only when config is loaded, storage answers a cheap
  bounded ping (writer liveness plus `SELECT 1` under a
  500 ms lock bound), and the shutdown drain has not
  begun, else `503` with a fixed-vocabulary reason
  (`storage_unavailable` / `draining`). Readiness never
  claims upstream/provider health. On a loopback bind
  the probes keep the DNS-rebinding Host guard even on a
  keyed server. The Dockerfile `HEALTHCHECK` now curls
  `/health/ready` instead of the keyed `/v1/models`,
  which 401'd forever once `server.api_keys` /
  `admin_keys` were set and restart-looped a healthy
  gateway. `GET /v1/models/{id}` (OpenAI
  models.retrieve, rest-of-path id) returns exactly the
  listing entry for that id under the same read-only
  auth, combos and auto models included; unlisted ids
  are an honest `404` (`model_not_found`).

- **Wave 61 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced;
  `preferred_max_latency` soft stated-p50 tiering and the
  honest `preferred_min_throughput` / p75+ refusal stated,
  finish-lock choice-identity, multipart bracket-index
  spellings, and null rerank `search_units` honesty
  stated. Numbers (wave 61, batches A-B): binary
  13,401,464 bytes (13.40 MB / 12.78 MiB), 1931 tests
  (1930 pass / 1 sandbox UDP fail), 61 waves, sampler
  2272 live samples assignment 200, RSS mean 13.91 MiB,
  median 13.48 MiB, demo 12 beats exit 0 in 1.6 s.

- **Soft latency preference** (wave 61 batch B).
  `provider.preferred_max_latency` (OpenRouter spelling: a
  number of seconds, or `{"p50": seconds}`) tiers each
  routing segment by catalog-stated p50 latency —
  stated at/under the ceiling first, unknown next
  (unknown neither meets nor misses), stated over last —
  stable within tiers, after any `sort`/measured-latency
  ordering, never excluding anyone and never defeating
  explicit `order`, demotion tiers, or `models[]` rank;
  affinity promotion and the `count_tokens` head follow
  it. A stated `p75`/`p90`/`p99` cutoff and any
  `provider.preferred_min_throughput` threshold are loud
  `400`s naming the missing stated data (no percentile
  beyond p50 and no throughput figure exist to judge by;
  `null`/`{}` spell unset), replacing the generic
  unsupported-key error. Both keys ride the canonical
  preference marker in the prompt-cache key and are
  stripped before any upstream send.

- **Wave 61 audit fixes** (batch A). The stream finish
  lock now follows the choice identity (explicit `index`,
  else chunk position) instead of the array position
  alone: interleaved choices each sitting at position 0
  no longer suppress each other's promotion or let a
  locked choice promote from a new position, live or on
  stream-cache replay (cache metadata carries the locked
  choice identities; a huge explicit index no longer
  wraps into a small choice's identity). Multipart
  bracket-index spellings of known fields (`model[0]`,
  `provider[max_price]`, `image[0]`, …) are loud `400`s
  like the `[]` spellings wave 60 rejected; only the
  exact `[]` spelling of the genuine array fields stays.
  A `null` rerank `meta.billed_units.search_units` states
  nothing and no longer shadows a stated
  `usage.search_units` bill.

- **Wave 60 numbers sync** (batch C). README/ARCHITECTURE
  and the introduction brief/demo synced; finish-lock
  honesty stated in the normalization feature text
  (non-allowlisted terminal labels locked through
  Anthropic/Responses egress and cache hit/replay),
  request-id stated in the ARCHITECTURE operational
  list. Numbers (wave 60, batches A-B): binary
  13,381,624 bytes (13.38 MB / 12.76 MiB), 1925 tests
  (1924 pass / 1 sandbox UDP fail), 60 waves, sampler
  2225 live samples assignment 200, RSS mean 13.89 MiB,
  median 13.46 MiB.

- **End-to-end request-id correlation** (wave 60 batch B).
  Every inference request (chat, Anthropic messages,
  `count_tokens`, Responses, and the side endpoints) is
  minted a server-generated id at ingress (`vr_` + 32
  lowercase hex chars) before auth, permits, body parsing,
  or routing, and every outcome carries it on both
  `x-vibe-request-id` and the `x-request-id` alias:
  success, stream, early-commit, cache hit, routed error,
  pre-routing rejection, wrong method, even a caught
  panic 500 (CORS preflights and non-inference reads mint
  nothing; both spellings are CORS-exposed). An inbound
  `x-request-id` is never adopted, stored, or forwarded
  upstream, and the id is never part of the prompt-cache
  key. The same value is stored on the usage row
  (schema v7: nullable `usage.request_id` plus a partial
  index, additive migration; pre-v7 rows read `null`),
  including cache-hit, routed-error, and 499 disconnect
  rows; `count_tokens` is header-only and books no row.
  Lookup: `request_id` on every `GET /api/usage/recent`
  row, an exact-match `?request_id=` filter there
  (malformed or duplicate parameters are loud `400`s; a
  well-formed unknown id is an empty list), a `request_id`
  column appended to the usage export (CSV/JSONL), and
  the dashboard Recent Request Log shows the id with a
  copy affordance (English/Persian).

- **Wave 60 audit fixes** (batch A). The finish lock now
  holds through every egress and the cache: Anthropic and
  Responses converters (JSON and stream) honor the
  translator lock (`end_turn` / `incomplete`, marker never
  emitted), and cache entries carry the locked choice
  positions as metadata reapplied on hit/replay, so a
  Gemini `OTHER` turn beside a complete call is never
  callable live, cached, streamed, or replayed. The
  unit-rate price ceiling is operation-aware: only the
  unit side the served operation bills fails closed;
  chat, auto combos, and assignment ignore unit sides.
  An explicit-zero unit rate beside an absent quantity
  prices the token component instead of booking unpriced.
  The side usable gate requires every entry usable
  (embeddings/images/rerank/moderations, segment shape
  for transcriptions) and a rerank `index` that reads as
  a non-negative integer. Multipart `[]` spellings of
  known singleton/routing fields are a loud 400 (only
  `image[]`, `timestamp_granularities[]`, `include[]`
  keep the spelling). A pool-less configured header
  secret that cannot resolve emits
  `provider.secret_unresolvable` once per attempt
  (counts 0/0, `count_tokens` still silent, no env name
  or file path in the payload).

- **Wave 59 numbers sync** (batch C). README/ARCHITECTURE,
  release draft, design-doc schema-version wording, and the
  introduction brief/demo synced (wave 57/58 history
  corrected, unit pricing stated, demo beat 11 narrated).
  Numbers (wave 59, batches A-B): binary 13,333,720 bytes
  (13.33 MB / 12.72 MiB), 1909 tests (1908 pass / 1 sandbox
  UDP fail), 59 waves, sampler 2162 live samples assignment
  200, RSS mean 13.85 MiB, median 13.45 MiB.

- **Wave 59 audit + `provider.secret_unresolvable`**
  (batches A-B). Finish-promotion allowlists now hold
  through the composed pipeline: translators lock a
  non-allowlisted terminal label mapped to `stop`
  (Gemini `OTHER`, Ollama `load`, unknown Anthropic stop
  reason) so the generic normalizer cannot re-promote a
  blocked/failed turn to callable `tool_calls` (marker
  stripped before client/cache). Side usable gate:
  embeddings/rerank/moderations junk entries (`[{}]`,
  `[null]`) fail over like images/translations. A nonzero
  unit-side persisted rate fails closed under any stated
  per-token price ceiling instead of judging 0/0.
  Multipart singular+array spellings of
  `timestamp_granularities`/`include` no longer mix.
  `config validate` enforces the runtime 64 KiB
  secret-file cap with a bounded read. New webhook event
  `provider.secret_unresolvable`: a configured secret
  that cannot be resolved for one pooled attempt emits a
  warning (paced 30 minutes per provider like
  `provider.auth_failed`, rides `alerts.provider_events`),
  counts as-is, no upstream status, never the env var
  name or file path; pool-less attempts still emit
  nothing.

- **Wave 58 numbers sync** (batch C). README/ARCHITECTURE
  and introduction brief/demo synced. Numbers (wave 58,
  batches A-B): binary 13,323,064 bytes (13.32 MB /
  12.71 MiB), 1908 tests (1907 pass / 1 sandbox UDP fail),
  58 waves, sampler 2117 samples assignment 200, RSS mean
  13.86 MiB.

- **Unit-side pricing for side operations** (wave 58
  batch B). Persisted operator rates gain four optional
  unit sides — `image_micros` (per returned image),
  `speech_char_micros` (per 1M speech input characters),
  `transcription_second_micros` (per transcription second;
  stated `usage.seconds`, millis internally),
  `search_unit_micros` (per rerank search unit, fractional
  included) — via `POST /api/rates` / `GET /api/rates` and
  `vibe-router rates set --image-micros /
  --speech-char-micros / --transcription-second-micros /
  --search-unit-micros` (also shown by `rates list`).
  Additive SQLite columns (schema v6: nullable unit rates
  on `rates`, nullable stated quantities on `usage`,
  surfaced on `/api/usage/recent` and the usage export);
  old rows read unstated/absent. Only stated/known
  quantities price: returned `data[]` length (not
  requested `n`), speech input Unicode scalars sent
  upstream, stated `usage.seconds`, stated `search_units`
  (Cohere `meta.billed_units` or `usage.search_units`).
  Mixed token + unit bills sum both components in one
  rounding; either component unrated, an absent rate, or
  an absent quantity books unpriced, never $0 (an explicit
  `0` unit rate states that side free, e.g. token-billed
  images — note token-priced image/rerank/transcription
  answers that also state a unit quantity now need the
  unit side stated, `0` included, instead of pricing
  tokens alone). Usage row, cost header, and body
  `usage.cost_micros` carry the same figure. A model with
  only a unit rate no longer reads free to the
  daily-budget gate on side operations; chat pricing is
  unchanged. No dashboard rates surface exists, so the
  dashboard is untouched.

- **Wave 58 audit fixes** (batch A). Alert webhooks: the
  webhook secret resolves once at sink construction and on
  config reload (a same-config reload re-resolves, so
  rotation lands there), never synchronously on the
  provider-event request path, and enqueue checks queue
  capacity before consulting the cached secret; a stated
  secret that cannot resolve still drops fail-closed.
  `config validate` now resolves `alerts.webhook_secret`
  in both its env and file secret scans, and an
  empty/whitespace literal `webhook_secret` is a config
  error instead of dropping every alert at resolve time.
  Budget alert cooldowns are scoped by day plus cap
  (plus threshold percent for `budget.threshold_crossed`),
  so raising the cap or changing the threshold mid-day
  alerts for the new line. Tool-call finish promotion is
  allowlisted in Gemini (`STOP` only), Anthropic-upstream
  (`end_turn`/`stop_sequence`/`pause_turn`/`tool_use`),
  and Ollama (`stop` only) translation: other terminal
  labels (Gemini `OTHER`/`LANGUAGE`/unspecified, Ollama
  `load`/`unload`, unknown Anthropic stop reasons) no
  longer become callable `tool_calls` beside a named
  call, and a whitespace-only tool-call id or name is
  not a complete identity anywhere promotion is decided.
  Multipart side surfaces reject duplicate known singleton
  fields (audio `language`/`prompt`/`response_format`/
  `temperature`/`chunking_strategy` and the singular
  array spellings; edits `size`/`quality`/
  `response_format`/`user`/`background`/`input_fidelity`/
  `output_format`/`output_compression`/`partial_images`)
  instead of forwarding both copies for the upstream
  parser to choose between, and image edits take a single
  image spelling: one `image` part or one or more
  `image[]` parts, not repeated `image` or both. The side
  usable-payload gate requires a real payload: image
  generations/edits need a `data` entry with non-empty
  `b64_json` or `url`, and audio translations (and
  transcriptions) need a `text` string or a non-empty
  `segments` array with a text-bearing segment, so
  `data: [{}]` and `segments: []` fail over as unusable
  2xx answers instead of booking empty successes.

- **Wave 57 numbers sync** (batch D). README/ARCHITECTURE
  numbers sync to wave 57; introduction brief/demo numbers
  updated to match. Numbers (wave 57, batches A–D): binary
  13,282,872 bytes (13.28 MB / 12.67 MiB), 1898 tests
  (1897 pass / 1 sandbox UDP fail), 57 waves, sampler 2031
  assignment-200 one-minute samples (mean RSS 13.89 MiB,
  median 13.48 MiB, range 7.6–20.6 MiB,
  2026-12-18T15:05Z–2026-12-20T03:13Z; 2 redeploy-moment
  000 rows, 17 pid-0 rows), live models 55 entries (17
  with stated tier, 38 with a latency figure,
  feed-dependent), assignment 200.

- **Wave 57 cache caller partition** (batch C). New opt-in
  `[cache] partition_by_client_key = true` (default `false`,
  hot-reloadable) partitions prompt/stream cache entries per
  presenting client key, closing the wave 52 residual that
  the cache was shared across client keys: one caller's
  cached answer no longer replays to another on the chat
  (JSON and stream), Anthropic, or Responses surfaces,
  while the same caller still shares across surfaces. The
  partition keys on the affinity salt (truncated hash of
  the presented key material; the raw key never enters the
  cache key or any stored state), domain-prefixed into the
  existing SHA-256 key. Default off passes no caller and
  the key is byte-identical to before (pinned by hash), so
  the shared cache is unchanged; open mode has no caller
  identity and stays shared even with the flag on.
  Duplicate configured keys share one partition and a
  key-list reorder keeps partitions (material, not slot);
  rotating a key cold-starts that caller's partition, key
  material being the interim identity until named clients
  land. The self-asserted `x-vibe-role` header is not a
  partition axis. Toggling needs no purge of its own
  (other-partition entries simply miss), but a successful
  hot reload purges the cache as it always has, so a
  toggle starts cold either way and no cross-partition
  entry can hit after it.

- **Wave 57 tool-call finish-reason normalization** (batch B).
  Free OpenAI-compatible providers that stream complete tool
  calls but end `finish_reason: "stop"` no longer stall
  agents: the terminal label is promoted to `tool_calls`
  (per choice, identity fragments assembled by index) on
  OpenAI chat streaming and non-streaming, to
  `stop_reason: "tool_use"` on the Anthropic surface
  (streaming and non-streaming), and in Anthropic/Gemini/
  Ollama upstream translation (`end_turn`/`STOP`/`stop`
  beside a complete call). The Responses surface has no
  label to promote (`stop` and `tool_calls` both complete
  with the function-call item present; pinned by test), and
  an `error` finish there now fails the response instead of
  completing a callable item. Only the label moves: a
  complete call means id and name seen (or a named legacy
  `function_call`), malformed arguments are never repaired,
  no ids are synthesized beyond existing behaviour, and
  `length`/`content_filter`/`error` finishes always win, so
  a truncated or failed call never becomes callable; a
  nameless call never promotes. Cached responses store the
  normalized body/frames and pre-existing cache entries
  replay normalized. Observable, not silent: non-streaming
  successes and cache hits (JSON and stream-cache replay)
  carry `x-vibe-finish-reason-normalized: tool_calls`,
  consistent with `x-vibe-dropped-fields` and CORS-exposed;
  live streams cannot carry it (headers precede the
  terminal chunk, like the cost header), so the relay logs
  the promotion and flags the stream outcome. Usage, cost,
  affinity, and budget accounting are unchanged.

- **Wave 57 audit fixes** (batch A). Alert webhooks:
  `provider.exhausted` cooldowns are expiry-based (the
  expiry is stored at reserve), so a new exhaustion after
  a short reopen is no longer suppressed by its own longer
  reopen and a repeat inside a long reopen no longer
  re-fires; auth-failed/budget pacing and drop rollback are
  unchanged. Delivery classifies from the status alone
  without draining the response body (fresh client per
  attempt, so a stalling body no longer holds the
  sequential worker), and a 429/503 `Retry-After`
  (delta-seconds or HTTP-date) floors the retry delay,
  clamped to 60s so one receiver cannot stall the queue.
  Multipart: `_vibe_*` parts are a loud 400 on
  transcriptions/translations/edits like `models`/
  `provider` (and drop at encode as the second lock);
  duplicate undefined `file` parts on image edits are a
  loud 400 instead of silently dropping at encode; a bare
  CR/LF in a filename or content-type is rejected at parse
  instead of being silently stripped upstream. Capability
  vocabulary: bare `translation`/`translations` no longer
  state `audio_translations` (ambiguous with text
  translation); `audio_translation`/`speech_translation`
  keep working.

- **Wave 56 numbers sync** (batch C). README/ARCHITECTURE
  numbers sync to wave 56; introduction brief/demo numbers
  updated to match. Numbers (wave 56, batches A–C): binary
  13,249,272 bytes (13.25 MB / 12.64 MiB), 1873 tests
  (1872 pass / 1 sandbox UDP fail), 56 waves, sampler 1941
  assignment-200 one-minute samples (mean RSS 13.89 MiB,
  median 13.48 MiB, range 7.6–20.6 MiB,
  2026-12-18T15:05Z–2026-12-20T01:37Z; 2 redeploy-moment
  000 rows, 16 pid-0 rows), live models 55 entries (17
  with stated tier, 38 with a latency figure,
  feed-dependent), assignment 200.

- **Wave 56 provider webhook events** (batch B). The
  `[alerts]` webhook gains the two provider transition
  events, emitted by the transport where the key-pool mark
  happens through core's non-blocking `ProviderEventSink`
  trait (the server alert sink implements it, wired in
  `build_router` like `with_health`; emission never blocks
  or fails the request path): `provider.auth_failed` when
  a pooled key is retired on a 401/403 key fault, and
  `provider.exhausted` when a mark (auth retirement, 429
  cooldown, proactive/stream-failure pacing) leaves zero
  healthy keys. No per-request events; pool-less attempts
  and missing-secret rotations record no mark and emit
  nothing. Cooldown per (event, provider): auth failures
  at most once per 30 minutes, exhaustion until the
  earliest reopen clamped to [60s, 24h]; repeats are
  suppressed and counted, and a dropped alert (full queue,
  unresolvable secret) rolls its cooldown back under the
  60s negative cooldown so it can refire. New
  `alerts.provider_events` toggle (default `true`,
  mirroring `budget_events`; the webhook itself stays
  opt-in — no URL, nothing spawns; hot-reload applies
  live). Payloads carry provider id, upstream status,
  healthy/total key counts, reopen seconds, and timestamp
  — never a key index, identity, secret, model, or prompt.
  `GET /api/status` reports the `provider_events` toggle
  beside `budget_events`. No dashboard surface lists alert
  events, so no UI change.

- **Wave 56 audit fixes** (batch A). Guardrails: the
  multipart `file` audio-bytes exemption is scoped to
  transcriptions/translations, so an undefined `file` part
  on image edits (forwarded verbatim) PII-scans like any
  other part instead of riding unscanned. Alert webhooks:
  the always-blocked address table unwraps NAT64
  (`64:ff9b::/96`), local-use NAT64 (`64:ff9b:1::/48`,
  refused outright), 6to4 (`2002::/16`), and Teredo
  embeddings, so a metadata address dressed as IPv6 is
  rejected even with `allow_private_targets`, as a literal
  and as a DNS answer. A dropped budget alert now starts a
  60s negative cooldown (distinct from the day cooldown,
  which stays unconsumed; a config change clears it), so
  `dropped_total` and the warn log count alerts, not
  per-request attempts. Webhook delivery retries transient
  DNS resolution failures (timeout, lookup failure, empty
  answer) instead of failing permanently; private/metadata
  answers stay permanent. Usage extraction: a stated token
  field in a float/string/negative/boolean spelling is
  unpriced on every operation, chat included, not only
  rerank (provably-zero spellings stay zero). Multipart
  `Content-Disposition` splitting is quote-aware, so
  `filename="a;b.png"` survives intact. Test-ping
  `Retry-After` is the ceiling of the remaining window,
  never a truncation into it.

- **Wave 55 numbers sync** (batch C). README/ARCHITECTURE
  numbers sync to wave 55; introduction brief/demo numbers
  updated to match. Numbers (wave 55, batches A–C): binary
  13,239,576 bytes (13.24 MB / 12.63 MiB), 1859 tests
  (1858 pass / 1 sandbox UDP fail), 55 waves, sampler 1900
  assignment-200 one-minute samples (mean RSS 13.87 MiB,
  median 13.48 MiB, range 7.6–20.6 MiB,
  2026-12-18T15:05Z–2026-12-20T00:56Z; 2 redeploy-moment
  000 rows, 16 pid-0 rows), live models 55 entries (17
  with stated tier, 38 with a latency figure,
  feed-dependent), assignment 200.

- **Wave 55 media parity** (batch B). `POST /v1/images/edits`
  and `POST /v1/audio/translations` join the side surfaces,
  OpenAI-shaped passthrough gated on the stated
  `images_edits` / `audio_translations` capabilities (never
  inferred, honest `404` when nothing states them, no
  upstream contact). Both are multipart through the
  generalized transcription handler: bounded parser,
  exactly one plain `model` part (rewritten per candidate
  across failover), `models`/`provider` parts a loud `400`,
  26 MiB upload bound, `stream: true` rejected. Edits
  require at least one non-empty `image`/`image[]` part
  (every part forwards verbatim), exactly one non-empty
  capped `prompt`, at most one non-empty `mask`, `n` 1–10;
  translations exactly one non-empty `file`. Auth, budget,
  price ceiling, data policy, failover, usage, and
  telemetry flow through the shared side route; guardrails
  PII-scan the edits prompt (image bytes exempt); usage
  records under `images/edits` / `audio/translations` from
  stated token counts only; translation text answers ride
  the transcription content-type allowlist; edits JSON gets
  the generations `created`/model-echo treatment.

- **Wave 55 audit fixes** (batch A). A dropped budget alert
  (unresolvable webhook secret, full queue) no longer
  consumes the once-per-day cooldown — the reservation
  rolls back when enqueue drops, so the event fires once
  the cause clears. Webhook delivery now applies the
  guard's fake-IP DNS exemption (198.18.0.0/15 and
  documentation ranges allowed as DNS answers; literals
  stay blocked, metadata/link-local always blocked). The
  daily-budget snapshot carries its own `day_start`, so a
  budget alert evaluated across UTC midnight scopes to the
  spend's day. `POST /api/alerts/test` is rate-limited to
  one queued ping per 5s (`429` + `Retry-After`) so test
  pings cannot starve real alerts. Rerank: a stated token
  field in a float/string spelling (`40.0`, `"40"`) is
  unpriced, never read as zero beside a priced other side
  (only a provably-zero spelling is zero, mirroring
  `search_units`).

- **Wave 54 numbers sync** (batch C). README/ARCHITECTURE
  numbers sync to wave 54 and ARCHITECTURE gains the
  webhook-alerts operational bullet (README/CHANGELOG
  already carried it from batch B); introduction
  brief/demo numbers updated to match. Numbers (wave 54,
  batches A–C): binary 13,211,384 bytes (13.21 MB /
  12.60 MiB), 1849 tests (1848 pass / 1 sandbox UDP
  fail), 54 waves, sampler 1875 assignment-200
  one-minute samples (mean RSS 13.87 MiB, median
  13.48 MiB, range 7.6–20.6 MiB,
  2026-12-18T15:05Z–2026-12-20T00:31Z; 2
  redeploy-moment 000 rows, 16 pid-0 rows), live
  models 55 entries (17 with stated tier, 38 with a
  latency figure, feed-dependent), assignment 200.

- **Wave 54 webhook alerts** (batch B). Opt-in `[alerts]`
  operator webhook: `budget.threshold_crossed` /
  `budget.exhausted` (once per UTC day each, threshold
  percent configurable, default 80) and `test.ping` via
  admin `POST /api/alerts/test`; `GET /api/status` reports
  `alerts` delivery counters. HMAC-SHA256 signing over
  `{timestamp}.{raw_body}`, bounded queue (64, drop+count),
  4 attempts (408/429/5xx/transport retry only), 10s per
  attempt, no redirects, at-least-once in-process (queued
  alerts lost on restart; dedupe on event id). SSRF policy:
  public `https` by default, loopback/private + local
  `http` only with `allow_private_targets = true`,
  metadata/link-local/credentialed/fragment URLs always
  rejected, DNS answers checked and pinned at delivery.
  Payloads carry operator facts only. Provider
  exhausted/auth-failed events deferred (no clean
  server-side hook in v1).

- **Wave 54 audit fixes** (batch A). Rerank: a nonzero
  `meta.billed_units.search_units` bill — any spelling
  (`1`, `1.0`, `"1"`) — stays unpriced beside a
  nonzero/cache-only top-level `usage` object too, not
  just beside billed tokens; an explicit-zero `usage`
  beside `meta.tokens` prices the meta tokens, not $0.
  Usage export: `x-vibe-export-retention-truncated`
  states whether retention-folded history sits inside
  the requested range; duplicate query params are loud
  `400`s; an over-cap `limit` past u32 clamps to 10,000;
  the CSV formula guard sees through leading
  whitespace/control characters and covers `|`; the
  README auth claim is scoped to the actual `/api/*`
  guard (admin key only when `server.admin_keys` is
  configured). A cache hit for a client `models[]` list
  no longer carries the combo-strategy header, and
  cache-hit rows store their combo (plus strategy on a
  direct combo hit) for the export.

- **Wave 53 design docs + numbers** (batch C).
  `docs/design/weighted-combo-strategy.md` and
  `docs/design/per-combo-budget.md` record the decisions
  an implementation needs — weighted: smooth vs batch
  algorithm (smooth recommended), weight surface
  (parallel `weights` array recommended), zero-weight as
  drain, sticky rejected under smooth; per-combo budget:
  daily micros mirroring the global cap (recommended),
  restrict-to-known-free vs hard-fail, placement on the
  combo, `combo_daily_budget_exceeded` error code, and
  name-identity/attribution rules. Design only, no
  implementation. README/ARCHITECTURE numbers sync to
  wave 53 (the introduction brief/demo script carry no
  wave-53 number changes in-repo; demo beats unchanged).
  Numbers (wave 53, batches A–C): binary 13,084,216
  bytes (13.08 MB / 12.48 MiB), 1835 tests (1834 pass /
  1 sandbox UDP fail), 53 waves, sampler 1820
  assignment-200 one-minute samples (mean RSS
  13.84 MiB, median 13.49 MiB, range 7.6–20.6 MiB,
  2026-12-18T15:05Z–2026-12-19T23:34Z; 2
  redeploy-moment 000 rows, 15 pid-0 rows), live
  models tracked 55, assignment roles boss 7 / chat 7 /
  code 8 / debug 7 (feed-dependent).

- **Usage/audit export** (wave 53 batch B).
  `GET /api/usage/export?format=csv|jsonl&from_ms=&to_ms=&limit=`
  (admin auth) downloads chronological usage rows in the
  inclusive epoch-ms range, bounded (default 1,000, max
  10,000) with `x-vibe-export-rows` /
  `x-vibe-export-truncated` stating the cap. Existing
  usage fields only — no prompt content exists in a row
  to leak; CSV is RFC 4180-quoted with a
  spreadsheet-formula guard.

- **Wave 53 audit fixes** (batch A). Session affinity is
  exempt server-side on a directly requested round-robin
  combo (no marker, no prompt-cache skip, stray affinity
  headers inert; a client `models[]` list keeps
  affinity). `member_budget_exhausted` survives the
  `/api/usage/recent` route pick-list. Rerank: an
  explicit-zero `usage` object no longer overrides
  authoritative `meta.billed_units`, and a mixed
  search+token bill stays unpriced instead of pricing
  the tokens and silently dropping the search charge.
  The dashboard combo editor sends a cleared description
  as explicit `null` (omit preserved the stored one).
  CORS exposes `x-vibe-router-combo-strategy`,
  `x-vr-combo-strategy`, and `x-vibe-count-tokens`;
  `count_tokens` on a round-robin combo carries the
  combo-strategy header.

- **Wave 52 numbers + exact-cache honesty** (batch C).
  The prompt cache was audited against exact-match
  honesty criteria and found already correct in
  mechanism (whole-body key, HIT/MISS header, weak-200
  and fallback-served answers never stored, purge on
  identity change, `Cache-Control: no-cache`/`no-store`
  bypass): no new cache feature. The semantics are now
  stated plainly in the README and pinned by test —
  exact repeats replay verbatim including
  `temperature > 0` and tool-call answers, and the cache
  is shared across client keys/roles (partition before
  multi-tenancy). README/ARCHITECTURE and the
  introduction brief/demo script sync to wave 52.
  Numbers (wave 52, batches A–C): binary 13,054,552
  bytes (13.05 MB / 12.45 MiB), 1830 tests (1829 pass /
  1 sandbox UDP fail), 52 waves, sampler 1787
  assignment-200 one-minute samples (mean RSS
  13.82 MiB, median 13.48 MiB, range 7.6–20.6 MiB,
  2026-12-18T15:05Z–2026-12-19T23:01Z; 2
  redeploy-moment 000 rows, 15 pid-0 rows), live
  catalog 55 entries / tier 17 / latency 38
  (feed-dependent).

- **Dashboard combo strategy picker** (wave 52 batch B).
  The combo list badges each declared combo's strategy
  (`round-robin ×N` or `fallback`, English/Persian);
  Edit populates name/description/models/strategy/sticky
  — file combos included, with a shadows-file warning —
  and the editor gains a fallback/round-robin select
  with the sticky-batch number disabled under fallback.
  Saving sends the strategy explicitly (fallback sends
  nulls, clearing any stored round-robin). The usage
  log names each row's operation and, for round-robin
  serves, its combo strategy (`route.combo_strategy`/
  `sticky_limit` now pass through `/api/usage/recent`);
  `vibe-router combos` gains a STRATEGY column.
  Portrait 390px QA in both languages.

- **Wave 52 audit fixes** (batch A). Rerank
  `meta.billed_units` is authoritative when present: a
  search-units bill (search-only, or zero tokens beside
  a search unit) stays unpriced even when `meta.tokens`
  states counts. Runtime-combo preserve-on-omit falls
  back to the effective file combo being shadowed, and
  an explicit fallback/null strategy drops a
  merely-preserved sticky batch instead of 400ing
  (explicit fallback + explicit sticky stays loud).
  Side-operation usage derives a missing side from
  `total_tokens` by saturating subtraction (total alone
  stays prompt-side; chat unchanged). Duplicate stored
  round-robin members dedupe order-preserving for
  rotation. The identity fingerprint includes combo
  strategy + sticky batch. Cache hits on a round-robin
  combo carry `x-vibe-router-combo-strategy` like a
  routed serve, and deleting a runtime combo drops its
  rotation cursor. Side operations share the chat
  rotation cursor (documented).

- **Wave 51 numbers + round-robin demo/intro sync**
  (batch C). The zero-key demo gains a third mock upstream
  (healthy `mock-peer`, `VIBE_DEMO_PEER_PORT`) and a
  `demo-round-robin` combo (`strategy = "round_robin"`,
  `sticky_limit = 1`): beat 10 sends four distinct prompts
  (identical repeats could cache-hit, and cache hits never
  consume the sticky batch) and asserts the provider
  alternates backup/peer/backup/peer with
  `x-vibe-router-combo-strategy: round_robin` on every
  response — rotation as stated strategy between two
  healthy members, not failover. Embeddings/dashboard
  beats renumber to 11/12; all 12 beats asserted against
  the deployed wave-51 binary. README/ARCHITECTURE and
  the introduction brief/demo script sync to wave 51.
  Numbers (wave 51, batches A–C): binary 13,038,360 bytes
  (13.04 MB / 12.43 MiB), 1823 tests (1822 pass / 1
  sandbox UDP fail), 51 waves, sampler 1744 live samples
  (mean RSS 13.83 MiB, median 13.48 MiB, range
  7.6–20.6 MiB, assignment 200 on 1743/1744 live rows,
  15 pid-0 rows), live catalog 56 entries / tier 18 /
  latency 39.

- **Combo round-robin strategy with sticky batch**
  (wave 51 batch B). A declared combo can now state
  `strategy = "round_robin"` (default remains the fallback
  ladder, unchanged) with an optional `sticky_limit`
  (default 3, `1` rotates per successful request): the
  current member serves that many consecutive successes,
  counted at completion, then rotation advances to the
  next member, wrapping. Failures never consume the
  batch — failover, cooldown/capability/budget skips, and
  the per-request attempted set behave exactly as in
  fallback, and the member that actually serves becomes
  current. Combo latency ordering and session affinity do
  not engage on a round-robin combo (they would defeat
  the stated rotation, like the cost ladders); explicit
  client `provider.order`/`sort` still reorder, client
  `models[]` lists never rotate, and generated auto
  combos keep their generated ordering. Rotation state
  is in-memory only (reload keeps the cursor by member
  id, restart restarts at the first member). Responses
  carry additive `x-vibe-router-combo-strategy:
  round_robin`; the route explanation gains additive
  `combo_strategy`/`sticky_limit`; `GET /api/combos` and
  the CLI combo list expose the same fields additively.
  Runtime combos accept `strategy`/`sticky_limit` via
  `POST /api/combos` (preserve-on-omit, `null` clears).
  Unknown strategy, `sticky_limit = 0`, or a batch
  without round-robin is a loud config/API error.

- **Wave 51 audit fixes** (batch A). Three proven bugs:
  a malformed tail combo member (no `provider/model`
  slash) counted as the "real alternative" arming the
  per-member elapsed cap and the `Retry-After`
  failover-instead-of-sleep rule, so both could cut the
  only contactable member and terminal-fail on an entry
  that can never be contacted — malformed members no
  longer arm either. The `count_tokens` head ignored
  combo latency ordering, so a native count could send
  the prompt to the stored head the generating walk
  would have tried later; it now orders the same
  (demotion-tier, order-rank, list-entry-rank) segments
  by measured p50 when no `provider.sort` is stated
  (cost ladders exempt, as in the walk). The routing
  identity fingerprint excluded all stated metadata, so
  a catalog/discovery sync changing only price, data
  policy, capability, context, effort, free/billing, or
  stated latency never purged the prompt cache and a
  cached answer replayed under the new declaration
  (the wave-50 persisted-rate identity, one layer
  down); routing-decision metadata now fingerprints,
  while display/provenance text and auto-only ordering
  inputs stay excluded so refeeds do not gut the cache.

- **Side-operation pricing honesty** (wave 50 batch C).
  Cohere-shape rerank answers now price: token counts are
  read from `meta.billed_units.input_tokens` /
  `output_tokens` (the billed spelling, preferred) or
  `meta.tokens.*` when no usable `usage` object is stated,
  through the same per-token rate table as chat. A
  `search_units`-only bill still books unpriced — search-unit
  billing has no per-token rate and no token figure is
  invented from it. The README gains the honesty table for
  every side operation: embeddings/moderations price from
  stated `usage` tokens, transcriptions/images only from
  stated token usage, and speech (binary audio, no usage;
  per-character pricing is not modelled), duration-billed
  transcription, and per-image billing always book unpriced
  (unknown cost, never a fabricated `0`). Every usage row
  now records its `operation` (`chat` by default, else the
  side operation's name; schema v5 additive
  `usage.operation TEXT NOT NULL DEFAULT 'chat'` migration,
  pre-existing rows read `chat` and are not relabelled),
  set on side success, error, and disconnect rows and
  returned on each `GET /api/usage/recent` row. The zero-key
  demo gains an embeddings beat through the demo combo
  (stated capability, priced `usage.cost_micros`).
  Numbers (wave 50, batches A–C): binary 12,985,272 bytes,
  1795 tests (1794 pass / 1 sandbox UDP fail), 50 waves,
  sampler 1712 live samples (mean RSS 13.83 MiB, median
  13.49 MiB, assignment 200 on 1712/1712), live catalog
  56 entries / tier 18 / latency 39.

- **Per-member retry budget opt-ins + `Retry-After`
  floor** (wave 50 batch B). Two opt-in bounds refine
  failover (absent = today's behaviour):
  `strategy.max_member_elapsed_ms` caps one member's
  attempt — sends plus same-candidate retry sleeps — at
  `min(request deadline, attempt start + cap)`, passed
  to the transport as the deadline and used for the
  retry-delay overrun check, applied only while an
  untried candidate remains behind the member (the
  sole/last member is never capped, so the cap only
  hastens failover to a real alternative; `0` is a
  config error, as is a magnitude past a week), and
  `strategy.max_member_attempts` caps contacted sends
  to one member, first send included, validated
  `1..=strategy.max_attempts` (a cap above the global
  one could never bind and is rejected rather than
  carried as dead protection). When a member bound is
  the constraint that ends an attempt, its
  route-explanation entry carries the additive
  `member_budget_exhausted: true`, serialized only
  when true. Independently, a same-candidate retry
  never fires before the upstream's stated
  `Retry-After`: the effective delay is
  `max(configured delay, stated wait)`; with an
  untried alternative behind the member, a stated wait
  longer than the configured delay fails over
  immediately instead of sleeping inside the request;
  the sole/last member sleeps the stated wait; and a
  wait past the remaining (member, when capped) budget
  ends the attempt instead of sleeping into a deadline
  the retry could never beat.

- **Wave 50 audit fixes** (batch A). Setting or deleting a
  persisted rate (`POST`/`DELETE /api/rates`) now purges the
  prompt cache bracketed around the rate refresh, like every
  other identity change: a rate is part of the `sort:price` /
  `max_price` identity a cached answer was produced under,
  and the pre-rate answer replayed. A `models[]` request
  skips the prompt cache for a generated auto-combo fallback
  regardless of member count (a single-member generated
  combo can regenerate to a different member unseen by the
  cache key). `count_tokens` selection mirrors the
  generating walk's head-shaping stages: the full
  `require_parameters` checks (tools, vision, effort —
  including the Anthropic `thinking` / `output_config.effort`
  spellings — `response_format` / `output_config.format`
  expressibility, and stated context), then the capability
  and context demotion partitions, with `provider.sort`
  ordering only inside demotion tiers. The terminal 4xx
  verdict merges a merely-blocked candidate's earlier reopen
  into `Retry-After`, like the 429/504/503 arms. A plain
  whitespace `model` with no list normalizes to the trimmed
  id in the body itself. Multipart transcription parts named
  `models` or `provider` are a loud `400` naming the part —
  router routing fields have no multipart spelling and are
  never forwarded for an upstream to reinterpret (nor
  silently stripped), consistent with the JSON surfaces. A
  non-string `response_format.type` is inexpressible on
  native (Anthropic/Gemini/Ollama) shapes under
  `require_parameters` instead of silently dropping.

- **`provider.data_collection` / `zdr` / `quantizations`**
  (wave 49 batch B). The OpenRouter compat fields join the
  provider-preference subset on chat, Anthropic, Responses,
  side endpoints, and `count_tokens`, parsed loudly (null
  spells unset), stripped before any upstream send, and
  carried in the canonical preference marker in the
  prompt-cache key. `data_collection: "deny"` requires a
  declared `training = false` and `zdr: true` declared zero
  retention — the body-field spellings of the
  `x-vibe-data-policy: no-train,zdr` header tokens, merging
  with the header and the operator floor by tightening only
  (`"allow"` / `zdr: false` state no client restriction and
  never loosen either; `deny` alone caps no retention,
  `zdr: true` alone states no training rule). Unknown
  declarations are ineligible and an empty remainder is the
  loud `403 data_policy` with exclusion counts (on
  `count_tokens` it estimates locally instead of forwarding
  the prompt). A non-empty `quantizations` list is a loud
  `400`: no stated quantization data exists in the
  registry/catalog to filter by, and the router neither
  guesses one from a model id nor silently serves any
  quantization under a filter it cannot judge (`null`/`[]`
  spell unset) — the `sort: "throughput"` precedent.
  `provider_preference.apply` on an already-empty candidate
  list (an earlier gate emptied it) now returns empty
  instead of erroring, so a `count_tokens` estimate is not
  turned into a `400` by a sort/deny preference.

- **Wave 49 audit fixes** (batch A). `count_tokens` now keeps
  the `models[]` entry-rank segment boundary under
  `provider.sort` (it discarded the ranks, so sort pulled a
  cheaper later entry ahead of the primary and the count head
  diverged from the generating head). The terminal
  `Retry-After` is the earliest stated reopen across real
  failures, not only a 429 pair (two 504s advertised the
  longer first wait; a stated 503 wait was lost behind a
  later generic/client-error verdict). Null spells "unset"
  for `provider` itself, `provider.order`/`only`/`ignore`,
  `provider.sort.partition`, and `provider.max_price` (the
  boolean/sort/`models` discipline), and `provider: null` is
  stripped instead of forwarded or bagged as an
  Anthropic-only field. A whitespace `model` beside a list
  matches the trimmed primary and normalizes to it. A
  `models[]` request skips the prompt cache when a fallback
  entry is a generated auto-combo or a latency-ordered combo
  chain, whose member order the cache key cannot see.
  Numbers (wave 49, batches A–C): binary 12,965,592 bytes,
  1775 tests (1774 pass / 1 sandbox UDP fail), 49 waves,
  sampler 1662 live samples (mean RSS 13.81 MiB, median
  13.50 MiB, assignment 200 on 1662/1662), live catalog
  56 entries / tier 18 / latency 39.

- **Wave 48 audit fixes** (batch A). `provider.sort` /
  `provider.require_parameters` are now stripped with every
  other router-enforced `provider.*` key: the strip list
  predated wave 47, so they leaked upstream verbatim, split
  the prompt-cache identity by spelling despite the canonical
  marker, and on the Anthropic surface were bagged as
  Anthropic-only fields (refusing non-Anthropic candidates,
  restoring `provider` toward Anthropic upstreams). The
  `require_parameters` `response_format` mirror now matches
  the converters: a non-object schema and an unknown
  `response_format` type exclude every native candidate
  (Anthropic conversion also refuses both loudly instead of
  silently dropping/forwarding them; Gemini requires a schema
  object like Ollama), and the effort judge canonicalizes the
  `max` alias to `xhigh` like coercion does. A terminal 504
  preserves an upstream-stated `Retry-After`, like the
  429/402/503 arms. Numbers (wave 48, batches A–C):
  binary 12,959,928 bytes, 1766 tests (1764 pass / 1 sandbox
  UDP fail / 1 timing flake under load), 48 waves, sampler
  1630 live samples (mean RSS 13.82 MiB, median 13.49 MiB,
  assignment 200 on 1630/1630), live catalog 56 entries /
  tier 18 / latency 39.

- **Client `models[]` fallback list** (wave 48 batch B).
  OpenRouter-style ordered `models: ["a/model", "b/model"]`
  beside `model` (which must equal `models[0]`, else loud
  400) or instead of it (`models[0]` becomes the requested
  model), on chat, Anthropic, Responses, JSON side
  endpoints, and `count_tokens`; multipart transcriptions
  carry no JSON list (documented exception). Honouring it
  is the operator opt-in
  `strategy.allow_client_model_lists`, **default off** —
  the design doc's conservative default pending the
  owner's call, since a client chain changes spend shape
  even though it grants no new reach. While off, a list is
  a loud 400 naming the switch (checked before the prompt
  cache and again in the driver), never forwarded or
  silently dropped — this replaces the old
  forward-verbatim / dropped-field signal. While on, each
  entry resolves exactly like a direct request (combo,
  alias, auto, concrete), chains concatenate deduplicated
  by concrete candidate, and data-policy, price-ceiling,
  daily-budget, capability/context, and provider-preference
  gates apply per candidate exactly as for a combo.
  Malformed lists (non-array, empty, >16 entries,
  non-string/empty entries) and entries resolving to
  nothing are loud 400s naming the entry. List order is a
  segment boundary: `provider.sort`, measured-latency
  ordering, affinity promotion, and spill reorder only
  inside one entry's chain; explicit `provider.order`,
  demotion gates, and judge-retry rotation keep their
  precedence. The list is part of the prompt-cache key
  (internal `_vibe_models` marker, stripped upstream),
  affinity-active multi-entry lists skip the prompt cache
  like multi-member combos, and the route explanation
  labels the chain `models[0] (+N fallback)`.

- **`provider.sort` + `provider.require_parameters`** (wave 47
  batch B). The remaining OpenRouter `provider.*` fields are
  implemented instead of loud-400 (other unknown keys stay
  loud). `sort: "price" | "latency"` (string or
  `{"by", "partition": "model" | "none"}`) orders each
  (capability/context demotion tier, explicit order-rank)
  segment by stated data only: judged stated price
  (known-free/subscription state zero marginal price) or
  catalog-stated `latency_p50_ms`; unknown price/latency
  sorts last, never as free/fast. Precedence: hard gates
  (data policy, price ceiling, preference exclusions,
  require-parameters) → demotion tiers → daily-budget gate →
  explicit `order` rank → sort inside the segment; an
  explicit sort replaces measured-latency ordering for the
  request and affinity promotion/spill do not defeat it (a
  sort-blocked pin reports blocked and is kept). Default
  partition is `none`, a documented divergence from
  OpenRouter's `model` (this chain spans models; `model`
  would silently no-op on a combo) — `partition: "model"`
  groups by upstream model explicitly. `sort: "throughput"`
  is a loud 400: no stated throughput data exists and none
  is fabricated. `require_parameters: true` excludes a
  candidate that cannot honor a request parameter per
  stated metadata (tools/vision stated support, reasoning
  effort vs the stated subset, stated context vs estimate,
  `response_format` expressibility per wire format) instead
  of demoting it or dropping/coercing the parameter;
  unknown metadata is kept, an empty remainder is a loud
  400 with exclusion counts by reason and no upstream
  contact, `false`/absent is unchanged, and side endpoints
  (already stated-capability strict) judge no chat
  parameters. Applies on chat/Anthropic/Responses/side
  endpoints and `count_tokens`; sort and
  `require_parameters` ride the canonical preference marker
  in the prompt-cache key. Numbers (wave 47, batches A–C):
  binary 12,938,328 bytes, 1749 tests (1747 pass / 1 sandbox
  UDP fail / 1 timing flake under load), 47 waves, sampler
  1566 live samples (mean RSS 13.76 MiB, median 13.46 MiB,
  assignment 200 on 1566/1566), live catalog 56 entries /
  tier 18 / latency 39.

- **Effort-leakage audit** (wave 47 batch A). Effort coercion
  against a model's declared `effort_levels` now covers every
  spelling, not just flat `reasoning_effort`: nested
  `reasoning.effort` (which converters read when the flat field
  is absent — including right after it was stripped), a verbatim
  Anthropic output effort sitting above the canonical level, and
  Ollama `think` (stripped toward models known to accept no
  effort, string levels clamped); strips signal in
  `x-vibe-dropped-fields`. Anthropic conversion rejects an
  unknown effort loudly like Gemini/Ollama (it vanished
  silently), recognizes a case-variant `"none"`, and signals
  effort skipped for a temperature conflict or a `max_tokens`
  with no room for the minimum thinking budget. Wrong-typed
  effort spellings reject toward every native shape. Gemini
  thinking follows the model generation: `thinkingLevel` on
  Gemini 3+ (`thinkingBudget` is deprecated there, rejected on
  Gemini 4; thinking cannot be disabled, so `"none"` is a loud
  failover; no xhigh on 3.x), and Gemini 2.5 budgets respect
  the documented ceilings (Flash 24576; Pro cannot disable).
  Ollama level-string `think` (`"low"`…`"max"`, e.g. gpt-oss)
  passes through instead of dropping; unknown levels reject.

- **Terminal-error fidelity, dropped-fields signalling,
  docs/intro** (wave 46 batches B–C). An exhausted failover
  chain now surfaces the most meaningful upstream refusal
  (429 > auth > billing > timeout > explicit candidate-scoped
  4xx), never masked by a later empty/generic fallback, and
  an upstream-stated `Retry-After` is preserved as stated.
  Successes toward native Anthropic/Gemini/Ollama candidates
  name unexpressible dropped top-level fields in
  `x-vibe-dropped-fields` (names only, capped at 16; absent
  on early-committed streams, cache hits, routed errors).
  A client `models[]` fallback list is not interpreted yet
  (design in `docs/design/models-fallback-list.md`).
  Numbers: binary 12,881,528 bytes, 1735 tests (1734 pass /
  1 sandbox UDP fail), 46 waves, sampler 1500 live samples
  (mean RSS 13.81 MiB, assignment 200 on 1500/1500).

- **Audit fixes** (wave 46 batch A). `count_tokens` now
  honours the provider preference (selection after the
  data-policy gate; unknown slugs and unsupported
  `provider.*` keys are loud 400s) instead of silently
  stripping it — a native count sends the prompt upstream,
  so `only`/`ignore` bind who may receive it. Explicit
  `provider.order` is a segment boundary: latency ordering,
  affinity promotion, and prefix spill move candidates only
  inside their order rank, never ahead of an earlier-ordered
  provider (an order-blocked pin is kept). Cache-token
  spellings are unified between recording and display:
  Anthropic non-stream/stream and Responses non-stream/
  stream now read every spelling recording accepts
  (`prompt_tokens_details`/`input_tokens_details`
  `cache_write_tokens`/`cached_tokens`, top-level
  `cache_write_tokens`), and recording reads
  `input_tokens_details.cached_tokens`.

- **Streaming cost, provider preference, cache-write
  recording** (wave 45). Anthropic/Responses streams carry
  the recorded `usage.cost`/`cost_micros` in their held
  terminal event (`message_delta` / `response.completed`),
  early-committed and JSON-after-commit included, exactly
  one usage row. OpenRouter-compatible per-request
  `provider: {order, only, ignore, allow_fallbacks}` on
  chat/Anthropic/Responses/side endpoints: narrow/reorder
  only, applied after the data-policy and price-ceiling
  hard gates; unknown `only`/`order` slugs, contradictory
  lists, and unsupported `provider.*` keys are loud 400s.
  Cache-write tokens (`prompt_tokens_details.cache_write_tokens`
  and friends) are now recorded into
  `cache_creation_input_tokens` on stream and non-stream
  paths, so stored cost no longer understates the write.
  Numbers: binary 12,841,400 bytes, 1720 tests, 45 waves,
  sampler 1465 live samples (mean RSS 13.82 MiB).

- **Docs/intro accuracy pass** (wave 43 batch C). README,
  ARCHITECTURE, introduction brief and demo script synced:
  binary 12,733,944 bytes (12.73 MB / 12.14 MiB, wave 43
  batch B), sampler 1387 live one-minute samples
  (2026-12-18T15:05Z-2026-12-19T16:06Z, mean 13.86 MiB,
  median 13.51 MiB, assignment 200 on 1387/1387 live rows),
  1702 tests, 43 launch waves, live catalog 56 entries /
  tier 18 / latency 39 (feed-dependent); README/ARCHITECTURE
  gain the context-window eligibility + overflow-retry
  description and the `demoted_context`/`context_overflow`
  route-explanation codes. No code change.

- **Audit fixes** (wave 43 batch B). Latency ordering and
  affinity promotion now stay inside the context-demotion
  tier as they already did the capability tier: a fast or
  pinned stated-too-small candidate no longer jumps ahead
  of every candidate whose window fits (a context-demoted
  pin reports blocked and is kept for smaller requests).
  The context estimate counts base64 media payloads by a
  flat allowance instead of bytes/3, so an ordinary vision
  request no longer demotes stated windows behind unknown
  ones. Overflow retry: a larger window blocked ahead of
  the overflowing candidate counts as remaining (the
  demoted tail keeps its last-resort attempt either way),
  and the tail reorder keeps the capability tier primary
  over window size.

- **Context-overflow retry to a larger window** (wave 43
  batch A). An upstream 400/413 whose wording clearly names
  a context-window overflow (`context_length_exceeded`,
  "prompt is too long", "maximum context length", …) is
  now candidate-scoped instead of a terminal client error:
  the chain fails over preferring larger stated
  `context_length` windows (largest first, unknown windows
  next, stated at-or-below the proven-too-small floor
  demoted to last resort with a `demoted_context`
  explanation entry), bounded by the existing attempt cap
  and request deadline. No cooldown — the candidate is
  healthy for smaller requests. With no larger or unknown
  window left, the upstream's own 400 answers terminally
  without burning attempts on ruled-out windows; genuine
  client errors and near-miss wording (rate-limit size
  errors, `context_length` parameter errors) stay terminal,
  and an explicit operator error rule still wins. Route
  explanations gain `context_overflow` (dashboard fa/en
  included).

- **Docs/intro accuracy pass** (wave 42 batch C). README,
  ARCHITECTURE, introduction brief and demo script synced:
  binary 12,714,744 bytes (12.71 MB / 12.13 MiB, wave 42
  batch B), sampler 1362 live one-minute samples
  (2026-12-18T15:05Z-2026-12-19T15:37Z, mean 13.87 MiB,
  median 13.52 MiB, assignment 200 on 1362/1362 live rows),
  1693 tests, 42 launch waves, live catalog 56 entries /
  tier 18 / latency 39 (feed-dependent). No code change.

- **Audit fixes** (wave 42 batch B). A nonzero persisted
  operator rate now meter-bills everywhere, not only under
  the price ceiling: stated-free/subscription candidates
  carrying one are no longer free for the daily-budget
  gate, `auto_free_only` generation, or execution-time
  `require_free` revalidation. Persisted-rate lookup
  judges the qualified `provider/vendor/model` key over a
  bare upstream id, matching charging. Guardrails treat
  only base64 data URIs as opaque media; a plain-text
  data URI scans like any other string.

- **Context-window eligibility** (wave 42 batch A). A
  candidate whose *stated* context window cannot hold the
  estimated request (serialized body bytes / 3 plus the
  client's stated `max_tokens` / `max_completion_tokens`
  reserve) is demoted behind every candidate that can,
  instead of burning an attempt on a near-certain
  context-overflow 400 while a larger window remains.
  Demoted, not dropped: the estimate is conservative but
  not exact, an unknown window is never demoted, and when
  every candidate is stated-too-small the original order
  stands. The route explanation gains `demoted_context`
  (dashboard fa/en included).

- **Docs/intro accuracy pass** (wave 41 batch C). README and
  ARCHITECTURE binary/RSS figures synced to the current build
  (12,704,280 bytes = 12.70 MB / 12.12 MiB, wave 41 batch B;
  sampler recount: 1328 live one-minute samples,
  2026-12-18T15:05Z–2026-12-19T15:03Z, mean 13.84 MiB,
  median 13.49 MiB, range 7.6–20.6 MiB, assignment 200 on
  1328/1328 live rows, 11 further pid-0 rows); ARCHITECTURE
  operational list gains the persisted-rate price-ceiling
  qualifier, `/v1/models` query filters, and streaming
  `usage.cost`; introduction brief/demo numbers corrected to
  the live recount (56 entries, 18 with stated tier/quality,
  39 with a latency figure — feed-dependent; recorded totals
  5 succeeded / 149 requests), 1690 tests, 41 launch waves,
  and demo beats for the persisted-rate ceiling, models
  filters, and streaming cost. No code or behavior change.

- **Streaming `usage.cost` + `/v1/models` query filters**
  (wave 41 batch B). OpenAI chat streams now carry the recorded
  cost: a terminal usage-bearing chunk is held until
  `[DONE]`/EOF, the usage row is recorded during the hold
  (keep-alives ride it; a disconnect during the hold still
  books exactly one row and sends nothing more), and the
  recorded `usage.cost` / `usage.cost_micros` is injected into
  that chunk before release — early-committed streams and the
  JSON-after-commit replay included. Only the terminal chunk
  carries cost; usage riding earlier chunks relays stripped.
  Unknown cost (unpriced / record failed) leaves the fields
  absent, never `0`; no usage chunk is ever synthesized, and
  an explicit `stream_options.include_usage: false` opts out
  entirely. Stream-cache recordings stay pre-injection, so a
  replay injects the hit's true `0`. Streams still carry no
  cost header (headers precede the cost), and
  Anthropic/Responses streams remain the documented exception
  (translator-generated terminal events; their non-streaming
  bodies carry cost). `GET /v1/models` accepts AND-combined
  query filters over the advertised stated fields —
  `capability` (repeatable/comma list, all must be stated),
  `min_context`, `max_price_micros` /
  `max_prompt_price_micros` / `max_completion_price_micros`,
  and `free` / `tools` / `vision` as `true|false` — where an
  unknown field never satisfies a filter requiring a stated
  value in either direction (`free=false` is known-paid, not
  unknown), the unfiltered listing is unchanged, and an
  unknown/duplicate/malformed parameter is a loud 400.

- **Audit fixes** (wave 41 batch A). The price ceiling now
  judges the persisted operator rate beside the declared
  price (per side the higher; persisted-only counts as
  known; known-free/subscription with a nonzero persisted
  rate is judged by it; persisted cache-creation terms —
  stated or 1.25x — judge as effective input; frontier
  estimates stay unjudged), in the driver gate, auto
  generation, execution re-validation, assignment, and
  the zero-eligible warning; rate edits refresh the
  judged snapshot immediately. Guardrails key renaming is
  linear in same-form keys (was quadratic), injection
  normalization no longer pre-sizes its offset vector to
  the input length, dollar ceilings stating whole micros
  ($1.005) no longer lose one to float flooring, and the
  dashboard data-policy card renders only when its slice
  changes.

- **Per-request hard price ceiling** (wave 40 batch B).
  Failover never silently escalates cost: an operator floor
  (`strategy.max_price_input_per_mtok` /
  `strategy.max_price_output_per_mtok`, dollars per 1M
  tokens, absent = no restriction, today's behaviour) and/or
  a per-request ceiling — OpenRouter-compatible
  `provider.max_price` (`prompt`/`input`,
  `completion`/`output`) in chat/Anthropic/Responses/side
  bodies, or the `x-vibe-max-price: input=<dollars>,output=<dollars>`
  header on every surface — caps the stated price of any
  candidate that may serve: primary, every failover hop,
  auto combos, direct requests, side endpoints, pre-warms.
  Client ceilings tighten only, never loosen the operator
  floor; malformed values (unknown keys, non-numeric,
  negative, non-finite, huge) are a loud 400. Eligibility is
  fail-closed in the driver hard gate beside data policy:
  over-ceiling stated prices and unknown prices are
  ineligible (unknown is not cheap; passthrough models state
  no price), known-free and operator-declared subscription
  providers pass any ceiling including zero (generalizing
  `server.auto_free_only`). An empty eligible set is a loud
  403 `price_ceiling` naming the ceiling and counting
  `over_ceiling`/`unknown_price` exclusions, with no
  upstream contact; exclusions explain as
  `skipped_price_ceiling`, the effective ceiling keys the
  prompt cache, `provider.max_price` and the internal marker
  are stripped before any upstream send, and eligibility is
  re-validated at execution. Generated auto chains exclude
  over-floor members with the excluded count stated (no
  double-counting against the free-only/data-policy notes),
  `GET /api/status` advertises the operator floor,
  `GET /v1/assignment` respects it
  (`price_ceiling_ineligible`), and startup/reload warn when
  a floor admits no declared model.

- **Docs/intro accuracy pass** (wave 39 batch C). README and
  ARCHITECTURE binary/RSS figures synced to the current build
  (12,597,432 bytes = 12.60 MB / 12.01 MiB, wave 39 batch B;
  sampler recount: 1161 live one-minute samples,
  2026-12-18T15:05Z–2026-12-19T12:14Z, mean 13.80 MiB,
  median 13.45 MiB, range 7.6–20.6 MiB, assignment 200 on
  1161/1161 live rows); data-policy routing added to the
  README key-features list and ARCHITECTURE operational list;
  introduction brief/demo numbers corrected to the live
  recount (56 entries, 18 with stated tier/quality, 38 with
  a latency figure — feed-dependent), 1627 tests, 39 launch
  waves, and an honest offline data-policy demo beat. No
  code or behavior change.

- **Data-policy routing v1** (wave 39 batch B, operator-declared).
  Providers may declare `[providers.data_policy]` (`training`,
  `retention = "zero"|"safety_only"|"retained"`, `retention_days`
  only with `retained`, `regions`, `source`, `as_of`) in config or
  via `POST /api/providers` (persisted in the provider payload;
  omitted preserves, `null` clears; malformed declarations are a
  config error / 400 at parity). `[strategy.data_policy]`
  (`require_no_training`, `max_retention`, `regions`) sets an
  operator floor, absent = no restriction (today's behaviour); the
  per-request `x-vibe-data-policy: no-train,zdr` header can only
  tighten it, and an unknown token is a loud 400 on every surface.
  Declarations are operator-declared, not verified, and never
  inferred (catalog/discovery providers are always unknown);
  unknown is ineligible under any requirement needing the unstated
  field. The driver gate runs first (before capability demotion,
  budget, latency, affinity; all operations incl. side endpoints,
  pre-warm, and direct requests; excluded affinity pins blocked
  and kept; explanation code `skipped_data_policy`; execution-time
  re-validation against the current provider generation), and an
  empty eligible set is a 403 `data_policy` counting exclusions by
  reason — never a silent fallback. Generated auto chains exclude
  ineligible members under an operator floor (descriptions state
  the count), the effective requirement keys the prompt cache, a
  declared provider counts as operator authorship catalog sync
  never clobbers, `/v1/models` advertises `data_policy` (combo
  guarantee aggregation), `/api/status` reports the requirement
  plus declared/unknown counts, and startup/reload warns loudly
  when a requirement has zero eligible providers. Dashboard UI
  deferred (status counts only).

- **Audit fixes** (wave 39 batch A). An absent-usage
  success (including an Anthropic cache pre-warm whose
  upstream reported no usage) no longer books a true $0:
  estimated-zero success rows are unpriced — no cost
  header, counted as unknown spend — while never-contacted
  error rows and reported zeros keep their genuine zero.
  A hot-reload shrink of `strategy.affinity.ttl_seconds`
  now re-clamps live pins (`min(expires, created + 4×ttl,
  refreshed + ttl)`) instead of leaving the old expiry in
  place until a refresh killed the pin instantly, and
  in-flight pre-reload records cannot re-extend past the
  shrunk TTL. Health cap eviction no longer resets learned
  state: entries with a nonzero backoff level or an
  unexpired observed limit survive a flood (expired
  observations still evict). Guardrails scan the model id
  PII-only on chat and side surfaces — a passthrough
  provider forwards the suffix verbatim, so a secret-shaped
  id now warns/blocks like any outbound text, and under
  `redact` it refuses locally rather than being rewritten
  (which would break routing); normal ids are unaffected.
  `Cache-Control` bypass directives are case-insensitive
  (`No-Store` bypasses). Config reload swaps the router
  before purging the prompt cache, closing the window
  where a request paired the post-purge generation with
  the old router. CLI response bodies are read capped at
  8 MiB (chunk loop, all four call sites); config load and
  the reload stamp gate on metadata at 4 MiB before
  reading content; `file:` secret reads cap at 64 KiB.

- **Docs/intro accuracy pass** (wave 38 batch C). README and
  ARCHITECTURE binary/RSS figures synced to the current build
  (12,470,136 bytes; sampler recount: 1100 one-minute samples,
  mean 13.75 MiB, median 13.44 MiB, range 7.6–20.6 MiB,
  assignment 200 on 1100/1100); introduction brief/demo numbers
  corrected to the live recount (54 entries = 35 provider models
  + 18 combos + 1 alias), 1593 tests, prerequisites and opt-in
  qualifiers stated. No code or behavior change.

- **Per-request `usage.cost` in response bodies** (wave 38
  batch B). Every non-streaming response whose body carries a
  `usage` object — chat completions, Anthropic messages,
  Responses, and JSON side endpoints (embeddings included) —
  now mirrors the recorded cost into the body: `usage.cost`
  in USD beside the exact integer `usage.cost_micros`, the
  same figure as the `x-vibe-router-cost-micros` header and
  the stored usage row, so clients that never read headers
  still see what a request cost. Injection happens after
  recording (and after the cache put, so stored bodies carry
  no router cost); cache hits state a true `0`. An unknown cost
  (unpriced model, or the usage record failed) removes
  `cost`/`cost_micros`/`cost_details` rather than relaying an
  upstream-sent figure as the router's own, and a body with
  no `usage` object never gains one just to carry cost (an
  Anthropic cache pre-warm without reported usage still has
  no usage object; with usage it carries the recorded cost).
  Streaming is the exception, plainly: streams carry no
  `usage.cost` and no cost header — the cost is not known
  until the stream ends and is recorded — and upstream-sent
  cost fields are stripped from relayed chunks.

- **Audit fixes** (wave 38 batch A). Multipart boundaries now
  carry 128 unpredictable bits (time/pid/counter hash) instead
  of the guessable `----vibe-router-{total}-{counter}`, so a
  crafted part can no longer embed upcoming candidates and
  force a full rescan per guess. The cache purge generation
  is captured before the router snapshot on all three
  surfaces, so a reload+purge mid-request can no longer pair
  the old router with the new generation and put an
  old-identity answer into the post-purge cache. A cache
  pre-warm no longer spills off a herding prefix pin (like
  judge retry, it must warm the pinned candidate). A deleted
  config file now warns once (a fresh watcher's
  `record_failure(None)` never did), and MCP/TUI refresh of a
  deleted previously-existing config errors/keeps the
  previous config instead of silently loading minimal
  defaults. Discovery drops model ids over 256 bytes or
  carrying control characters. CORS is now the outermost
  layer, so a panic 500 carries
  `Access-Control-Allow-Origin`/`Vary` for an allowlisted
  origin and browser clients can read the error.

- **Anthropic `max_tokens: 0` cache pre-warm** (wave 37
  batch C). On `/v1/messages` only, `max_tokens: 0` is now
  served end-to-end as a prompt-cache pre-warm instead of
  refusing: the translator marks it (`_vibe_prewarm`, set
  only for that exact spelling — a client-supplied marker is
  never copied) and requires an Anthropic-format candidate,
  so non-Anthropic combo members are skipped pre-contact and
  a direct non-Anthropic model is an honest 400. The
  Anthropic upstream converter emits `max_tokens: 0` only
  with the marker (never the 4096 default; a bare canonical
  zero from an OpenAI-shaped client stays loud, and
  OpenAI/Responses zero handling is unchanged).
  Incompatible combinations refuse locally with a 400 before
  any contact: `stream: true`, thinking that is not
  explicitly disabled, structured outputs
  (`output_config.format`), and a forced `tool_choice`
  (`any`/named). The expected empty-content
  `stop_reason: "max_tokens"` answer is a success (no
  failover on empty), reported back as `content: []` with
  usage — cache creation/read included — preserved for
  cost accounting; absent usage stays unknown (estimated
  flag, no synthesized zero usage in the response), never
  reported zero. A pre-warm bypasses the prompt cache get
  and put (every pre-warm contacts upstream; the empty
  answer is never replayed), disables judge retry
  (rotating would warm the wrong candidate), and otherwise
  behaves like a generating request: session affinity pins
  are honoured and recorded, guardrails/transforms apply,
  and the daily budget gate applies.

- **Health-map hard cap + prefix-herding spill** (wave 37
  batch B). Tracked health state is now hard-capped:
  65,536 per-model entries, 8,192 per-provider circuits,
  and no mint for a key over 2,048 bytes. All mint sites
  (reserve, charge, record, observed limit/pacing, latency,
  circuit state/trip, RPM) go through one gate per map; at
  the cap an idle entry (no RPM config, no active cooldown,
  nothing in flight) or idle circuit (closed, zero
  failures, no probe) from a bounded rotating 256-key slice
  is evicted, and if the slice holds nothing evictable the
  model/provider is served ephemerally (reserve answers
  from the circuit alone, per-model records/observations
  drop while the circuit verdict still lands, releases are
  no-ops) instead of growing the map. Configured RPM
  entries are pinned — they may exceed the cap, a reload
  evicts idle entries back down to it, and the pinned
  excess is exposed. Aggregate counters only, in
  `/api/status` (`health_counters`) and metrics
  (`vibe_router_health_*`); no tracked name is ever
  labelled. Prefix-derived affinity pins (never explicit
  session/cache-key pins) now spill under herding: pinned
  in-flight ≥8 and ≥4× the next same-tier,
  different-provider, same-free-class Ready candidate + 4
  demotes the pin exactly one position for one request in
  four per pin (atomic per-pin ticket), reporting the new
  `spilled` affinity outcome/header/counter; a spill serve
  keeps and refreshes the original pin, and a spill
  neighbour failure falls back to the pin as usual.

- **Audit fixes** (wave 37 batch A). Guardrails opaque-media
  exemption is path-aware: a media-shaped object
  (`{"type":"base64","data":…}`, data-URI `file_data`,
  thinking `signature`, …) exempts only at a recognized
  content-part position; the same shape under `metadata`,
  tool definitions, unknown fields, or side bodies scans
  and redacts. Transcriptions require exactly one `file`
  part (duplicates rejected at ingress, dropped by the
  transport encoder) instead of riding guardrails-exempt.
  CORS: Private Network Access grant only to an allowlisted
  origin that requested it, `Vary: Origin` on every
  Origin-bearing `/v1/*` response while CORS is enabled,
  `cache-control` in allow-headers, guardrails + `x-vr-*`
  headers exposed. Side validation counts nested input
  arrays recursively against the char cap, rejects
  non-boolean `stream`, and caps rerank query+documents
  together. `VIBE_LOCAL_TOKEN` is sent only to loopback
  discovery bases — LAN nodes register without auth on the
  trusted-LAN boundary. Guardrails `redacted` counts actual
  replacements (verbatim dual-writes included); affinity
  reports a new `failed` outcome when the pin was contacted
  and failed instead of inflating hit/promoted.

- **Audit fixes** (wave 36 batch C; no HIGH found). CLI
  `--host`/`--port` overrides now get config-file validation
  (`--port 0` refused instead of binding ephemeral while
  `/api/status` advertised port 0; padded/bracketed-non-IPv6
  hosts named at startup). Open-mode loopback warning uses
  the real loopback predicate (`::1`, `127.0.0.2` no longer
  false-warn). `config validate` checks `file:` secret
  references readable/non-empty. Config `price_micros` over
  the charging ceiling is rejected (stated price can no
  longer disagree with charged). `update --check` sanitizes
  the server-supplied tag; top-level `-c` before `update`
  refuses instead of silently ignoring. Cache-hit usage rows
  record measured latency, not synthetic zero. Boolean usage
  aggregates count `!= 0` consistently, so corrupt non-binary
  rows cannot inflate estimated/streamed counts.

- **Per-credential daily budget design**
  (`docs/design/per-credential-daily-budget.md`, wave 36
  batch B; design only, nothing ships). Demand research
  ranked a declared daily token allowance per upstream
  credential — skip-and-failover instead of learning
  exhaustion from a 429 — as the top gateway gap. The doc
  specifies named credentials inside a provider (identity
  survives reorder/rotation, duplicates rejected),
  tokens-first accounting over usage rows with flagged
  estimates, tripwire overshoot stated plainly, three
  distinct budget error codes, and six open decisions for
  the owner before implementation.

- **Opt-in exact-origin CORS** (wave 36; OmniRoute/9Router
  browser-client demand). `server.cors_allowed_origins`
  (default empty = off, no `Access-Control-*` headers at
  all) lists bare `http(s)://host[:port]` origins allowed
  to call `/v1/*` from a browser; `*`, paths, queries, and
  userinfo are config errors, duplicates collide after
  normalization to browser `Origin` spelling. Only an exact
  match is echoed (never `*`, never credentials), preflight
  answers `204` before auth with a fixed allow-header list
  (no echo of requested headers), actual responses —
  errors and streams included — carry the grant plus
  `Vary: Origin` and exposed transparency headers. The
  admin surface and dashboard are never covered, and auth
  is unchanged. Applies on config reload.

- **Observability cardinality caps + explanation truncation
  quality** (wave 35 batch A). `/metrics` per-model series cap
  at 1024 models and per-provider at 256, prioritising observed
  state over alphabetical, with a
  `vibe_router_metrics_omitted{kind}` gauge so truncation is
  never silent and registry totals stay exact; scrapes intersect
  with the registry instead of cloning client-minted health
  entries. `/api/health` caps `models` at 1024 and `circuits`
  at 512 (cooling/degraded/non-closed first) with additive exact
  `models_omitted`/`circuits_omitted` and a true `tracked_models`
  total. Explanation truncation now drops least-informative
  attempts first (`not_tried` filler before `blocked_cooldown`
  evidence) in both the driver cap and the byte-cap serializer.
- **`server.auto_free_only`** (wave 35 batch B; OmniRoute
  `hidePaidModels` demand, tightened fail-closed). Opt-in,
  default off: every generated chain — same-model combos,
  `others`, and the five auto models — keeps only members
  that cannot meter-bill, known-free models plus providers
  the operator declared `billing = "subscription"`.
  Known-paid *and* unknown-price members are excluded
  (unknown is not free; hiding only known-paid would still
  let an unpriced member bill during failover), a same-model
  group left under two providers is omitted, the five auto
  models are omitted when nothing eligible is declared
  (never a fallback to the paid pool), and each generated
  description states the filter and the excluded count.
  Direct `provider/model` requests, config/runtime combos,
  and the `/v1/models` listing are unaffected. Applies on
  config reload; no effect while `auto_combos = false`.
- **Release readiness: workflow hardening, docs accuracy,
  local dry-run rehearsal** (wave 34 batch C). Release workflow:
  `macos-13` (retired) → `macos-15-intel`, Linux pinned to
  `ubuntu-24.04` (glibc 2.39 floor); a fail-loud version guard
  requires the tag — or an explicit `workflow_dispatch` version —
  to equal the version in all 12 manifests (no workspace
  inheritance), and an empty dispatch input packages the tree's
  actual Cargo version, so a mislabeled binary cannot ship;
  each build artifact now carries its own `checksums.txt` (dry
  runs are install-script verifiable); the release job creates a
  **draft** release with notes extracted from
  `docs/release-<version>.md` (CHANGELOG section fallback)
  instead of an immediately public `--generate-notes` release.
  `docs/release-1.0.0.md` corrected: all-12-manifest bump list,
  pre-1.0 wording flips (README/CONTRIBUTING/SECURITY/CHANGELOG/
  ARCHITECTURE), Cursor public-HTTPS+key qualification, Docker
  build-from-clone only (no published image), demo not in the
  tarball, dry-run steps (checksums in artifacts; `install.ps1`
  needs an HTTP base URL), shipped headlines (affinity,
  free-tiers, side endpoints, translation fidelity), and the
  pre-existing remote `v0.1.0` tag recorded (left untouched).
  Docs accuracy: README/ARCHITECTURE binary size (12.36 MB /
  11.79 MiB) and RSS sampler (903 samples, mean 13.7 MiB,
  assignment 903/903), CLI `env` tool list, dashboard i18n/RTL +
  quota/health + Free Tiers + Connect, auto/affinity/free-tiers
  headline bullets, quickstart install honesty, Responses/
  Gemini/Ollama/side-endpoint compatibility, ARCHITECTURE API
  surface/auth split/per-key caps (spend caps future) and a
  dated 9Router snapshot; missing wave 27 distribution,
  wave 30 batch 2 i18n, and wave 34 batch A entries added here,
  auto models clarified as five. Local dry run executed against
  the host target packaged exactly as the workflow does:
  `install.sh` via `file://` base, corrupt-byte checksum refusal,
  installed-binary demo (all 10 beats), serve smoke, and
  `update --check` against a local v1.0.0 stub + 404 case.
  No version bump, tag, or publish.
- **Audit fixes: affinity trust boundary, explanation
  honesty, reserved provider ids, wrong-typed fields**
  (wave 34 batch B). Session-affinity pins are now salted
  by a truncated hash of the presenting client key's
  material instead of its slot index: pins survive a
  key-list reorder, a rotated key re-pins naturally, and
  a different client taking the slot inherits nothing
  (open-auth requests still share one namespace, now
  documented). Header `x-vibe-affinity: on` can no longer
  enable an operator-off affinity unless the new
  `strategy.affinity.allow_header_override = true` is set
  (`off` always opts out; an unrecognized value is a 400
  only when affinity would engage) — `/api/status` reports
  the flag. Pin total age is capped at 4× `ttl_seconds`:
  pinned serves and blocked outcomes refresh the TTL only
  up to the cap, then the session re-probes.
  `prompt_cache_key` trims and caps at 128 bytes like the
  session header (whitespace-only/oversize falls through
  to the prefix identity), and the stated-user salt caps
  at 128 bytes. Route explanations: the affinity
  disposition now survives `GET /api/usage/recent` (it was
  stripped by the pick-list) and renders in the dashboard
  trail head (English/Persian); a streamed attempt that
  merely opened books no health verdict (`outcome:
  served` means opened) instead of a premature `success`
  on rows that finish 502/499. Provider ids `combo` and
  `alias` are reserved like `auto` — config validation,
  runtime creation, catalog auto-registration, and
  discovery all refuse them, since they are the
  `owned_by` values of virtual entries. Wrong-typed
  inexpressible fields toward Anthropic/Gemini/Ollama
  (`n: "2"`, `logprobs: "true"`, non-array `functions`,
  non-object `_vibe_anthropic_fields`) are loud errors
  instead of silent drops. Docs corrected: affinity
  promotion runs after latency ordering, not ahead of it.
- **Audit fixes: guardrails carrier sweep** (wave 34 batch A).
  Guardrails scanning now covers the remaining forwarded text
  carriers on every surface: verbatim Anthropic blocks
  (citation text, document titles, unknown blocks, tool extra
  fields — deduplicated against exact canonical twins so nothing
  is double-counted, redactions dual-written so an Anthropic
  upstream cannot replay the original), identifier fields
  (names, ids), multipart part names/filenames/content-types
  and text-part data on transcriptions, and the `anthropic-beta`
  header value (outside the beta token charset it drops
  silently). Only the model id, router-internal fields, and
  opaque media at exact known paths (data-URI `image_url.url`,
  base64 `source.data`, thinking signatures) stay exempt.
  Side-endpoint binary responses carry an allowlisted
  `Content-Type` plus `X-Content-Type-Options: nosniff`.
- **Docs: named-client spend caps design + 1.0.0 release
  rehearsal** (wave 33 batch C). `docs/design/
  named-client-spend-caps.md` records the design (not implemented;
  eight open decisions await owner approval) and
  `docs/release-1.0.0.md` the prep-only release checklist, notes
  draft, and changelog move plan. No behavior change.
- **Audit fixes: guardrails carriers, classifier boundaries,
  unpriced cost, failover count, tool_choice** (wave 33
  batch B). Guardrails now scan every forwarded text carrier,
  not just messages/tools/named side inputs: `metadata`,
  `user`, `response_format` schema text, unknown fields
  (recursively, keys included), the restored Anthropic
  carriers (`mcp_servers`, `container`,
  `context_management`, `output_config`, `thinking`), the
  whole side-endpoint body, and every transcription multipart
  text part but `model` — PII there blocks/redacts exactly
  like message text, with zero upstream contact on block.
  The invalid-model 400 classifier matches on token
  boundaries: `invalid_model_parameter` / "unknown model
  parameter" stay client errors, while "model `x` does not
  exist", "model x not found", "unsupported model", "model
  is not supported", and "deployment not found" now fail
  over. An unpriced success no longer emits a fabricated
  `cost-micros: 0` header (unknown cost omits it; a cache
  hit's true zero stays), and `/api/status` `daily_budget`
  gains `unknown_spend_rows_today` so spend reads as a floor
  while unknown-cost rows exist. Client-error failover
  counts ignore capability-demoted candidates that stood
  behind the terminal candidate and were never reached
  (parity with the success path), and explanation truncation
  drops early blocked entries first, never the served/
  terminal attempt. Accepted non-OpenAI `tool_choice`
  spellings normalize toward the chat shape (`any` →
  `required`, `{type: auto}` → `"auto"`, flat named/allowed
  nest) instead of forwarding verbatim, and `allowed_tools`
  entry types plus named-choice kinds must match the
  declared tool. Dashboard: the cached badge renders on
  cache hits, the per-api-key caps strip renders from
  `/api/status`, and unknown-cost rows label the budget
  spend a floor.

- **Cache-aware session affinity** (wave 33 batch A, opt-in
  `[strategy.affinity]`, default off): a session is pinned to
  the concrete model that last served it and that model is
  promoted to the front of its capability tier on the
  session's next request, so the provider-side prompt/KV
  cache stays warm instead of paying a cold prefill on
  whichever member chain order or measured-latency ordering
  would have picked. Identity, in priority order: the
  `x-vibe-session` header (128-byte cap), the body's
  `prompt_cache_key`, or a fingerprint of the stable prompt
  prefix (leading system/developer text + tools + first user
  message, ≥1024 canonical bytes, `cache_control` placement
  ignored), derived after Caveman/RTK/guardrails. The identity
  is hashed server-side — salted by client-key slot and stated
  user (`metadata.user_id`/`user`; never
  `safety_identifier`), scoped to the requested model/combo —
  and never stored or logged; pins are in-memory only
  (`ttl_seconds` default 600, range 60..=86400; `max_entries`
  default 4096, range 16..=65536, LRU, reload-resized live).
  Semantics: promotion runs after the capability filter,
  the daily-budget gate, and latency ordering, and
  only within the pin's capability tier; the cost ladders
  `auto/cheap` / `auto/tiered` are exempt (affinity never
  spends past a cheaper tier, the latency-ordering exemption),
  a judge retry (`x-vibe-retry`) disables affinity for that
  request, and direct single-model requests record without
  reordering. A blocked pin (cooling down / rate-limited,
  budget-skipped, capability-demoted) fails over immediately
  with no extra wait and is kept, not overwritten; only a
  contacted failure re-pins to whoever served; no pin is
  written on a client error or total failure. While affinity
  is active on a multi-member combo the request skips the
  combo prompt cache (get and put), like latency-ordered
  combos. `x-vibe-affinity: on|off` overrides the config
  either way (`on` may enable it while the config is off);
  invalid header values and an oversize session id are
  surface-envelope 400s. Responses report
  `x-vibe-router-affinity: hit|promoted|miss|blocked` (alias
  `x-vr-affinity`); the route explanation gains an additive
  `affinity {outcome, source, promoted_from_index}`; `/api/status`
  and `/api/metrics` carry aggregate counters only, never an
  entry listing.

- **Invalid-model 400 fails over + honesty fixes** (wave 32
  batch E): an upstream 400 whose wording/code clearly names an
  invalid/unknown model or alias (stale catalog alias, e.g.
  `Invalid model or alias: openai/gpt-6-luna:classic`, or
  `error.code: model_not_found` on a generic message — the code
  now rides alongside the message to the classifier) is a
  candidate fault like the wave-31 404: fail over to the next
  combo member and cool briefly, instead of terminating the
  chain. Generic client 400s stay terminal; a single gone model
  surfaces as its honest 400 with the upstream wording (not a
  masked 503); an explicit operator `[[error_rules]]` 400 entry
  still wins. Health: the verdict kind (provider/candidate fault
  vs client error) now drives the health word, so model-gone
  (404/invalid-model 400) and auth-dead (401/403) stay visibly
  `degraded`/`cooling` with `last_error_status` as the reason
  (`/api/providers` per-model, dashboard badge title,
  `/api/health` `last_error.provider_fault`) even after cooldown
  lapses — a generic client 400 still does not degrade a proven
  model. Unknown price never renders as $0: cost lines carry
  per-line `unpriced_rows` (`/api/costs`, CLI JSON), and the
  dashboard/CLI/MCP render zero-priced-plus-unpriced as
  "unknown (unpriced)" and partly-unpriced spend as a `≥` floor.

- **Translation fidelity fixes** (wave 32 batch D): unenumerated
  Anthropic top-level fields (`cache_control`, `inference_geo`,
  `speed`, `diagnostics`, `fallbacks`, …) are preserved in a
  `_vibe_anthropic_fields` bag, restored toward Anthropic
  upstreams, and mark the request require-anthropic-format (as
  do non-standard `thinking` types `between_tools`/`compaction`);
  guardrails scan/redact the bag. Shared `tool_choice`
  validation on every surface: `required`/`any`/named with no
  declared tools, or naming an undeclared tool, is a loud
  error/400, never silent `auto` (Gemini named/`allowed_tools`
  validated against declarations; Anthropic upstream rejects
  non-function tools like Gemini/Ollama). `reject_inexpressible`
  now covers non-text `modalities`, output `audio`,
  `prediction`, non-default `verbosity`, `safety_identifier`,
  `prompt_cache_key`, and non-`auto` `service_tier` toward
  Anthropic/Gemini/Ollama (loud failover). Declared known loss:
  `cache_control`/`strict` toward Gemini/Ollama are dropped, not
  rejected, so Claude Code failover is not blocked. Usage
  extras: Anthropic `service_tier`/`inference_geo` reach
  Anthropic clients (JSON + stream), Gemini
  `thoughtsTokenCount` reports as
  `completion_tokens_details.reasoning_tokens`, Responses usage
  gains `input_tokens_details.cache_write_tokens`. Also:
  non-object tool schemas error instead of empty substitution,
  duplicate tool names rejected (Anthropic ingress + native
  shapes), duplicate Gemini `tool_call_id` errors,
  `tool_result` content keeps its block array when a cache
  breakpoint is present, and Anthropic streams report a
  tail-matched `stop_sequence` like the JSON path. New
  table-driven conformance suite
  (`crates/vibe-router-translate/tests/conformance.rs`) pins
  outcomes per shape with known-loss declarations. Deferred:
  Anthropic `max_tokens: 0` cache pre-warm refuses loudly
  (not expressible end-to-end yet).

- **Per-API-key fairness caps + deferred audit fixes** (wave 32
  batch C): `[limits.per_api_key]` applies uniform caps to each
  configured client key individually —
  `max_concurrent_requests` / `max_concurrent_body_mb` (a
  per-key concurrency gate with the global gate's charging and
  lone-request rule) and exact fixed-window
  `requests_per_minute` — each optional, at least one required,
  zero rejected, and the table rejected when no client keys are
  configured. Identity is the first matching key (constant-time
  against every key, duplicates share a slot); slots are
  bounded by the key count and ride inside the auth pair, so a
  hot reload resizes them atomically with the keys, preserving
  held permits, the RPM window, and the aggregate rejection
  counter. Acquisition order is per-key concurrency → global
  gate → per-key RPM (a concurrency rejection never burns RPM;
  RPM counts at the extractor, cache hits included). New
  errors: `503` `client_concurrency_limit` (Anthropic
  `overloaded_error`) and `429` `client_rate_limit_exceeded`
  (Anthropic `rate_limit_error`), other keys unaffected.
  `GET /api/status` gains `per_api_key` (caps + aggregate
  `rejected_total`, or `null`). No per-key spend cap: keys are
  anonymous slots, spend attribution awaits named clients.
  Audit M1: guardrails now scan tool/function definitions
  (injection included; redact dual-writes
  `_vibe_anthropic_tool`) and side endpoints PII-only over
  their outbound text (embeddings/moderations `input`, rerank
  `query`+`documents`, speech `input`+`instructions`, images
  `prompt`, transcription multipart `prompt`) — moderations
  injection text passes to the classifier; invalid
  `x-vibe-guardrails` is a 400 on side surfaces too, with
  transparency headers on side success/error. Audit M6:
  binary side responses carry an allowlisted `Content-Type`
  (speech `audio/*`/`application/octet-stream`; transcription
  `text/plain`/`text/vtt`/SRT/`application/octet-stream`; else
  octet-stream) and `X-Content-Type-Options: nosniff` on every
  side success. Audit M5: Responses reasoning items carry
  `x-vibe-reasoning-source: verbatim_upstream_reasoning` (JSON
  and stream) — the summary text is upstream reasoning
  verbatim, not a Router-produced summary.

- **Route explanation surface** (wave 32 batch B): the routing
  driver fills a `RouteExplanation` sink progressively on every
  return (success, client error, terminal failure, and the
  missing-model / unknown-model / empty-combo / capability-gate /
  budget-gate early returns): combo, chain length, served
  candidate, `fell_back_past` (semantics unchanged), failover
  transitions, and a chronological attempt trail capped at 32
  entries (`truncated` flag; counts exact) with outcome codes
  (`served`, `failed`, `client_error`, `blocked_cooldown`,
  `blocked_rate_limited`, `demoted_capability`, `skipped_budget`,
  `skipped_capability`, `malformed`, `format_mismatch`,
  `budget_blocked`, `not_tried_attempt_cap`, `not_tried_deadline`),
  honest statuses, contacted flags, verdicts, classifier-stated
  cooldowns, per-candidate blocked-for times, and contacted
  sends (retries included). Codes/statuses/counts only — no
  detail strings, URLs, or key data. Storage gains
  `UsageRecord.route_explanation` (byte-capped `{"v":1,...}`
  JSON) in a nullable `usage`-only column via the additive
  schema v3→v4 migration (old rows null, rollup untouched).
  Every route call site passes the sink, including the
  early-commit task; failed rows book real failovers.
  `GET /api/usage/recent` rows gain `route` (object|null),
  `error_code`, and `cached`. Responses carry
  `x-vibe-router-failovers` / `x-vibe-router-served-model`
  (plus `x-vr-` aliases) on success, stream, cache hit
  (`cache`), and routed error (served-model absent); absent on
  early-committed streams and pre-routing rejections. The
  dashboard usage log shows a failovers badge and an
  expandable attempt trail (en/fa, `textContent` only).
- **Prometheus metrics** (wave 32 batch A): `GET /api/metrics`
  serves hand-rolled Prometheus text exposition
  (`text/plain; version=0.0.4`, zero new dependencies) from
  inside the admin router — admin auth and the host guard
  apply, and there is no top-level `/metrics`. Process counters
  (auth failures now split by inference/anthropic/readonly/
  admin surface, cache lookups with stream hits separate and
  evictions, gate rejections, RTK saved bytes, guardrails,
  deferred-record drops) count since process start;
  `vibe_router_recorded_*` counters read persisted usage
  through the TTL-cached costs path (requests by outcome,
  tokens as separate series, estimated/streamed/failovers,
  priced cost micros plus unpriced rows) with the
  recorded-rows caveat in HELP. Gauges cover build/start,
  registry, cache, gates with byte budget, daily budget
  (omitted when unconfigured/unknown), per-model health
  (registry-intersected concrete models only), and
  per-provider circuit/keys. Labels never carry role,
  base_url, keys, proxy, or error text. A storage failure
  degrades to process metrics plus
  `vibe_router_usage_metrics_available 0` with the recorded
  families omitted. README documents the scrape config, the
  open-mode warning, and counter lifetimes.

- **Stranger-friction fixes** (wave 31 batch B): an upstream
  404 (JSON model-not-found or non-JSON error page) is now a
  candidate fault that fails over and cools, instead of
  stopping a free/auto chain as `invalid_request_error`
  (client 400/422 still fail fast; an explicit 404 error rule
  still wins). Failover is attempt-bounded:
  `strategy.max_attempts` (default 16 contacted sends per
  request, retries included) alongside the existing
  wall-clock `strategy.request_budget_ms` (new alias
  `max_elapsed_ms`). The demo preflight sets `SO_REUSEADDR`,
  so back-to-back demo runs no longer false-positive on
  TIME_WAIT. The dashboard Status/Providers empty states show
  onboarding next steps (free catalog, config provider,
  runtime API, zero-key demo) with a copyable config snippet,
  in English and Persian. README install section leads with
  the pre-1.0 honesty note until the 1.0.0 release exists.

- **Audit fixes** (wave 31 batch A): guardrails enforcement
  can no longer be bypassed by clients — `x-vibe-guardrails:
  off` is honoured only with the new
  `[guardrails] allow_header_override = true` (default
  `false`) or when every action is `warn`, and the blocked
  message no longer teaches the bypass; private-key
  redaction now removes the whole PEM block (through the END
  line, bounded; truncated blocks lose their body lines),
  not just the BEGIN header. Truncated Gemini/Ollama streams
  (EOF without `finishReason` / `done: true`) are failures
  with an error terminal — no fabricated `stop`, and
  Responses ends `response.failed`, never
  `response.completed`, for a truncated stream. Generated
  auto chains exclude side-only models (stated capabilities
  non-empty with no chat-adjacent capability). Responses
  rejects unknown top-level fields, unsupported `include`
  values, and `top_logprobs > 0` with a loud `400` +
  `param` (`reasoning.encrypted_content` surfaces as
  `encrypted_content: null`); usage totals saturate instead
  of overflowing. Ollama client `keep_alive` and
  resource-shaping `options` (`num_ctx`, `num_gpu`, …) are
  stripped unless the provider sets
  `allow_ollama_client_options = true`; benign sampling
  options still pass.

- **Side endpoints with stated-capability gating** (wave 30
  batch 4): `POST /v1/embeddings`, `POST /v1/rerank` (the
  Cohere/Jina shape; OpenAI has no rerank endpoint),
  `POST /v1/moderations`, `POST /v1/audio/speech`,
  `POST /v1/audio/transcriptions` (multipart, hand-rolled
  parser, 26 MiB bound), and `POST /v1/images/generations`
  route through the same auth, concurrency permit, failover,
  health, budget, and usage accounting as chat. A candidate
  may serve a side endpoint only when its declaration *states*
  the matching capability — `capabilities = ["embeddings"]`
  in config (unknown names are a config error), the admin
  API, or a `capabilities` array in any catalog/discovery
  feed shape (tolerant: unknown/malformed states nothing) —
  never inferred from the model id. Combos skip incapable
  members; when nothing states the capability the answer is
  an honest 404 before any upstream contact. Bodies forward
  verbatim (model rewritten per candidate, multipart `model`
  part included) to OpenAI-format providers only, deriving
  the URL from the configured endpoint (`.../chat/completions`
  → `.../embeddings`, or a bare `.../v1` base); a 2xx without
  usable payload for the operation fails over instead of
  fabricating success. Usage records stated
  prompt/input/output/total tokens where the upstream reports
  them, estimated-zero otherwise. `GET /v1/models` and the
  CLI model list gain a `capabilities` array (combo =
  member intersection). No dashboard change.

- **Guardrails** (wave 30 batch 3): opt-in `[guardrails]`
  (`enabled = false` default; `scan_pii`/`scan_injection`
  default on, both-off is a config error) scans outbound
  request text on all three surfaces — canonical message
  text and tool-call arguments, after Caveman/RTK and before
  the cache key — for PII/secret patterns (email with
  placeholder/example exclusions, phone in international/
  NANP/trunk-`0`/`09…` forms only, Luhn-valid card-like
  numbers with known issuer prefixes and test-PAN exclusion,
  well-known API-key prefixes `sk-…`/`ghp_…`/`AKIA…`/… with
  placeholder-tail exclusion, mod-97 IBANs) and conservative
  prompt-injection override phrases in user/tool text only
  (quoted, fenced, or meta-discussed phrases never match;
  a benign coding-prompt corpus pins the false-positive
  safeguards). `pii_action = warn` (default) `| redact`
  (`[REDACTED:<kind>]`, dual-written into verbatim Anthropic
  blocks; the redacted form is cached) `| block` (local 400,
  no upstream contact); `injection_action = warn` (default)
  `| block`. Per-request `x-vibe-guardrails: off|on`
  overrides the config either way (invalid = 400 per
  surface); scanned responses carry
  `x-vibe-guardrails-action`/`-matches`/`-kinds` (+ `x-vr-`
  aliases) on success, stream, cache hit, routed error, and
  blocked alike — counts and kinds only, a matched value is
  never logged or reported. `GET /api/status` gains the
  `guardrails` block (config + cumulative counters), the
  dashboard Status page shows the toggle state and counters
  with Persian/English strings, and hot reload applies live.
  Hand-rolled matchers, no new dependencies.

- **Persian/English dashboard i18n with RTL** (wave 30 batch 2):
  the embedded dashboard ships full English and Persian string
  tables with a persisted language toggle; Persian renders
  right-to-left (layout mirrors, while numbers, ids, and code
  stay LTR), and every dashboard surface — status, providers,
  combos, usage, quota/health cards, Free Tiers, Connect,
  guardrails counters, route-explanation trail — is translated,
  including the zero-provider onboarding empty state. No build
  step and no new dependency: the string tables ship in the
  same embedded static bundle.
- **Honest free-tiers dashboard** (wave 30 batch 1): catalog
  stated free-tier limits (`limits` object: rpm/rpd/rpw/rpmo/
  tpm/tpd/tpw/tpmo/concurrency + basis/reset/source) now
  ingest in every feed shape (legacy, `provider_models`,
  keyless detailed, `providers_catalog`, discovery entries),
  tolerant per-dimension (malformed/zero = not stated, entry
  kept), survive snapshot replay, and fill declared models
  through the catalog overlay. New `GET /api/free-tiers`
  (admin-guarded) and dashboard Free Tiers tab show, per
  registered provider, stated limits exactly as stated —
  unstated dimensions are unknown, never unlimited or zero.
  Identical stated sets across a provider's models collapse
  to one set and are never multiplied by model count (the
  feed does not say whether quota is shared per account or
  per model); a provider monthly estimate exists only for a
  single stated set and derives only from stated daily
  (×30) and/or stated monthly limits. Totals are labelled
  sum-of-stated-only, count only providers whose set covers
  known-free models exclusively, name how many providers
  have no stated estimate, deduplicate identical
  endpoint+limits registrations, and are `null` (unknown)
  when nothing stated contributes — never a fabricated zero.

- **Gemini + Ollama native upstreams** (wave 29 batch 3):
  `format = "gemini"` and `format = "ollama"` providers speak
  the native protocols, translated to/from the canonical
  OpenAI-shaped body at the transport (upstream-only; no new
  client surface, no catalog changes). Gemini: `base_url` is a
  prefix (`https://generativelanguage.googleapis.com/v1beta`)
  and the router appends `/models/{model}:generateContent`
  (streaming `:streamGenerateContent?alt=sse`); a complete
  endpoint, `/chat/completions`, or a query/fragment in the
  prefix is a config/admin error. The key header is explicit
  config (`x-goog-api-key` in the examples). System
  instruction, inline-data media (data URIs only — http images
  fail over uncontacted), function declarations
  (`parametersJsonSchema` verbatim), `toolConfig` modes,
  generation config incl. thinking budget from
  `reasoning_effort`, thought parts + `thoughtSignature`
  round-trip (`extra_content.google.thought_signature` /
  `reasoning_signature`; unsigned reasoning dropped), named
  `functionResponse` results, finish-reason and usage mapping
  (completion = candidates + thoughts, cached broken out), and
  a blocked prompt (`promptFeedback.blockReason`) as a 502
  with the reason preserved. Ollama: `base_url` is the full
  `/api/chat` endpoint, NDJSON streaming, `stream` explicit
  both ways, raw-base64 `images`, argument-object tool calls,
  `tool_name` results, `options` passthrough with mapped
  sampling fields winning, `format` from `response_format`,
  and `think` only when `reasoning_effort` was explicit.
  Content a native format cannot express (`n != 1`, logit
  bias, logprobs, legacy `functions`, non-function tools,
  required/named `tool_choice` toward Ollama, …) refuses
  locally as not-contacted so combos fail over; shapeless 2xx
  bodies and empty/error streams book the same 502/failure
  verdicts as the other formats; Anthropic-only features
  refuse Gemini/Ollama candidates exactly like OpenAI ones.

- **RTK compression + `auto/tiered`** (wave 29 batch 2): RTK
  (`[rtk]`, `enabled = false` default, `min_bytes = 16384`,
  `head_bytes`/`tail_bytes = 6144`, `dedupe_repeated_lines` and
  `keep_latest` default on; bounds validated at load) shrinks
  oversized canonical tool results on every surface before the
  cache key: only `tool`/`function` text over `min_bytes` and
  ≥50 lines, consecutive duplicate runs (≥4) collapse behind an
  exact-count marker, then the middle is omitted behind an
  exact bytes/lines marker keeping whole head/tail lines.
  `cache_control`-bearing and already-marked results skip
  (idempotent); `keep_latest` leaves results after the last
  assistant message whole; verbatim Anthropic `tool_result`
  blocks dual-write when simple and skip the result entirely
  when complex. Per-request `x-vibe-rtk: off|on` overrides the
  config (invalid = 400 on chat/messages/responses);
  `x-vibe-router-rtk-saved-bytes` (+ `x-vr-` alias) reports
  exact saved bytes on success/stream/committed-stream/cache
  hit, `GET /api/status` gains the `rtk` block with cumulative
  `saved_bytes_total`, hot reload applies live. Bytes only —
  no token/dollar figure anywhere. Fifth generated auto model
  `auto/tiered`: a cost ladder over every declared model —
  operator-declared `billing = "subscription"` providers first
  (new provider field, config and `POST /api/providers`,
  persisted for runtime providers; unknown values reject,
  never inferred, stated price ignored for this ordering),
  then known-priced by stated price ascending, then
  known-paid-unpriced/unknown, then known-free last best-first,
  with up to 8 of the 64 cap slots reserved for the best free
  members and kept/declared class counts in its description.
  `auto/tiered` and `auto/cheap` are exempt from
  `server.combo_latency_ordering` reordering (capability
  demotion and the daily-budget gate still apply); reservation,
  generation-yield, and assignment exclusion inherit from the
  five-name `AUTO_MODELS` set.

- **OpenAI Responses endpoint** (wave 29 batch 1):
  `POST /v1/responses` — the third client surface, for Codex.
  Requests translate to the canonical OpenAI-chat shape at
  ingress (no `_vibe_*` extensions; echo state rides server-side
  in `ResponsesContext`) and answers translate back: `resp_`
  ids, reasoning (only when a summary was requested) / message /
  `function_call` / `custom_tool_call` output items, `length` /
  `content_filter` finishes as `incomplete` with
  `incomplete_details`, honest usage (cached/reasoning token
  details, zero when unreported). Instructions, string/array
  input (message, reasoning, function/custom call + output items;
  consecutive calls merge into one assistant turn), flat function
  tools, custom tools (canonical `{"input": …}` function wrapper,
  grammar folded into the description — Codex's `apply_patch`),
  `tool_choice` incl. `allowed_tools` (enforced by filtering),
  `reasoning.effort` (`max` → `xhigh`), `text.format` /
  `verbosity`, `max_output_tokens`. Streaming emits the full
  Responses event lifecycle with monotonic `sequence_number` and
  no `[DONE]`; `response.created`/`in_progress` stay lazy behind
  the usable-payload gate, the terminal
  completed/incomplete/failed event defers until usage lands,
  and a shapeless stream books 502 with error events. Loud `400`
  + `param` for what the Router cannot do: `previous_response_id`
  / `conversation` / `prompt` / `background: true` /
  `item_reference` (no stored responses), built-in server tools
  (`web_search`, …), unknown/server input items, orphan tool
  outputs, `file_id`-only image/file parts. `store`/`include`
  accepted and ignored (`store` echoes `false`);
  `truncation: "auto"` echoes `"disabled"`. Non-streaming
  answers cache on the canonical key; Responses streams are not
  stream-cached in v1. Auth, concurrency permit, alias, Caveman
  (before the cache key), judge-retry, disconnect accounting,
  early-commit, telemetry headers, and usage recording match the
  other surfaces. The Codex connect snippet is unblocked
  (`vibe-router env codex` now prints a working provider block).

- **Tool connection snippets + Caveman mode** (wave 28 batch 3):
  one shared pure snippet renderer (`vibe-router-config::connect`)
  behind `vibe-router env <tool>` (`claude-code` — now also
  `ANTHROPIC_DEFAULT_HAIKU_MODEL` — `codex`, `cursor`, `cline`,
  `opencode`, `openai`) and the dashboard Connect tab
  (`GET /api/connect`, admin-guarded, `{endpoint, model, tools:
  {<tool>: {title, snippet, warnings}}}`). Snippets reference the
  inference key by `$api_key_env` name (OpenCode `{env:NAME}`),
  a placeholder for literal keys, or `vibe-router` in open mode;
  no literal key — and never the admin key — is printed. Codex's
  snippet carries an explicit blocked warning (it needs
  `/v1/responses`, not yet exposed); Cursor's warns that it
  proxies through Cursor's servers and needs public HTTPS, so a
  loopback/LAN/plain-HTTP Router cannot work from Cursor.
  Caveman mode: `[caveman]` (`enabled = false` default,
  `level = light|medium|full`, optional capped `prompt`
  override), hot-reloadable, with a per-request
  `x-vibe-caveman: off|light|medium|full` override (invalid =
  400 on both surfaces). The directive appends to the last
  leading system/developer message (array content gets a text
  part without `cache_control`; Anthropic verbatim system blocks
  get it too), idempotently, before the cache key, never
  touching user/tool messages or `response_format`. Applied
  responses carry `x-vibe-router-caveman: <level>` (+
  `x-vr-caveman`) on success/stream/cache-hit on both surfaces;
  `GET /api/status` gains `caveman.{enabled,level}`. No
  token-savings claim is made anywhere.

- **Quota/health dashboard cards** (wave 28 batch 2):
  `GET /api/health` gains per-model `provider`,
  `cooling_until_ms`, `rpm_reset_after_ms`, `rpm_remaining`
  (null without a configured limit), `last_success_age_secs`
  (null when never observed), `in_flight`, server-computed
  `observed_limit.reset_in_ms` / `age_ms`, and a trailing-24h
  `measured` block (null with no samples), plus top-level
  `measured_window_secs`, `measured_available`, and a
  `providers[]` rollup (enabled, circuit, key health with
  earliest cooldown, health counts, quota as the *lowest*
  reported remaining — never summed across models or keys —
  and measured success pooled over served model keys only, so
  combo/alias-addressed rows are not double-counted; disabled
  runtime providers are included). A storage failure degrades
  measured to unavailable with a 200 instead of darkening
  health. `ObservedLimit` gains `reset_clamped` (omitted when
  false) when a reset hint exceeded the 10-minute clamp.
  `GET /api/status` gains `daily_budget` (null without a cap;
  spend/remaining null when no same-day total is cached —
  unknown, not zero; the poll never triggers a refresh). The
  dashboard Status page renders Provider Quota & Health cards
  and a daily-budget strip from these fields, stating unknown
  quota/measured/spend as unknown.

- **Generated `auto` models** (wave 28 batch 1): with
  `server.auto_combos` on (the default), the registry now also
  generates `auto`, `auto/coding`, `auto/fast`, and `auto/cheap`
  over every declared concrete `provider/model` (deduplicated,
  each chain capped at 64 members after ordering, the cap stated
  in the combo description; omitted entirely when nothing is
  declared). `auto` reuses the same-model ordering (known-free,
  then stated tier/score, then measured success/p50);
  `auto/coding` orders by tool-support class, tier, score, and
  measured reliability; `auto/fast` by measured then stated p50
  with known-unreliable members (success < 0.5 on ≥5 samples)
  last and standard → weak → strong tier as the latency-class
  tiebreak; `auto/cheap` by known-free/zero price, stated price
  ascending, unknown price, then known-paid-unpriced. Orderings
  demote, never drop; unknown metadata ranks after known;
  measured/stated evidence floors are ≥5 samples. The four are
  advertised on `GET /v1/models`, routable on both surfaces, and
  valid `[roles.*]` models; assignment ranking (and the boss
  heuristic fallback) never picks them (a configured role
  pointing at one is still honored). The name
  `auto` is now reserved: a config provider/combo named `auto`
  is a config error, a new runtime provider/combo/alias named
  `auto` is rejected on the admin API, CLI, and MCP surfaces,
  combo members naming any of the four are rejected everywhere
  (including the catalog `daily-free` chain), and the catalog
  never auto-registers a provider named `auto`. Generation
  yields to a pre-existing owner of a name (stored combo/alias,
  or a provider named `auto`, which suppresses all four), and a
  pre-existing stored `auto` provider/combo/alias stays editable
  and disable-able. `server.auto_combos = false` removes the
  four along with the same-model combos. (A fifth,
  `auto/tiered`, joined in wave 29 batch 2 — five generated
  auto models in total today: `auto`, `auto/coding`,
  `auto/fast`, `auto/cheap`, `auto/tiered`.)

- **Distribution pipeline + `update --check`** (wave 27):
  `.github/workflows/release.yml` builds five platform targets
  (Linux x86_64/arm64, macOS x86_64/arm64, Windows x86_64) on a
  `v*` tag and packages each binary with README/LICENSE/
  CHANGELOG/example config; `workflow_dispatch` is an
  artifacts-only dry run. One-line installers `install.sh`
  (Linux/macOS) and `install.ps1` (Windows) download the
  archive for the host platform from GitHub Releases, verify
  its SHA-256 against `checksums.txt`, and refuse to install
  on mismatch (`VIBE_ROUTER_VERSION` / `VIBE_ROUTER_INSTALL_DIR`
  / `VIBE_ROUTER_BASE_URL` overrides for mirrors and local
  testing). A `Dockerfile` builds a minimal non-root image
  (build-from-clone; no published image) with a `/v1/models`
  healthcheck. `vibe-router update --check` asks GitHub for the
  latest release tag and compares it with the running version —
  read-only, it prints the install command instead of replacing
  the binary, and answers "no published release found yet" on
  a 404. Nothing was published in this wave: the first binary
  release is 1.0.0, and until then the installers have nothing
  to download.

- **Routing/health audit fixes (wave 26 batch A)**: latency
  ordering now runs within capability tiers (a fast
  stated-incapable candidate no longer jumps ahead of capable
  ones); budget expiry during a same-candidate retry sleep
  keeps the contacted verdict (429/401) instead of a
  breaker-counted 504; same-candidate retries and key rotation
  re-admit through the half-open canary gate atomically,
  claiming the probe when it is free; client disconnect
  mid-stream releases the health in-flight count; error text
  rules only match on plausible statuses (a 400 mentioning
  "capacity" is a client error again) and fixed-cooldown
  fallbacks no longer reset the exponential-backoff level;
  an unusable key secret no longer masks a cooling key's
  reopen; sibling canary verdicts after the breaker closes no
  longer move it.
- **Docs/help accuracy pass**: quickstart now disables the
  default-on proxy/local auto-discovery explicitly (banner
  "Providers: 2" holds as written); binary/RSS figures corrected
  to measured MB/MiB; cache `max_memory_mb`/`ttl_seconds` labelled
  restart-only (example cap commented out so copying it no longer
  overrides the profile default); CLI help names the Anthropic
  surface and claude-code-only `env`; demo mock ports are
  overridable (`VIBE_DEMO_PRIMARY_PORT`/`VIBE_DEMO_BACKUP_PORT`);
  CI/CONTRIBUTING fmt gate covers the whole workspace
  (`cargo fmt --all -- --check`).

- **Dashboard proxy save no longer leaks or resets**: the
  derived proxy id now comes from host/port/path only (mirroring
  the CLI) instead of the raw URL, so a `user:pass@` password no
  longer lands in the persisted/listed id; the save omits
  `enabled`/`weight` (the admin API preserves the stored pair)
  instead of hardcoding `true`/`1` and silently re-enabling a
  disabled proxy; and the message reports the server's new
  `outcome` (`created`/`updated`/`unchanged` on
  `POST /api/proxies`) instead of always claiming "added".
- **`auth_scheme` spellings normalize before persist**:
  `BEARER` / ` Bearer ` validated (trim + case-fold) but stored
  raw, so the provider served a custom `BEARER` header with the
  secret raw and no `Authorization`, behind a 201. They now
  store/echo/serve as `Bearer` (a genuine custom header name is
  trimmed and kept), and a legacy stored spelling also serves
  as Bearer.
- **Provider-create parity completed** (wire behavior):
  `POST /api/providers` now rejects empty/whitespace/duplicate
  `api_keys` (including a duplicate of `auth_secret`), an empty
  `auth_secret` (explicit `null` still clears), duplicate,
  transport-reserved (`Content-Type`/`Content-Length`/`Host`),
  and auth-colliding headers (a pinned `Authorization` with no
  credential stays valid, as in config), and model
  `price_micros` above the rate cap (previously advertised raw
  on `/v1/models` while pricing clamped it). The create echo's
  `key_count` is pool-derived, agreeing with
  `GET /api/providers` even for legacy pools.
- **Playground reports stream failure honestly**: an in-stream
  `{"error": ...}` frame (or `finish_reason: "error"`) now
  shows "Failed" with the error, and a stream ending without
  `[DONE]` shows "Truncated", instead of always "Completed".
- **Persistence detail stays off the inference surface**:
  `GET /v1/models` storage failures return a generic
  `persistence_failed` message/code (detail to the log) instead
  of raw filesystem paths and rusqlite/SQL text; admin `/api/*`
  keeps the detail.
- **Combo description preserve-on-omit**: `POST /api/combos`
  without `description` keeps the stored one (explicit `null`
  clears, a value replaces), and the dashboard omits an empty
  description box instead of erasing the stored text per save.
- **Dashboard latencies are `n/a` at zero requests** instead of
  a measured-looking `0 ms` (status card and costs page).
- **`/api/health` rpm consistency**: `rpm_used` is 0 for models
  with no configured limit, matching `/api/status` and
  `/v1/models`, instead of the unbounded tracker's raw count.
- **Reserved alias names + control characters** (wire
  behavior): `daily-free` and `free` cannot be set as aliases
  on any surface (admin API, CLI, MCP — the config-only CLI/MCP
  registry has neither, so `set_alias` used to persist a dead
  or catalog-overwriting alias), and `POST /api/aliases`,
  `/api/proxies`, and `/api/combos` reject control characters
  (ESC, newline, …) in names/ids/targets like the CLI/MCP
  surfaces already did. `GET /api/usage/recent` rejects unknown
  query parameters instead of silently ignoring them.

- **Secret-bearing types no longer print secrets in `Debug`**
  (hardening): `RouterConfig`/`ServerConfig`/`ProviderConfig`/
  `AuthConfig`, `AppConfig`, storage `Provider`/`RuntimeProvider`/
  `ProxyRecord`/`CatalogSnapshot`, providers `ProxyEntry`/
  `ProxyPool`, and the server's resolved auth keys previously
  derived `Debug` over literal API keys, pinned header values,
  and credentialed URLs (`user:pass@`, query tokens), so any log
  line or panic formatting one would echo the secret. They now
  format manually — key lists as a redacted count, headers as
  names only, URLs through the shared core redactor (userinfo,
  query, and fragment stripped), catalog payloads as a byte
  count; `env:`/`file:` secret references still show as
  references. Serialization is unchanged.
- **`GET /api/status` endpoint is a valid URL on IPv6 binds**:
  the endpoint was rendered from the bare bind form, so a
  `[::1]`/`::1` host produced the invalid
  `http://::1:20128/v1`. It now comes from
  `AppConfig::endpoint_url`, which brackets colon hosts
  (`http://[::1]:20128/v1`) and maps wildcard binds
  (`::`/`0.0.0.0`) to loopback; IPv4/hostname output is
  unchanged. The CLI client endpoint shares the same rendering.
- **Cooldown bounds apply on hot reload, both halves**:
  `limits.cooldown.transient_ms`/`max_ms` previously swapped
  only in the classifier while the health tracker's bounds
  stayed at the built values until restart (with a restart-only
  warning claiming neither applied) — raising `max_ms` silently
  did nothing to TimedOut/Fallback cooling or prune age. The
  health bounds are now shared atomics swapped in
  `swap_config`; existing cooldowns are not recomputed.
- **No spurious `server.host/port` restart-only warning with
  `--host`/`--port`**: the overrides were baked into the built
  config but reload loaded the raw file without reapplying
  them, so every reload warned the bind had changed. Reload
  now reapplies the same overrides (with `[::1]` normalized
  like TOML loading) before swapping.

- **Anthropic-only features are no longer silently degraded**
  (wire behavior): a `/v1/messages` request carrying server tools
  (e.g. `web_search_20250305`), `mcp_servers`, `container`,
  `context_management`, assistant server-tool history, Files-API
  `file_id` image/document blocks (including nested in a
  `tool_result` or in system blocks), url-sourced documents, or
  assistant-turn image/document blocks now
  requires an Anthropic-format candidate — combos fail over past
  OpenAI-format members (which are never contacted), and a direct
  OpenAI-format model (or an all-OpenAI combo) answers `400`
  `invalid_request_error` instead of sending the server tool as a
  plain function tool, dropping the verbatim fields, handing an
  Anthropic Files-API id to an OpenAI-shaped upstream (or
  degrading a file image to placeholder text), putting a document
  URL in the base64 `file_data` field, or dropping assistant-turn
  image/document blocks. Base64/text documents and base64/url
  images still translate and route as before. Wrong-typed
  known Anthropic fields (`system`, `tool_choice`,
  `temperature`/`top_p`/`top_k`, `stop_sequences`) likewise answer
  a local `400` instead of vanishing in translation; unknown
  top-level fields stay allowed.
- **Adaptive thinking carries its default effort** (wire
  behavior): `thinking: {type: "adaptive"}` now maps to
  `reasoning_effort: "high"` (Anthropic's adaptive default)
  toward OpenAI-shaped upstreams instead of omitting the field
  and inheriting the upstream's default; an explicit
  `output_config.effort` still wins. Effort coercion likewise
  sees the adaptive default: a model accepting no effort levels
  strips the verbatim adaptive thinking, and clamping it down
  materializes the level as `output_config.effort` so an
  Anthropic upstream is not re-asked for high.
- **Tool errors stay visible toward OpenAI-shaped upstreams**
  (wire behavior): `tool_result.is_error` was preserved for
  Anthropic upstreams but stripped with the other canonical
  markers toward OpenAI-shaped ones, losing the signal. The tool
  message content now carries a `[tool error] ` text prefix
  (a prepended text part for array content, never a bare
  `is_error` field, never double-prefixed).
- **Cache tokens on the usage endpoints** (additive JSON):
  `GET /api/usage/totals`, the `totals` object of
  `GET /api/status`, and each `GET /api/usage/recent` row now
  carry `cache_read_input_tokens` /
  `cache_creation_input_tokens` — the prompt-cache subsets of
  `prompt_tokens`, under the same names `GET /api/costs` already
  used. The dashboard status card reads them from totals (so
  they survive a costs-fetch failure) and the Recent Request
  Log shows them per request when nonzero.
- **Byte-weighted concurrency gate**
  (`server.max_concurrent_body_mb`, absent = hardware-profile
  default VPS 64 / Portable 256 / Workstation 512 MiB,
  hot-reloadable, `0` rejected, no off switch): the
  concurrent-request count cap alone admitted count x the
  32 MiB body limit — 32 x 32 MiB = 1 GiB of request bodies
  on the VPS profile, before JSON-parse expansion. The
  inference gate now also budgets the summed declared
  request-body sizes in flight: each request is charged its
  `Content-Length` (rounded up to 64 KiB units, capped at
  the 32 MiB body limit; no usable length, e.g. chunked
  transfer, is charged a fixed 4 MiB) after auth and before
  its body is read, held until the response stream ends and
  released on completion, error, and client disconnect
  alike. Small requests stay count-bound exactly as before
  (the profile budgets hold the full profile request count
  at a 2 MiB average body); many large bodies are bounded by
  bytes (two max-size bodies at once on VPS, not 32); a lone
  request is always admitted to an empty byte gate, even
  over the whole budget. Byte saturation answers the same
  `503` (`overloaded` / Anthropic `overloaded_error`) +
  `Retry-After: 1` as count saturation, never queued, and
  counts into `concurrency.rejected_total`; no wire-format
  change. Shrinking the budget on reload never revokes held
  charges.
- **Accepted-connection cap** (`server.max_connections`,
  absent = hardware-profile default VPS 128 / Portable 256 /
  Workstation 512, hot-reloadable, `0` rejected, no off
  switch): the concurrent-request cap cannot bound
  pre-header connections, which sit pre-auth held only by
  the 30s header-read timeout — measured ~13 KiB RSS + 1 FD
  per idle/pre-header connection, and ~1,014 of them (a
  sustained ~34/s refresh) exhaust a 1024 soft FD limit,
  starving legitimate clients in the accept backlog and
  leaving no FD for upstream connections. The accept loop
  now takes a permit per connection before spawning its
  task, held until the connection closes; excess connections
  are closed immediately, never queued. Defaults sit above
  the profile request caps so in-flight inference plus
  dashboard/models/admin and pooled idle keep-alive
  connections fit, with worst-case FD use under a 1024 soft
  limit on every profile; an effective connection cap at or
  below the request cap warns at startup/reload.
  `GET /api/status` gains additive
  `connections.{limit,open,rejected_total}`.
- **Global concurrency cap** (`server.max_concurrent_requests`,
  absent = hardware-profile default VPS 32 / Portable 128 /
  Workstation 256, hot-reloadable, `0` rejected, no off
  switch): per-request resources were bounded but the
  concurrent inference count was not (measured ~84 KB RSS +
  2 FDs per sleeping request, ~5.9 MB per 1 MiB-body request;
  1,000 concurrent 100 KB requests ≈ 700 MB + 2,000 FDs).
  Excess `POST /v1/chat/completions` / `POST /v1/messages`
  requests are now rejected before their body is read —
  never queued — with `503` (`overloaded` / Anthropic
  `overloaded_error`) + `Retry-After: 1`; the slot is held
  until the response stream ends, dashboard/models/admin are
  exempt, shrinking on reload never revokes held slots, and
  `GET /api/status` gains additive
  `concurrency.{limit,in_flight,rejected_total}`.

- **Dashboard honesty:** model health on `GET /api/providers`
  (additive `health` on `GET /api/status` / `GET /api/health`
  model entries, and the dashboard badges) is now reported as
  observed — `cooling` / `degraded` / `healthy` / `unknown`.
  A provider whose freshest verdict is a 5xx/timeout, 429, or
  401/402/403 reads `degraded` once its cooldown lapses instead
  of `healthy` merely because an entry existed and its circuit
  never tripped; `healthy` requires an observed success, and
  the dashboard's circuit badge names recent failures on a
  closed circuit. Usage totals (`GET /api/usage/totals`,
  `GET /api/status`) count cache hits as requests — they always
  did in SQL, as zero-cost `cached` rows — and the totals cache
  is now invalidated by every recorded row, so totals no longer
  lag the live cache counters for up to the 10s TTL after a hit.
- **README:** the zero-key demo moved to the top (prerequisites,
  Unix/Bash limitation, and the exact `DEMO_KEEP_RUNNING=1`
  command with dashboard URL and Ctrl+C stop stated before the
  commands), Quick Start now says to remove a deleted provider's
  combo entry and skip its key export, states the Ollama
  prerequisites and config-file location/working directory, puts
  the open-auth warning beside the minimal config, and names
  where the dashboard tester lives (Combos page).

- **Body-read deadline** (`server.body_read_timeout_ms`, default
  60s, hot-reloadable, `0` rejected): collecting a request body
  on the inference and admin surfaces is timed, so a slow-loris
  trickle or an unfinished `Content-Length` answers `408`
  (`request_timeout`) in the surface envelope instead of holding
  the connection and handler task indefinitely. Only collection
  is timed — SSE response streaming is never cut by it. A local
  Anthropic-surface `413` now also carries the
  `request_too_large` type, matching upstream passthrough.
- **Panic guard:** a panic in any handler, extractor, or fallback
  now answers a clean `500` in the surface's error envelope
  (`internal_error` / Anthropic `api_error`) instead of dropping
  the connection; the panic message is logged server-side only.
  A panic inside an already-committed streaming body still aborts
  that stream after the chunks already sent — no envelope is
  possible once the `200` head is on the wire.
- **Opt-in stream early-commit** (`strategy.stream_early_commit_ms`,
  off by default): routing that outlives the grace period commits the
  streaming response to `200` SSE with keep-alives while failover
  continues, bounding time-to-first-byte behind header-timeout
  proxies. Terminal failures after commit arrive as in-stream error
  frames (no `[DONE]`), telemetry headers are omitted, and the usage
  row keeps the real terminal status.
- **Error-envelope completeness:** every surface answers its own JSON
  error envelope (OpenAI / Anthropic / admin) — including wrong-method
  and unknown-path verdicts — instead of framework plain text, and a
  daily-budget `429` carries `Retry-After` to the next UTC midnight.
  The canonical example config was brought to parity with the schema.
- RPM accounting is per actual send: same-candidate retries and
  multi-key rotation each book a slot and stop when the window is
  full; reserve slots refund until a send contacts an upstream.
  `GET /v1/models` reports `rpm_used` as a number for concrete models
  (0 when untracked) with additive `rpm_reset_after_ms`, and ordering
  evidence floors (5 samples; latency needs 5 successes) gate
  auto-combo/latency ordering.

- **Behavior change (hardening):** pricing rates are capped at
  1,000,000,000,000 micro-dollars per 1M tokens ($1M per 1M
  tokens) at the admin API, the CLI, and storage — an unbounded
  rate previously priced usage at a cost that wrapped negative
  and silently disabled the daily-budget gate. Stored costs now
  saturate instead of wrapping; pre-existing out-of-bounds rate
  rows clamp to the ceiling on load. The persisted catalog
  snapshot's 8 MiB cap is enforced on load/replay as well as
  save, its embedded feed URL must match the configured one, and
  a far-future stored `generated_at` watermark is clamped on
  seed so it cannot freeze catalog sync. The read-only store's
  `immutable=1` fallback also refuses a non-empty rollback
  `-journal` (and non-UTF-8 paths it cannot address faithfully).
  Unknown paths — including `//api/...` and `/API/...`
  lookalikes, which get the admin auth verdict first — always
  answer the JSON 404 envelope, never plain text.
- **Behavior change:** when every candidate is cooling down /
  rate-limited, a request now waits for the earliest reopen only
  up to `strategy.max_blocked_wait_ms` (default 2000; `0` = never
  wait). Beyond the cap it fails fast with 429/503 + `Retry-After`
  instead of sleeping inside the request for a whole cooldown.
- RPM accounting: a send is charged from dispatch, so a client
  disconnect after dispatch no longer refunds its slot (pre-dispatch
  local refusals still refund), and refunds carry the window
  generation so a stale refund cannot decrement a later window.
- Early-commit: a client disconnect during the grace period now
  cancels routing and books `499` instead of detaching it.

- The remote catalog snapshot persists across restarts: after each
  changed sync the applied collections are saved (8 MiB cap) and
  replayed at startup before the first fetch, so a restart serves
  the catalog it already had while the feed mirror is down. The
  stale-feed `generated_at` guard is seeded from the snapshot too.
  A snapshot saved from a different feed URL is ignored.
- `GET /v1/assignment` roles carry an additive `readiness`
  evidence object (`basis`: `observed_success` / `never_observed`
  / `cooling` / `rate_limited` / `unavailable`, last-success and
  last-error ages, retry-after). `never_observed` means no success
  observed by this process — ready is not proven. `status` and
  `offline_fallback_recommended` are unchanged; no active probing.
- The TUI dashboard reads the database truly read-only (no writer,
  WAL, or schema setup; a missing/old/newer schema is a named
  error, never fabricated zeros).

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
