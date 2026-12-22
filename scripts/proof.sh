#!/usr/bin/env bash
# Vibe Router full-path proof run.
#
# One bounded, scripted pass over everything the launch proof needs,
# ready to execute the moment real provider keys land:
#   health probes -> assignment (roles + readiness) -> catalog
#   counts (models / stated tier / stated latency) -> one real
#   completion -> /v1/responses -> /v1/messages -> streaming first
#   content -> usage row recorded for the completion's request-id.
#
# Usage:
#   scripts/proof.sh [model]
#   VIBE_ROUTER_URL=http://127.0.0.1:20150 scripts/proof.sh demo
#
# Environment:
#   VIBE_ROUTER_URL      base URL of the running router
#                        (default http://127.0.0.1:20128)
#   VIBE_ROUTER_API_KEY  client key if the router requires one.
#                        Read from the environment only, sent as a
#                        header, never printed.
#   VIBE_ROUTER_ADMIN_KEY  admin key for the usage-row check;
#                        falls back to VIBE_ROUTER_API_KEY. If the
#                        usage API is unreachable the step SKIPs
#                        honestly instead of failing the proof.
#   PROOF_MODEL          model/combo to prove (default daily-free;
#                        a positional argument wins)
#   PROOF_TIMEOUT        per-request timeout seconds (default 120)
#
# Exit code: 0 when every non-skipped step passes, 1 otherwise.
# A step that cannot run (no admin access) is SKIP, never PASS.
# Upstream quota/auth failures are reported as FAIL with the
# router's own error code, so "router broken" and "upstream
# exhausted" stay distinguishable in the output.
#
# Bounded by design: exactly one completion, one responses call,
# one messages call, one stream. Never loops, never retries.
set -u

BASE="${VIBE_ROUTER_URL:-http://127.0.0.1:20128}"
BASE="${BASE%/}"
MODEL="${1:-${PROOF_MODEL:-daily-free}}"
TIMEOUT="${PROOF_TIMEOUT:-120}"

for tool in curl python3; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "FAIL setup: $tool not on PATH" >&2
    exit 1
  }
done

PASS=0; FAIL=0; SKIP=0
pass() { PASS=$((PASS+1)); echo "PASS $1"; }
fail() { FAIL=$((FAIL+1)); echo "FAIL $1"; }
skip() { SKIP=$((SKIP+1)); echo "SKIP $1"; }

AUTH=()
if [ -n "${VIBE_ROUTER_API_KEY:-}" ]; then
  AUTH=(-H "Authorization: Bearer ${VIBE_ROUTER_API_KEY}")
fi
ADMIN_KEY="${VIBE_ROUTER_ADMIN_KEY:-${VIBE_ROUTER_API_KEY:-}}"

# req METHOD PATH [JSON_BODY] -> body on stdout, status in $STATUS,
# response headers in $HDRS (temp file). One attempt, bounded.
HDRS="$(mktemp)"
STATUS_FILE="$(mktemp)"
trap 'rm -f "$HDRS" "$STATUS_FILE"' EXIT
STATUS=""
req() {
  local method="$1" path="$2" body="${3:-}"
  local args=(-sS -m "$TIMEOUT" -X "$method" -D "$HDRS" -w $'\n%{http_code}'
    ${AUTH[@]+"${AUTH[@]}"} -H 'Content-Type: application/json')
  [ -n "$body" ] && args+=(-d "$body")
  local out
  out="$(curl "${args[@]}" "$BASE$path" 2>/dev/null)" || out=$'\n000'
  # Runs in a command-substitution subshell: the status must
  # travel back through a file, not a variable.
  printf '%s' "${out##*$'\n'}" > "$STATUS_FILE"
  printf '%s' "${out%$'\n'*}"
}

json_get() { # stdin JSON, python expression over d
  python3 -c "import sys,json
try: d=json.load(sys.stdin)
except Exception: sys.exit(3)
print($1)" 2>/dev/null
}

echo "== Vibe Router proof: $BASE model=$MODEL =="

# 1. Health probes (unauthenticated by design).
BODY="$(req GET /health/live)"; STATUS="$(cat "$STATUS_FILE")"
[ "$STATUS" = 200 ] && pass "health/live 200" || fail "health/live status=$STATUS"
BODY="$(req GET /health/ready)"; STATUS="$(cat "$STATUS_FILE")"
[ "$STATUS" = 200 ] && pass "health/ready 200" || fail "health/ready status=$STATUS body=$BODY"

# 2. Assignment: every role named and ready, readiness basis stated.
BODY="$(req GET /v1/assignment)"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" != 200 ]; then
  fail "assignment status=$STATUS"
else
  SUMMARY="$(printf '%s' "$BODY" | json_get "','.join(f\"{r}={v.get('model')}[{v.get('status')}/{v.get('readiness',{}).get('basis')}]\" for r,v in sorted(d.get('roles',{}).items()))")"
  READY="$(printf '%s' "$BODY" | json_get "all(v.get('model') and v.get('status')=='ready' for v in d.get('roles',{}).values()) and bool(d.get('roles'))")"
  echo "     $SUMMARY"
  [ "$READY" = True ] && pass "assignment all roles ready" || fail "assignment roles not all ready"
fi

# 3. Catalog counts: models, stated tier, stated latency.
BODY="$(req GET /v1/models)"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" != 200 ]; then
  fail "models status=$STATUS"
