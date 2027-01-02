#!/usr/bin/env bash
# Vibe Router zero-key demo: mock primary (always 503) -> mock backup
# (healthy) failover combo, plus a round-robin combo alternating the
# backup with a healthy mock peer. No API keys, loopback only.
#
# Usage:
#   examples/demo/demo.sh [path-to-vibe-router-binary]
#
# With no argument the binary is taken from target/release/vibe-router
# at the repository root (build it first: cargo build --release).
# Ports: router 20150 (override with VIBE_DEMO_PORT), mocks
# 20151/20152/20153 (override with VIBE_DEMO_PRIMARY_PORT /
# VIBE_DEMO_BACKUP_PORT / VIBE_DEMO_PEER_PORT; the generated demo
# config is rewritten to match).
# Set DEMO_KEEP_RUNNING=1 to leave the demo up at the end (dashboard
# inspection); Ctrl+C then cleans up. Everything started here is
# killed on exit either way, and the demo database is removed.
set -eu
# Wave 91 batch C L2: a curl failure inside a pipe
# (stream/models/messages beats) must fail the beat,
# not hide behind the consumer's exit status.
set -o pipefail

# Argument contract first (wave 92 batch C): `--help`
# used to be treated as a binary path, and extra
# arguments were silently ignored while the demo ran.
# Help prints usage and exits 0; anything beyond one
# binary path (or a flag-shaped one) is a usage error.
# Neither starts anything.
usage() {
    cat <<'EOF'
Usage: examples/demo/demo.sh [path-to-vibe-router-binary]

Zero-key demo against loopback mock upstreams. With no
argument the binary is target/release/vibe-router at the
repository root (build it first: cargo build --release).

Environment:
  VIBE_DEMO_PORT           router port (default 20150)
  VIBE_DEMO_PRIMARY_PORT   mock primary port (default 20151)
  VIBE_DEMO_BACKUP_PORT    mock backup port (default 20152)
  VIBE_DEMO_PEER_PORT      mock peer port (default 20153)
  DEMO_KEEP_RUNNING=1      leave the demo up at the end
EOF
}
case "${1:-}" in
    -h|--help)
        [ "$#" -eq 1 ] || { usage >&2; exit 2; }
        usage
        exit 0
        ;;
esac
if [ "$#" -gt 1 ]; then
    echo "error: expected at most one argument (binary path), got $#." >&2
    usage >&2
    exit 2
fi
case "${1:-}" in
    -*)
        # Never echo a control-carrying value (wave 112
        # batch C): a newline in the option injected
        # fake lines into the demo log.
        case "$1" in
            *[[:cntrl:]]*)
                echo "error: unknown option (control-carrying value)." >&2
                ;;
            *)
                echo "error: unknown option '$1'." >&2
                ;;
        esac
        usage >&2
        exit 2
        ;;
esac
# An explicitly empty binary path (wave 109 batch C)
# was silently replaced with the default binary and
# the whole demo ran on a binary nobody named.
if [ "$#" -eq 1 ] && [ -z "$1" ]; then
    echo "error: binary path argument is empty; pass a path or omit the argument." >&2
    usage >&2
    exit 2
fi

# DEMO_KEEP_RUNNING: `=true` is the natural spelling a
# stranger reaches for; it used to be silently ignored, so
# the demo exited and cleaned up exactly when they meant
# to inspect the dashboard (wave 101 batch C). Accept the
# common truthy spellings, refuse anything else by name
# before anything starts.
case "${DEMO_KEEP_RUNNING:-}" in
    ''|0|false|FALSE|no|NO|off|OFF) DEMO_KEEP_RUNNING="" ;;
    1|true|TRUE|yes|YES|on|ON) DEMO_KEEP_RUNNING=1 ;;
    *)
        case "$DEMO_KEEP_RUNNING" in
            *[[:cntrl:]]*)
                echo "error: DEMO_KEEP_RUNNING must be 1 (or true/yes/on) to keep the demo running, got a control-carrying value." >&2
                ;;
            *)
                echo "error: DEMO_KEEP_RUNNING must be 1 (or true/yes/on) to keep the demo running, got '${DEMO_KEEP_RUNNING}'." >&2
                ;;
        esac
        exit 2
        ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
BIN="${1:-$REPO_ROOT/target/release/vibe-router}"
PORT="${VIBE_DEMO_PORT:-20150}"
PRIMARY_PORT="${VIBE_DEMO_PRIMARY_PORT:-20151}"
BACKUP_PORT="${VIBE_DEMO_BACKUP_PORT:-20152}"
PEER_PORT="${VIBE_DEMO_PEER_PORT:-20153}"

# Cleanup trap FIRST (wave 89 batch C): the temp dir and
# the early validation exits used to precede the trap, so
# a missing binary or a bad port leaked the temp dir (and
# a Ctrl+C during startup leaked the children). Everything
# the trap touches starts empty and is filled in below.
TMP_DIR=""
DB=""
HDRS=""
MOCK_PID=""
ROUTER_PID=""
cleanup() {
    trap - EXIT INT TERM
    if [ -n "$ROUTER_PID" ]; then
        kill "$ROUTER_PID" 2>/dev/null || true
        wait "$ROUTER_PID" 2>/dev/null || true
        ROUTER_PID=""
    fi
    if [ -n "$MOCK_PID" ]; then
        kill "$MOCK_PID" 2>/dev/null || true
        wait "$MOCK_PID" 2>/dev/null || true
        MOCK_PID=""
    fi
    [ -n "$HDRS" ] && rm -f "$HDRS"
    if [ -n "$DB" ]; then
        rm -f "$DB" "$DB-wal" "$DB-shm"
    fi
    [ -n "$TMP_DIR" ] && rm -rf "$TMP_DIR"
    true
}
trap cleanup EXIT
# INT/TERM clean up AND exit: a handler that only cleans
# up lets bash resume the script with its children dead.
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

# Ports must be numbers in 1-65535, judged numerically:
# 020150 is port 20150 (distinctness included), and a
# non-numeric override gets a named error here instead of
# a Python traceback from the bind preflight below.
validate_port() { # $1 = value, $2 = override env var; echoes canonical port
    case "$1" in
        '' | *[!0-9]*)
            case "$1" in
                *[[:cntrl:]]*)
                    echo "error: $2 must be a port number (1-65535), got a control-carrying value." >&2
                    ;;
                *)
                    echo "error: $2 must be a port number (1-65535), got '$1'." >&2
                    ;;
            esac
            return 1
            ;;
    esac
    _port="$1"
    while [ "${#_port}" -gt 1 ]; do
        case "$_port" in
            0*) _port="${_port#0}" ;;
            *) break ;;
        esac
    done
    if [ "${#_port}" -gt 5 ] || [ "$_port" -lt 1 ] || [ "$_port" -gt 65535 ]; then
        echo "error: $2 must be a port number (1-65535), got '$1'." >&2
        return 1
    fi
    printf '%s' "$_port"
}
PORT="$(validate_port "$PORT" VIBE_DEMO_PORT)"
PRIMARY_PORT="$(validate_port "$PRIMARY_PORT" VIBE_DEMO_PRIMARY_PORT)"
BACKUP_PORT="$(validate_port "$BACKUP_PORT" VIBE_DEMO_BACKUP_PORT)"
PEER_PORT="$(validate_port "$PEER_PORT" VIBE_DEMO_PEER_PORT)"
BASE="http://127.0.0.1:$PORT"
# Distinctness on the canonical numeric values above.
if [ "$PORT" = "$PRIMARY_PORT" ] || [ "$PORT" = "$BACKUP_PORT" ] || \
   [ "$PORT" = "$PEER_PORT" ] || [ "$PRIMARY_PORT" = "$BACKUP_PORT" ] || \
   [ "$PRIMARY_PORT" = "$PEER_PORT" ] || [ "$BACKUP_PORT" = "$PEER_PORT" ]; then
    echo "error: demo ports must be distinct (router $PORT, primary $PRIMARY_PORT, backup $BACKUP_PORT, peer $PEER_PORT)." >&2
    echo "Override with VIBE_DEMO_PORT / VIBE_DEMO_PRIMARY_PORT / VIBE_DEMO_BACKUP_PORT / VIBE_DEMO_PEER_PORT." >&2
    exit 1
fi
# Generated config: the checked-in vibe-router.toml with the mock
# ports rewritten to the (possibly overridden) values above. It
# lives in a temp dir, so the demo database (relative sqlite_path,
# resolved against the config directory) lands there too.
TMP_DIR="$(mktemp -d)"
# Wave 156 batch C: the beat-start marker a stated
# latency meets (proof.sh wave 155 twin); exported
# for assert_headers_clean below.
export DEMO_BEAT_START_FILE="$TMP_DIR/beat-start"
# Wave 157 batch C: the inference request-ids stated
# so far, exported for assert_headers_clean below;
# the router mints a fresh id per request, so a
# replayed id across beats is a canned answer
# (proof.sh twin).
export DEMO_REQIDS_FILE="$TMP_DIR/beat-request-ids"
CONFIG="$TMP_DIR/vibe-router.toml"
sed -e "s/:20151\//:__PRIMARY__\//" -e "s/:20152\//:__BACKUP__\//" \
    -e "s/:20153\//:__PEER__\//" \
    -e "s/:__PRIMARY__\//:$PRIMARY_PORT\//" \
    -e "s/:__BACKUP__\//:$BACKUP_PORT\//" \
    -e "s/:__PEER__\//:$PEER_PORT\//" \
    "$SCRIPT_DIR/vibe-router.toml" > "$CONFIG"
# Restrict the generated config (wave 96 batch C): at a
# normal umask it lands group-readable, so a stranger's
# first run opened with group-readable/writable warnings
# about a file this script itself just created.
chmod 600 "$CONFIG"
DB="$TMP_DIR/vibe-router-demo.db"

# A bare binary name (`demo.sh vibe-router`, the
# installed spelling) resolves on PATH (wave 105 batch
# C): it used to be judged as a relative path and
# refused as "not found" while sitting executable on
# PATH. Only a name with no slash resolves this way;
# the default and explicit paths are judged as given.
case "$BIN" in
    */*) ;;
    *)
        if resolved="$(command -v "$BIN" 2>/dev/null)"; then
            BIN="$resolved"
        fi
        ;;
esac
# -f as well as -x (wave 104 batch C): a directory is
# +x, so a directory passed as the binary reached the
# validate beat and died with a bare "Is a directory".
if [ ! -f "$BIN" ] || [ ! -x "$BIN" ]; then
    case "$BIN" in
        *[[:cntrl:]]*)
            echo "error: vibe-router binary not found/executable (control-carrying path)" >&2
            ;;
        *)
            echo "error: vibe-router binary not found/executable: $BIN" >&2
            ;;
    esac
    echo "build it first (cargo build --release) or pass its path:" >&2
    echo "  $0 /path/to/vibe-router" >&2
    exit 1
fi
command -v curl >/dev/null || { echo "error: curl is required" >&2; exit 1; }
command -v python3 >/dev/null || { echo "error: python3 is required (mock upstream)" >&2; exit 1; }

# The demo talks to loopback only; a proxy from the environment must
# never see (or break) these requests. Merge the uppercase
# NO_PROXY entries too (wave 120 batch C, proof.sh parity):
# overwriting NO_PROXY from the lowercase variable alone
# dropped a user's uppercase-only bypass list for the
# router child this script starts.
export no_proxy="127.0.0.1,localhost${no_proxy:+,$no_proxy}${NO_PROXY:+,$NO_PROXY}"
export NO_PROXY="$no_proxy"

beat() { printf '\n== %s ==\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
assert_ctype() { # $1 = expected media type, headers in $HDRS
    _ct_count="$(grep -ci '^content-type:' "$HDRS" || true)"
    [ "$_ct_count" -le 1 ] || fail "duplicate content-type header"
    _ct="$(grep -i '^content-type:' "$HDRS" | tr -d '\r' | head -n 1 | cut -d: -f2- | sed 's/^ *//;s/;.*//;s/ *$//' | tr 'A-Z' 'a-z')"
    # Wave 133 batch C: an absent content-type passed
    # every beat; the demo runs its own binary, which
    # always states one, so absent proves nothing.
    [ "$_ct" = "$1" ] || fail "expected content-type $1, got '${_ct:-<absent>}'"
    # Wave 134 batch C: a charset of "banana" beside
    # the right media type completed the demo.
    _charset="$(grep -i '^content-type:' "$HDRS" | tr -d '\r' | head -n 1 | sed -n 's/.*[Cc][Hh][Aa][Rr][Ss][Ee][Tt]=\([^;]*\).*/\1/p' | sed 's/^ *//;s/ *$//;s/^"//;s/"$//' | tr 'A-Z' 'a-z')"
    [ -z "$_charset" ] || [ "$_charset" = "utf-8" ] || fail "expected content-type charset utf-8, got '$_charset'"
    # A parameter the router never states beside its
    # charset (wave 135 batch C, proof.sh twin).
    _params="$(grep -i '^content-type:' "$HDRS" | tr -d '\r' | head -n 1 | cut -d';' -f2- -s | tr 'A-Z' 'a-z')"
    case "$_params" in
        ''|' charset=utf-8'|'charset=utf-8') ;;
        *) fail "expected content-type charset utf-8, got '$_params'" ;;
    esac
}

