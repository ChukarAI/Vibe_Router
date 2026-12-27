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
"$BIN" serve -c "$CONFIG" --port "$PORT" &
ROUTER_PID=$!
for _ in $(seq 1 50); do
    if router_ready; then break; fi
    kill -0 "$ROUTER_PID" 2>/dev/null || fail "router exited during startup (port $PORT busy?)"
    sleep 0.2
done
router_ready || fail "router did not come up as the demo instance on $BASE (demo combo missing from /v1/models)"

beat "4. Models: the demo combo is addressable next to both providers"
curl -fsS -m 30 "$BASE/v1/models" | python3 -c '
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
for m in resp["data"]:
    assert isinstance(m, dict), resp
    assert m.get("object") in (None, "model"), resp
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
'

completion() { # $1 = model, $2 = header dump file
    curl -fsS -m 30 -D "$2" "$BASE/v1/chat/completions" \
        -H 'Content-Type: application/json' \
        -d "{\"model\":\"$1\",\"messages\":[{\"role\":\"user\",\"content\":\"Say hello\"}]}"
}
completion_msg() { # $1 = model, $2 = header dump file, $3 = message text
    curl -fsS -m 30 -D "$2" "$BASE/v1/chat/completions" \
        -H 'Content-Type: application/json' \
        -d "{\"model\":\"$1\",\"messages\":[{\"role\":\"user\",\"content\":\"$3\"}]}"
}
header() { grep -i "^x-vibe-router-$1:" "$2" | tr -d '\r' | awk '{print $2}'; }
content_of() {
    python3 -c '
import json, sys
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
# Wave 131 batch C: numeric id/model, created -1,
# a usage total that is not prompt+completion,
# and negative usage cost beside the exact
# expected content completed the demo.
for key in ("id", "model", "system_fingerprint"):
    assert resp.get(key) is None or isinstance(resp.get(key), str), resp
assert resp.get("created") is None or (
    type(resp.get("created")) is int and resp.get("created") >= 0), resp
usage = resp.get("usage")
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
choice = resp["choices"][0]
assert not choice.get("error"), resp
assert choice.get("index") is None or (
    type(choice.get("index")) is int and choice.get("index") >= 0), resp
finish = choice.get("finish_reason")
# Wave 128 batch C: an invented finish label
# ("banana") beside the exact content completed
# the demo; only clean terminal labels count.
assert isinstance(finish, str) and finish.strip().lower() in (
    "stop", "tool_calls", "function_call"), resp
message = choice["message"]
# Wave 125 batch C: a user-role echo beside the
# exact expected content completed the demo.
assert message.get("role") == "assistant", resp
assert not message.get("refusal"), resp
assert message.get("tool_calls") is None \
    or isinstance(message.get("tool_calls"), list), resp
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
            "stop", "tool_calls", "function_call"), resp
    other_message = other.get("message")
    assert isinstance(other_message, dict) \
        and other_message.get("role") == "assistant" \
        and (other_message.get("content") is None
             or isinstance(other_message.get("content"), str)) \
        and not other_message.get("refusal"), resp
content = message["content"]
assert isinstance(content, str), content
print(content)'
}
# The beats below printed the content without
# asserting it (wave 122 batch C): empty content
# with correct provider/cache headers completed
# the demo claiming failover and cache honesty.
# Every completion beat now judges the text the
# mock that served it actually states.
assert_content() { # $1 = body, $2 = expected substring
    _content="$(printf '%s' "$1" | content_of)" || fail "completion content is not a clean string completion (error/terminal verdict or non-string content)"
    case "$_content" in
        *"$2"*) ;;
        *) fail "expected completion content containing '$2', got '$_content'" ;;
    esac
}

HDRS="$(mktemp)"

beat "5. Completion via combo \"demo\": primary 503s, backup answers (failover)"
BODY="$(completion demo "$HDRS")"
echo "  provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")   cost-micros: $(header cost-micros "$HDRS")"
echo "  content:  $(printf '%s' "$BODY" | content_of)"
assert_content "$BODY" "mock-backup"
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected failover to mock-backup"