else
  COUNTS="$(printf '%s' "$BODY" | json_get "f\"{len(d.get('data',[]))} models, tier {sum(1 for m in d.get('data',[]) if m.get('tier'))}, latency {sum(1 for m in d.get('data',[]) if m.get('latency_p50_ms'))}\"")"
  echo "     $COUNTS"
  N="$(printf '%s' "$BODY" | json_get "len(d.get('data',[]))")"
  [ "${N:-0}" -gt 0 ] 2>/dev/null && pass "catalog non-empty" || fail "catalog empty"
fi

# 4. One real completion. max_tokens is generous on purpose: a
# reasoning model can spend a tiny cap thinking and return empty
# content with finish_reason=length, which proves nothing.
REQ_ID=""
BODY="$(req POST /v1/chat/completions "{\"model\":\"$MODEL\",\"messages\":[{\"role\":\"user\",\"content\":\"Reply with exactly: OK\"}],\"max_tokens\":512}")"; STATUS="$(cat "$STATUS_FILE")"
REQ_ID="$(grep -i '^x-vibe-request-id:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
if [ "$STATUS" = 200 ]; then
  CONTENT="$(printf '%s' "$BODY" | json_get "(d.get('choices') or [{}])[0].get('message',{}).get('content') or ''")"
  SERVED="$(grep -i '^x-vibe-router-provider:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  echo "     served_by=${SERVED:-?} request_id=${REQ_ID:-?} content=$(printf '%s' "$CONTENT" | head -c 60)"
  [ -n "$CONTENT" ] && pass "completion 200 with content" || fail "completion 200 but empty content"
else
  CODE="$(printf '%s' "$BODY" | json_get "d.get('error',{}).get('code') or d.get('error',{}).get('type') or '?'")"
  fail "completion status=$STATUS code=${CODE:-?} (upstream quota/auth is not a router pass)"
fi

# 5. Responses surface (Codex path).
BODY="$(req POST /v1/responses "{\"model\":\"$MODEL\",\"input\":\"Reply with exactly: OK\",\"max_output_tokens\":512}")"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" = 200 ]; then
  TEXT="$(printf '%s' "$BODY" | json_get "d.get('output_text') or ''.join(c.get('text','') for o in d.get('output',[]) for c in o.get('content',[]) if isinstance(c,dict))")"
  [ -n "$TEXT" ] && pass "responses 200 with text" || fail "responses 200 but empty text"
else
  CODE="$(printf '%s' "$BODY" | json_get "d.get('error',{}).get('code') or d.get('error',{}).get('type') or '?'")"
  fail "responses status=$STATUS code=${CODE:-?}"
fi

# 6. Anthropic surface (Claude Code path).
BODY="$(req POST /v1/messages "{\"model\":\"$MODEL\",\"max_tokens\":512,\"messages\":[{\"role\":\"user\",\"content\":\"Reply with exactly: OK\"}]}")"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" = 200 ]; then
  TEXT="$(printf '%s' "$BODY" | json_get "''.join(b.get('text','') for b in d.get('content',[]) if isinstance(b,dict))")"
  [ -n "$TEXT" ] && pass "messages 200 with text" || fail "messages 200 but empty text"
else
  CODE="$(printf '%s' "$BODY" | json_get "d.get('error',{}).get('type') or '?'")"
  fail "messages status=$STATUS type=${CODE:-?}"
fi

# 7. Streaming: first content chunk arrives, stream terminates.
STREAM_OUT="$(curl -sS -m "$TIMEOUT" -N ${AUTH[@]+"${AUTH[@]}"} -H 'Content-Type: application/json' \
  -d "{\"model\":\"$MODEL\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"Reply with exactly: OK\"}],\"max_tokens\":512}" \
  "$BASE/v1/chat/completions" 2>/dev/null | head -c 65536)"
if printf '%s' "$STREAM_OUT" | grep -q '"content":"[^"]'; then
  pass "stream delivered content"
elif printf '%s' "$STREAM_OUT" | grep -q 'data:'; then
  fail "stream delivered frames but no content"
else
  fail "stream delivered nothing usable"
fi

# 8. Usage row recorded for the completion request-id.
if [ -z "$REQ_ID" ]; then
  skip "usage row (no request-id captured)"
else
  ADMIN_AUTH=()
  [ -n "$ADMIN_KEY" ] && ADMIN_AUTH=(-H "Authorization: Bearer $ADMIN_KEY")
  UOUT="$(curl -sS -m 10 ${ADMIN_AUTH[@]+"${ADMIN_AUTH[@]}"} -w $'\n%{http_code}' \
    "$BASE/api/usage/recent?request_id=$REQ_ID" 2>/dev/null)" || UOUT=$'\n000'
  USTATUS="${UOUT##*$'\n'}"
  UBODY="${UOUT%$'\n'*}"
  if [ "$USTATUS" = 200 ] && printf '%s' "$UBODY" | grep -q "$REQ_ID"; then
    pass "usage row recorded for $REQ_ID"
  elif [ "$USTATUS" = 401 ] || [ "$USTATUS" = 403 ] || [ "$USTATUS" = 000 ]; then
    skip "usage row (admin API status=$USTATUS; set VIBE_ROUTER_ADMIN_KEY)"
  else
    fail "usage row lookup status=$USTATUS"
  fi
fi

echo "== proof: $PASS pass, $FAIL fail, $SKIP skip =="
[ "$FAIL" -eq 0 ]