# Stated router headers judged like proof.sh (wave
# 135 batch C): alias twins state together or not at
# all, headers the demo never earns (deadline/tags/
# trace echoes it never presented, count-tokens/
# export/retry-after on a served 200, x-accel-
# buffering off the stream beat) never state, only
# the requests rate-limit trio states in the surface
# spelling with a window-bounded reset, the
# guardrails trio states whole, a served-model rides
# its failover count, figures state canonically, the
# dropped-fields list states sorted/deduplicated,
# and plain beats (models/dashboard) carry no
# inference telemetry. Wave 136 batch C: generic
# headers no beat earns (public cache-control,
# CORS grants, www-authenticate/allow/content-
# disposition/CSP off the dashboard, request-only
# names echoed), a cache identity with no HIT, an
# affinity outcome beside a HIT, healing on a hit
# or the stream, and a day-stale Anthropic reset
# completed the demo beside them (proof.sh twin).
# Wave 137 batch C: the next generic layer
# (set-cookie / location / refresh, cache
# validators, content-encoding / range, auth
# challenges, clear-site-data / timing-allow-
# origin / alt-svc / link / digest, browser
# security headers), a latency past the beat
# timeout, a non-canonical guardrails kind count,
# and invented cache / affinity / combo-strategy /
# caveman / guardrails / healed / normalized
# labels completed the demo beside them. Wave 138
# batch C: the next generic layer (reporting /
# browser / CDN grants, forwarding echoes), header
# figures past the bounds of a demo request, and
# the guardrails/cache relations proof.sh judges
# (kinds summing to matches, action relations, a
# HIT stating cache identity and zero figures)
# completed the demo beside them. Wave 139
# batch C: the vendor/proxy/echo layer, invented
# x-vibe-*/x-vr-* names outside the closed header
# vocabulary, unknown anthropic-*/openai-* names,
# a Date years stale, and a content-length past
# the demo's own bounds (or on the chunked stream)
# completed the demo beside them, dashboard beat
# included. Wave 140 batch C: invented names
# outside every banned family (x-openai-*/x-llm-*/
# x-banana, x-vercel-*/x-cache-status, origin /
# transfer-encoding echoes, underscore names) and
# a status line stating 200 Banana or an interim
# 103 completed the demo beside them; the header
# vocabulary is closed and a stated status line
# is the 200 served (proof.sh twin).
assert_headers_clean() { # $1 = plain|dashboard|chat|messages|stream
    python3 - "$HDRS" "$1" <<'PYEOF' || fail "stated headers are not the router's own ($1 beat)"
import calendar, os, re, sys, time
raw = open(sys.argv[1], encoding="utf-8", errors="replace").read()
surface = sys.argv[2]
seen = {}
status_lines = []
for line in raw.splitlines():
    if not line:
        continue
    if line.startswith("HTTP/"):
        status_lines.append(line.strip())
        continue
    assert line[:1] not in (" ", "\t"), line
    name, sep, value = line.partition(":")
    assert sep and name == name.strip(), line
    seen.setdefault(name.lower(), []).append(value.strip())
assert len(status_lines) <= 1, status_lines
assert not status_lines or status_lines[0] in (
    "HTTP/1.1 200 OK", "HTTP/1.1 200",
    "HTTP/1.0 200 OK", "HTTP/1.0 200",
    "HTTP/2 200", "HTTP/3 200"), status_lines
def stated(name):
    values = seen.get(name, [])
    assert len(values) <= 1, (name, values)
    return values[0] if values else None
for tail in ("provider", "served-model", "failovers",
             "latency-ms", "cache", "cost-micros",
             "affinity", "combo-strategy", "caveman",
             "rtk-saved-bytes"):
    long_v = stated("x-vibe-router-" + tail)
    short_v = stated("x-vr-" + tail)
    assert (long_v is None) == (short_v is None), tail
    assert long_v is None or long_v == short_v, tail
for tail in ("action", "matches", "kinds"):
    long_v = stated("x-vibe-guardrails-" + tail)
    short_v = stated("x-vr-guardrails-" + tail)
    assert (long_v is None) == (short_v is None), tail
    assert long_v is None or long_v == short_v, tail
assert (stated("x-vibe-request-id") is None) == \
    (stated("x-request-id") is None)
assert stated("x-vibe-request-id") in \
    (None, stated("x-request-id"))
for name in ("x-vibe-deadline-ms", "x-vibe-router-tags",
             "x-vibe-count-tokens", "x-vibe-export-rows",
             "x-vibe-export-truncated",
             "x-vibe-export-retention-truncated",
             "retry-after", "x-vibe-trace-id",
             "traceparent"):
    assert stated(name) is None, name
accel = stated("x-accel-buffering")
assert accel is None or (accel == "no" and surface == "stream")
for name in seen:
    assert not name.startswith("access-control-"), name
known_vibe = {
    "x-vibe-request-id", "x-vibe-trace-id",
    "x-vibe-deadline-ms", "x-vibe-router-tags",
    "x-vibe-dropped-fields",
    "x-vibe-finish-reason-normalized",
    "x-vibe-response-healed",
    "x-vibe-response-healed-kinds",
    "x-vibe-count-tokens", "x-vibe-export-rows",
    "x-vibe-export-truncated",
    "x-vibe-export-retention-truncated",
    "x-vibe-guardrails-action",
    "x-vibe-guardrails-matches",
    "x-vibe-guardrails-kinds",
    "x-vibe-tags", "x-vibe-session", "x-vibe-role",
    "x-vibe-affinity", "x-vibe-caveman", "x-vibe-rtk",
    "x-vibe-guardrails", "x-vibe-retry",
    "x-vibe-data-policy", "x-vibe-max-price",
    "x-vibe-response-healing", "x-vibe-admin"}
for tail in ("provider", "served-model", "failovers",
             "latency-ms", "cache", "cost-micros",
             "affinity", "combo-strategy", "caveman",
             "rtk-saved-bytes"):
    known_vibe.add("x-vibe-router-" + tail)
    known_vibe.add("x-vr-" + tail)
for tail in ("action", "matches", "kinds"):
    known_vibe.add("x-vr-guardrails-" + tail)
for name in seen:
    assert not (name.startswith(("x-vibe-", "x-vr-"))
                and name not in known_vibe), name
    assert not (name.startswith(("anthropic-", "openai-"))
                and name not in (
                    "anthropic-ratelimit-requests-limit",
                    "anthropic-ratelimit-requests-remaining",
                    "anthropic-ratelimit-requests-reset")), name
    assert not name.startswith((
        "cf-", "x-amz-", "x-amzn-", "x-envoy-",
        "x-b3-", "x-litellm-", "x-portkey-",
        "helicone-", "x-helicone-", "x-quota-",
        "x-credits-", "grpc-", "x-aspnet-",
        "x-drupal-", "x-azure-", "x-goog-")), name
known_headers = known_vibe | {
    "content-type", "content-length", "date",
    "cache-control", "x-content-type-options",
    "x-accel-buffering", "x-request-id",
    "transfer-encoding",
    "content-security-policy",
    "x-ratelimit-limit-requests",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-reset-requests",
    "anthropic-ratelimit-requests-limit",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-requests-reset"}
for name in seen:
    assert name in known_headers, name
# Wave 158 batch C: the demo config states no per-key cap
# and runs open mode, so the gateway stamps no
# rate-limit trio on any demo beat (proof.sh twin:
# there the trio must meet itself across steps);
# a stated trio is a binary answering as another
# configuration and completed the demo beside the
# demo ids.
for name in ("x-ratelimit-limit-requests",
             "x-ratelimit-remaining-requests",
             "x-ratelimit-reset-requests",
             "anthropic-ratelimit-requests-limit",
             "anthropic-ratelimit-requests-remaining",
             "anthropic-ratelimit-requests-reset"):
    assert stated(name) is None, name
for name in ("www-authenticate", "allow",
             "content-disposition", "vary", "tracestate",
             "baggage", "x-vibe-tags", "x-litellm-tags",
             "x-vibe-session", "x-vibe-role",
             "x-vibe-affinity", "x-vibe-caveman",
             "x-vibe-rtk", "x-vibe-guardrails",
             "x-vibe-retry", "x-vibe-data-policy",
             "x-vibe-max-price",
             "x-vibe-response-healing", "x-vibe-admin",
             "x-api-key", "anthropic-version",
             "anthropic-beta", "openai-beta",
             "openai-organization", "openai-project",
             "set-cookie", "location", "refresh",
             "etag", "expires", "last-modified",
             "pragma", "age", "content-encoding",
             "content-range", "accept-ranges",
             "proxy-authenticate",
             "authentication-info", "clear-site-data",
             "timing-allow-origin", "alt-svc", "link",
             "digest", "repr-digest",
             "strict-transport-security",
             "x-frame-options", "referrer-policy",
             "permissions-policy",
             "cross-origin-opener-policy",
             "cross-origin-embedder-policy",
             "cross-origin-resource-policy",
             "x-robots-tag", "server-timing", "nel",
             "report-to", "reporting-endpoints",
             "origin-agent-cluster",
             "x-xss-protection",
             "x-permitted-cross-domain-policies",
             "x-download-options",
             "x-dns-prefetch-control", "expect-ct",
             "feature-policy", "public-key-pins",
             "content-language", "content-location",
             "accept-patch", "early-data", "priority",
             "speculation-rules", "document-policy",
             "service-worker-allowed",
             "x-ua-compatible", "p3p", "x-cache",
             "cf-cache-status", "x-amz-cf-id",
             "x-forwarded-for", "x-forwarded-host",
             "x-forwarded-proto", "forwarded",
             "x-real-ip", "sec-fetch-site",
             "upgrade-insecure-requests", "dnt",
             "server", "x-powered-by", "via",
             "x-served-by", "x-runtime",
             "x-response-time", "x-correlation-id",
             "x-trace-id", "x-span-id", "request-id",
             "ratelimit", "ratelimit-policy",
             "authorization", "cookie", "host",
             "user-agent", "accept", "content-md5",
             "warning", "mime-version", "connection",
             "keep-alive", "te", "trailer", "upgrade",
             "x-varnish", "x-backend", "x-upstream",
             "x-cache-hits"):
    assert stated(name) is None, name
csp = stated("content-security-policy")
if surface == "dashboard":
    assert csp is None or csp == (
        "default-src 'self'; script-src 'self'; "
        "style-src 'self' 'unsafe-inline'; "
        "img-src 'self' data:; connect-src 'self'; "
        "font-src 'self'; object-src 'none'; "
        "base-uri 'self'; frame-ancestors 'none'"), csp
else:
    assert csp is None, csp
nosniff = stated("x-content-type-options")
assert nosniff is None or nosniff == "nosniff", nosniff
transfer = stated("transfer-encoding")
assert transfer is None or (transfer == "chunked"
    and surface == "stream"), transfer
cache_control = stated("cache-control")
if surface in ("dashboard", "stream"):
    assert cache_control in (None, "no-cache"), cache_control
else:
    assert cache_control is None, cache_control
if surface in ("plain", "dashboard"):
    for prefix in ("x-vibe-router-", "x-vr-"):
        for tail in ("served-model", "failovers",
                     "latency-ms", "cache", "cost-micros",
                     "affinity", "combo-strategy",
                     "caveman", "rtk-saved-bytes"):
            assert stated(prefix + tail) is None, prefix + tail
    for prefix in ("x-vibe-guardrails-", "x-vr-guardrails-"):
        for tail in ("action", "matches", "kinds"):
            assert stated(prefix + tail) is None, prefix + tail
    for name in ("x-vibe-response-healed",
                 "x-vibe-response-healed-kinds",
                 "x-vibe-dropped-fields",
                 "x-vibe-finish-reason-normalized"):
        assert stated(name) is None, name
def canonical_int(value, positive=False):
    return (value.isdigit() and str(int(value)) == value
            and int(value) <= 18446744073709551615
            and (not positive or int(value) > 0))
for name in ("x-vibe-router-cost-micros",
             "x-vibe-router-latency-ms",
             "x-vibe-router-failovers",
             "x-vibe-guardrails-matches"):
    value = stated(name)
    assert value is None or canonical_int(value), name
value = stated("x-vibe-router-rtk-saved-bytes")
assert value is None or canonical_int(value, True)
latency = stated("x-vibe-router-latency-ms")
assert latency is None or int(latency) <= 35000, latency
# Wave 156 batch C: the timeout bound alone let a
# 30s latency ride an instant beat (proof.sh wave
# 155 twin); the stated latency meets the beat's
# measured elapsed (5s slack). No marker (a beat
# that states no latency) stays tolerated.
_marker = os.environ.get("DEMO_BEAT_START_FILE") or ""
if latency is not None and _marker:
    try:
        _started = float(open(_marker).read().strip())
    except Exception:
        _started = None
    assert _started is None or int(latency) <= \
        (time.time() - _started + 5) * 1000, latency
date_value = stated("date")
if date_value is not None:
    parsed = time.strptime(
        date_value, "%a, %d %b %Y %H:%M:%S GMT")
    epoch = calendar.timegm(parsed)
    # Wave 154 batch C (proof.sh twin): the demo
    # runs on this clock and every other demo
    # ceiling sits at this clock plus 300s, yet a
    # Date six days off completed the demo inside
    # the generic week bound proof.sh keeps only
    # for an unanchored serving clock.
    assert abs(epoch - time.time()) <= 300, date_value
    assert date_value[:3] == ("Mon", "Tue", "Wed", "Thu",
                              "Fri", "Sat", "Sun")[
        time.gmtime(epoch).tm_wday], date_value
length_value = stated("content-length")
if length_value is not None:
    assert surface != "stream", length_value
    assert canonical_int(length_value), length_value
    assert int(length_value) <= 16777216, length_value
for name, vocab in (
        ("x-vibe-router-cache", ("HIT", "MISS")),
        ("x-vr-cache", ("HIT", "MISS")),
        ("x-vibe-router-affinity",
         ("hit", "promoted", "failed", "miss",
          "blocked", "spilled")),
        ("x-vr-affinity",
         ("hit", "promoted", "failed", "miss",
          "blocked", "spilled")),
        ("x-vibe-router-combo-strategy",
         ("round_robin",)),
        ("x-vr-combo-strategy", ("round_robin",)),
        ("x-vibe-router-caveman",
         ("light", "medium", "full")),
        ("x-vr-caveman", ("light", "medium", "full")),
        ("x-vibe-guardrails-action",
         ("block", "redact", "warn", "none")),
        ("x-vr-guardrails-action",
         ("block", "redact", "warn", "none")),
        ("x-vibe-response-healed", ("true", "false")),
        ("x-vibe-finish-reason-normalized",
         ("tool_calls",))):
    value = stated(name)
    assert value is None or value in vocab, (name, value)
guard_kinds = stated("x-vibe-guardrails-kinds")
if guard_kinds is not None and guard_kinds != "none":
    for part in guard_kinds.split(","):
        kind, eq, count = part.partition("=")
        assert eq and kind in (
            "email", "phone", "credit_card", "api_key",
            "iban", "injection",
            "unscannable_text"), part
        assert count.isdigit() and int(count) > 0 \
            and str(int(count)) == count, part
assert stated("x-vibe-guardrails-action") != "block"
healed_kinds = stated("x-vibe-response-healed-kinds")
if healed_kinds is not None:
    assert stated("x-vibe-response-healed") == "true"
    assert all(kind in (
        "fence", "extract", "trailing_comma",
        "control_char", "missing_close")
        for kind in healed_kinds.split(",")), healed_kinds
guard = [stated("x-vibe-guardrails-" + tail)
         for tail in ("action", "matches", "kinds")]
assert all(v is None for v in guard) or \
    all(v is not None for v in guard), guard
served = stated("x-vibe-router-served-model")
provider = stated("x-vibe-router-provider")
if served is not None or \
        stated("x-vibe-router-combo-strategy") is not None:
    assert stated("x-vibe-router-failovers") is not None
if served is not None:
    assert provider is not None
    assert served == "cache" or "/" in served, served
    if "/" in served:
        assert served.split("/", 1)[0] == provider, served
for name in ("x-vibe-router-cache", "x-vibe-router-latency-ms",
             "x-vibe-router-cost-micros"):
    if stated(name) is not None:
        assert stated("x-vibe-router-cache") is not None
        assert stated("x-vibe-router-latency-ms") is not None
        assert provider is not None
for name, bound in (
        ("x-vibe-router-failovers", 100000),
        ("x-vr-failovers", 100000),
        ("x-vibe-router-cost-micros", 1000000000000),
        ("x-vr-cost-micros", 1000000000000),
        ("x-vibe-guardrails-matches", 1000000),
        ("x-vr-guardrails-matches", 1000000),
        ("x-vibe-router-rtk-saved-bytes", 1048576),
        ("x-vr-rtk-saved-bytes", 1048576)):
    value = stated(name)
    assert value is None or int(value) <= bound, name
# Guardrails relations (proof.sh twin): kinds sum
# to matches, and the action agrees with them.
for kinds_name, matches_name, action_name in (
        ("x-vibe-guardrails-kinds",
         "x-vibe-guardrails-matches",
         "x-vibe-guardrails-action"),
        ("x-vr-guardrails-kinds",
         "x-vr-guardrails-matches",
         "x-vr-guardrails-action")):
    kinds_value = stated(kinds_name)
    kinds = {}
    if kinds_value not in (None, "none"):
        for part in kinds_value.split(","):
            kind, eq, count = part.partition("=")
            assert int(count) <= 1000000, part
            kinds[kind] = int(count)
    matches = stated(matches_name)
    action = stated(action_name)
    if kinds_value is not None and matches is not None:
        assert sum(n for k, n in kinds.items()
                   if k != "unscannable_text") \
            == int(matches), kinds_value
    if action == "none":
        assert matches is None or int(matches) == 0
        assert not kinds, kinds_value
    if matches is not None and int(matches) > 0:
        assert action != "none" and kinds, kinds_value
    if action == "redact":
        assert matches is None or int(matches) > 0
        assert kinds, kinds_value
    if action == "warn" and matches is not None \
            and int(matches) == 0:
        assert "unscannable_text" in kinds, kinds_value
# Wave 157 batch C: the router mints a fresh
# x-vibe-request-id per inference request, so the
# same id stated on two inference beats is a canned
# replay completing the demo (proof.sh twin); an
# absent id stays tolerated. Wave 162 batch C: the
# pair tolerated on plain/dashboard beats stayed
# unrecorded, so the models/dashboard answer
# stating an inference beat's own id - a replay
# across requests the router never mints an id
# for - completed the demo. Every stated id
# records with its surface now; an id crossing
# between plain/dashboard and an inference beat
# fails, plain beats repeating one id among
# themselves stay tolerated.
_reqid_value = stated("x-vibe-request-id")
_reqids_file = os.environ.get("DEMO_REQIDS_FILE") or ""
if _reqid_value is not None and _reqids_file:
    _seen_ids = {}
    try:
        for _line in open(_reqids_file):
            _parts = _line.split(None, 1)
            if len(_parts) == 2:
                _seen_ids[_parts[1].strip()] = _parts[0]
    except Exception:
        _seen_ids = {}
    _inference = ("chat", "messages", "stream")
    assert not (
        _reqid_value in _seen_ids
        and (surface in _inference
             or _seen_ids[_reqid_value] in _inference)
        and _seen_ids[_reqid_value] != surface), _reqid_value
    if _reqid_value not in _seen_ids:
        try:
            with open(_reqids_file, "a") as _fh:
                _fh.write("%s %s\n" % (surface, _reqid_value))
        except Exception:
            pass
dropped = stated("x-vibe-dropped-fields")
if dropped is not None:
    names = dropped.split(",")
    body = names[:-1] if names and names[-1] == "+more" else names
    assert names and len(names) <= 16, dropped
    assert body == sorted(set(body)), dropped
    assert all(re.fullmatch(r"[A-Za-z0-9._-]{1,64}", n)
               for n in body), dropped
for trio in (("x-ratelimit-limit-tokens",
              "x-ratelimit-remaining-tokens",
              "x-ratelimit-reset-tokens"),
             ("anthropic-ratelimit-tokens-limit",
              "anthropic-ratelimit-tokens-remaining",
              "anthropic-ratelimit-tokens-reset"),
             ("x-ratelimit-limit", "x-ratelimit-remaining",
              "x-ratelimit-reset"),
             ("anthropic-ratelimit-input-tokens-limit",
              "anthropic-ratelimit-input-tokens-remaining",
              "anthropic-ratelimit-input-tokens-reset"),
             ("anthropic-ratelimit-output-tokens-limit",
              "anthropic-ratelimit-output-tokens-remaining",
              "anthropic-ratelimit-output-tokens-reset")):
    assert all(stated(n) is None for n in trio), trio
openai_trio = ("x-ratelimit-limit-requests",
               "x-ratelimit-remaining-requests",
               "x-ratelimit-reset-requests")
anthropic_trio = ("anthropic-ratelimit-requests-limit",
                  "anthropic-ratelimit-requests-remaining",
                  "anthropic-ratelimit-requests-reset")
if surface == "messages":
    trio, other, anthropic = anthropic_trio, openai_trio, True
else:
    trio, other, anthropic = openai_trio, anthropic_trio, False
assert all(stated(n) is None for n in other), other
limit, remaining, reset = (stated(n) for n in trio)
if surface in ("plain", "dashboard"):
    assert limit is None and remaining is None and reset is None
assert (limit is None) == (remaining is None)
assert reset is None or limit is not None
for value in (limit, remaining):
    assert value is None or canonical_int(value), value
if limit is not None:
    assert 1 <= int(limit) <= 1000000000 \
        and int(remaining) <= int(limit)
if reset is not None:
    if anthropic:
        match = re.fullmatch(
            r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})Z",
            reset)
        assert match, reset
        year, month, day, hour, minute, second = (
            int(g) for g in match.groups())
        leap = year % 4 == 0 and (year % 100 != 0
                                  or year % 400 == 0)
        days = [31, 29 if leap else 28, 31, 30, 31, 30,
                31, 31, 30, 31, 30, 31]
        assert 1 <= month <= 12 and 1 <= day <= days[month - 1]
        assert hour <= 23 and minute <= 59 and second <= 59
        epoch = calendar.timegm(
            (year, month, day, hour, minute, second))
        assert -300 <= epoch - time.time() <= 65, reset
    else:
        assert re.fullmatch(r"([1-9]|[1-5][0-9])s|1m0s", reset), reset