beat "6. Same combo request again: still MISS, by design"
BODY="$(completion demo "$HDRS")"
echo "  provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")"
assert_content "$BODY" "mock-backup"
echo "  A fallback-served answer is never cached under the combo name,"
echo "  so the primary is never replayed past once it recovers (it is"
echo "  retried after its failure cooldown, not masked by a stale hit)."
[ "$(header cache "$HDRS")" = "MISS" ] || fail "fallback answer must not be cached"

beat "7. Direct provider model twice: MISS, then cache HIT"
BODY="$(completion mock-backup/demo-model "$HDRS")"
echo "  first:  provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")"
assert_content "$BODY" "mock-backup"
[ "$(header cache "$HDRS")" = "MISS" ] || fail "first direct request should MISS"
BODY="$(completion mock-backup/demo-model "$HDRS")"
echo "  second: provider: $(header provider "$HDRS")   cache: $(header cache "$HDRS")   cost-micros: $(header cost-micros "$HDRS")"
echo "  content:  $(printf '%s' "$BODY" | content_of)"
assert_content "$BODY" "mock-backup"
[ "$(header cache "$HDRS")" = "HIT" ] || fail "repeat direct request should HIT the cache"

beat "8. Streaming via combo \"demo\": full text, first word included"
curl -fsS -m 30 -N "$BASE/v1/chat/completions" \
    -H 'Content-Type: application/json' \
    -d '{"model":"demo","stream":true,"messages":[{"role":"user","content":"Say hello"}]}' \
    | python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
parts, done, finished = [], False, False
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
    assert frame.get("object") in (None, "chat.completion.chunk"), frame
    for key in ("id", "model"):
        assert frame.get(key) is None or isinstance(frame.get(key), str), frame
    assert frame.get("created") is None or (
        type(frame.get("created")) is int and frame.get("created") >= 0), frame
    usage = frame.get("usage")
    if usage is not None:
        assert isinstance(usage, dict), frame
        for key in ("prompt_tokens", "completion_tokens",
                    "total_tokens", "cost_micros"):
            value = usage.get(key)
            assert value is None or (
                type(value) is int and value >= 0), frame
        sides = [usage.get(k) for k in
                 ("prompt_tokens", "completion_tokens", "total_tokens")]
        assert not (all(type(v) is int for v in sides)
                    and sides[2] != sides[0] + sides[1]), frame
    choices = frame.get("choices", [])
    assert isinstance(choices, list), frame
    for choice in choices:
        assert isinstance(choice, dict), frame
        assert not choice.get("error"), frame
        assert choice.get("index") is None or (
            type(choice.get("index")) is int
            and choice.get("index") >= 0), frame
        finish = choice.get("finish_reason")
        assert finish is None or (
            isinstance(finish, str) and finish.strip().lower() in (
                "stop", "tool_calls", "function_call")), frame
        delta = choice.get("delta", {})
        assert isinstance(delta, dict), frame
        assert delta.get("role") in (None, "assistant"), frame
        assert not delta.get("error") and not delta.get("refusal"), frame
        assert delta.get("tool_calls") is None \
            or isinstance(delta.get("tool_calls"), list), frame
        # A stated content of 0 read as "" through
        # `or ""` and completed the demo.
        assert delta.get("content") is None \
            or isinstance(delta.get("content"), str), frame
        content = delta.get("content") or ""
        assert isinstance(content, str), frame
        assert not finished or not content, frame
        parts.append(content)
        if finish is not None:
            assert not finished, frame
            finished = True
text = "".join(parts)
print("  streamed: " + text)
assert done, "stream never sent [DONE]"
assert text == "Hello from the mock-backup upstream, routed by Vibe Router.", text
'

beat "9. Anthropic surface: POST /v1/messages with the same combo"
curl -fsS -m 30 "$BASE/v1/messages" \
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
# Wave 131 batch C: numeric id/model/stop_sequence
# and a numeric text block beside the expected
# text completed the demo (proof.sh twin).
for key in ("id", "model", "stop_sequence"):
    assert resp.get(key) is None or isinstance(resp.get(key), str), resp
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
        "end_turn", "stop_sequence", "tool_use")), resp