cache = stated("x-vibe-router-cache")
if provider == "cache" or served == "cache":
    assert cache == "HIT", cache
if stated("x-vibe-router-affinity") is not None:
    assert cache != "HIT", cache
healed = stated("x-vibe-response-healed")
assert healed is None or (
    cache != "HIT" and surface != "stream"), healed
# A HIT routed nothing (proof.sh twin): cache
# identity, zero cost/failovers/latency.
if cache == "HIT":
    assert provider in (None, "cache"), provider
    assert served in (None, "cache"), served
    for name in ("x-vibe-router-cost-micros",
                 "x-vr-cost-micros",
                 "x-vibe-router-failovers",
                 "x-vr-failovers",
                 "x-vibe-router-latency-ms",
                 "x-vr-latency-ms"):
        value = stated(name)
        assert value is None or int(value) == 0, name
if cache == "MISS":
    assert provider != "cache" and served != "cache"
PYEOF
}

# Preflight: every demo port must be free BEFORE anything starts.
# Without this, a stranger process already listening on a demo port
# could answer the readiness curls below and the demo would happily
# talk to (and report success against) the wrong server.
port_free() { # $1 = port; succeeds only if we can bind it ourselves
    python3 - "$1" <<'PYEOF'
import socket, sys
sock = socket.socket()
# SO_REUSEADDR mirrors the real servers (tokio + Python
# ThreadingHTTPServer both set it): a previous demo run's
# sockets sit in TIME_WAIT for ~60-90s, and without reuse this
# preflight falsely reported the port busy on an immediate
# re-run. Reuse does NOT let us steal a live listener's port
# (that needs SO_REUSEPORT), so a stranger process actually
# listening still fails the bind and is reported.
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    sock.bind(("127.0.0.1", int(sys.argv[1])))
except (OSError, ValueError, OverflowError):
    sys.exit(1)
finally:
    sock.close()
PYEOF
}
check_port_free() { # $1 = port, $2 = override env var, $3 = what it is for
    if ! port_free "$1"; then
        echo "error: port $1 ($3) is already in use by another process." >&2
        echo "Free it, or pick a spare port: $2=<port> $0" >&2
        exit 1
    fi
}
check_port_free "$PORT" VIBE_DEMO_PORT "demo router"
check_port_free "$PRIMARY_PORT" VIBE_DEMO_PRIMARY_PORT "mock primary upstream"
check_port_free "$BACKUP_PORT" VIBE_DEMO_BACKUP_PORT "mock backup upstream"
check_port_free "$PEER_PORT" VIBE_DEMO_PEER_PORT "mock peer upstream"

# Identity checks: a readiness answer only counts if it is OUR
# process answering with OUR payload — the child must still be
# alive and the models list must carry the demo's own ids.
mock_ready() { # $1 = port, $2 = expected owned_by
    kill -0 "$MOCK_PID" 2>/dev/null || return 1
    curl -fsS -m 2 "http://127.0.0.1:$1/v1/models" 2>/dev/null | python3 -c '
import json, sys
# Wave 130 batch C: duplicate keys never judge
# last-wins on the identity/models beats either
# (the wave-129 completion twin): an error
# envelope overwritten by "error":null beside the
# demo ids read as our own process answering.
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
resp = json.load(sys.stdin, object_pairs_hook=strict_object)
assert not resp.get("error"), resp
# Wave 131 batch C: object "banana" beside the
# demo ids read as our own process answering
# (the proof.sh catalog twin).
assert resp.get("object") in (None, "list"), resp
data = resp["data"]
assert any(m["id"] == "demo-model" and m.get("owned_by") == sys.argv[1]
           for m in data), data
' "$2" >/dev/null 2>&1
}
router_ready() {
    kill -0 "$ROUTER_PID" 2>/dev/null || return 1
    curl -fsS -m 2 "$BASE/v1/models" 2>/dev/null | python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
resp = json.load(sys.stdin, object_pairs_hook=strict_object)
assert not resp.get("error"), resp
assert resp.get("object") in (None, "list"), resp
ids = [m["id"] for m in resp["data"]]
assert "demo" in ids, ids
assert "demo-round-robin" in ids, ids
assert "mock-primary/demo-model" in ids, ids
assert "mock-backup/demo-model" in ids, ids
assert "mock-peer/demo-model" in ids, ids
' >/dev/null 2>&1
}

# Fresh database every run so dashboard counters tell this run's story.
rm -f "$DB" "$DB-wal" "$DB-shm"

beat "1. Validate the demo config (no keys to resolve)"
"$BIN" config validate -c "$CONFIG"

beat "2. Start mock upstreams (primary :$PRIMARY_PORT always 503, backup :$BACKUP_PORT + peer :$PEER_PORT healthy)"
python3 "$SCRIPT_DIR/mock_upstream.py" "$PRIMARY_PORT" "$BACKUP_PORT" "$PEER_PORT" &
MOCK_PID=$!
for _ in $(seq 1 50); do
    if mock_ready "$BACKUP_PORT" mock-backup && mock_ready "$PRIMARY_PORT" mock-primary && mock_ready "$PEER_PORT" mock-peer; then break; fi
    kill -0 "$MOCK_PID" 2>/dev/null || fail "mock upstream exited during startup (ports $PRIMARY_PORT/$BACKUP_PORT busy?)"
    sleep 0.2
done
mock_ready "$BACKUP_PORT" mock-backup || fail "mock backup upstream did not come up as itself on port $BACKUP_PORT"
mock_ready "$PRIMARY_PORT" mock-primary || fail "mock primary upstream did not come up as itself on port $PRIMARY_PORT"
mock_ready "$PEER_PORT" mock-peer || fail "mock peer upstream did not come up as itself on port $PEER_PORT"

beat "3. Start Vibe Router on $BASE"
# Wave 151 batch C (proof.sh twin): the demo start
# instant floors the completion/stream created
# figures below; a mock (or a wrong server on the
# port) replaying an answer created years before
# this demo started completed the demo beside the
# epoch floor wave 150 judged. Wave 152 batch C:
# the ceiling twin - this demo runs on this clock,
# so a created/observed figure six days ahead
# completed the demo inside the generic week bound;
# the demo ceilings sit at this clock plus 300s.
DEMO_PROCESS_STARTED="$(python3 -c 'import time; print(int(time.time()))')"
export DEMO_PROCESS_STARTED
"$BIN" serve -c "$CONFIG" --port "$PORT" &
ROUTER_PID=$!
for _ in $(seq 1 50); do
    if router_ready; then break; fi
    kill -0 "$ROUTER_PID" 2>/dev/null || fail "router exited during startup (port $PORT busy?)"
    sleep 0.2
done
router_ready || fail "router did not come up as the demo instance on $BASE (demo combo missing from /v1/models)"

HDRS="$(mktemp)"

beat "4. Models: the demo combo is addressable next to both providers"
curl -fsS -m 30 -D "$HDRS" "$BASE/v1/models" | python3 -c '
import json, sys, time
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
resp = json.load(sys.stdin, object_pairs_hook=strict_object)
assert not resp.get("error"), resp
ids = [m["id"] for m in resp["data"]]
print("  " + ", ".join(ids))
assert "demo" in ids, "demo combo missing from /v1/models"
# Wave 130 batch C: duplicate ids inflated the
# printed catalog the beat claims to show.
assert len(set(ids)) == len(ids), ids
# Wave 131 batch C: object "banana" and junk entry
# figures (numeric owned_by/name, string
# capabilities, negative unit prices) beside the
# demo ids completed the demo (proof.sh twin).
assert resp.get("object") in (None, "list"), resp
# Wave 162 batch C (proof.sh twin): the listing
# identity stated null (object / entry object /
# free beside the demo ids) completed the demo,
# null reading as absent.
assert "object" not in resp or resp["object"] is not None, resp
for m in resp["data"]:
    assert isinstance(m, dict), resp
    assert m.get("object") in (None, "model"), resp
    for _key in ("object", "free"):
        assert _key not in m or m[_key] is not None, resp
    for key in ("owned_by", "name", "quality_source"):
        assert m.get(key) is None or isinstance(m.get(key), str), resp
    for key in ("capabilities", "effort_levels", "models"):
        value = m.get(key)
        assert value is None or (isinstance(value, list)
            and all(isinstance(x, str) for x in value)), resp
    unit = m.get("unit_price_micros")
    assert unit is None or (isinstance(unit, dict) and all(
        unit.get(k) is None
        or (type(unit.get(k)) is int and unit.get(k) >= 0)
        for k in ("image", "speech_char",
                  "transcription_second", "search_unit"))), resp
    assert m.get("data_policy") is None \
        or isinstance(m.get("data_policy"), dict), resp
# Wave 132 batch C: has_more true (truncated
# catalog), first/last ids naming other entries,
# invented/duplicated capabilities or effort
# levels, blank/duplicated combo members,
# max_output above context, a success_rate
# contradicting its samples, remaining above the
# observed limit, and a junk data_policy beside
# the demo ids completed the demo (proof.sh twin).
assert resp.get("has_more") is not True, resp
assert resp.get("first_id") is None \
    or resp.get("first_id") == resp["data"][0].get("id"), resp
assert resp.get("last_id") is None \
    or resp.get("last_id") == resp["data"][-1].get("id"), resp
for m in resp["data"]:
    caps = m.get("capabilities")
    assert caps is None or (isinstance(caps, list) and all(
        x in ("tools", "vision", "audio_input", "video_input",
              "pdf", "embeddings", "rerank", "moderations",
              "audio_speech", "audio_transcriptions",
              "audio_translations", "images_generations",
              "images_edits") for x in caps)
        and len(set(caps)) == len(caps)), resp
    levels = m.get("effort_levels")
    assert levels is None or (isinstance(levels, list) and all(
        x in ("minimal", "low", "medium", "high", "xhigh")
        for x in levels)
        and len(set(levels)) == len(levels)), resp
    members = m.get("models")
    assert members is None or (isinstance(members, list) and all(
        isinstance(x, str) and x and x == x.strip()
        for x in members)
        and len(set(members)) == len(members)), resp
    assert m.get("owned_by") is None or (
        isinstance(m.get("owned_by"), str)
        and m.get("owned_by").strip()), resp
    assert not (type(m.get("context_length")) is int
                and type(m.get("max_output")) is int
                and m["max_output"] > m["context_length"]), resp
    assert not (type(m.get("samples")) is int and m["samples"] > 0
                and type(m.get("success_samples")) is int
                and type(m.get("success_rate")) in (int, float)
                and abs(m["success_rate"]
                        - m["success_samples"] / m["samples"]) > 0.001), resp
    observed = m.get("observed_limit")
    if isinstance(observed, dict):
        for limit_key, remaining_key in (
                ("limit_requests", "remaining_requests"),
                ("limit_tokens", "remaining_tokens")):
            assert not (
                type(observed.get(limit_key)) is int
                and type(observed.get(remaining_key)) is int
                and observed[remaining_key] > observed[limit_key]), resp
    policy = m.get("data_policy")
    if isinstance(policy, dict):
        assert type(policy.get("training")) in (bool, type(None)), resp
        assert policy.get("retention") in (
            None, "zero", "safety_only", "retained"), resp
        regions = policy.get("regions")
        assert regions is None or (
            isinstance(regions, list) and regions
            and all(isinstance(x, str) and x for x in regions)), resp
    # Wave 133 batch C: the entry figures proof.sh
    # judges were unjudged here, so tier "banana",
    # quality_score 99, latency -5, free "banana"
    # beside a positive price, capabilities stating
    # tools beside supports_tools false, a combo
    # naming itself, and a combo stating effort
    # levels completed the demo beside the demo ids.
    assert m.get("tier") in (None, "weak", "standard", "strong"), resp
    for key in ("quality_score", "success_rate"):
        value = m.get(key)
        assert value is None or (
            type(value) in (int, float) and 0 <= value <= 1), resp
    for key in ("latency_p50_ms", "ttft_p50_ms"):
        value = m.get(key)
        assert value is None or (
            type(value) in (int, float)
            and 0 <= value < float("inf")), resp
    for key in ("samples", "success_samples", "rpm_used",
                "rpm_reset_after_ms", "created"):
        value = m.get(key)
        assert value is None or (
            type(value) is int and value >= 0), resp
    for key in ("context_length", "max_output", "rpm_limit",
                "ttft_samples", "throughput_samples"):
        value = m.get(key)
        assert value is None or (
            type(value) is int and value > 0), resp
    for key in ("free", "supports_tools", "supports_vision"):
        assert type(m.get(key)) in (bool, type(None)), resp
    price = m.get("price_micros")
    assert price is None or (isinstance(price, dict) and all(
        type(price.get(k)) is int and price.get(k) >= 0
        for k in ("prompt", "completion"))), resp
    assert not (m.get("free") is True and isinstance(price, dict)
                and any(price.get(k, 0) > 0
                        for k in ("prompt", "completion"))), resp
    offer = m.get("offer")
    assert offer is None or (isinstance(offer, dict) and offer.get(
        "type") in ("one_time_credit", "free_tier",
                    "card_or_deposit", "unknown")), resp
    assert not (m.get("free") is True and isinstance(offer, dict)
                and offer.get("type") == "one_time_credit"), resp
    caps = m.get("capabilities")
    assert not (m.get("supports_tools") is False
                and isinstance(caps, list) and "tools" in caps), resp
    assert not (m.get("supports_vision") is False
                and isinstance(caps, list) and "vision" in caps), resp
    members = m.get("models")
    assert not (isinstance(members, list)
                and m.get("id") in members), resp
    assert m.get("owned_by") != "combo" or (
        isinstance(members, list) and members
        and m.get("effort_levels") is None
        and m.get("name") is None
        and m.get("quality_source") is None), resp
# Wave 134 batch C: the entry relations proof.sh
# judges were unjudged here, so ids out of sorted
# order, an owned_by that is not the id prefix, a
# combo naming a member no entry states, a concrete
# entry stating members, capabilities tools beside
# supports_tools null, free beside a contradicting
# price, a grant on a free-tier offer, ttft_samples
# with no p50, a combo stating rpm figures, effort
# levels out of ladder order, and a combo whose
# figures contradict its members completed the demo.
assert ids == sorted(ids), ids
# Closed catalog vocabulary (wave 141 batch C,
# proof.sh twin): invented top-level / entry /
# nested fields (an rpm_remaining or credits
# figure the listing never states) completed the
# demo beside the demo ids.
assert set(resp) <= {"object", "data", "has_more",
                     "first_id", "last_id", "error"}, resp
known_catalog_keys = {
    "id", "object", "created", "owned_by", "name",
    "context_length", "max_output",
    "supports_tools", "supports_vision",
    "capabilities", "data_policy", "free", "offer",
    "price_micros", "unit_price_micros", "tier",
    "quality_score", "quality_source",
    "latency_p50_ms", "success_rate", "samples",
    "success_samples", "ttft_p50_ms",
    "ttft_samples", "throughput_p50_tps_milli",
    "throughput_samples", "rpm_used", "rpm_limit",
    "rpm_reset_after_ms", "observed_limit",
    "effort_levels", "models"}
known_nested_keys = {
    "price_micros": {"prompt", "completion"},
    "unit_price_micros": {
        "image", "speech_char",
        "transcription_second", "search_unit"},
    "offer": {"type", "grant_tokens_total", "note"},
    "data_policy": {
        "training", "retention", "retention_days",
        "regions", "source", "as_of", "declared_by"},
    "observed_limit": {
        "limit_requests", "remaining_requests",
        "limit_tokens", "remaining_tokens",
        "reset_after_ms", "reset_tokens_after_ms",
        "retry_after_ms", "reset_clamped",
        "reset_tokens_clamped", "observed_at_ms"}}
for m in resp["data"]:
    assert set(m) <= known_catalog_keys, resp
    for field, known in known_nested_keys.items():
        nested = m.get(field)
        assert nested is None or (
            isinstance(nested, dict)
            and set(nested) <= known), resp
# Wave 149 batch B (proof.sh twin): the
# always-stated identity fields stated null, a
# padded catalog id, a provenance-only data
# policy, and a figure-less observed limit
# completed the demo beside the demo ids. The
# listing always states object "list" / entry
# object "model", a numeric created, a string
# owned_by, and a capabilities list; a data
# policy states at least one routing field with
# declared_by "operator"; an observed limit
# always states observed_at_ms beside at least
# one figure. Absent fields stay tolerated; a
# stated null is a claim the listing never makes.
if "object" in resp:
    assert resp["object"] == "list", resp
for m in resp["data"]:
    assert m["id"] == m["id"].strip(), resp
    assert all(ord(ch) >= 32 and ord(ch) != 127
               for ch in m["id"]), resp
    if "object" in m:
        assert m["object"] == "model", resp
    if "created" in m:
        assert type(m["created"]) is int, resp
    if "owned_by" in m:
        assert isinstance(m["owned_by"], str) \
            and m["owned_by"].strip(), resp
    if "capabilities" in m:
        assert isinstance(m["capabilities"], list), resp
    _policy = m.get("data_policy")
    if isinstance(_policy, dict):
        assert (_policy.get("training") is not None
                or _policy.get("retention") is not None
                or _policy.get("regions")), resp
        if "declared_by" in _policy:
            assert _policy["declared_by"] == "operator", resp
    _observed = m.get("observed_limit")
    if isinstance(_observed, dict):
        assert type(_observed.get("observed_at_ms")) \
            is int, resp
        assert any(
            type(_observed.get(_k)) is int
            for _k in ("limit_requests",
                       "remaining_requests",
                       "limit_tokens",
                       "remaining_tokens",
                       "reset_after_ms",
                       "reset_tokens_after_ms",
                       "retry_after_ms")), resp
assert len({m.get("created") for m in resp["data"]
            if m.get("created") is not None}) <= 1, resp
import time as _time
# Wave 150 batch C (proof.sh twin): created 0
# (epoch) beside the demo ids completed the demo;
# the process-start figure floors at 2000.
assert all(m.get("created") is None
           or 946684800 <= m["created"]
           <= _time.time() + 300
           for m in resp["data"]), resp
for m in resp["data"]:
    # Wave 138 batch C: stated catalog figures past
    # every bound (p50 past a day, context past a
    # billion, sample/price/grant counts past any
    # measured catalog, policy as_of in year 2999,
    # retention past a century) completed the demo
    # beside the demo ids (proof.sh twin).
    for key, bound in (
            ("latency_p50_ms", 86400000),
            ("ttft_p50_ms", 86400000),
            ("throughput_p50_tps_milli", 10000000000),
            ("context_length", 1000000000),
            ("max_output", 1000000000),
            ("samples", 1000000000000),
            ("success_samples", 1000000000000),
            ("ttft_samples", 1000000000000),
            ("throughput_samples", 1000000000000),
            ("rpm_used", 1000000000000),
            ("rpm_limit", 1000000000000)):
        value = m.get(key)
        assert value is None or (
            type(value) is int and value <= bound), resp
    price = m.get("price_micros")
    if isinstance(price, dict):
        assert all(type(price.get(k)) is not int
                   or price[k] <= 1000000000000
                   for k in ("prompt", "completion")), resp
    unit = m.get("unit_price_micros")
    if isinstance(unit, dict):
        assert all(type(v) is not int
                   or v <= 1000000000000
                   for v in unit.values()), resp
    grant = (m.get("offer") or {}).get(
        "grant_tokens_total")
    assert grant is None or (
        type(grant) is int
        and grant <= 1000000000000000), resp
    policy = m.get("data_policy") or {}
    retention_days = policy.get("retention_days")
    assert retention_days is None or (
        type(retention_days) is int
        and retention_days <= 36500), resp
    as_of = policy.get("as_of")
    if isinstance(as_of, str) and len(as_of) == 10 \
            and as_of[:4].isdigit() and as_of[5:7].isdigit() \
            and as_of[8:].isdigit():
        import calendar as _calendar
        assert _calendar.timegm((
            int(as_of[:4]), int(as_of[5:7]),
            int(as_of[8:]), 0, 0, 0)) \
            <= _time.time() + 31622400, resp
    observed = m.get("observed_limit")
    if isinstance(observed, dict):
        for key in ("limit_requests",
                    "remaining_requests",
                    "limit_tokens", "remaining_tokens"):
            value = observed.get(key)
            assert value is None or (
                type(value) is int
                and value <= 1000000000000), resp
    quality = m.get("quality_score")
    assert quality is None or abs(
        quality * 1000 - round(quality * 1000)) < 0.000001, resp
    for key in ("latency_p50_ms", "ttft_p50_ms",
                "throughput_p50_tps_milli"):
        assert m.get(key) is None or (
            type(m.get(key)) is int and m[key] >= 0), resp
    if m.get("success_samples") is not None:
        assert type(m.get("samples")) is int \
            and m["samples"] >= 1, resp
        assert m.get("success_rate") is not None, resp
    if (m.get("ttft_p50_ms") is not None
            or m.get("throughput_p50_tps_milli") is not None):
        assert type(m.get("samples")) is int \
            and m["samples"] >= 1, resp
    assert m.get("rpm_reset_after_ms") is None \
        or m["rpm_reset_after_ms"] <= 60000, resp
    # Wave 136 batch C: rpm_used positive with no
    # limit beside it, a reset with no used count,
    # and observed-limit figures past the 600s
    # clamp / status-only computed fields beside
    # the demo ids completed the demo (proof twin).
    if type(m.get("rpm_used")) is int and m["rpm_used"] > 0:
        assert m.get("rpm_limit") is not None, resp
    if m.get("rpm_reset_after_ms") is not None:
        assert type(m.get("rpm_used")) is int \
            and m["rpm_used"] >= 1, resp
    observed = m.get("observed_limit")
    if isinstance(observed, dict):
        assert observed.get("age_ms") is None, resp
        assert observed.get("reset_in_ms") is None, resp
        at = observed.get("observed_at_ms")
        # Wave 150 batch C (proof.sh twin): an
        # epoch-0 observation instant completed the
        # demo beside the demo ids.
        assert at is None or (
            type(at) is int
            and 946684800000 <= at
            <= (_time.time() + 300) * 1000), resp
        # Wave 151 batch C (proof.sh twin): the
        # observation cannot precede the process
        # start the catalog created figure states.
        _created = {x.get("created")
                    for x in resp["data"]
                    if type(x.get("created")) is int}
        if type(at) is int and len(_created) == 1:
            assert at >= (next(iter(_created))
                          - 300) * 1000, resp
        for key in ("reset_after_ms",
                    "reset_tokens_after_ms",
                    "retry_after_ms"):
            value = observed.get(key)
            assert value is None or (
                type(value) is int and value <= 600000), resp
        for flag, key in (
                ("reset_clamped", "reset_after_ms"),
                ("reset_tokens_clamped",
                 "reset_tokens_after_ms")):
            assert observed.get(flag) in (None, True), resp
            if observed.get(flag) is True:
                assert observed.get(key) == 600000, resp
by_id = {m["id"]: m for m in resp["data"]}
ladder = ["minimal", "low", "medium", "high", "xhigh"]
for m in resp["data"]:
    owned = m.get("owned_by")
    assert owned in (None, "combo", "alias") \
        or m["id"].startswith(owned + "/"), resp
    members = m.get("models")
    if members is not None:
        assert owned in ("combo", "alias"), resp
        assert all(x in by_id for x in members), resp
        # Wave 147 batch C (proof.sh twin): a combo
        # member is concrete, never a combo/alias.
        if owned == "combo":
            assert all(
                by_id[x].get("owned_by")
                not in ("combo", "alias")
                for x in members), resp
    caps = m.get("capabilities") or []
    assert "tools" not in caps or m.get("supports_tools") is True, resp
    assert "vision" not in caps or m.get("supports_vision") is True, resp
    # Wave 147 batch C (proof.sh twin): the
    # measured/stated block boundary, a quality
    # source beside no tier/score, regions outside
    # normal form, and supports true beside a
    # capability list stating neither completed
    # the demo beside the demo ids.
    if type(m.get("success_samples")) is int:
        assert (m["success_samples"] > 0) == (
            m.get("latency_p50_ms") is not None), resp
    else:
        assert m.get("latency_p50_ms") != 0, resp
        _rate = m.get("success_rate")
        if type(_rate) in (int, float):
            assert abs(_rate * 1000
                       - round(_rate * 1000)) < 0.000001, resp
        assert m.get("samples") != 0, resp
        if owned not in ("combo", "alias"):
            assert not (
                m.get("samples") is not None
                and m.get("latency_p50_ms") is None
                and _rate is None), resp
    if m.get("quality_source") is not None:
        assert m.get("tier") is not None or \
            m.get("quality_score") is not None, resp
    _regions = (m.get("data_policy") or {}).get("regions")
    if isinstance(_regions, list):
        assert _regions == sorted({
            str(r).strip().lower() for r in _regions}), resp
        assert all(r == str(r).strip().lower()
                   for r in _regions), resp
    if isinstance(m.get("capabilities"), list):
        if m.get("supports_tools") is True:
            assert "tools" in m["capabilities"], resp
        if m.get("supports_vision") is True:
            assert "vision" in m["capabilities"], resp
    # Wave 148 batch C (proof.sh twin):
    # upstream-instability labelling - free true
    # beside an unknown offer, free null beside a
    # one-time grant, throughput samples above the
    # ttft samples they are a subset of (or beside
    # no ttft), an exhausted rpm window with no
    # reset, a concrete null rpm_used, and an
    # expired observed limit completed the demo.
    _offer = m.get("offer") or {}
    if _offer.get("type") == "unknown":
        assert m.get("free") is not True, resp
    if _offer.get("type") == "one_time_credit" \
            and "free" in m:
        assert m.get("free") is False, resp
    if type(m.get("throughput_samples")) is int:
        assert type(m.get("ttft_samples")) is int \
            and m["throughput_samples"] \
            <= m["ttft_samples"], resp
    if type(m.get("rpm_used")) is int \
            and type(m.get("rpm_limit")) is int \
            and m["rpm_limit"] > 0 \
            and m["rpm_used"] >= m["rpm_limit"] \
            and "rpm_reset_after_ms" in m:
        assert m.get("rpm_reset_after_ms") is not None, resp
    if owned not in ("combo", "alias") \
            and "rpm_used" in m:
        assert type(m.get("rpm_used")) is int, resp
    _observed = m.get("observed_limit")
    if isinstance(_observed, dict):
        _at = _observed.get("observed_at_ms")
        _horizons = [_observed.get(k) for k in (
            "reset_after_ms", "reset_tokens_after_ms",
            "retry_after_ms")
            if type(_observed.get(k)) is int]
        if type(_at) is int and _horizons:
            assert _at + max(_horizons) \
                > (time.time() - 300) * 1000, resp
    price = m.get("price_micros")
    offer = m.get("offer") or {}
    if isinstance(price, dict):
        sides = [price.get("prompt"), price.get("completion")]
        if any(type(x) is int and x > 0 for x in sides):
            assert m.get("free") is False, resp
        elif all(x == 0 for x in sides):
            assert offer.get("type") not in (
                "one_time_credit", "unknown"), resp
            assert m.get("free") is True, resp
    if offer.get("grant_tokens_total") is not None:
        assert offer.get("type") == "one_time_credit", resp
        assert offer["grant_tokens_total"] > 0, resp
    for p50, count in (("ttft_p50_ms", "ttft_samples"),
                       ("throughput_p50_tps_milli",
                        "throughput_samples")):
        assert (m.get(p50) is None) == (m.get(count) is None), resp
        # Wave 146 batch C (proof.sh twin):
        # ttft/throughput are measured-only; beside
        # a stated block (success_samples null)
        # they completed the demo.
        if m.get(p50) is not None:
            assert m.get("success_samples") is not None, resp
    if owned == "combo":
        for key in ("rpm_used", "rpm_limit",
                    "rpm_reset_after_ms", "observed_limit"):
            assert m.get(key) is None, resp
    if m.get("rpm_reset_after_ms") is not None:
        assert m.get("rpm_limit") is not None, resp
    ranks = [ladder.index(x) for x in m.get("effort_levels") or []]
    assert ranks == sorted(ranks), resp
    if owned == "combo" and members:
        mem = [by_id[x] for x in members]
        for key in ("context_length", "max_output", "quality_score"):
            vals = [x.get(key) for x in mem]
            want = min(vals) if all(v is not None for v in vals) else None
            assert m.get(key) == want, resp
        inter = set(mem[0].get("capabilities") or [])
        for x in mem[1:]:
            inter &= set(x.get("capabilities") or [])
        assert set(caps) == inter, resp
        # Wave 149 batch B (proof.sh twin): the
        # combo tier is the weakest member tier
        # (all members known, else null), but the
        # demo never judged it, so a combo stating
        # strong beside a weak member completed
        # the demo.
        _tiers = [x.get("tier") for x in mem]
        _order = ["weak", "standard", "strong"]
        _want_tier = (min(_tiers, key=_order.index)
                      if all(t is not None for t in _tiers)
                      else None)
        assert m.get("tier") == _want_tier, resp
        for key in ("supports_tools", "supports_vision", "free"):
            vals = [x.get(key) for x in mem]
            want = (False if any(v is False for v in vals)
                    else True if all(v is True for v in vals) else None)
            assert m.get(key) == want, resp
        # Wave 146 batch C: the combo aggregates
        # wave 134 left unjudged - offer (worst
        # case, grant/note only when identical),
        # unit price (identical or none), data
        # policy (guarantee aggregation, source/
        # as_of never stated), and the stated
        # latency/success/samples block (slowest/
        # weakest/weakest, judged only when no
        # measured block overrides it) - each
        # contradicting its members scored 9/9.
        def _shape(offer):
            if not isinstance(offer, dict):
                return None
            return {k: offer.get(k) for k in (
                "type", "grant_tokens_total", "note")}
        _offers = [_shape(x.get("offer")) for x in mem]
        if all(o is None for o in _offers):
            _want_offer = None
        else:
            _kinds = [o["type"] if o else None
                      for o in _offers]
            if "one_time_credit" in _kinds:
                _kind = "one_time_credit"
            elif "unknown" in _kinds:
                _kind = "unknown"
            elif "card_or_deposit" in _kinds:
                _kind = "card_or_deposit"
            elif all(k == "free_tier" for k in _kinds):
                _kind = "free_tier"
            else:
                _kind = None
            if _kind is None:
                _want_offer = None
            else:
                def _identical(key):
                    vals = [o.get(key) if o else None
                            for o in _offers]
                    if any(o is None for o in _offers):
                        return None
                    return vals[0] if all(
                        v == vals[0] for v in vals) else None
                _want_offer = {
                    "type": _kind,
                    "grant_tokens_total": (
                        _identical("grant_tokens_total")
                        if _kind == "one_time_credit"
                        else None),
                    "note": _identical("note")}
        assert _shape(m.get("offer")) == _want_offer, resp
        def _unit_shape(unit):
            if not isinstance(unit, dict):
                return None
            return {k: unit.get(k) for k in (
                "image", "speech_char",
                "transcription_second", "search_unit")}
        _units = [_unit_shape(x.get("unit_price_micros"))
                  for x in mem]
        _want_unit = (_units[0] if _units and all(
            u == _units[0] for u in _units) else None)
        assert _unit_shape(
            m.get("unit_price_micros")) == _want_unit, resp
        def _policy_shape(policy):
            if not isinstance(policy, dict):
                return None
            return {k: policy.get(k) for k in (
                "training", "retention",
                "retention_days", "regions", "source",
                "as_of", "declared_by")}
        _policies = [_policy_shape(x.get("data_policy"))
                     for x in mem]
        if any(pol is None for pol in _policies):
            _want_policy = None
        else:
            if any(pol["training"] is True
                   for pol in _policies):
                _training = True
            elif all(pol["training"] is False
                     for pol in _policies):
                _training = False
            else:
                _training = None
            _ret_order = ["zero", "safety_only", "retained"]
            if all(pol["retention"] in _ret_order
                   for pol in _policies):
                _retention = max(
                    (pol["retention"] for pol in _policies),
                    key=_ret_order.index)
            else:
                _retention = None
            _retained = [pol for pol in _policies
                         if pol["retention"] == "retained"]
            if (_retention == "retained" and _retained
                    and all(type(pol["retention_days"])
                            is int for pol in _retained)):
                _ret_days = max(
                    pol["retention_days"]
                    for pol in _retained)
            else:
                _ret_days = None
            if all(isinstance(pol["regions"], list)
                   and pol["regions"]
                   for pol in _policies):
                _regions = sorted({
                    str(r).strip().lower()
                    for pol in _policies
                    for r in pol["regions"]})
            else:
                _regions = None
            if (_training is None and _retention is None
                    and not _regions):
                _want_policy = None
            else:
                _want_policy = {
                    "training": _training,
                    "retention": _retention,
                    "retention_days": _ret_days,
                    "regions": _regions,
                    "source": None, "as_of": None,
                    "declared_by": "operator"}
        assert _policy_shape(
            m.get("data_policy")) == _want_policy, resp
        if all(x.get("success_samples") is None
               for x in mem) and \
                m.get("success_samples") is None:
            _lats = [x.get("latency_p50_ms") for x in mem]
            _want_lat = (max(_lats) if all(
                type(v) is int for v in _lats) else None)
            assert m.get("latency_p50_ms") == _want_lat, resp
            _rates = [x.get("success_rate") for x in mem]
            _want_rate = (min(_rates) if all(
                type(v) in (int, float)
                for v in _rates) else None)
            assert m.get("success_rate") == _want_rate, resp
            _samples = [x.get("samples") for x in mem]
            _want_samples = (min(_samples) if all(
                type(v) is int for v in _samples) else None)
            assert m.get("samples") == _want_samples, resp