assert all(isinstance(b, dict) and b.get("type") not in ("error", "refusal")
           and not b.get("error")
           and (b.get("type") != "text"
                or isinstance(b.get("text"), str))
           for b in resp.get("content", [])), resp
# Wave 130 batch C: negative usage figures beside
# the expected text completed the demo.
usage = resp.get("usage")
assert usage is None or (isinstance(usage, dict) and all(
    usage.get(k) is None
    or (type(usage.get(k)) is int and usage.get(k) >= 0)
    for k in ("input_tokens", "output_tokens",
              "cache_read_input_tokens",
              "cache_creation_input_tokens",
              "cost_micros"))), resp
assert "mock-backup" in text, text
'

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
    assert_content "$BODY" "$(header provider "$HDRS")"
    SEEN="$SEEN $(header provider "$HDRS")"
done
[ "$SEEN" = " $EXPECTED" ] || fail "expected rotation $EXPECTED, saw:$SEEN"
echo "  Rotation is the stated strategy, not failover: both members are"
echo "  healthy, each success advances the cursor (sticky_limit = 1)."

beat "11. Side endpoint: POST /v1/embeddings via the same combo (stated capability, priced usage)"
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
# Wave 131 batch C: object "banana", a numeric
# model, negative usage figures beside the priced
# zero, and a negative entry index completed the
# demo (the second-entry twin).
assert resp.get("object") in (None, "list"), resp
assert resp.get("model") is None or isinstance(resp.get("model"), str), resp
usage = resp.get("usage")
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
for entry in resp["data"]:
    assert isinstance(entry, dict) and not entry.get("error"), resp
    assert entry.get("object") in (None, "embedding"), resp
    assert entry.get("index") is None or (
        type(entry.get("index")) is int and entry.get("index") >= 0), resp
    embedding = entry.get("embedding")
    assert isinstance(embedding, list) and embedding and all(
        type(x) in (int, float) and x == x
        and abs(x) != float("inf") for x in embedding), resp
# The mock model states a zero price, so the recorded cost is a
# priced true 0 injected into usage — not unknown/unpriced.
# Type-exact: a bool is not a priced zero.
assert type(resp["usage"]["cost_micros"]) is int, resp
assert resp["usage"]["cost_micros"] == 0, resp
print("  embedding:", resp["data"][0]["embedding"], " usage.cost_micros:", resp["usage"]["cost_micros"])
'
echo "  provider: $(header provider "$HDRS")   cost-micros: $(header cost-micros "$HDRS")"
[ "$(header provider "$HDRS")" = "mock-backup" ] || fail "expected embeddings failover to mock-backup"

beat "12. Dashboard"
# Wave 123 batch C: <title>Error</title> beside the
# words "Vibe Router is broken" passed the old
# substring grep; the dashboard's own title is exact.
# Wave 131 batch C: any page stating the title
# (and nothing of the dashboard) passed; the
# dashboard's own shell markers must ride too.
DASHBOARD="$(curl -fsS -m 30 "$BASE/")" || fail "dashboard did not serve"
printf '%s' "$DASHBOARD" | grep -F "<title>Vibe Router</title>" >/dev/null || fail "dashboard did not serve"
printf '%s' "$DASHBOARD" | grep -F 'href="app.css"' >/dev/null || fail "dashboard shell did not serve"
printf '%s' "$DASHBOARD" | grep -F 'data-page="status"' >/dev/null || fail "dashboard shell did not serve"
echo "  Dashboard is live at $BASE/ (status, providers, combos, usage)."
echo "  Counters now show this run: failovers served by mock-backup,"
echo "  one cache hit, zero spend (mock models are declared free)."

beat "Demo complete: failover, cache honesty, streaming, Anthropic surface, round-robin, embeddings"
if [ "${DEMO_KEEP_RUNNING:-}" = "1" ]; then
    echo "DEMO_KEEP_RUNNING=1: leaving the demo up at $BASE/ — Ctrl+C to stop and clean up."
    wait "$ROUTER_PID"
fi