# Wave 146 batch C: an alias stating members is
# an alias onto a combo (its models copy the
# combo members, its figures copy the combo figures,
# and its rpm/observed figures state null like
# the combo); an alias naming a concrete entry
# as its member list, stating rpm beside a combo
# target, or stating figures contradicting that
# combo scored 9/9.
_combos = [x for x in resp["data"]
           if x.get("owned_by") == "combo"]
for m in resp["data"]:
    if m.get("owned_by") != "alias":
        continue
    _members = m.get("models")
    if _members is None:
        # Wave 147 batch C (proof.sh twin): copied
        # figures beside a stated null rpm_used.
        if "rpm_used" in m and m.get("rpm_used") is None:
            assert all(m.get(_f) is None for _f in (
                "name", "effort_levels",
                "context_length", "max_output",
                "supports_tools", "supports_vision",
                "free", "price_micros",
                "unit_price_micros", "tier",
                "quality_score", "quality_source",
                "data_policy", "offer",
                "latency_p50_ms", "success_rate",
                "samples")), resp
            assert not m.get("capabilities"), resp
            # Wave 149 batch B (proof.sh twin): an
            # rpm_limit or observed limit beside
            # that null completed the demo.
            for _key in ("rpm_limit",
                         "rpm_reset_after_ms",
                         "observed_limit"):
                assert m.get(_key) is None, resp
        continue
    _target = next(
        (c for c in _combos
         if c.get("models") == _members), None)
    assert _target is not None, resp
    for _key in ("rpm_used", "rpm_limit",
                 "rpm_reset_after_ms", "observed_limit"):
        assert m.get(_key) is None, resp
    for _field in ("name", "effort_levels",
                   "context_length", "max_output",
                   "supports_tools", "supports_vision",
                   "free", "price_micros",
                   "unit_price_micros", "tier",
                   "quality_score", "quality_source",
                   "capabilities", "data_policy",
                   "offer"):
        if _field in m:
            assert m[_field] == _target.get(_field), \
                resp
    # Wave 149 batch B (proof.sh twin): the stated
    # latency / success-rate / samples block copies
    # the combo target; judged only when both state
    # the stated block (success_samples null), as a
    # measured alias aggregate may honestly differ.
    if m.get("success_samples") is None and \
            _target.get("success_samples") is None:
        for _field in ("latency_p50_ms",
                       "success_rate", "samples"):
            if _field in m:
                assert m[_field] == _target.get(_field), \
                    resp
'

assert_ctype application/json
assert_headers_clean plain

completion() { # $1 = model, $2 = header dump file
    python3 -c 'import time; print(time.time())' > "$DEMO_BEAT_START_FILE"
    curl -fsS -m 30 -D "$2" "$BASE/v1/chat/completions" \
        -H 'Content-Type: application/json' \
        -d "{\"model\":\"$1\",\"messages\":[{\"role\":\"user\",\"content\":\"Say hello\"}]}"
}
completion_msg() { # $1 = model, $2 = header dump file, $3 = message text
    python3 -c 'import time; print(time.time())' > "$DEMO_BEAT_START_FILE"
    curl -fsS -m 30 -D "$2" "$BASE/v1/chat/completions" \
        -H 'Content-Type: application/json' \
        -d "{\"model\":\"$1\",\"messages\":[{\"role\":\"user\",\"content\":\"$3\"}]}"
}
header() { grep -i "^x-vibe-router-$1:" "$2" | tr -d '\r' | awk '{print $2}'; }
# Stated headers judged like stated body labels
# (wave 132 batch C, proof.sh twin): every beat
# completed on text/html JSON, and the printed
# cost-micros header was never judged, so a junk or
# missing priced-free cost completed the demo.
assert_cost_zero() {
    [ "$(header cost-micros "$HDRS")" = "0" ] || fail "expected x-vibe-router-cost-micros: 0 (priced-free mock), got '$(header cost-micros "$HDRS")'"
}
# Wave 159 batch C: the demo config is known
# exactly, so each beat's failover count is known
# exactly - combo beats fail over once past the
# always-503 primary, direct/round-robin/cache
# beats never fail over - yet no beat asserted
# the figure, so a failovers count of 0 on a
# failover beat (or 999 on a direct beat)
# completed the demo beside the right provider.
assert_failovers() { # $1 = exact expected count
    [ "$(header failovers "$HDRS")" = "$1" ] || fail "expected x-vibe-router-failovers: $1, got '$(header failovers "$HDRS")'"
}
content_of() {
    python3 -c '
import json, os, sys
# Wave 123 batch C: an error envelope, a
# finish_reason of "error"/"content_filter"/
# "length"/"refusal", a per-choice error, or a
# message refusal beside the exact expected
# content and headers completed the demo. The
# text only counts on a clean terminal verdict.
# Wave 129 batch C: duplicate keys never judge
# last-wins (an error envelope overwritten by
# "error":null beside the exact expected content
# completed the demo, the proof.sh twin).
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
resp = json.load(sys.stdin, object_pairs_hook=strict_object)
assert isinstance(resp, dict) and not resp.get("error"), resp
# Wave 130 batch C: object "banana" and negative
# usage figures beside the exact expected content
# completed the demo (the proof.sh twin).
assert resp.get("object") in (None, "chat.completion"), resp
# Wave 162 batch C (proof.sh twin): the identity
# figures stated null (id / object / created /
# model beside the exact expected content)
# completed the demo, null reading as absent.
for _key in ("id", "object", "created", "model"):
    assert _key not in resp or resp[_key] is not None, resp
# Wave 142 batch C (proof.sh twin): the internal
# stated-prompt marker and a usage.cost_details
# breakdown are stripped on every surface; either
# beside the exact expected content completed the
# demo, as did a created of 0 (epoch) beside the
# judged future bound.
assert resp.get("_vibe_stated_prompt") is None, resp
# Wave 134 batch C: a body stating another model
# than the beat requested completed the demo (the
# router rewrites `model` to the requested name).
_expect_model = os.environ.get("DEMO_EXPECT_MODEL") or ""
assert not _expect_model or resp.get("model") in (None, _expect_model), resp
# Wave 131 batch C: numeric id/model, created -1,
# a usage total that is not prompt+completion,
# and negative usage cost beside the exact
# expected content completed the demo.
for key in ("id", "model", "system_fingerprint"):
    assert resp.get(key) is None or isinstance(resp.get(key), str), resp
# Wave 132 batch C: invisible-only id/model, usage
# details above their side, junk tool_call entries,
# a duplicated choice index, and a second choice
# stating a negative index / junk tool_calls beside
# the exact expected content completed the demo.
for key in ("id", "model"):
    assert resp.get(key) is None or resp.get(key).strip(
        " \t\r\n\u00ad\u200b\u200c\u200d\ufeff"), resp
import time as _time
_started = os.environ.get("DEMO_PROCESS_STARTED") or ""
assert resp.get("created") is None or (
    type(resp.get("created")) is int
    and 946684800 <= resp.get("created")
    <= _time.time() + 300
    and (not _started.isdigit()
         or resp.get("created")
         >= int(_started) - 300)), resp
assert resp.get("service_tier") in (
    None, "auto", "default", "flex", "priority", "scale"), resp
usage = resp.get("usage")
# Wave 164 batch C (proof.sh twin): the usage
# object, its sides/total/cost figures, details
# objects/leaves, cache figures, and twin
# spellings stated null beside the exact expected
# content completed the demo, null reading as
# absent at every meet.
assert "usage" not in resp or usage is not None, resp
if isinstance(usage, dict):
    for _key in ("prompt_tokens", "completion_tokens",
                 "total_tokens", "cost", "cost_micros",
                 "input_tokens", "output_tokens",
                 "cache_read_input_tokens",
                 "cache_creation_input_tokens",
                 "cache_write_tokens",
                 "prompt_tokens_details",
                 "completion_tokens_details",
                 "input_tokens_details",
                 "output_tokens_details"):
        assert _key not in usage \
            or usage[_key] is not None, resp
    for _det_key in ("prompt_tokens_details",
                     "completion_tokens_details",
                     "input_tokens_details",
                     "output_tokens_details"):
        _det = usage.get(_det_key)
        assert not isinstance(_det, dict) or all(
            _det[_k] is not None for _k in _det), resp
assert not isinstance(usage, dict) \
    or usage.get("cost_details") is None, resp
assert usage is None or (isinstance(usage, dict) and all(
    usage.get(k) is None
    or (type(usage.get(k)) is int and usage.get(k) >= 0)
    for k in ("prompt_tokens", "completion_tokens",
              "total_tokens", "cost_micros"))), resp
if isinstance(usage, dict):
    sides = [usage.get(k) for k in
             ("prompt_tokens", "completion_tokens", "total_tokens")]
    assert not (all(type(v) is int for v in sides)
                and sides[2] != sides[0] + sides[1]), resp
    cost = usage.get("cost")
    assert cost is None or (type(cost) in (int, float)
                            and 0 <= cost < float("inf")), resp
    for det_key, side, keys in (
            ("prompt_tokens_details", usage.get("prompt_tokens"),
             ("cached_tokens", "cache_write_tokens",
              "audio_tokens", "text_tokens")),
            ("completion_tokens_details",
             usage.get("completion_tokens"),
             ("reasoning_tokens", "audio_tokens", "text_tokens",
              "accepted_prediction_tokens",
              "rejected_prediction_tokens")),
            # Wave 178 batch C (proof.sh twin):
            # the twin details spelling was read
            # by nobody in the beats, so its
            # leaves (past the side, modality,
            # prediction) completed the demo.
            ("input_tokens_details",
             usage.get("prompt_tokens"),
             ("cached_tokens", "cache_write_tokens",
              "audio_tokens", "text_tokens")),
            ("output_tokens_details",
             usage.get("completion_tokens"),
             ("reasoning_tokens", "audio_tokens", "text_tokens",
              "accepted_prediction_tokens",
              "rejected_prediction_tokens"))):
        details = usage.get(det_key)
        assert details is None or (isinstance(details, dict) and all(
            details.get(k) is None
            or (type(details.get(k)) is int and details.get(k) >= 0
                and (type(side) is not int or details.get(k) <= side))
            for k in keys)), resp
    # Wave 145 batch C (proof.sh twin): twin usage
    # spellings beside the canonical sides, cache
    # subsets summing past the prompt, and audio /
    # prediction tokens no text beat earns
    # completed the demo.
    for canonical, twin in (("prompt_tokens", "input_tokens"),
                            ("completion_tokens", "output_tokens")):
        assert usage.get(canonical) is None \
            or usage.get(twin) is None, resp
    def _count(value):
        return value if type(value) is int and value >= 0 else None
    _det = usage.get("prompt_tokens_details")
    _det = _det if isinstance(_det, dict) else {}
    # Wave 179 batch C (proof.sh twin): the
    # cache figure read one details spelling
    # only, so a read in the twin spelling
    # beside a creation in the first summed
    # past the prompt unread; judge the
    # effective figure (per-side max).
    _idet = usage.get("input_tokens_details")
    _idet = _idet if isinstance(_idet, dict) else {}
    _read = max([v for v in (
        _count(usage.get("cache_read_input_tokens")),
        _count(_det.get("cached_tokens")),
        _count(_idet.get("cached_tokens")))
        if v is not None], default=None)
    _creation = max([v for v in (
        _count(usage.get("cache_creation_input_tokens")),
        _count(usage.get("cache_write_tokens")),
        _count(_det.get("cache_write_tokens")),
        _count(_idet.get("cache_write_tokens")))
        if v is not None], default=None)
    for _value in (usage.get("cache_read_input_tokens"),
                   usage.get("cache_creation_input_tokens"),
                   usage.get("cache_write_tokens")):
        assert _value is None or _count(_value) is not None, resp
    assert type(usage.get("prompt_tokens")) is not int \
        or (_read or 0) + (_creation or 0) \
        <= usage["prompt_tokens"], resp
    _cdet = usage.get("completion_tokens_details")
    _cdet = _cdet if isinstance(_cdet, dict) else {}
    # Wave 178 batch C (proof.sh twin): the twin
    # details spellings state one breakdown.
    _odet = usage.get("output_tokens_details")
    _odet = _odet if isinstance(_odet, dict) else {}
    for _d in (_det, _cdet, _idet, _odet):
        assert _d.get("audio_tokens") in (None, 0), resp
    # Wave 175 batch C (proof.sh twin): the beats
    # present text only, yet usage stating image/
    # audio tokens (details leaf or top-level)
    # completed the demo beside the exact text.
    for _key in ("audio_tokens", "image_tokens"):
        assert usage.get(_key) in (None, 0), resp
        for _d in (_det, _cdet, _idet, _odet):
            assert _d.get(_key) in (None, 0), resp
    # Wave 176 batch C (proof.sh twin): side-
    # operation unit quantities beside a text
    # beat completed the demo. Zero stays honest.
    for _key in ("seconds", "search_units"):
        assert usage.get(_key) in (None, 0), resp
    for _key in ("accepted_prediction_tokens",
                 "rejected_prediction_tokens"):
        assert _cdet.get(_key) in (None, 0), resp
        assert _odet.get(_key) in (None, 0), resp
    # Wave 177 batch C (proof.sh twin): the
    # disjoint reasoning+text leaves summed past
    # the completion side completed the demo.
    # Wave 178 batch C (proof.sh twin): split
    # across the twin spellings (or the spellings
    # disagreeing) it completed the demo again;
    # judge the effective leaves (per-leaf max).
    _eff = {}
    for _d in (_cdet, _odet):
        for _k in ("reasoning_tokens", "text_tokens"):
            if type(_d.get(_k)) is int:
                _eff[_k] = max(_d[_k], _eff.get(_k, 0))
    assert type(usage.get("completion_tokens")) is not int \
        or sum(_eff.values()) \
        <= usage["completion_tokens"], resp
    # Wave 146 batch C (proof.sh twin): a total
    # below the one stated side completed the demo.
    _total = _count(usage.get("total_tokens"))
    _sides = [v for v in (_count(usage.get("prompt_tokens")),
             _count(usage.get("completion_tokens")))
             if v is not None]
    assert _total is None or len(_sides) != 1 \
        or _total >= _sides[0], resp
# Wave 136 batch C: a second clean choice for a
# one-choice request and zero usage sides beside
# the exact content completed the demo (proof twin).
assert len(resp["choices"]) == 1, resp
if isinstance(usage, dict):
    for key in ("prompt_tokens", "completion_tokens"):
        assert usage.get(key) is None or usage[key] > 0, resp
    # Wave 138 batch C: usage figures past the demo
    # request (a million tokens a side, a million
    # dollars) completed the demo (proof.sh twin).
    for key in ("prompt_tokens", "completion_tokens"):
        assert usage.get(key) is None \
            or usage[key] <= 1000000, resp
    assert usage.get("total_tokens") is None \
        or usage["total_tokens"] <= 2000000, resp
    assert usage.get("cost_micros") is None \
        or usage["cost_micros"] <= 1000000000000, resp
choice = resp["choices"][0]
assert not choice.get("error"), resp
# Wave 178 batch C (proof.sh twin): a choice
# (or its message) restating the top-level id
# completed the demo; one identity names one
# object, a distinct nested id stays honest.
assert resp.get("id") is None or (
    choice.get("id") != resp.get("id")
    and (not isinstance(choice.get("message"), dict)
         or choice["message"].get("id")
         != resp.get("id"))), resp
# Wave 179 batch C (proof.sh twin): a choice
# and its message sharing one nested id
# completed the demo the same way.
assert choice.get("id") is None or \
    not isinstance(choice.get("message"), dict) or \
    choice["message"].get("id") != choice.get("id"), resp
assert "index" not in choice or choice["index"] is not None, resp
assert choice.get("index") is None or (
    type(choice.get("index")) is int and choice.get("index") >= 0), resp
finish = choice.get("finish_reason")
# Wave 128 batch C: an invented finish label
# ("banana") beside the exact content completed
# the demo; only clean terminal labels count.
assert isinstance(finish, str) and finish.strip().lower() in (
    "stop",), resp
# Wave 144 batch C (proof.sh twin): the internal
# _vibe_finish_locked marker (stripped on every
# client-bound body/frame), logprobs no beat
# requested, and a tool_calls/function_call finish
# beside no call at all completed the demo.
assert choice.get("_vibe_finish_locked") is None, resp
assert choice.get("logprobs") is None, resp
# Wave 176 batch C (proof.sh twin): no beat
# presents stop sequences, yet a stated
# stop_sequence or a non-clean Anthropic
# stop_reason (pause_turn beside the stop
# finish) completed the demo. A null sequence
# stays honest.
assert not choice.get("stop_sequence"), resp
_stop_reason = choice.get("stop_reason")
assert not (isinstance(_stop_reason, str)
            and _stop_reason.strip().lower() in (
                "pause_turn",
                "model_context_window_exceeded",
                "stop_sequence", "tool_use",
                "refusal", "max_tokens", "length",
                "content_filter", "error")), resp
message = choice["message"]
# Wave 166 batch C (proof.sh twin): the converse
# of wave 144 - a stop finish beside a stated
# tool call completed the demo; the router
# promotes that ending to tool_calls.
# Wave 175 batch C (proof.sh twin): no beat
# presents tools or search, yet a tool call (or
# search annotations) beside the exact text
# completed the demo; only the stop ending a
# text beat earns states here. Empty spellings
# stay honest.
assert not (message.get("tool_calls")
            or message.get("function_call")
            or message.get("annotations")
            or message.get("audio")), resp
# Wave 125 batch C: a user-role echo beside the
# exact expected content completed the demo.
assert message.get("role") == "assistant", resp
assert not message.get("refusal"), resp
assert message.get("tool_calls") is None \
    or isinstance(message.get("tool_calls"), list), resp
def clean_tool_calls(calls):
    return calls is None or (isinstance(calls, list) and all(
        isinstance(e, dict)
        and (e.get("id") is None
             or (isinstance(e.get("id"), str) and e.get("id").strip()))
        and e.get("type") in (None, "function")
        and (e.get("function") is None
             or (isinstance(e.get("function"), dict)
                 and (e.get("function").get("name") is None
                      or (isinstance(e.get("function").get("name"), str)
                          and e.get("function").get("name").strip()))
                 and (e.get("function").get("arguments") is None
                      or isinstance(e.get("function").get("arguments"),
                                    str))))
        for e in calls))
assert clean_tool_calls(message.get("tool_calls")), resp
indexes = [c.get("index") for c in resp["choices"]
           if isinstance(c, dict) and c.get("index") is not None]
assert len(set(indexes)) == len(indexes), resp
# Wave 133 batch C: a single choice stating index 5
# and usage.cost contradicting cost_micros beside
# the exact expected content completed the demo
# (the proof.sh twin).
assert len(indexes) != len(resp["choices"]) \
    or sorted(indexes) == list(range(len(indexes))), resp
if isinstance(usage, dict):
    assert not (type(usage.get("cost_micros")) is int
                and type(usage.get("cost")) in (int, float)
                and abs(usage["cost"] * 1000000
                        - usage["cost_micros"]) > 1), resp
# Wave 129 batch C: only choices[0] was judged, so
# a second choice stating error/content_filter or
# a user-role echo beside the exact expected
# content completed the demo (the wave-127
# proof.sh twin); every stated choice must be a
# clean assistant finish.
for other in resp["choices"][1:]:
    assert isinstance(other, dict) and not other.get("error"), resp
    other_finish = other.get("finish_reason")
    assert isinstance(other_finish, str) \
        and other_finish.strip().lower() in (
            "stop",), resp
    assert other.get("index") is None or (
        type(other.get("index")) is int
        and other.get("index") >= 0), resp
    assert other.get("_vibe_finish_locked") is None, resp
    assert other.get("logprobs") is None, resp
    other_message = other.get("message")
    assert not (isinstance(other_message, dict)
                and (other_message.get("tool_calls")
                     or other_message.get("function_call")
                     or other_message.get("annotations")
                     or other_message.get("audio"))), resp
    assert isinstance(other_message, dict) \
        and other_message.get("role") == "assistant" \
        and (other_message.get("content") is None
             or isinstance(other_message.get("content"), str)) \
        and not other_message.get("refusal") \
        and clean_tool_calls(other_message.get("tool_calls")), resp
content = message["content"]
assert isinstance(content, str), content
# Wave 180 batch C (proof.sh twin): the output
# text never met the stated completion figure
# it counts, so 100000 characters beside the
# exact mock usage (9 completion tokens)
# completed the demo. A generous 1024
# characters per stated token bounds it; the
# mock text stays far inside.
_stated = None
if isinstance(usage, dict):
    for _key in ("completion_tokens",
                 "output_tokens"):
        if type(usage.get(_key)) is int:
            _stated = usage[_key]
            break
if _stated is not None:
    _chars = len(content) + sum(
        len(message[_key])
        for _key in ("reasoning_content",
                     "reasoning")
        if isinstance(message.get(_key), str))
    assert _chars <= _stated * 1024, resp
print(content)'
}
# The beats below printed the content without
# asserting it (wave 122 batch C): empty content
# with correct provider/cache headers completed
# the demo claiming failover and cache honesty.
# Every completion beat now judges the text the
# mock that served it actually states.
# Wave 160 batch C: the mock usage is exact
# (prompt 12, completion 9 words, total 21) but no
# beat asserted it, so inflated usage completed
# the demo beside the exact content. Wave 161
# batch C: the exact token sides rode beside a
# body cost nobody asserted - the mock models are
# declared free, so the recorded cost is a priced
# true 0 in the body too, yet a body stating
# cost_micros 999999 beside the exact-zero cost
# header completed the demo. The stream,
# messages, and embeddings beats state the same
# exact figures on their surfaces and assert
# them there (the twins below).
assert_exact_mock_usage() { # $1 = body
    printf '%s' "$1" | python3 -c '
import json, sys
usage = json.load(sys.stdin).get("usage") or {}
assert (usage.get("prompt_tokens"),
        usage.get("completion_tokens"),
        usage.get("total_tokens")) == (12, 9, 21), usage
assert type(usage.get("cost_micros")) is int \
    and usage["cost_micros"] == 0, usage
_cost = usage.get("cost")
assert _cost is None or (type(_cost) in (int, float)
                         and _cost == 0), usage
' || fail "completion usage is not the exact mock usage (12/9/21, priced-free cost 0)"
}

assert_content() { # $1 = body, $2 = expected substring, $3 = requested model
    _content="$(printf '%s' "$1" | DEMO_EXPECT_MODEL="${3:-}" content_of)" || fail "completion content is not a clean string completion (error/terminal verdict or non-string content)"
    case "$_content" in
        *"$2"*) ;;
        *) fail "expected completion content containing '$2', got '$_content'" ;;
    esac
}

beat "5. Completion via combo \"demo\": primary 503s, backup answers (failover)"
BODY="$(completion demo "$HDRS")"
echo "  provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")   cost-micros: $(header cost-micros "$HDRS")"
echo "  content:  $(printf '%s' "$BODY" | content_of)"
assert_content "$BODY" "mock-backup" demo
assert_exact_mock_usage "$BODY" # exact mock usage
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected failover to mock-backup"
[ "$(header served-model "$HDRS")" = "mock-backup/demo-model" ] || fail "expected served-model mock-backup/demo-model"
assert_ctype application/json
assert_headers_clean chat
assert_cost_zero
assert_failovers 1

beat "6. Same combo request again: still MISS, by design"
BODY="$(completion demo "$HDRS")"
echo "  provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")"
assert_content "$BODY" "mock-backup" demo
assert_exact_mock_usage "$BODY" # exact mock usage
# Wave 133 batch C: this beat printed the provider
# without asserting it and never judged the cost
# header, so a banana provider or a priced cost on
# a priced-free mock completed the demo.
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected failover to mock-backup"
assert_cost_zero
echo "  A fallback-served answer is never cached under the combo name,"
echo "  so the primary is never replayed past once it recovers (it is"
echo "  retried after its failure cooldown, not masked by a stale hit)."
[ "$(header cache "$HDRS")" = "MISS" ] || fail "fallback answer must not be cached"
assert_failovers 1
assert_ctype application/json
assert_headers_clean chat

beat "7. Direct provider model twice: MISS, then cache HIT"
BODY="$(completion mock-backup/demo-model "$HDRS")"
echo "  first:  provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")"
assert_content "$BODY" "mock-backup" mock-backup/demo-model
assert_exact_mock_usage "$BODY" # exact mock usage
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected direct serve by mock-backup"
[ "$(header served-model "$HDRS")" = "mock-backup/demo-model" ] || fail "expected served-model mock-backup/demo-model"
[ "$(header cache "$HDRS")" = "MISS" ] || fail "first direct request should MISS"
assert_failovers 0
assert_ctype application/json
assert_headers_clean chat
assert_cost_zero
BODY="$(completion mock-backup/demo-model "$HDRS")"
echo "  second: provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")   cost-micros: $(header cost-micros "$HDRS")"
echo "  content:  $(printf '%s' "$BODY" | content_of)"
assert_content "$BODY" "mock-backup" mock-backup/demo-model
assert_exact_mock_usage "$BODY" # exact mock usage
[ "$(header provider "$HDRS")" = "cache" ] || fail "expected cache serve to state provider cache"
[ "$(header cache "$HDRS")" = "HIT" ] || fail "repeat direct request should HIT the cache"
assert_failovers 0
[ "$(header served-model "$HDRS")" = "cache" ] || fail "expected cache serve to state served-model cache"
assert_ctype application/json
assert_headers_clean chat
assert_cost_zero

beat "8. Streaming via combo \"demo\": full text, first word included"
python3 -c 'import time; print(time.time())' > "$DEMO_BEAT_START_FILE"
curl -fsS -m 30 -N -D "$HDRS" "$BASE/v1/chat/completions" \
    -H 'Content-Type: application/json' \
    -d '{"model":"demo","stream":true,"messages":[{"role":"user","content":"Say hello"}]}' \
    | python3 -c '
import json, os, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
parts, done, finished = [], False, False
# Wave 180 batch C (proof.sh twin): reasoning
# delta characters beside the exact text.
reasoning_chars = 0
frame_identity = {}
seen_indexes = set()
tool_indexes = set()
# SSE events, not lines (wave 126 batch C, proof.sh
# parity): consecutive `data:` lines join into one
# event, so an error object split across two data
# lines is one error frame — judged line by line it
# died as a bare JSON traceback instead of the named
# stream failure, and an honest multi-line frame
# crashed the beat the same way.
event_type, data_lines = "", []
events = []
for raw_line in sys.stdin:
    line = raw_line.rstrip("\r\n")
    # One leading BOM is not part of the first field
    # name (wave 127 batch C, proof.sh parity): glued
    # to an opening error event it hid the frame from
    # judging entirely.
    if not events and not data_lines and not event_type \
            and line.startswith("\ufeff"):
        line = line[1:]
    if not line:
        if data_lines or event_type:
            events.append((event_type, "\n".join(data_lines)))
        event_type, data_lines = "", []
        continue
    if line.startswith(":"):
        continue
    field, sep, value = line.partition(":")
    if sep and value.startswith(" "):
        value = value[1:]
    if field == "event":
        event_type = value
    elif field == "data":
        data_lines.append(value if sep else "")
    else:
        # Wave 142 batch C (proof.sh twin): an
        # id:/retry: framing field completed the
        # demo; the router states data frames and
        # comment keep-alives only.
        event_type = "error"
if data_lines or event_type:
    events.append((event_type, "\n".join(data_lines)))
for event_type, payload in events:
    payload = payload.strip()
    # Wave 123 batch C: an `event: error` frame (or
    # an error envelope / bad finish_reason) beside
    # the exact expected text and [DONE] completed
    # the demo; a stream failure is not a stream.
    assert event_type.strip().lower() != "error", payload
    # Wave 131 batch C: content under an invented
    # SSE event name, a frame stating object
    # "banana" / a type / numeric id/model /
    # created -1, negative usage on the usage
    # frame, and a second finish beside the exact
    # expected text completed the demo (the
    # proof.sh stream twin; wave 130 judged the
    # object label only there).
    assert not payload or event_type.strip().lower() in ("", "message"), payload
    if payload == "[DONE]":
        assert not done, "stream sent [DONE] twice"
        done = True
        continue
    if not payload:
        continue
    assert not done, "stream continued after [DONE]"
    # Duplicate keys never judge last-wins (wave
    # 129 batch C, the proof.sh twin).
    frame = json.loads(payload, object_pairs_hook=strict_object)
    # Malformed shapes are a named stream failure, not
    # a bare traceback (wave 127 batch C): a choices
    # object, a null delta, or a non-string content
    # crashed the beat with AttributeError/TypeError
    # instead of the assertion every other bad frame
    # earns.
    assert isinstance(frame, dict), frame
    assert not frame.get("error") and frame.get("type") is None, frame
    assert frame.get("_vibe_stated_prompt") is None, frame
    assert frame.get("object") in (None, "chat.completion.chunk"), frame
    # Wave 162 batch C (proof.sh twin): the frame
    # identity stated null (id / object / created /
    # model beside the exact expected text)
    # completed the demo.
    for _key in ("id", "object", "created", "model"):
        assert _key not in frame or frame[_key] is not None, frame
    # Wave 146 batch C (proof.sh twin): a frame
    # service_tier outside the judged vocabulary
    # completed the demo.
    assert frame.get("service_tier") in (
        None, "auto", "default", "flex",
        "priority", "scale"), frame
    # Wave 172 batch C (proof.sh twin): a tier
    # restated differently mid-stream completed
    # the demo; one completion is served at one
    # tier (the fingerprint identity precedent).
    if frame.get("service_tier") is not None:
        assert frame_identity.setdefault(
            "service_tier",
            frame.get("service_tier")) \
            == frame.get("service_tier"), frame
    # Wave 134 batch C: frames naming another model
    # than requested completed the demo.
    assert frame.get("model") in (None, "demo"), frame
    for key in ("id", "model"):
        assert frame.get(key) is None or isinstance(frame.get(key), str), frame
        # Wave 132 batch C: frames restating a
        # different id/model, a numeric
        # system_fingerprint, usage details above
        # their side, and junk tool_call entries
        # beside the exact text completed the demo.
        if frame.get(key) is not None:
            assert frame.get(key).strip(
                " \t\r\n\u00ad\u200b\u200c\u200d\ufeff"), frame
            assert frame_identity.setdefault(
                key, frame.get(key)) == frame.get(key), frame
    # Wave 133 batch C: an invisible-only
    # system_fingerprint beside the exact text
    # completed the demo (the proof.sh twin). (A
    # restated created is not judged: the mock
    # stamps it per chunk.)
    fingerprint = frame.get("system_fingerprint")
    # Wave 142 batch C (proof.sh twin): a
    # fingerprint restated differently mid-stream
    # completed the demo (created stays unjudged:
    # the mock stamps it per chunk).
    if fingerprint is not None:
        assert frame_identity.setdefault(
            "system_fingerprint",
            fingerprint) == fingerprint, frame
    assert fingerprint is None or (
        isinstance(fingerprint, str)
        and fingerprint.strip(" \t\r\n\u00ad\u200b\u200c\u200d\ufeff")), frame
    assert frame.get("system_fingerprint") is None or isinstance(
        frame.get("system_fingerprint"), str), frame
    import time as _time
    _started = os.environ.get(
        "DEMO_PROCESS_STARTED") or ""
    assert frame.get("created") is None or (
        type(frame.get("created")) is int
        and 946684800 <= frame.get("created")
        <= _time.time() + 300
        and (not _started.isdigit()
             or frame.get("created")
             >= int(_started) - 300)), frame
    # Wave 170 batch C (proof.sh twin): the frames
    # of one stream never met each other, so a
    # first frame stating created=now beside a
    # second stating created an hour earlier
    # completed the demo - a replayed tail spliced
    # onto a live head. A restated created is
    # still not identity (the mock stamps it per
    # chunk), but one beat is one bounded request:
    # its stated stamps span at most the proof
    # timeout bound plus slack.
    if type(frame.get("created")) is int:
        _lo = frame_identity.setdefault(
            "_created_min", frame["created"])
        _hi = frame_identity.setdefault(
            "_created_max", frame["created"])
        frame_identity["_created_min"] = min(
            _lo, frame["created"])
        frame_identity["_created_max"] = max(
            _hi, frame["created"])
        assert frame_identity["_created_max"] \
            - frame_identity["_created_min"] <= 420, frame
    usage = frame.get("usage")
    if usage is not None:
        assert isinstance(usage, dict), frame
        assert usage.get("cost_details") is None, frame
        for key in ("prompt_tokens", "completion_tokens",
                    "total_tokens", "cost_micros"):
            value = usage.get(key)
            assert value is None or (
                type(value) is int and value >= 0), frame
        sides = [usage.get(k) for k in
                 ("prompt_tokens", "completion_tokens", "total_tokens")]
        assert not (all(type(v) is int for v in sides)
                    and sides[2] != sides[0] + sides[1]), frame
        # Wave 146 batch C (proof.sh twin): a total
        # below the one stated side completed it.
        _stated_sides = [v for v in sides[:2]
                         if type(v) is int]
        assert not (type(sides[2]) is int
                    and len(_stated_sides) == 1
                    and sides[2] < _stated_sides[0]), frame
        # Wave 136 batch C: zero usage sides and a
        # nonzero frame cost on the priced-free mock
        # completed the demo (proof twin).
        for key in ("prompt_tokens", "completion_tokens"):
            assert usage.get(key) is None or usage[key] > 0, frame
        for key in ("prompt_tokens", "completion_tokens"):
            assert usage.get(key) is None \
                or usage[key] <= 1000000, frame
        assert usage.get("total_tokens") is None \
            or usage["total_tokens"] <= 2000000, frame
        assert usage.get("cost_micros") is None \
            or usage["cost_micros"] <= 1000000000000, frame
        assert usage.get("cost_micros") in (None, 0), frame
        # Wave 161 batch C: the terminal frame usage
        # is the exact mock usage (12/9/21, the chat
        # twin); a frame stating 5/1/6 beside the
        # exact text completed the demo.
        assert (usage.get("prompt_tokens"),
                usage.get("completion_tokens"),
                usage.get("total_tokens")) == (12, 9, 21), frame
        # Wave 164 batch C (proof.sh twin): details
        # objects/leaves, cache figures, and twin
        # spellings stated null beside the exact
        # terminal usage completed the demo.
        for _key in ("cost", "cost_micros",
                     "input_tokens", "output_tokens",
                     "cache_read_input_tokens",
                     "cache_creation_input_tokens",
                     "cache_write_tokens",
                     "prompt_tokens_details",
                     "completion_tokens_details",
                     "input_tokens_details",
                     "output_tokens_details"):
            assert _key not in usage \
                or usage[_key] is not None, frame
        for _det_key in ("prompt_tokens_details",
                         "completion_tokens_details",
                         "input_tokens_details",
                         "output_tokens_details"):
            _det = usage.get(_det_key)
            assert not isinstance(_det, dict) or all(
                _det[_k] is not None for _k in _det), frame
        assert not (type(usage.get("cost_micros")) is int
                    and type(usage.get("cost")) in (int, float)
                    and abs(usage["cost"] * 1000000
                            - usage["cost_micros"]) > 1), frame
        for det_key, side, keys in (
                ("prompt_tokens_details", sides[0],
                 ("cached_tokens", "cache_write_tokens",
                  "audio_tokens", "text_tokens")),
                ("completion_tokens_details", sides[1],
                 ("reasoning_tokens", "audio_tokens", "text_tokens",
                  "accepted_prediction_tokens",
                  "rejected_prediction_tokens")),
                # Wave 178 batch C (proof.sh twin):
                # the twin details spelling was read
                # by nobody in the beats.
                ("input_tokens_details", sides[0],
                 ("cached_tokens", "cache_write_tokens",
                  "audio_tokens", "text_tokens")),
                ("output_tokens_details", sides[1],
                 ("reasoning_tokens", "audio_tokens", "text_tokens",
                  "accepted_prediction_tokens",
                  "rejected_prediction_tokens"))):
            details = usage.get(det_key)
            assert details is None or (
                isinstance(details, dict) and all(
                    details.get(k) is None
                    or (type(details.get(k)) is int
                        and details.get(k) >= 0
                        and (type(side) is not int
                             or details.get(k) <= side))
                    for k in keys)), frame
        # Wave 145 batch C (proof.sh twin): twin
        # spellings, cache subsets summing past the
        # prompt, and audio / prediction tokens
        # completed the demo beside clean text.
        for canonical, twin in (
                ("prompt_tokens", "input_tokens"),
                ("completion_tokens", "output_tokens")):
            assert usage.get(canonical) is None \
                or usage.get(twin) is None, frame
        def _count(value):
            return value if type(value) is int \
                and value >= 0 else None
        _det = usage.get("prompt_tokens_details")
        _det = _det if isinstance(_det, dict) else {}
        # Wave 179 batch C (proof.sh twin): the
        # cache figure read one details
        # spelling only (the chat twin above);
        # judge the effective figure.
        _idet = usage.get("input_tokens_details")
        _idet = _idet if isinstance(_idet, dict) \
            else {}
        _read = max([v for v in (
            _count(usage.get("cache_read_input_tokens")),
            _count(_det.get("cached_tokens")),
            _count(_idet.get("cached_tokens")))
            if v is not None], default=None)
        _creation = max([v for v in (
            _count(usage.get("cache_creation_input_tokens")),
            _count(usage.get("cache_write_tokens")),
            _count(_det.get("cache_write_tokens")),
            _count(_idet.get("cache_write_tokens")))
            if v is not None], default=None)
        for _value in (usage.get("cache_read_input_tokens"),
                       usage.get("cache_creation_input_tokens"),
                       usage.get("cache_write_tokens")):
            assert _value is None \
                or _count(_value) is not None, frame
        assert type(usage.get("prompt_tokens")) is not int \
            or (_read or 0) + (_creation or 0) \
            <= usage["prompt_tokens"], frame
        _cdet = usage.get("completion_tokens_details")
        _cdet = _cdet if isinstance(_cdet, dict) else {}
        # Wave 178 batch C (proof.sh twin): the
        # twin details spellings state one
        # breakdown.
        _odet = usage.get("output_tokens_details")
        _odet = _odet if isinstance(_odet, dict) else {}
        for _d in (_det, _cdet, _idet, _odet):
            assert _d.get("audio_tokens") in (None, 0), frame
        for _key in ("accepted_prediction_tokens",
                     "rejected_prediction_tokens"):
            assert _cdet.get(_key) in (None, 0), frame
            assert _odet.get(_key) in (None, 0), frame
        # Wave 176 batch C (proof.sh twin): image
        # tokens and side-operation unit
        # quantities beside the exact streamed
        # text completed the demo.
        for _d in (_det, _cdet, _idet, _odet):
            assert _d.get("image_tokens") in (None, 0), frame
        for _key in ("audio_tokens", "image_tokens",
                     "seconds", "search_units"):
            assert usage.get(_key) in (None, 0), frame
        # Wave 177 batch C (proof.sh twin): the
        # disjoint reasoning+text leaves summed
        # past the completion side completed the
        # demo. Wave 178 batch C (proof.sh twin):
        # split across the twin spellings it
        # completed the demo again; judge the
        # effective leaves (per-leaf max).
        _eff = {}
        for _d in (_cdet, _odet):
            for _k in ("reasoning_tokens",
                       "text_tokens"):
                if type(_d.get(_k)) is int:
                    _eff[_k] = max(_d[_k],
                                   _eff.get(_k, 0))
        assert type(sides[1]) is not int \
            or sum(_eff.values()) <= sides[1], frame
    choices = frame.get("choices", [])
    assert isinstance(choices, list), frame
    frame_indexes = [c.get("index") for c in choices
                     if isinstance(c, dict)
                     and c.get("index") is not None]
    assert len(set(map(repr, frame_indexes))) \
        == len(frame_indexes), frame
    # Wave 171 batch C (proof.sh twin): the demo
    # asks for one choice, but two choices in one
    # frame spliced a second answer into the beat.
    assert len(choices) <= 1, frame
    for position, choice in enumerate(choices):
        assert isinstance(choice, dict), frame
        assert not choice.get("error"), frame
        # Wave 178 batch C (proof.sh twin): a
        # frame choice (or its delta) restating
        # the frame id completed the demo.
        assert frame.get("id") is None or (
            choice.get("id") != frame.get("id")
            and (not isinstance(choice.get("delta"),
                                dict)
                 or choice["delta"].get("id")
                 != frame.get("id"))), frame
        # Wave 179 batch C (proof.sh twin): a
        # frame choice and its delta sharing
        # one nested id completed the demo.
        assert choice.get("id") is None or \
            not isinstance(choice.get("delta"),
                           dict) or \
            choice["delta"].get("id") != \
            choice.get("id"), frame
        # Wave 144 batch C (proof.sh twin): the
        # internal _vibe_finish_locked marker and
        # unrequested logprobs beside the exact
        # text completed the demo.
        assert choice.get("_vibe_finish_locked") is None, frame
        assert choice.get("logprobs") is None, frame
        # Wave 176 batch C (proof.sh twin): a
        # frame choice stating a stop_sequence
        # no beat presented, or a non-clean
        # stop_reason beside the stop finish,
        # completed the demo.
        assert not choice.get("stop_sequence"), frame
        _stop_reason = choice.get("stop_reason")
        assert not (isinstance(_stop_reason, str)
                    and _stop_reason.strip().lower() in (
                        "pause_turn",
                        "model_context_window_exceeded",
                        "stop_sequence", "tool_use",
                        "refusal", "max_tokens",
                        "length", "content_filter",
                        "error")), frame
        assert choice.get("index") is None or (
            type(choice.get("index")) is int
            and choice.get("index") >= 0), frame
        if type(choice.get("index")) is int:
            seen_indexes.add(choice["index"])
        finish = choice.get("finish_reason")
        assert finish is None or (
            isinstance(finish, str) and finish.strip().lower() in (
                "stop",)), frame
        delta = choice.get("delta", {})
        assert isinstance(delta, dict), frame
        # Wave 165 batch C (proof.sh twin): a stream
        # delta role stated null beside clean
        # content completed the demo; a later delta
        # states no role at all, never a null one.
        assert "role" not in delta \
            or delta.get("role") == "assistant", frame
        assert not delta.get("error") and not delta.get("refusal"), frame
        # Wave 176 batch C (proof.sh twin):
        # search annotations or an audio delta
        # beside the exact text completed the demo.
        assert not (delta.get("annotations")
                    or delta.get("audio")), frame
        assert delta.get("tool_calls") is None \
            or isinstance(delta.get("tool_calls"), list), frame
        for entry in delta.get("tool_calls") or []:
            assert isinstance(entry, dict), frame
            assert entry.get("index") is None or (
                type(entry.get("index")) is int
                and entry.get("index") >= 0), frame
            assert entry.get("type") in (None, "function"), frame
            function = entry.get("function")
            assert function is None or (
                isinstance(function, dict)
                and (function.get("name") is None
                     or isinstance(function.get("name"), str))
                and (function.get("arguments") is None
                     or isinstance(function.get("arguments"), str))), frame
        # A stated content of 0 read as "" through
        # `or ""` and completed the demo.
        assert delta.get("content") is None \
            or isinstance(delta.get("content"), str), frame
        # Wave 175 batch C (proof.sh twin): the
        # stream beat presents no tools, yet a
        # tool delta beside the exact text
        # completed the demo.
        assert not (delta.get("tool_calls")
                    or delta.get("function_call")), frame
        if delta.get("tool_calls") or delta.get("function_call"):
            tool_indexes.add(
                choice["index"]
                if type(choice.get("index")) is int
                else position)
        content = delta.get("content") or ""
        assert isinstance(content, str), frame
        assert not finished or not content, frame
        parts.append(content)
        for _key in ("reasoning_content",
                     "reasoning"):
            if isinstance(delta.get(_key), str):
                reasoning_chars += len(delta[_key])
        if finish is not None:
            # Wave 144 batch C (proof.sh twin): a
            # tool finish beside no tool delta
            # completed the demo. Wave 166 batch C
            # (proof.sh twin): the converse, a stop
            # finish beside a stated tool delta,
            # completed it too.
            assert (finish.strip().lower() == "stop") != ((
                choice["index"]
                if type(choice.get("index")) is int
                else position) in tool_indexes), frame
            assert not finished, frame
            finished = True
# Wave 134 batch C: a choice stating index 5 for a
# one-choice stream completed the demo. Wave 171
# batch C (proof.sh twin): contiguity was not the
# bound - index 1 beside index 0 is a second
# choice the one-choice request never asked for.
assert not seen_indexes or seen_indexes == {0}, \
    seen_indexes
text = "".join(parts)
print("  streamed: " + text)
assert done, "stream never sent [DONE]"
assert text == "Hello from the mock-backup upstream, routed by Vibe Router.", text
# Wave 180 batch C (proof.sh twin): the exact
# text rode beside 100000 reasoning characters
# and the exact mock usage (9 completion
# tokens) completed the demo; output text
# states at most a generous 1024 characters
# per stated token.
assert len(text) + reasoning_chars <= 9 * 1024, \
    reasoning_chars
'
assert_ctype text/event-stream
assert_headers_clean stream
# Wave 133 batch C: the stream beat judged no
# provider/cache header, so a stream stating
# provider mock-primary (the 503 member) or a cache
# HIT completed the demo claiming failover.
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected stream failover to mock-backup"
[ "$(header cache "$HDRS")" = "MISS" ] || fail "fallback stream must not be cached"
[ "$(header served-model "$HDRS")" = "mock-backup/demo-model" ] || fail "expected stream served-model mock-backup/demo-model"
assert_failovers 1

beat "9. Anthropic surface: POST /v1/messages with the same combo"
python3 -c 'import time; print(time.time())' > "$DEMO_BEAT_START_FILE"
curl -fsS -m 30 -D "$HDRS" "$BASE/v1/messages" \
    -H 'Content-Type: application/json' \
    -H 'anthropic-version: 2023-06-01' \
    -d '{"model":"demo","max_tokens":64,"messages":[{"role":"user","content":"Say hello"}]}' \
    | python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
resp = json.load(sys.stdin, object_pairs_hook=strict_object)
text = "".join(b.get("text", "") for b in resp.get("content", [])
               if isinstance(b, dict) and b.get("type") == "text"
               and isinstance(b.get("text"), str))
print("  type:", resp.get("type"), " model:", resp.get("model"))
print("  content:  " + text)
assert not resp.get("error"), resp
assert resp.get("type") == "message", resp
# Wave 143 batch C (proof.sh twin): the messages
# body is converter-built, not passthrough, yet
# invented credits/billing fields (top level,
# inside usage, on the text block) and a container
# this beat never presented completed the demo.
known_message_keys = {
    "id", "type", "role", "content", "model",
    "stop_reason", "stop_sequence", "usage",
    "container", "error"}
assert set(resp) <= known_message_keys, resp
assert resp.get("container") is None, resp
assert resp.get("_vibe_stated_prompt") is None, resp
assert resp.get("model") in (None, "demo"), resp
# Wave 162 batch C (proof.sh twin): the converter
# identity stated null (id / model / stop_reason /
# usage beside the exact expected text) completed
# the demo.
for _key in ("id", "model", "stop_reason", "usage"):
    assert _key not in resp or resp[_key] is not None, resp
# Wave 131 batch C: numeric id/model/stop_sequence
# and a numeric text block beside the expected
# text completed the demo (proof.sh twin).
for key in ("id", "model", "stop_sequence"):
    assert resp.get(key) is None or isinstance(resp.get(key), str), resp
for key in ("id", "model"):
    assert resp.get(key) is None or resp.get(key).strip(
        " \t\r\n\u00ad\u200b\u200c\u200d\ufeff"), resp
# Wave 125 batch C: only assistant text blocks
# prove the Anthropic surface.
assert resp.get("role") == "assistant", resp
# Wave 123 batch C: stop_reason refusal beside
# the expected text completed the demo.
stop = resp.get("stop_reason")
# Wave 128 batch C: invented stop label / error
# block beside the expected text completed the
# demo; only clean stop labels, no error block.
assert stop is None or (
    isinstance(stop, str) and stop.strip().lower() in (
        "end_turn",)), resp
# Wave 176 batch C (proof.sh twin): the beat
# presents no stop sequences, yet a
# stop_sequence ending stating its sequence
# completed the demo; only end_turn states
# here, a null sequence stays honest.
assert not resp.get("stop_sequence"), resp
# Wave 132 batch C: an invented content block type
# beside the expected text completed the demo.
# Wave 175 batch C (proof.sh twin): the beat
# presents no tools/search, yet a tool_use /
# server_tool_use block and search citations
# beside the exact text completed the demo;
# only text/thinking blocks state here, empty
# citations stay honest.
assert all(not isinstance(b, dict)
           or not b.get("citations")
           for b in resp.get("content", [])), resp
# Wave 178 batch C (proof.sh twin): a block
# restating the top-level message id completed
# the demo; one identity names one object.
assert resp.get("id") is None or all(
    not isinstance(b, dict)
    or b.get("id") != resp.get("id")
    for b in resp.get("content", [])), resp
# Wave 179 batch C (proof.sh twin): two
# blocks sharing one nested id completed
# the demo; distinct block ids stay honest.
_block_ids = [b.get("id")
              for b in resp.get("content", [])
              if isinstance(b, dict)
              and b.get("id") is not None]
assert len(set(map(repr, _block_ids))) == \
    len(_block_ids), resp
assert all(isinstance(b, dict) and b.get("type") in (
               "text", "thinking", "redacted_thinking")
           and not b.get("error")
           and (b.get("type") != "text"
                or isinstance(b.get("text"), str))
           and (b.get("thinking") is None
                or isinstance(b.get("thinking"), str))
           for b in resp.get("content", [])), resp
# Wave 130 batch C: negative usage figures beside
# the expected text completed the demo.
usage = resp.get("usage")
# Wave 143 batch C (proof.sh twin): the usage
# object and text blocks are converter-built too.
assert not isinstance(usage, dict) or set(usage) <= {
    "input_tokens", "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens", "cache_creation",
    "server_tool_use", "service_tier",
    "inference_geo", "cost", "cost_micros"}, resp
assert all(not isinstance(b, dict)
           or b.get("type") != "text"
           or set(b) <= {"type", "text", "citations"}
           for b in resp.get("content", [])), resp
# Wave 144 batch C (proof.sh twin): invented
# credits on the converter-built tool_use block,
# stop_reason tool_use beside no tool_use block,
# and stop_sequence beside no stated sequence
# completed the demo.
assert all(not isinstance(b, dict)
           or b.get("type") != "tool_use"
           or set(b) <= {"type", "id", "name", "input"}
           for b in resp.get("content", [])), resp
assert stop is None or stop.strip().lower() != "tool_use" \
    or any(isinstance(b, dict)
           and b.get("type") == "tool_use"
           for b in resp.get("content", [])), resp
# Wave 166 batch C (proof.sh twin): the converse -
# end_turn beside a tool_use block completed the
# demo; server_tool_use beside end_turn is honest.
assert stop is None or stop.strip().lower() == "tool_use" \
    or not any(isinstance(b, dict)
               and b.get("type") == "tool_use"
               for b in resp.get("content", [])), resp
assert stop is None or stop.strip().lower() != "stop_sequence" \
    or resp.get("stop_sequence"), resp
assert not isinstance(usage, dict) \
    or usage.get("cost_details") is None, resp
assert usage is None or (isinstance(usage, dict) and all(
    usage.get(k) is None
    or (type(usage.get(k)) is int and usage.get(k) >= 0)
    for k in ("input_tokens", "output_tokens",
              "cache_read_input_tokens",
              "cache_creation_input_tokens",
              "cost_micros"))), resp
assert usage is None or usage.get("service_tier") in (
    None, "standard", "priority"), resp
if isinstance(usage, dict):
    for key in ("input_tokens", "output_tokens"):
        assert usage.get(key) is None or usage[key] > 0, resp
    # Wave 138 batch C: output past the 64 cap this
    # beat requested (proof.sh twin).
    assert usage.get("input_tokens") is None \
        or usage["input_tokens"] <= 1000000, resp
    assert usage.get("output_tokens") is None \
        or usage["output_tokens"] <= 64, resp
    for key in ("cache_read_input_tokens",
                "cache_creation_input_tokens"):
        assert usage.get(key) is None \
            or usage[key] <= 1000000, resp
    assert usage.get("cost_micros") is None \
        or usage["cost_micros"] <= 1000000000000, resp
# Wave 133 batch C: a cache_creation breakdown
# contradicting its total, a stated stop_sequence
# beside a non-stop_sequence ending, and usage.cost
# contradicting cost_micros beside the expected
# text completed the demo (the proof.sh twin).
if isinstance(usage, dict):
    creation = usage.get("cache_creation")
    assert not (isinstance(creation, dict)
                and type(usage.get("cache_creation_input_tokens")) is int
                and type(creation.get("ephemeral_5m_input_tokens")) is int
                and type(creation.get("ephemeral_1h_input_tokens")) is int
                and creation["ephemeral_5m_input_tokens"]
                + creation["ephemeral_1h_input_tokens"]
                != usage["cache_creation_input_tokens"]), resp
    assert not (type(usage.get("cost_micros")) is int
                and type(usage.get("cost")) in (int, float)
                and abs(usage["cost"] * 1000000
                        - usage["cost_micros"]) > 1), resp
    # Wave 145 batch C (proof.sh twin): a positive
    # cache_creation breakdown beside no stated
    # total, server_tool_use counts beside no
    # server block, and a numeric inference_geo
    # completed the demo.
    if isinstance(creation, dict):
        assert set(creation) <= {
            "ephemeral_5m_input_tokens",
            "ephemeral_1h_input_tokens"}, resp
        _leaves = [creation.get(k) for k in (
            "ephemeral_5m_input_tokens",
            "ephemeral_1h_input_tokens")]
        _total = usage.get("cache_creation_input_tokens")
        assert not any(type(v) is int and v > 0
                       for v in _leaves) or (
            type(_total) is int and sum(
                v for v in _leaves if type(v) is int)
            <= _total), resp
    _geo = usage.get("inference_geo")
    assert _geo is None or (
        isinstance(_geo, str) and _geo.strip()), resp
    _server_use = usage.get("server_tool_use")
    if _server_use is not None:
        assert isinstance(_server_use, dict) and all(
            type(v) is int and v >= 0
            for v in _server_use.values()), resp
        assert not any(v > 0 for v in _server_use.values()) \
            or any(isinstance(b, dict) and b.get("type") in (
                "server_tool_use", "web_search_tool_result",
                "web_fetch_tool_result",
                "code_execution_tool_result",
                "bash_code_execution_tool_result",
                "text_editor_code_execution_tool_result",
                "tool_search_tool_result")
                for b in resp.get("content", [])), resp
assert not resp.get("stop_sequence") \
    or resp.get("stop_reason") == "stop_sequence", resp
# Wave 161 batch C: the messages usage is the
# exact mock usage on this surface (input 12,
# output 9, priced-free cost 0, the chat twin);
# inflated input/output or a nonzero body cost
# beside the exact-zero cost header completed
# the demo.
assert isinstance(usage, dict), resp
# Wave 180 batch C (proof.sh twin): the output
# text (text plus thinking blocks) never met
# the stated output figure, so 100000
# characters beside the exact mock usage
# (9 output tokens) completed the demo; a
# generous 1024 characters per stated token
# bounds it.
_chars = sum(
    len(_block[_key])
    for _block in resp.get("content", [])
    if isinstance(_block, dict)
    for _key in ("text", "thinking")
    if isinstance(_block.get(_key), str))
assert _chars <= 9 * 1024, resp
assert (usage.get("input_tokens"),
        usage.get("output_tokens")) == (12, 9), resp
assert type(usage.get("cost_micros")) is int \
    and usage["cost_micros"] == 0, resp
_msg_cost = usage.get("cost")
assert _msg_cost is None or (
    type(_msg_cost) in (int, float)
    and _msg_cost == 0), resp
assert "mock-backup" in text, text
'
assert_ctype application/json
assert_headers_clean messages
# Wave 133 batch C: the messages beat judged no
# provider/cache/cost header (the stream twin).
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected messages failover to mock-backup"
[ "$(header cache "$HDRS")" = "MISS" ] || fail "fallback messages answer must not be cached"
[ "$(header served-model "$HDRS")" = "mock-backup/demo-model" ] || fail "expected messages served-model mock-backup/demo-model"
assert_failovers 1
assert_cost_zero

beat "10. Round-robin combo \"demo-round-robin\": backup and peer alternate per success (sticky_limit = 1)"
# Distinct message per request: an identical repeat could answer from
# the prompt cache, and cache hits never consume the sticky batch --
# rotation is counted on served successes only, so vary the prompt.
EXPECTED="mock-backup mock-peer mock-backup mock-peer"
SEEN=""
for i in 1 2 3 4; do
    BODY="$(completion_msg demo-round-robin "$HDRS" "Say hello, round-robin request $i")"
    echo "  request $i: provider: $(header provider "$HDRS")   combo-strategy: $(header combo-strategy "$HDRS")   cache: $(header cache "$HDRS")"
    [ "$(header combo-strategy "$HDRS")" = "round_robin" ] || fail "round-robin combo must state x-vibe-router-combo-strategy: round_robin"
    [ "$(header cache "$HDRS")" = "MISS" ] || fail "distinct prompts must not cache-hit during the rotation beat"
    assert_failovers 0
    assert_content "$BODY" "$(header provider "$HDRS")" demo-round-robin
    assert_exact_mock_usage "$BODY" # exact mock usage
    assert_ctype application/json
    assert_headers_clean chat
    assert_cost_zero
    SEEN="$SEEN $(header provider "$HDRS")"
done
[ "$SEEN" = " $EXPECTED" ] || fail "expected rotation $EXPECTED, saw:$SEEN"
echo "  Rotation is the stated strategy, not failover: both members are"
echo "  healthy, each success advances the cursor (sticky_limit = 1)."

beat "11. Side endpoint: POST /v1/embeddings via the same combo (stated capability, priced usage)"
python3 -c 'import time; print(time.time())' > "$DEMO_BEAT_START_FILE"
curl -fsS -m 30 -D "$HDRS" "$BASE/v1/embeddings" \
    -H 'Content-Type: application/json' \
    -d '{"model":"demo","input":"hello"}' \
    | python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
resp = json.load(sys.stdin, object_pairs_hook=strict_object)
# Wave 123 batch C: an error envelope beside the
# embedding, with usage.cost_micros false, passed
# the priced-zero assert (Python False == 0).
assert not resp.get("error"), resp
# Wave 144 batch C: invented credits/billing
# fields on the embeddings body, its usage, or
# its entry completed the demo beside the exact
# embedding; the beat states one closed shape.
known_embedding_keys = {"object", "data", "model", "usage"}
assert set(resp) <= known_embedding_keys, resp
# Wave 131 batch C: object "banana", a numeric
# model, negative usage figures beside the priced
# zero, and a negative entry index completed the
# demo (the second-entry twin).
assert resp.get("object") in (None, "list"), resp
assert resp.get("model") in (None, "demo"), resp
# Wave 162 batch C (proof.sh twin): the identity
# stated null (object / model / entry object /
# entry index beside the exact embedding)
# completed the demo.
for _key in ("object", "model", "data", "usage"):
    assert _key not in resp or resp[_key] is not None, resp
assert resp.get("model") is None or (
    isinstance(resp.get("model"), str)
    and resp.get("model").strip(
        " \t\r\n\u00ad\u200b\u200c\u200d\ufeff")), resp
usage = resp.get("usage")
assert not isinstance(usage, dict) \
    or usage.get("cost_details") is None, resp
assert not isinstance(usage, dict) or set(usage) <= {
    "prompt_tokens", "total_tokens", "cost",
    "cost_micros"}, resp
assert usage is None or (isinstance(usage, dict) and all(
    usage.get(k) is None
    or (type(usage.get(k)) is int and usage.get(k) >= 0)
    for k in ("prompt_tokens", "total_tokens"))), resp
assert resp["data"][0]["embedding"] == [0.1, 0.2, 0.3], resp
# Wave 130 batch C: only data[0] was judged, so a
# second entry stating error / a non-numeric
# embedding beside the exact first completed the
# demo (the second-choice twin); every stated
# entry must be a clean numeric embedding.
assert isinstance(resp["data"], list) and resp["data"], resp
# Wave 133 batch C: a second clean embedding entry
# beside the exact first completed the demo; one
# input states one entry, index 0.
assert len(resp["data"]) == 1, resp
assert resp["data"][0].get("index") in (None, 0), resp
for entry in resp["data"]:
    assert isinstance(entry, dict) and not entry.get("error"), resp
    assert set(entry) <= {"object", "embedding", "index"}, resp
    assert entry.get("object") in (None, "embedding"), resp
    for _key in ("object", "index", "embedding"):
        assert _key not in entry or entry[_key] is not None, resp
    assert entry.get("index") is None or (
        type(entry.get("index")) is int and entry.get("index") >= 0), resp
    embedding = entry.get("embedding")
    assert isinstance(embedding, list) and embedding and all(
        type(x) in (int, float) and x == x
        and abs(x) != float("inf") for x in embedding), resp
# The mock model states a zero price, so the recorded cost is a
# priced true 0 injected into usage — not unknown/unpriced.
# Type-exact: a bool is not a priced zero.
# Wave 132 batch C: a usage total that is not the
# prompt total and a duplicated entry index beside
# the exact embedding completed the demo.
assert resp["usage"].get("prompt_tokens") is None \
    or resp["usage"]["prompt_tokens"] > 0, resp
assert resp["usage"].get("prompt_tokens") is None \
    or resp["usage"]["prompt_tokens"] <= 1000000, resp
assert resp["usage"].get("total_tokens") is None \
    or resp["usage"]["total_tokens"] <= 1000000, resp
assert not (type(resp["usage"].get("prompt_tokens")) is int
            and type(resp["usage"].get("total_tokens")) is int
            and resp["usage"]["total_tokens"]
            != resp["usage"]["prompt_tokens"]), resp
entry_indexes = [e.get("index") for e in resp["data"]
                 if isinstance(e, dict) and e.get("index") is not None]
assert len(set(entry_indexes)) == len(entry_indexes), resp
assert type(resp["usage"]["cost_micros"]) is int, resp
assert resp["usage"]["cost_micros"] == 0, resp
# Wave 161 batch C: the mock embedding usage is
# exact (prompt 3, total 3); a stated 999/999
# beside the exact embedding and priced zero
# completed the demo.
assert (resp["usage"].get("prompt_tokens"),
        resp["usage"].get("total_tokens")) == (3, 3), resp
_cost = resp["usage"].get("cost")
assert _cost is None or (
    type(_cost) in (int, float) and 0 <= _cost < float("inf")
    and abs(_cost * 1000000
            - resp["usage"]["cost_micros"]) <= 1), resp
print("  embedding:", resp["data"][0]["embedding"], " usage.cost_micros:", resp["usage"]["cost_micros"])
'
echo "  provider: $(header provider "$HDRS")   cost-micros: $(header cost-micros "$HDRS")"
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected embeddings failover to mock-backup"
[ "$(header cache "$HDRS")" = "MISS" ] || fail "fallback embeddings answer must not be cached"
[ "$(header served-model "$HDRS")" = "mock-backup/demo-model" ] || fail "expected embeddings served-model mock-backup/demo-model"
assert_failovers 1
assert_ctype application/json
assert_headers_clean chat
assert_cost_zero

beat "12. Dashboard"
# Wave 123 batch C: <title>Error</title> beside the
# words "Vibe Router is broken" passed the old
# substring grep; the dashboard's own title is exact.
# Wave 131 batch C: any page stating the title
# (and nothing of the dashboard) passed; the
# dashboard's own shell markers must ride too.
DASHBOARD="$(curl -fsS -m 30 -D "$HDRS" "$BASE/")" || fail "dashboard did not serve"
assert_ctype text/html
assert_headers_clean dashboard
printf '%s' "$DASHBOARD" | grep -F "<title>Vibe Router</title>" >/dev/null || fail "dashboard did not serve"
printf '%s' "$DASHBOARD" | grep -F 'href="app.css"' >/dev/null || fail "dashboard shell did not serve"
printf '%s' "$DASHBOARD" | grep -F 'data-page="status"' >/dev/null || fail "dashboard shell did not serve"
# Wave 133 batch C: a page stating the title, the
# stylesheet link, and one tab marker passed; the
# dashboard shell also states its script and the
# remaining page tabs.
printf '%s' "$DASHBOARD" | grep -F 'src="app.js"' >/dev/null || fail "dashboard shell did not serve"
printf '%s' "$DASHBOARD" | grep -F 'data-page="usage"' >/dev/null || fail "dashboard shell did not serve"
printf '%s' "$DASHBOARD" | grep -F 'data-page="providers"' >/dev/null || fail "dashboard shell did not serve"
# Wave 134 batch C: a page stating only the three
# tabs above passed; the shell states every page tab.
for _page in aliases assignment combos connect costs free-tiers proxies; do
    printf '%s' "$DASHBOARD" | grep -F "data-page=\"$_page\"" >/dev/null || fail "dashboard shell did not serve"
done
echo "  Dashboard is live at $BASE/ (status, providers, combos, usage)."
echo "  Counters now show this run: failovers served by mock-backup,"
echo "  one cache hit, zero spend (mock models are declared free)."

beat "Demo complete: failover, cache honesty, streaming, Anthropic surface, round-robin, embeddings"
if [ "${DEMO_KEEP_RUNNING:-}" = "1" ]; then
    echo "DEMO_KEEP_RUNNING=1: leaving the demo up at $BASE/ — Ctrl+C to stop and clean up."
    wait "$ROUTER_PID"
fi
