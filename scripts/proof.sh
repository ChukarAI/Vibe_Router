#!/usr/bin/env bash
# Vibe Router full-path proof run.
#
# One bounded, scripted pass over everything the launch proof needs,
# ready to execute the moment real provider keys land:
#   health probes -> assignment (roles + readiness) -> catalog
#   counts (models / stated tier / stated latency) -> one real
#   completion -> /v1/responses -> /v1/messages -> streaming
#   content + clean termination -> usage row recorded for the
#   completion's request-id.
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

# Argument contract first (wave 92 batch C): `--help`
# used to run the whole proof with the model literally
# named "--help", and extra arguments were silently
# ignored while real requests fired. Help prints usage
# and exits 0; anything beyond one model argument (or a
# flag-shaped one) is a usage error. Neither makes a
# request.
usage() {
  cat <<'EOF'
Usage: scripts/proof.sh [model]

Runs one bounded proof pass against a running Vibe Router
(health, assignment, catalog, one completion, Responses,
Anthropic messages, streaming, usage row).

Environment:
  VIBE_ROUTER_URL        base URL (default http://127.0.0.1:20128)
  VIBE_ROUTER_API_KEY    client key, if the router requires one
  VIBE_ROUTER_ADMIN_KEY  admin key for the usage-row check
  PROOF_MODEL            model/combo to prove (default daily-free;
                         a positional argument wins)
  PROOF_TIMEOUT          per-request timeout seconds (default 120)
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
  echo "FAIL setup: expected at most one argument (model), got $#" >&2
  usage >&2
  exit 2
fi
case "${1:-}" in
  -*)
    # Never echo a control-carrying value (wave 112
    # batch C): a newline in the option injected fake
    # PASS lines into the proof log.
    case "$1" in
      *[[:cntrl:]]*)
        echo "FAIL setup: unknown option (control-carrying value)" >&2
        ;;
      *)
        echo "FAIL setup: unknown option '$1'" >&2
        ;;
    esac
    usage >&2
    exit 2
    ;;
esac
# An explicitly empty model argument (wave 109 batch
# C) was silently replaced with the default model, so
# the proof ran against a model nobody named.
if [ "$#" -eq 1 ] && [ -z "$1" ]; then
  echo "FAIL setup: model argument is empty; name a model/combo or omit the argument" >&2
  usage >&2
  exit 2
fi

BASE="${VIBE_ROUTER_URL:-http://127.0.0.1:20128}"
# A query or fragment on the base URL mangles every
# request path (`$BASE/health` lands after the query and
# 404s as a different route; wave 94 batch C). Refuse it
# as a named setup error before the first request; the
# pasted value itself is never printed (it may carry a
# token).
case "$BASE" in
  *'?'*|*'#'*)
    echo "FAIL setup: VIBE_ROUTER_URL must not contain a query string or fragment; give the bare base URL" >&2
    exit 1
    ;;
esac
# A garbage base (no scheme, wrong scheme, embedded
# whitespace, bad port) reached curl verbatim and every
# step failed status=000 with no setup error naming the
# defect (wave 108 batch C, install.sh base parity).
# Refuse it by name before the first request; the pasted
# value is never printed (it may carry credentials).
case "$BASE" in
  *[[:space:]]*|*[[:cntrl:]]*)
    echo "FAIL setup: VIBE_ROUTER_URL must not contain whitespace; give the bare base URL (e.g. http://127.0.0.1:20128)" >&2
    exit 1
    ;;
  # URL schemes are case-insensitive (wave 109 batch
  # C): HTTP://127.0.0.1:20128 is a valid base curl
  # accepts, and refusing it as garbage named a defect
  # that does not exist.
  [Hh][Tt][Tt][Pp]://?*|[Hh][Tt][Tt][Pp][Ss]://?*) ;;
  *)
    echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
    exit 1
    ;;
esac
authority="${BASE#*://}"
authority="${authority%%/*}"
# Embedded credentials (wave 113 batch C): curl turns
# userinfo into an `Authorization: Basic` header, which
# the router refuses with a cryptic 400 at the assignment
# step (health passes unauthenticated first), and the
# credential rides curl's argv where `ps` shows it.
# Refuse by name at setup, like `env --endpoint`; the
# value is never printed. Keys come from
# VIBE_ROUTER_API_KEY, never the URL.
case "$authority" in
  *@*)
    echo "FAIL setup: VIBE_ROUTER_URL must not embed credentials (userinfo); remove them and set VIBE_ROUTER_API_KEY instead" >&2
    exit 1
    ;;
esac
authority="${authority##*@}"
host_part="$authority"
port_part=""
case "$authority" in
  \[*\]:*)
    host_part="${authority%:*}"
    port_part="${authority##*:}"
    ;;
  \[*\]) ;;
  *:*)
    host_part="${authority%:*}"
    port_part="${authority##*:}"
    case "$host_part" in
      *:*)
        echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
        exit 1
        ;;
    esac
    ;;
esac
case "$authority" in
  *:)
    echo "FAIL setup: VIBE_ROUTER_URL port is not a port number; expected e.g. http://127.0.0.1:20128" >&2
    exit 1
    ;;
esac
if [ -z "$host_part" ] || [ "$host_part" = "[]" ]; then
  echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
  exit 1
fi
if [ -n "$port_part" ]; then
  case "$port_part" in
    *[!0-9]*)
      echo "FAIL setup: VIBE_ROUTER_URL port is not a port number; expected e.g. http://127.0.0.1:20128" >&2
      exit 1
      ;;
  esac
  port_num="$port_part"
  while [ "${#port_num}" -gt 1 ]; do
    case "$port_num" in
      0*) port_num="${port_num#0}" ;;
      *) break ;;
    esac
  done
  if [ "${#port_num}" -gt 5 ] || [ "$port_num" -lt 1 ] || [ "$port_num" -gt 65535 ]; then
    echo "FAIL setup: VIBE_ROUTER_URL port is outside 1-65535; expected e.g. http://127.0.0.1:20128" >&2
    exit 1
  fi
fi
# A garbage host (`exa<mple`, `[::1]]`, `..`) passed
# the checks above, reached curl verbatim, and every
# step failed status=000 with no setup error naming
# the defect (wave 114 batch C, install.sh authority
# parity). Judge the host shape here; the pasted
# value is never printed. A trailing-dot host and
# underscore LAN names stay valid. Bracketed IPv6 is
# judged by the strict grammar the Docker entrypoint
# uses (wave 115 batch C): `[1:2:3]`, a nine-group
# literal, a doubled `::`, and a garbage IPv4 tail
# are setup errors, not status=000 on every step.
valid_ipv4() {
  local rest=$1 labels=0 more label
  while :; do
    more=0
    case "$rest" in
      *.*) label=${rest%%.*}; rest=${rest#*.}; more=1 ;;
      *) label=$rest; rest="" ;;
    esac
    labels=$((labels + 1))
    case "$label" in
      ''|0?*|*[!0-9]*) return 1 ;;
    esac
    [ "${#label}" -le 3 ] && [ "$label" -le 255 ] || return 1
    [ "$more" = 1 ] || break
  done
  [ "$labels" -eq 4 ]
}
valid_ipv6() {
  local double=0 after rest groups=0 more label
  case "$1" in
    ''|*[!0-9A-Fa-f:.]*|*:::*) return 1 ;;
  esac
  case "$1" in
    *::*)
      double=1
      after=${1#*::}
      case "$after" in
        *::*) return 1 ;;
      esac
      ;;
  esac
  case "$1" in
    :[!:]*) return 1 ;;
    *[!:]:) return 1 ;;
  esac
  rest=$1
  while :; do
    more=0
    case "$rest" in
      *:*) label=${rest%%:*}; rest=${rest#*:}; more=1 ;;
      *) label=$rest; rest="" ;;
    esac
    if [ -n "$label" ]; then
      case "$label" in
        *.*)
          [ "$more" = 0 ] || return 1
          valid_ipv4 "$label" || return 1
          groups=$((groups + 2))
          ;;
        *)
          [ "${#label}" -le 4 ] || return 1
          groups=$((groups + 1))
          ;;
      esac
    fi
    [ "$more" = 1 ] || break
  done
  if [ "$double" = 1 ]; then
    [ "$groups" -le 7 ]
  else
    [ "$groups" -eq 8 ]
  fi
}
# Wave 169 batch C (install.sh parity): a genuine
# IDN base host (münchen.example) was refused as
# not a valid base URL although curl/IDNA
# resolves it; only its punycode spelling ran.
# The host judge below shapes the host by its
# ASCII skeleton and this check keeps invalid
# UTF-8 a named setup error.
valid_utf8() {
  printf '%s' "$1" | LC_ALL=C awk '
    BEGIN { for (i = 128; i < 256; i++) B[sprintf("%c", i)] = i }
    {
      s = $0; n = length(s); i = 1
      while (i <= n) {
        c = substr(s, i, 1); b = (c in B) ? B[c] : 0
        if (b == 0) { i++; continue }
        if (b >= 194 && b <= 223) need = 1
        else if (b >= 224 && b <= 239) need = 2
        else if (b >= 240 && b <= 244) need = 3
        else exit 1
        if (i + need > n) exit 1
        for (j = 1; j <= need; j++) {
          d = substr(s, i + j, 1); db = (d in B) ? B[d] : 0
          if (db < 128 || db > 191) exit 1
        }
        db1 = B[substr(s, i + 1, 1)]
        if (b == 224 && db1 < 160) exit 1
        if (b == 237 && db1 > 159) exit 1
        if (b == 240 && db1 < 144) exit 1
        if (b == 244 && db1 > 143) exit 1
        i += need + 1
      }
    }'
}
# An all-numeric dotted host is judged as a URL IPv4
# spelling, mirroring the binary's --endpoint validation
# (wave 116 batch C, install.sh parity): `999.1.1.1`,
# `1.2.3.4.5`, `08.1.1.1`, `256.1`, and `4294967296`
# passed the host charset below, reached curl verbatim,
# and every step failed status=000. One to four labels;
# a leading zero spells octal (`0377.0.0.1` stays valid,
# `08` does not); labels before the last are at most 255
# and the last carries the remaining bytes (`127.1`,
# `255.16777215`, `1234` stay valid). One trailing root
# dot is judged after stripping it.
is_numeric_host_spelling() {
  local host=$1 rest label
  case "$host" in
    *.) host=${host%.} ;;
  esac
  [ -n "$host" ] || return 1
  rest=$host
  while :; do
    case "$rest" in
      *.*) label=${rest%%.*}; rest=${rest#*.} ;;
      *) label=$rest; rest="" ;;
    esac
    case "$label" in
      0[xX]*)
        case "${label#0?}" in
          ''|*[!0-9A-Fa-f]*) return 1 ;;
        esac
        ;;
      ''|*[!0-9]*) return 1 ;;
    esac
    [ -n "$rest" ] || break
  done
  return 0
}
valid_numeric_host() {
  local host=$1 labels=1 rest label base value digits digit digit_value index=0 last_max
  case "$host" in
    *.) host=${host%.} ;;
  esac
  rest=$host
  while :; do
    case "$rest" in
      *.*) rest=${rest#*.}; labels=$((labels + 1)) ;;
      *) break ;;
    esac
  done
  [ "$labels" -le 4 ] || return 1
  case "$labels" in
    1) last_max=4294967295 ;;
    2) last_max=16777215 ;;
    3) last_max=65535 ;;
    *) last_max=255 ;;
  esac
  rest=$host
  while :; do
    index=$((index + 1))
    case "$rest" in
      *.*) label=${rest%%.*}; rest=${rest#*.} ;;
      *) label=$rest; rest="" ;;
    esac
    base=10
    digits=$label
    case "$label" in
      0[xX]*)
        base=16
        digits=${label#0?}
        case "$digits" in
          ''|*[!0-9A-Fa-f]*) return 1 ;;
        esac
        [ "${#digits}" -le 12 ] || return 1
        ;;
      ''|*[!0-9]*) return 1 ;;
      0?*)
        base=8
        case "$label" in
          *[89]*) return 1 ;;
        esac
        [ "${#label}" -le 12 ] || return 1
        ;;
      *)
        [ "${#label}" -le 10 ] || return 1
        ;;
    esac
    value=0
    while [ -n "$digits" ]; do
      digit=${digits%"${digits#?}"}
      digits=${digits#?}
      case "$digit" in
        [0-9]) digit_value=$digit ;;
        [aA]) digit_value=10 ;;
        [bB]) digit_value=11 ;;
        [cC]) digit_value=12 ;;
        [dD]) digit_value=13 ;;
        [eE]) digit_value=14 ;;
        [fF]) digit_value=15 ;;
        *) return 1 ;;
      esac
      value=$((value * base + digit_value))
    done
    if [ "$index" -lt "$labels" ]; then
      [ "$value" -le 255 ] || return 1
    else
      [ "$value" -le "$last_max" ] || return 1
    fi
    [ -n "$rest" ] || break
  done
  return 0
}
# Wave 169 batch C: shape the host by its ASCII
# skeleton, so a genuine IDN base host runs
# (valid_utf8 above); ASCII garbage beside the
# IDN letters still fails the same checks.
host_skeleton="$(printf '%s' "$host_part" | LC_ALL=C tr '\200-\377' 'a')"
case "$host_part" in
  \[*\])
    host_inner="${host_part#\[}"
    host_inner="${host_inner%\]}"
    if ! valid_ipv6 "$host_inner"; then
      echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
      exit 1
    fi
    ;;
  *)
    case "$host_skeleton" in
      *\[*|*\]*|*[!A-Za-z0-9._-]*|.*|*..*|-*|*-|*.-*|*-.*)
        echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
        exit 1
        ;;
    esac
    if [ "$host_skeleton" != "$host_part" ]; then
      if ! valid_utf8 "$host_part"; then
        echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
        exit 1
      fi
    # Hex labels too (wave 125 batch C, install.sh
    # parity): 0x100000000 read as a hostname and
    # every step failed status=000.
    elif is_numeric_host_spelling "$host_part" && ! valid_numeric_host "$host_part"; then
      echo "FAIL setup: VIBE_ROUTER_URL is not a valid base URL; expected e.g. http://127.0.0.1:20128" >&2
      exit 1
    fi
    ;;
esac
# A pasted base URL often carries trailing slashes
# and/or one trailing `/v1` (the OpenAI base-URL
# spelling); both mangle every request path
# (`//health`, `/v1/v1/models`; wave 95 batch C).
# Strip trailing slashes, then one trailing `/v1`
# path segment, then any slashes that exposes. The
# scheme's `//` is never eaten, and a query/fragment
# still refuses above.
strip_trailing_slashes() {
  while :; do
    case "$BASE" in
      *://) break ;;
      */) BASE="${BASE%/}" ;;
      *) break ;;
    esac
  done
}
strip_trailing_slashes
# Only a `/v1` path segment strips: a host literally
# named `v1` (`http://v1`) is an authority, not a path.
case "$BASE" in
  *://*/*)
    case "$BASE" in
      */v1) BASE="${BASE%/v1}" ;;
    esac
    ;;
  /*/v1|v1)
    case "$BASE" in
      */v1) BASE="${BASE%/v1}" ;;
    esac
    ;;
esac
strip_trailing_slashes
MODEL="${1:-${PROOF_MODEL:-daily-free}}"
# A whitespace-only, whitespace-padded, or
# control-carrying model (argument or PROOF_MODEL) is
# the empty-model twin wave 109 refused: it ran real
# requests against a model nobody named, and a newline
# in the name injected fake PASS lines into the proof
# log (wave 110 batch C). Internal spaces stay legal
# (a declared model id may carry one); the name itself
# is never printed here.
case "$MODEL" in
  *[![:space:]]*) ;;
  *)
    echo "FAIL setup: model is empty or whitespace only; name a model/combo or omit it" >&2
    exit 2
    ;;
esac
case "$MODEL" in
  [[:space:]]*|*[[:space:]]|*[[:cntrl:]]*)
    echo "FAIL setup: model must not carry leading/trailing whitespace or control characters" >&2
    exit 2
    ;;
esac
TIMEOUT="${PROOF_TIMEOUT:-120}"

# Display form of BASE with any userinfo redacted (wave
# 92 batch C): a base URL pasted with credentials used
# to print them in the proof header, where logs keep
# them. Userinfo bases refuse at setup above (wave 113
# batch C); this stays as defence in depth for the
# printed form. (Query/fragment bases refuse above.)
redact_base() {
  local rest authority suffix
  rest="${BASE%%#*}"
  rest="${rest%%\?*}"
  case "$rest" in
    *://*)
      local scheme="${rest%%://*}"
      rest="${rest#*://}"
      authority="${rest%%/*}"
      suffix="${rest#"$authority"}"
      authority="${authority##*@}"
      printf '%s://%s%s' "$scheme" "$authority" "$suffix"
      ;;
    *)
      authority="${rest%%/*}"
      suffix="${rest#"$authority"}"
      authority="${authority##*@}"
      printf '%s%s' "$authority" "$suffix"
      ;;
  esac
}
DISPLAY_BASE="$(redact_base)"

# The proof talks to the router the operator named; a
# loopback router must never be reached through a proxy
# from the environment (wave 105 batch C: with
# http_proxy set and no no_proxy, every step failed
# status=000 against a healthy loopback router, exactly
# the wall demo.sh already guards). Only loopback
# bypasses; a remote base still uses the proxy as the
# environment intends. The IPv6 loopback spelling is
# listed too (wave 118 batch C): curl auto-bypasses
# 127.0.0.1/localhost but not [::1], and the bare
# `::1` entry (not `[::1]`) is the spelling its
# no_proxy matching accepts. Wave 120 batch C: merge
# the uppercase NO_PROXY entries too — rebuilding from
# the lowercase variable only and overwriting NO_PROXY
# dropped a user's uppercase-only bypass list, and
# curl ignores the uppercase form once the lowercase
# one is set, so a remote base the user had bypassed
# went through the proxy.
# The exact host token joins the list when the base
# host is loopback in a spelling curl does not
# canonicalise to 127.0.0.1/localhost/::1 (wave 121
# batch C): 127.0.0.2, 0.0.0.0, and IPv4-mapped IPv6
# loopbacks ([::ffff:7f00:1] and kin) went through
# the environment proxy and every step failed
# against a healthy local router, while the numeric
# spellings (0177.0.0.1, 2130706433, 127.1) already
# canonicalise in curl. A remote base adds nothing:
# the proxy is the environment's intent there.
LOOPBACK_HOST=""
if command -v python3 >/dev/null 2>&1; then
  LOOPBACK_HOST="$(python3 -c '
import ipaddress, sys
host = sys.argv[1].strip("[]").lower()
if host in ("localhost", "localhost."):
    print(host)
    raise SystemExit
try:
    ip = ipaddress.ip_address(host)
except ValueError:
    raise SystemExit
mapped = ip.ipv4_mapped if isinstance(ip, ipaddress.IPv6Address) else None
v4 = mapped or (ip if isinstance(ip, ipaddress.IPv4Address) else None)
if ip.is_loopback or ip.is_unspecified or (
    v4 is not None and (v4.is_loopback or str(v4).startswith("0."))
):
    print(host)
' "$host_part" 2>/dev/null)" || LOOPBACK_HOST=""
fi
export no_proxy="127.0.0.1,localhost,::1${LOOPBACK_HOST:+,$LOOPBACK_HOST}${no_proxy:+,$no_proxy}${NO_PROXY:+,$NO_PROXY}"
export NO_PROXY="$no_proxy"

for tool in curl python3; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "FAIL setup: $tool not on PATH" >&2
    exit 1
  }
done

# Wave 91 batch C L3: a garbage PROOF_TIMEOUT used to
# reach curl verbatim and fail every step as a transport
# error. Validate up front with a named setup error.
case "$TIMEOUT" in
  ''|*[!0-9.]*|*.*.*|.*|*.)
    # Control-carrying values are never echoed (wave
    # 112 batch C, unknown-option twin above).
    case "$TIMEOUT" in
      *[[:cntrl:]]*)
        echo "FAIL setup: PROOF_TIMEOUT must be a positive number of seconds (got a control-carrying value)" >&2
        ;;
      *)
        echo "FAIL setup: PROOF_TIMEOUT must be a positive number of seconds (got '$TIMEOUT')" >&2
        ;;
    esac
    exit 1
    ;;
esac
if ! awk -v t="$TIMEOUT" 'BEGIN { exit !(t > 0 && t <= 3600) }'; then
  echo "FAIL setup: PROOF_TIMEOUT must be > 0 and <= 3600 seconds (got '$TIMEOUT')" >&2
  exit 1
fi

PASS=0; FAIL=0; SKIP=0
pass() { PASS=$((PASS+1)); echo "PASS $1"; }
# Whitespace-only content is not content (wave 121
# batch C): a stub answering blanks on every surface
# scored 9/9, because each step judged non-empty
# rather than non-whitespace. The prompt asks for
# exactly OK; a blank reply proves nothing. Wave 129
# batch C: invisible-only content is the same stub
# in unicode dress (NBSP passed completion/messages,
# ZWSP passed every surface, control-only bytes read
# as text to the shell charset), so judge by visible
# characters, not shell whitespace.
has_text() {
  printf '%s' "$1" | python3 -c '
import sys, unicodedata
# Wave 130 batch C: the wave-129 set missed the
# rest of the invisible repertoire — bidi/format
# controls (U+206A kin, category Cf), variation
# selectors, braille blank, and Hangul fillers
# counted as text on every surface.
invisible = set("\u00ad\u034f\u115f\u1160\u180e\u2800\u3164\uffa0")
text = sys.stdin.read()
sys.exit(0 if any(
    not ch.isspace() and ch not in invisible
    and unicodedata.category(ch) != "Cf"
    and not 0xFE00 <= ord(ch) <= 0xFE0F
    and not 0xE0100 <= ord(ch) <= 0xE01EF
    and ord(ch) > 31 and ord(ch) != 127
    for ch in text) else 1)
'
}
fail() { FAIL=$((FAIL+1)); echo "FAIL $1"; }
skip() { SKIP=$((SKIP+1)); echo "SKIP $1"; }

# Server-derived display values (error codes, model
# names in the assignment summary, served-by/request-id
# headers, completion content) are printed raw below
# (wave 117 batch C): a newline in an error code
# injected fake PASS lines into the proof log and an
# ESC carried terminal escapes, the same log-injection
# class waves 110-112 refused for operator values.
# Control characters display as `?` (tab kept).
sanitize_display() {
  printf '%s' "$1" | LC_ALL=C tr '\000-\010\012-\037\177' '?'
}

# Keys travel to curl through its config on stdin
# (`-K -`), never argv, where `ps` would show them
# (wave 91 batch C L3). The config value is quoted with
# backslash/quote escaped; a key carrying CR/LF cannot
# be a header at all and is a named setup error (the
# key itself is never printed). Wave 120 batch C: any
# other control character is the same defect — an
# ESC-carrying key passed setup and failed every step
# with a bare 400. Tab stays legal (header whitespace).
curl_config_for_key() { # $1 = key (may be empty); config on stdout
  local key="$1" escaped
  [ -n "$key" ] || return 0
  case "$key" in
    *$'\n'*|*$'\r'*)
      echo "FAIL setup: API key contains a newline; cannot send it as a header" >&2
      exit 1
      ;;
  esac
  if [[ "$key" =~ [$'\x01'-$'\x08'$'\x0b'$'\x0c'$'\x0e'-$'\x1f'$'\x7f'] ]]; then
    echo "FAIL setup: API key contains control characters; cannot send it as a header" >&2
    exit 1
  fi
  escaped="${key//\\/\\\\}"
  escaped="${escaped//\"/\\\"}"
  printf 'header = "Authorization: Bearer %s"\n' "$escaped"
}
API_KEY="${VIBE_ROUTER_API_KEY:-}"
ADMIN_KEY="${VIBE_ROUTER_ADMIN_KEY:-${VIBE_ROUTER_API_KEY:-}}"
# Validate both keys' shape before any request.
curl_config_for_key "$API_KEY" >/dev/null
curl_config_for_key "$ADMIN_KEY" >/dev/null

# req METHOD PATH [JSON_BODY] -> body on stdout, status in $STATUS,
# response headers in $HDRS (temp file). One attempt, bounded.
HDRS="$(mktemp)"
STATUS_FILE="$(mktemp)"
STREAM_FILE="$(mktemp)"
ELAPSED_FILE="$(mktemp)"
DATE_FILE="$(mktemp)"
STAMP_FILE="$(mktemp)"
REQIDS_FILE="$(mktemp)"
RATELIMIT_FILE="$(mktemp)"
trap 'rm -f "$HDRS" "$STATUS_FILE" "$STREAM_FILE" "$ELAPSED_FILE" "$DATE_FILE" "$STAMP_FILE" "$REQIDS_FILE" "$RATELIMIT_FILE"' EXIT
STATUS=""
# Wave 155 batch C: the body stamp of the step being
# judged (inference created/completed, or a refresh
# figure) and its kind travel into headers_ok, where
# the Date header and the first stated Date of the
# run meet it; reset per step below.
BODY_STAMP=""
BODY_STAMP_KIND=""
# Two stamps of one proof run meet inside the bounded
# requests between them (wave 155 batch C): either
# absent stays tolerated, the slack covers a stated
# stamp rounding to whole seconds.
stamps_meet() { # $1 $2 stamps, $3 request bound count
  [ -n "$1" ] && [ -n "$2" ] || return 0
  awk -v a="$1" -v b="$2" -v t="$TIMEOUT" -v n="$3" \
      'BEGIN { d = a - b; if (d < 0) d = -d; exit !(d <= n * t + 300) }'
}
req() {
  local method="$1" path="$2" body="${3:-}"
  # Bounded body too (wave 126 batch C): only the stream
  # step capped its download, so a wrong/hostile server
  # on the port could stream an unbounded models or
  # completion body into memory until the timeout. The
  # cap is far above any honest catalog/completion here.
  # Wave 155 batch C: the measured elapsed rides the
  # write-out beside the status, so a stated latency
  # figure meets the request that actually happened.
  local args=(-sS -m "$TIMEOUT" --max-filesize 16777216 -X "$method" -D "$HDRS" -w $'\n%{http_code} %{time_total}'
    -K - -H 'Content-Type: application/json')
  [ -n "$body" ] && args+=(-d "$body")
  local out last
  out="$(curl_config_for_key "$API_KEY" | curl "${args[@]}" "$BASE$path" 2>/dev/null)" || out=$'\n000'
  # Runs in a command-substitution subshell: the status must
  # travel back through a file, not a variable. An older
  # stub stating the status alone leaves elapsed empty
  # (tolerated, like every absent figure).
  last="${out##*$'\n'}"
  printf '%s' "${last%% *}" > "$STATUS_FILE"
  case "$last" in
    *' '*) printf '%s' "${last#* }" > "$ELAPSED_FILE" ;;
    *) printf '' > "$ELAPSED_FILE" ;;
  esac
  printf '%s' "${out%$'\n'*}"
}

# Stated response headers are judged like stated body
# labels (wave 132 batch C): a stub answering every
# step as text/html, with a duplicated
# x-vibe-request-id / x-vibe-router-provider, an
# invisible-only provider value, a cache header of
# "banana", or a negative cost-micros header scored
# a full 9/9, because only the provider header's
# presence was judged. An absent content-type stays
# tolerated (older stubs/proxies); a stated one must
# be the type this surface states. Duplicate
# singleton headers and folded header lines are
# malformed stated headers, not values to pick from.
# Wave 133 batch C: only the long header names were
# judged, so a stub stating the short x-vr- aliases
# contradicting their long twins (x-vr-provider
# naming another provider, x-vr-cache "banana",
# x-vr-cost-micros -5), an x-request-id naming a
# different request than x-vibe-request-id,
# failovers "banana", a served-model/affinity/
# combo-strategy/caveman/guardrails/healed label
# outside the vocabulary the router states, a
# traceparent contradicting x-vibe-trace-id, a
# deadline of "banana", or a rate-limit trio whose
# remaining exceeds its limit scored a full 9/9.
# Every stated router header is judged like the
# router states it, alias twins included; a cache
# HIT stating a nonzero cost or failover count (or
# an affinity outcome, which a hit never routes)
# contradicts itself the same way. Wave 134 batch C:
# the next layer beside them scored 9/9 too — a
# combo-strategy of "fallback" (the header states
# only round_robin; fallback is the unstated
# default), a served-model naming another provider
# than the provider header, a cache HIT stating a
# non-cache provider/served-model and a 999ms
# latency (a hit states cache/cache/0), guardrails
# action "block" on a served 200, healed true with
# no kinds, the generic and Anthropic input/output
# rate-limit trios with remaining above limit,
# retry-after "banana", x-accel-buffering "yes",
# export-truncated "banana", and a content-type
# charset of "banana". The affinity vocabulary also
# missed "spilled", which the router does state, so
# an honest spilled serve failed every step. Wave 135
# batch C: the next layer beside them scored 9/9 too
# — short aliases stated without their long twins
# (the router inserts both or neither), headers the
# proof request never earns (a deadline/tags/trace
# echo it never presented, count-tokens/export/
# retry-after on a served 200, x-accel-buffering on
# JSON), token/generic rate-limit trios the gateway
# strips rather than stamps (only the requests trio
# states, in the surface's spelling, reset bounded
# by the 60s window), guardrails action stated
# without its matches/kinds, a served-model with no
# failover count beside it, a latency of "007"
# (figures state canonically), an unsorted duplicate
# dropped-fields list, telemetry/rate-limit headers
# riding the plain health/assignment/catalog/usage
# surfaces (inference outcomes only; the provider/
# request-id pair stays tolerated there for older
# stubs), and a content-type parameter the router
# never states beside its charset. Wave 136 batch
# C: the next layer beside them scored 9/9 too —
# generic headers no proof step earns (a public
# cache-control on the no-store health probe and
# the no-cache stream, CORS grants for an Origin
# never presented, www-authenticate/allow/content-
# disposition/CSP on served JSON, request-only
# x-vibe-*/tracestate names echoed back), a cache
# provider/served-model with no HIT beside it, an
# affinity outcome beside a cache HIT, healing
# stated on a cache hit or a stream (healing runs
# on neither), and an Anthropic reset instant a
# day stale (the window resets within 60s). Wave
# 137 batch C: the next generic layer scored 9/9
# too — a set-cookie / location / refresh redirect
# on a served 200, cache validators (etag /
# expires / last-modified / pragma / age) beside
# the no-store health probe and no-cache stream,
# a content-encoding / content-range / accept-
# ranges for a body curl never negotiated, auth
# challenges (proxy-authenticate / authentication-
# info) on a served answer, clear-site-data /
# timing-allow-origin / alt-svc / link / digest
# grants no step earns, and browser security
# headers (HSTS / frame / referrer / permissions /
# cross-origin / robots) the router never states
# beside its exact dashboard CSP; a latency-ms
# past the proof's own per-request timeout, and
# a guardrails kind count stated non-canonically
# (email=01) beside canonical figures. Wave 138
# batch C: the next generic layer scored 9/9 too
# (reporting/browser/CDN grants and forwarding
# echoes no step earns), beside header figures
# past every bound the proof itself sets:
# failovers/cost/guardrails/rtk/rate-limit counts
# no bounded proof request can state. Wave 139
# batch C: the next layer beside them scored 9/9
# too — a vendor/proxy/echo layer (server,
# x-powered-by, via, cf-ray and the cf-/x-amz-/
# x-amzn-/x-envoy-/x-b3-/x-litellm-/x-portkey-/
# helicone-/x-quota-/x-credits-/grpc- families,
# bare request-id and tracing ids, the IETF
# ratelimit pair, and request echoes: authorization,
# cookie, host, user-agent, accept), invented
# x-vibe-*/x-vr-* names outside the closed header
# vocabulary the router states (a credits/billing
# figure no proof step earns), unknown anthropic-*/
# openai-* names beside the judged requests trio, a
# Date years stale (a cached or wrong server's
# answer), and a content-length contradicting the
# body it rides on (or stated on the chunked
# stream at all). Wave 140 batch C: the next layer
# beside them scored 9/9 too - invented names
# outside every banned family (x-openai-*/x-anthropic-*/
# x-llm-*/x-model-*/x-provider-*/x-router-*/x-banana,
# a bare x-credits/x-quota figure), CDN/host families
# (x-vercel-/x-netlify-/x-fastly-/x-akamai-/x-sucuri-/
# x-fly-/x-ms-/x-cloudflare-/x-cache-status/x-edge-/
# x-upstream-*/x-backend-*/x-proxy-*), request echoes
# (origin/referer/accept-encoding/if-none-match/range/
# true-client-ip/x-forwarded-server/transfer-encoding),
# underscore/empty/space header names, and a status
# line stating 200 Banana or an interim 103 beside
# the served answer. The header vocabulary is closed
# now: a name the router never states fails, whatever
# family it invents, and a stated status line is the
# 200 it served.
headers_ok() { # $1 = expected media type, $2 = surface, $3 = body bytes
  PROOF_TIMEOUT_VALUE="$TIMEOUT" PROOF_ANCHOR_VALUE="${PROCESS_STARTED:-${HEALTH_STARTED:-${CATALOG_CREATED:-}}}" PROOF_ELAPSED_VALUE="$(cat "$ELAPSED_FILE" 2>/dev/null)" PROOF_BODY_STAMP_VALUE="${BODY_STAMP:-}" PROOF_BODY_STAMP_KIND="${BODY_STAMP_KIND:-}" PROOF_DATE_FILE_VALUE="$DATE_FILE" PROOF_STAMP_FILE_VALUE="$STAMP_FILE" PROOF_REQIDS_FILE_VALUE="$REQIDS_FILE" PROOF_RATELIMIT_FILE_VALUE="$RATELIMIT_FILE" python3 - "$HDRS" "$1" "$2" "${3:-}" <<'PYEOF'
import calendar, os, re, sys, time, unicodedata
try:
    raw = open(sys.argv[1], encoding="utf-8", errors="replace").read()
except Exception:
    sys.exit(0)
expected = sys.argv[2]
surface = sys.argv[3]
# Wave 162 batch C: the plain/health steps state
# distinct surface labels (health-live/-ready,
# plain-assignment/-catalog/-usage) so the
# request-id replay judgement below can tell a
# re-judge of one response from a second request
# stating the same id; the class judgements keep
# reading the family.
surface_class = surface
if surface.startswith("health"):
    surface_class = "health"
elif surface.startswith("plain"):
    surface_class = "plain"
seen = {}
invisible = set("\u00ad\u034f\u115f\u1160\u180e\u2800\u3164\uffa0")
def visible(value):
    return any(
        not ch.isspace() and ch not in invisible
        and unicodedata.category(ch) != "Cf"
        and not 0xFE00 <= ord(ch) <= 0xFE0F
        and not 0xE0100 <= ord(ch) <= 0xE01EF
        and ord(ch) > 31 and ord(ch) != 127
        for ch in value)
status_lines = []
for line in raw.splitlines():
    if not line:
        continue
    if line.startswith("HTTP/"):
        status_lines.append(line.strip())
        continue
    if line[:1] in (" ", "\t"):
        sys.exit(1)
    name, sep, value = line.partition(":")
    if not sep or name != name.strip():
        sys.exit(1)
    name = name.lower()
    value = value.strip()
    seen.setdefault(name, []).append(value)
# A stated status line is the answer served (wave
# 140 batch C): one line, 200, the reason the
# router states or none; an interim 103 or a
# 200 Banana beside the body is another server.
# No status line stays tolerated (older stubs).
if len(status_lines) > 1 or (status_lines and
        status_lines[0] not in (
            "HTTP/1.1 200 OK", "HTTP/1.1 200",
            "HTTP/1.0 200 OK", "HTTP/1.0 200",
            "HTTP/2 200", "HTTP/3 200")):
    sys.exit(1)
singletons = (
    "content-type", "x-vibe-request-id", "x-request-id",
    "x-vibe-trace-id", "traceparent", "x-vibe-deadline-ms",
    "x-vibe-router-tags", "x-vibe-dropped-fields",
    "x-vibe-finish-reason-normalized",
    "x-vibe-response-healed", "x-vibe-response-healed-kinds",
    "x-vibe-count-tokens", "x-vibe-export-rows",
    "x-vibe-export-truncated",
    "x-vibe-export-retention-truncated",
    "retry-after", "x-accel-buffering", "cache-control",
    "date", "content-length",
    "www-authenticate", "allow", "content-disposition",
    "content-security-policy", "x-content-type-options",
    "tracestate", "baggage")
for prefix in ("x-vibe-router-", "x-vr-"):
    singletons += tuple(prefix + tail for tail in (
        "provider", "served-model", "failovers", "latency-ms",
        "cache", "cost-micros", "affinity", "combo-strategy",
        "caveman", "rtk-saved-bytes"))
for prefix in ("x-vibe-guardrails-", "x-vr-guardrails-"):
    singletons += tuple(prefix + tail for tail in
                        ("action", "matches", "kinds"))
for trio in (("x-ratelimit-limit-requests",
              "x-ratelimit-remaining-requests",
              "x-ratelimit-reset-requests"),
             ("x-ratelimit-limit-tokens",
              "x-ratelimit-remaining-tokens",
              "x-ratelimit-reset-tokens"),
             ("anthropic-ratelimit-requests-limit",
              "anthropic-ratelimit-requests-remaining",
              "anthropic-ratelimit-requests-reset"),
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
    singletons += trio
for name in singletons:
    if len(seen.get(name, [])) > 1:
        sys.exit(1)
def stated(name):
    return seen.get(name, [None])[0]
# Alias twins state the same figure twice; a pair
# that disagrees is two different answers.
for long_tail, short_tail in (
        ("provider", "provider"), ("served-model", "served-model"),
        ("failovers", "failovers"), ("latency-ms", "latency-ms"),
        ("cache", "cache"), ("cost-micros", "cost-micros"),
        ("affinity", "affinity"),
        ("combo-strategy", "combo-strategy"),
        ("caveman", "caveman"),
        ("rtk-saved-bytes", "rtk-saved-bytes")):
    long_v = stated("x-vibe-router-" + long_tail)
    short_v = stated("x-vr-" + short_tail)
    if long_v is not None and short_v is not None and long_v != short_v:
        sys.exit(1)
for tail in ("action", "matches", "kinds"):
    long_v = stated("x-vibe-guardrails-" + tail)
    short_v = stated("x-vr-guardrails-" + tail)
    if long_v is not None and short_v is not None and long_v != short_v:
        sys.exit(1)
# Alias twins state together or not at all: every
# attach site inserts the long and short spelling in
# one breath (wave 135 batch C).
for tail in ("provider", "served-model", "failovers",
             "latency-ms", "cache", "cost-micros",
             "affinity", "combo-strategy", "caveman",
             "rtk-saved-bytes"):
    if ((stated("x-vibe-router-" + tail) is None)
            != (stated("x-vr-" + tail) is None)):
        sys.exit(1)
for tail in ("action", "matches", "kinds"):
    if ((stated("x-vibe-guardrails-" + tail) is None)
            != (stated("x-vr-guardrails-" + tail) is None)):
        sys.exit(1)
if ((stated("x-vibe-request-id") is None)
        != (stated("x-request-id") is None)):
    sys.exit(1)
# Headers this proof never earns: it presents no
# deadline, tags, or trace context (the echoes strip
# instead of inventing one), never calls count-tokens
# or export, and every step here is a served 200, so
# no retry-after rides either (wave 135 batch C).
for name in ("x-vibe-deadline-ms", "x-vibe-router-tags",
             "x-vibe-count-tokens", "x-vibe-export-rows",
             "x-vibe-export-truncated",
             "x-vibe-export-retention-truncated",
             "retry-after", "x-vibe-trace-id",
             "traceparent"):
    if stated(name) is not None:
        sys.exit(1)
# Generic headers no proof step earns (wave 136
# batch C): no Origin is presented (no CORS grant),
# every step is a served 200 (no www-authenticate
# or allow), nothing is an export or a dashboard
# asset (no content-disposition/CSP), and the
# request-only names are never echoed back under
# their request spelling. Cache-Control states
# only where the router states it: no-store on
# the health probes, no-cache on the stream.
for name in seen:
    if name.startswith("access-control-"):
        sys.exit(1)
# Vendor/proxy families and invented router names
# (wave 139 batch C): the router states a closed
# x-vibe-*/x-vr-* vocabulary, the anthropic
# requests trio is its only anthropic-*/openai-*
# name, and no CDN/proxy/gateway family rides a
# proof answer.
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
    if name.startswith(("x-vibe-", "x-vr-")) \
            and name not in known_vibe:
        sys.exit(1)
    if name.startswith(("anthropic-", "openai-")) and name not in (
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset"):
        sys.exit(1)
    if name.startswith((
            "cf-", "x-amz-", "x-amzn-", "x-envoy-",
            "x-b3-", "x-litellm-", "x-portkey-",
            "helicone-", "x-helicone-", "x-quota-",
            "x-credits-", "grpc-", "x-aspnet-",
            "x-drupal-", "x-azure-", "x-goog-")):
        sys.exit(1)
# Closed header vocabulary (wave 140 batch C):
# the banned-family lists above still let any
# other invented name ride (x-openai-*, x-llm-*,
# x-banana, x-vercel-*, origin, transfer-encoding,
# underscore spellings). A proof answer states
# only the names below; anything else is a
# header no step earns, whatever it claims.
known_headers = known_vibe | {
    "content-type", "content-length", "date",
    "cache-control", "x-content-type-options",
    "x-accel-buffering", "x-request-id",
    "transfer-encoding",
    "x-ratelimit-limit-requests",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-reset-requests",
    "anthropic-ratelimit-requests-limit",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-requests-reset"}
for name in seen:
    if name not in known_headers:
        sys.exit(1)
for name in ("www-authenticate", "allow",
             "content-disposition",
             "content-security-policy", "vary", "tracestate",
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
    if stated(name) is not None:
        sys.exit(1)
nosniff = stated("x-content-type-options")
if nosniff is not None and nosniff != "nosniff":
    sys.exit(1)
# The chunked stream states its framing; a
# transfer-encoding anywhere else (or another
# coding) is an echo no step earns (wave 140).
transfer = stated("transfer-encoding")
if transfer is not None and (transfer != "chunked"
        or surface != "stream"):
    sys.exit(1)
cache_control = stated("cache-control")
if surface_class == "health":
    if cache_control not in (None, "no-store"):
        sys.exit(1)
elif surface == "stream":
    if cache_control not in (None, "no-cache"):
        sys.exit(1)
elif cache_control is not None:
    sys.exit(1)
# Plain surfaces (health/assignment/catalog/usage)
# carry no inference telemetry or rate-limit state;
# the provider/request-id pair stays tolerated there
# for older stubs and proxies (wave 135 batch C).
if surface_class in ("plain", "health"):
    for prefix in ("x-vibe-router-", "x-vr-"):
        for tail in ("served-model", "failovers",
                     "latency-ms", "cache", "cost-micros",
                     "affinity", "combo-strategy",
                     "caveman", "rtk-saved-bytes"):
            if stated(prefix + tail) is not None:
                sys.exit(1)
    for prefix in ("x-vibe-guardrails-", "x-vr-guardrails-"):
        for tail in ("action", "matches", "kinds"):
            if stated(prefix + tail) is not None:
                sys.exit(1)
    for name in ("x-vibe-response-healed",
                 "x-vibe-response-healed-kinds",
                 "x-vibe-dropped-fields",
                 "x-vibe-finish-reason-normalized",
                 "x-accel-buffering"):
        if stated(name) is not None:
            sys.exit(1)
if (stated("x-request-id") is not None
        and stated("x-vibe-request-id") is not None
        and stated("x-request-id") != stated("x-vibe-request-id")):
    sys.exit(1)
ctype = stated("content-type")
if ctype is not None:
    media = ctype.split(";", 1)[0].strip().lower()
    if media != expected:
        sys.exit(1)
    param_names = []
    for param in ctype.split(";")[1:]:
        pname, eq, pvalue = param.partition("=")
        pname = pname.strip().lower()
        if not eq or pname != "charset" or pname in param_names:
            sys.exit(1)
        param_names.append(pname)
        if pvalue.strip().strip('"').lower() != "utf-8":
            sys.exit(1)
for name in ("x-vibe-request-id", "x-request-id",
             "x-vibe-router-provider", "x-vr-provider"):
    value = stated(name)
    if value is not None and (
        not visible(value) or value.split() != [value]
    ):
        sys.exit(1)
for name in ("x-vibe-router-served-model", "x-vr-served-model",
             "x-vibe-router-tags", "x-vibe-dropped-fields"):
    value = stated(name)
    if value is not None and not visible(value):
        sys.exit(1)
for name in ("x-vibe-router-cache", "x-vr-cache"):
    value = stated(name)
    if value is not None and value not in ("HIT", "MISS"):
        sys.exit(1)
def canonical_int(value, positive=False):
    return (value.isdigit() and str(int(value)) == value
            and int(value) <= 18446744073709551615
            and (not positive or int(value) > 0))
for name in ("x-vibe-router-cost-micros", "x-vr-cost-micros",
             "x-vibe-router-latency-ms", "x-vr-latency-ms",
             "x-vibe-router-failovers", "x-vr-failovers",
             "x-vibe-guardrails-matches",
             "x-vr-guardrails-matches"):
    value = stated(name)
    if value is not None and not canonical_int(value):
        sys.exit(1)
for name in ("x-vibe-router-rtk-saved-bytes",
             "x-vr-rtk-saved-bytes"):
    value = stated(name)
    if value is not None and not canonical_int(value, True):
        sys.exit(1)
# A stated latency past the proof's own bounded
# per-request timeout is a figure no served answer
# here can carry (wave 137 batch C); slack covers
# the server-side clock starting before curl's.
try:
    timeout_ms = float(os.environ.get(
        "PROOF_TIMEOUT_VALUE", "120")) * 1000
except ValueError:
    timeout_ms = 120000
for name in ("x-vibe-router-latency-ms", "x-vr-latency-ms"):
    value = stated(name)
    if value is not None and int(value) > timeout_ms + 5000:
        sys.exit(1)
# Wave 155 batch C: the timeout bound alone let a 60s
# latency header ride an instant answer (inside the
# 120s default timeout) and score 9/9; the stated
# latency is this request's, so it meets the measured
# elapsed (5s slack for clock granularity). An absent
# elapsed (older stub) stays tolerated.
_elapsed = os.environ.get("PROOF_ELAPSED_VALUE") or ""
try:
    _elapsed_ms = float(_elapsed) * 1000
except ValueError:
    _elapsed_ms = None
if _elapsed_ms is not None:
    for name in ("x-vibe-router-latency-ms",
                 "x-vr-latency-ms"):
        value = stated(name)
        if value is not None and \
                int(value) > _elapsed_ms + 5000:
            sys.exit(1)
# The remaining header figures state counts of a
# bounded proof request (wave 138 batch C): a
# failover count past any chain, a cost past a
# million dollars for 512 capped tokens, guardrails
# matches past the tiny prompt, rtk savings past
# the request itself, or a rate limit past a
# billion a minute is a figure no served answer
# here can carry.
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
    if value is not None and int(value) > bound:
        sys.exit(1)
for name in ("x-vibe-router-combo-strategy", "x-vr-combo-strategy"):
    value = stated(name)
    if value is not None and value != "round_robin":
        sys.exit(1)
for name in ("x-vibe-router-affinity", "x-vr-affinity"):
    value = stated(name)
    if value is not None and value not in (
            "hit", "promoted", "failed", "miss", "blocked",
            "spilled"):
        sys.exit(1)
for name in ("x-vibe-router-caveman", "x-vr-caveman"):
    value = stated(name)
    if value is not None and value not in ("light", "medium", "full"):
        sys.exit(1)
for name in ("x-vibe-guardrails-action", "x-vr-guardrails-action"):
    value = stated(name)
    if value is not None and value not in (
            "block", "redact", "warn", "none"):
        sys.exit(1)
# Guardrails kinds: "none", or kind=count pairs over
# the closed kind vocabulary; the counts (bar the
# unscannable marker) sum to the matches figure, and
# action "none" rides only a clean scan.
guard_kinds = {}
for name in ("x-vibe-guardrails-kinds", "x-vr-guardrails-kinds"):
    value = stated(name)
    if value is None:
        continue
    if value == "none":
        guard_kinds[name] = {}
        continue
    parsed = {}
    for part in value.split(","):
        kind, eq, count = part.partition("=")
        if (not eq or kind not in (
                "email", "phone", "credit_card", "api_key", "iban",
                "injection", "unscannable_text")
                or kind in parsed or not count.isdigit()
                or str(int(count)) != count
                or int(count) == 0 or int(count) > 1000000):
            sys.exit(1)
        parsed[kind] = int(count)
    guard_kinds[name] = parsed
for kinds_name, matches_name, action_name in (
        ("x-vibe-guardrails-kinds", "x-vibe-guardrails-matches",
         "x-vibe-guardrails-action"),
        ("x-vr-guardrails-kinds", "x-vr-guardrails-matches",
         "x-vr-guardrails-action")):
    kinds = guard_kinds.get(kinds_name)
    matches = stated(matches_name)
    action = stated(action_name)
    if kinds is not None and matches is not None:
        total = sum(n for k, n in kinds.items()
                    if k != "unscannable_text")
        if total != int(matches):
            sys.exit(1)
    if action == "none" and (
            (matches is not None and int(matches) != 0)
            or (kinds is not None and kinds)):
        sys.exit(1)
    if matches is not None and int(matches) > 0 and (
            action == "none" or kinds == {}):
        sys.exit(1)
for kinds_name, matches_name, action_name in (
        ("x-vibe-guardrails-kinds", "x-vibe-guardrails-matches",
         "x-vibe-guardrails-action"),
        ("x-vr-guardrails-kinds", "x-vr-guardrails-matches",
         "x-vr-guardrails-action")):
    kinds = guard_kinds.get(kinds_name)
    matches = stated(matches_name)
    action = stated(action_name)
    # A block never serves: every proof step is a 200.
    if action == "block":
        sys.exit(1)
    if action == "redact" and (
            (matches is not None and int(matches) == 0)
            or kinds == {}):
        sys.exit(1)
    if action == "warn" and matches is not None and int(matches) == 0 \
            and not (kinds and "unscannable_text" in kinds):
        sys.exit(1)
# The guardrails trio states together: a scanned
# answer reports action, matches, and kinds in one
# breath, clean scans included (wave 135 batch C).
guard_trio = [stated("x-vibe-guardrails-" + tail)
              for tail in ("action", "matches", "kinds")]
if any(v is not None for v in guard_trio) and \
        any(v is None for v in guard_trio):
    sys.exit(1)
healed = stated("x-vibe-response-healed")
if healed is not None and healed not in ("true", "false"):
    sys.exit(1)
healed_kinds = stated("x-vibe-response-healed-kinds")
if healed_kinds is not None:
    kinds = healed_kinds.split(",")
    if (healed != "true" or len(set(kinds)) != len(kinds)
            or any(k not in ("fence", "extract", "trailing_comma",
                             "control_char", "missing_close")
                   for k in kinds)):
        sys.exit(1)
if healed == "true" and healed_kinds is None:
    sys.exit(1)
accel = stated("x-accel-buffering")
if accel is not None and (accel != "no" or surface != "stream"):
    sys.exit(1)
normalized = stated("x-vibe-finish-reason-normalized")
if normalized is not None and normalized != "tool_calls":
    sys.exit(1)
# Dropped fields state as the canonical sorted,
# deduplicated, capped name list (the +more overflow
# sentinel only in the last slot).
dropped = stated("x-vibe-dropped-fields")
if dropped is not None:
    names = dropped.split(",")
    body_names = names[:-1] if names and names[-1] == "+more" else names
    if (not names or len(names) > 16
            or body_names != sorted(set(body_names))
            or any(not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", n)
                   for n in body_names)):
        sys.exit(1)
# Rate-limit state: the gateway stamps only its own
# per-key requests trio, in the surface spelling
# (Anthropic on messages, OpenAI elsewhere), and
# strips every token/generic/input/output name a
# relayed upstream might state (wave 135 batch C).
# The reset is bounded by the 60-second window:
# 1s..59s or exactly 1m0s, an RFC 3339 instant near
# now on the Anthropic spelling.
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
    if any(stated(name) is not None for name in trio):
        sys.exit(1)
openai_trio = ("x-ratelimit-limit-requests",
               "x-ratelimit-remaining-requests",
               "x-ratelimit-reset-requests")
anthropic_trio = ("anthropic-ratelimit-requests-limit",
                  "anthropic-ratelimit-requests-remaining",
                  "anthropic-ratelimit-requests-reset")
if surface == "messages":
    trio, other, anthropic = anthropic_trio, openai_trio, True
elif surface_class in ("plain", "health"):
    trio, other, anthropic = openai_trio, anthropic_trio, False
else:
    trio, other, anthropic = openai_trio, anthropic_trio, False
if any(stated(name) is not None for name in other):
    sys.exit(1)
limit = stated(trio[0])
remaining = stated(trio[1])
reset = stated(trio[2])
if surface_class in ("plain", "health") and (limit is not None
                           or remaining is not None
                           or reset is not None):
    sys.exit(1)
if (limit is None) != (remaining is None):
    sys.exit(1)
if reset is not None and limit is None:
    sys.exit(1)
for value in (limit, remaining):
    if value is not None and not canonical_int(value):
        sys.exit(1)
if limit is not None and not 1 <= int(limit) <= 1000000000:
    sys.exit(1)
if (limit is not None and remaining is not None
        and int(remaining) > int(limit)):
    sys.exit(1)
if reset is not None:
    if anthropic:
        match = re.fullmatch(
            r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})Z",
            reset)
        if not match:
            sys.exit(1)
        year, month, day, hour, minute, second = (
            int(g) for g in match.groups())
        leap = year % 4 == 0 and (year % 100 != 0
                                  or year % 400 == 0)
        days = [31, 29 if leap else 28, 31, 30, 31, 30,
                31, 31, 30, 31, 30, 31]
        if not (1 <= month <= 12
                and 1 <= day <= days[month - 1]
                and hour <= 23 and minute <= 59
                and second <= 59):
            sys.exit(1)
        # Wave 156 batch C: the reset instant is the
        # serving clock's, judged below against the
        # stated Date (or the run's prior stamp), not
        # this clock alone: a wall-clock reset beside
        # a coherently skewed Date scored 9/9, and the
        # honest skewed reset failed the wall bound.
        _reset_epoch = calendar.timegm(
            (year, month, day, hour, minute, second))
    elif not re.fullmatch(r"([1-9]|[1-5][0-9])s|1m0s", reset):
        sys.exit(1)
# Wave 158 batch C: the reset states exactly when
# the window is running, which is exactly when
# remaining is below the limit: an idle or rolled
# window states full remaining and no reset phase,
# a running window states its end. Full remaining
# beside a reset, or partial remaining beside no
# reset, is a window that cannot exist, yet each
# scored 9/9.
if limit is not None and remaining is not None and \
        (reset is None) != (int(remaining) == int(limit)):
    sys.exit(1)
# A cache HIT routed nothing: its cost and failover
# figures state zero and no affinity outcome rides.
cache = stated("x-vibe-router-cache") or stated("x-vr-cache")
if cache == "HIT":
    for name in ("x-vibe-router-cost-micros", "x-vr-cost-micros",
                 "x-vibe-router-failovers", "x-vr-failovers"):
        value = stated(name)
        if value is not None and int(value) != 0:
            sys.exit(1)
    if (stated("x-vibe-router-affinity") is not None
            or stated("x-vr-affinity") is not None):
        sys.exit(1)
    for name in ("x-vibe-router-latency-ms", "x-vr-latency-ms"):
        value = stated(name)
        if value is not None and int(value) != 0:
            sys.exit(1)
provider = (stated("x-vibe-router-provider")
            or stated("x-vr-provider"))
served_model = (stated("x-vibe-router-served-model")
                or stated("x-vr-served-model"))
if cache == "HIT" and (
        provider not in (None, "cache")
        or served_model not in (None, "cache")):
    sys.exit(1)
if cache == "MISS" and (provider == "cache"
                        or served_model == "cache"):
    sys.exit(1)
if (served_model is not None and "/" in served_model
        and provider is not None
        and served_model.split("/", 1)[0] != provider):
    sys.exit(1)
# Route/telemetry grouping (wave 135 batch C): a
# served model or combo strategy rides the route
# headers, whose failover count always states; the
# cache/latency/cost figures ride the telemetry
# headers beside the provider that served.
if (served_model is not None
        or stated("x-vibe-router-combo-strategy") is not None) \
        and stated("x-vibe-router-failovers") is None:
    sys.exit(1)
if served_model is not None and provider is None:
    sys.exit(1)
if (served_model is not None and served_model != "cache"
        and "/" not in served_model):
    sys.exit(1)
if provider is not None and "/" in provider:
    sys.exit(1)
for name in ("x-vibe-router-cache", "x-vibe-router-latency-ms",
             "x-vibe-router-cost-micros"):
    if stated(name) is not None and (
            stated("x-vibe-router-cache") is None
            or stated("x-vibe-router-latency-ms") is None
            or provider is None):
        sys.exit(1)
# Cache identity states only on a HIT, an affinity
# outcome never beside a HIT (absent on cache
# hits; telemetry absence stays tolerated for
# older stubs, wave 134 spilled), and healing runs
# on neither a cache hit nor a stream (wave 136
# batch C).
if (provider == "cache" or served_model == "cache") \
        and cache != "HIT":
    sys.exit(1)
if stated("x-vibe-router-affinity") is not None \
        and cache == "HIT":
    sys.exit(1)
if healed is not None and (cache == "HIT"
                           or surface == "stream"):
    sys.exit(1)
# A stated Date is the serving clock (wave 139
# batch C): an IMF-fixdate years stale or ahead
# is a cached or wrong server's answer, and the
# weekday must be the date's own. A week of slack
# covers a skewed serving clock. Wave 154 batch
# C: beside a stated process start (either health
# probe, or the catalog created stating the same
# instant) the serving clock is anchored like
# every other stated timestamp waves 152-153
# ceilinged, yet a Date six days ahead beside
# that start scored 9/9 inside the week bound.
date_value = stated("date")
# Wave 155 batch C: the week bound absent a stated
# start let a Date six days ahead ride a body stamp
# stating now (and a health-probe Date six days ahead
# ride every later stamp stating now) and score 9/9.
# The serving clock meets the stamps of its own run
# whatever its offset from this clock: a Date meets
# its response's inference stamp inside the bounded
# request, never precedes a refresh stamp by more
# than slack (a refresh may honestly be stale, never
# future), and every later stamp meets the first
# stated Date inside the whole bounded run. A
# coherently skewed clock still passes: every figure
# carries the same offset.
_stamp_raw = os.environ.get("PROOF_BODY_STAMP_VALUE") or ""
_stamp = float(_stamp_raw) if _stamp_raw.replace(
    ".", "", 1).isdigit() else None
_stamp_kind = os.environ.get("PROOF_BODY_STAMP_KIND") or ""
_timeout_s = timeout_ms / 1000
_first_date = None
_date_file = os.environ.get("PROOF_DATE_FILE_VALUE") or ""
if _date_file:
    try:
        _raw_first = open(_date_file).read().strip()
        _first_date = float(_raw_first) if _raw_first else None
    except Exception:
        _first_date = None
if _stamp is not None and _first_date is not None:
    if _stamp_kind == "inference" and abs(
            _stamp - _first_date) > 10 * _timeout_s + 300:
        sys.exit(1)
    if _stamp_kind == "refresh" and \
            _stamp - _first_date > 300:
        sys.exit(1)
if date_value is not None:
    try:
        parsed = time.strptime(
            date_value, "%a, %d %b %Y %H:%M:%S GMT")
    except ValueError:
        sys.exit(1)
    epoch = calendar.timegm(parsed)
    _anchor = os.environ.get("PROOF_ANCHOR_VALUE") or ""
    _bound = 300 if _anchor.replace(".", "", 1).isdigit() \
        else 604800
    if abs(epoch - time.time()) > _bound:
        sys.exit(1)
    if date_value[:3] != ("Mon", "Tue", "Wed", "Thu",
                          "Fri", "Sat", "Sun")[
            time.gmtime(epoch).tm_wday]:
        sys.exit(1)
    if _stamp is not None:
        if _stamp_kind == "inference" and abs(
                epoch - _stamp) > _timeout_s + 300:
            sys.exit(1)
        if _stamp_kind == "refresh" and \
                _stamp - epoch > 300:
            sys.exit(1)
    if _first_date is not None and abs(
            epoch - _first_date) > 10 * _timeout_s + 300:
        sys.exit(1)
    if _first_date is None and _date_file:
        try:
            with open(_date_file, "w") as _fh:
                _fh.write(str(epoch))
        except Exception:
            pass
# Wave 156 batch C: a Date first appearing on a
# surface stating no stamp of its own (messages, the
# terminal usage lookup) met only later stamps, so a
# Date six days ahead there beside every stamp
# already stated scored 9/9. The last stated stamp
# of the run travels in a file; a stated Date meets
# it too (an inference stamp inside the bounded run,
# a refresh stamp never future beside it), and the
# Anthropic reset above meets the same serving
# clock. A coherently skewed clock still passes.
_prior_kind = ""
_prior_stamp = None
_stamp_file = os.environ.get("PROOF_STAMP_FILE_VALUE") or ""
if _stamp_file:
    try:
        _parts = open(_stamp_file).read().split()
        if len(_parts) == 2:
            _prior_kind = _parts[0]
            _prior_stamp = float(_parts[1])
    except Exception:
        _prior_stamp = None
_date_epoch = None
if date_value is not None:
    try:
        _date_epoch = calendar.timegm(time.strptime(
            date_value, "%a, %d %b %Y %H:%M:%S GMT"))
    except ValueError:
        _date_epoch = None
if _date_epoch is not None and _prior_stamp is not None:
    if _prior_kind == "inference" and abs(
            _date_epoch - _prior_stamp) > 10 * _timeout_s + 300:
        sys.exit(1)
    if _prior_kind == "refresh" and \
            _prior_stamp - _date_epoch > 300:
        sys.exit(1)
_reset_epoch_value = globals().get("_reset_epoch")
if _reset_epoch_value is not None:
    _anchor_epoch = _date_epoch
    if _anchor_epoch is None and _stamp is not None:
        _anchor_epoch = _stamp
    if _anchor_epoch is None \
            and _prior_kind == "inference":
        _anchor_epoch = _prior_stamp
    if _anchor_epoch is None:
        if not -300 <= _reset_epoch_value - time.time() <= 65:
            sys.exit(1)
    elif not -300 <= _reset_epoch_value - _anchor_epoch \
            <= 65 + (0 if _date_epoch is not None
                     else 2 * _timeout_s + 300):
        sys.exit(1)
if _stamp is not None and _stamp_file:
    try:
        with open(_stamp_file, "w") as _fh:
            _fh.write("%s %s" % (_stamp_kind, _stamp))
    except Exception:
        pass
# Wave 157 batch C: every stated figure met every
# other, but the identity figure never met itself
# across requests. The router mints a fresh
# x-vibe-request-id per inference request (two
# identical requests mint two ids), yet a canned
# stub stating one id on the completion, responses,
# messages, and stream answers scored 9/9. A stated
# inference request-id travels between steps and
# must be new on each inference surface (a re-judge
# of the same surface states the same id); an
# absent id stays tolerated like every absent
# figure; the pair tolerated on plain/health
# surfaces for older stubs (and session-id
# proxies) stays unrecorded.
_reqid_value = stated("x-vibe-request-id")
_reqids_file = os.environ.get("PROOF_REQIDS_FILE_VALUE") or ""
if _reqid_value is not None and _reqids_file and surface in (
        "chat", "responses", "messages", "stream"):
    _seen_ids = {}
    try:
        for _line in open(_reqids_file):
            _parts = _line.split(None, 1)
            if len(_parts) == 2:
                _seen_ids[_parts[1].strip()] = _parts[0]
    except Exception:
        _seen_ids = {}
    if _reqid_value in _seen_ids \
            and _seen_ids[_reqid_value] != surface:
        sys.exit(1)
    if _reqid_value not in _seen_ids:
        try:
            with open(_reqids_file, "a") as _fh:
                _fh.write("%s %s\n" % (surface, _reqid_value))
        except Exception:
            pass
# Wave 158 batch C: the rate-limit trio is one
# per-key fixed window stated on every inference
# surface, yet it never met itself across steps:
# remaining 99 stated four times, a limit jumping
# 100 to 50 to 1000, remaining rising mid-window,
# and a reset end jumping 49s forward inside the
# running window each scored 9/9. The stated
# window travels between steps: one limit, and
# while the prior window end is still ahead,
# remaining is booked down by at least this
# request (concurrent requests on the key only
# lower it further) behind the same window end.
# A rolled window (prior end reached) and an
# absent trio stay tolerated; a same-surface
# re-judge states the same figures. The Anthropic
# reset duration is known only beside its own
# Date (both serving-clock); without it the end
# coherence for that pair stays unjudged, like
# every absent figure.
_rl_file = os.environ.get("PROOF_RATELIMIT_FILE_VALUE") or ""
if limit is not None and remaining is not None \
        and _rl_file and surface in (
        "chat", "responses", "messages", "stream"):
    _rl_now = time.time()
    _rl_dur = None
    if reset is not None and not anthropic:
        _rl_dur = 60 if reset == "1m0s" else int(reset[:-1])
    elif reset is not None and _date_epoch is not None \
            and _reset_epoch_value is not None:
        _rl_candidate = _reset_epoch_value - _date_epoch
        if 0 <= _rl_candidate <= 65:
            _rl_dur = _rl_candidate
    _rl_end = _rl_now + _rl_dur if _rl_dur is not None else None
    _rl_lines = []
    try:
        for _line in open(_rl_file):
            _parts = _line.split()
            if len(_parts) == 4:
                _rl_lines.append(_parts)
    except Exception:
        _rl_lines = []
    _rl_prev = _rl_lines[-1] if _rl_lines else None
    _rl_rejudge = False
    if _rl_prev is not None:
        _p_surface, _p_limit, _p_remaining, _p_end = _rl_prev
        _p_end = None if _p_end == "-" else float(_p_end)
        if _p_surface == surface \
                and int(_p_limit) == int(limit) \
                and int(_p_remaining) == int(remaining) \
                and ((_p_end is None and _rl_end is None)
                     or (_p_end is not None
                         and _rl_end is not None
                         and abs(_p_end - _rl_end) <= 5)):
            _rl_rejudge = True
        else:
            if int(_p_limit) != int(limit):
                sys.exit(1)
            if _p_end is not None and _rl_now < _p_end - 2:
                if int(remaining) > int(_p_remaining) - 1:
                    sys.exit(1)
                if _rl_end is not None \
                        and abs(_rl_end - _p_end) > 5:
                    sys.exit(1)
            # Wave 162 batch C: the Anthropic reset
            # without its own Date states no known
            # window end, and that line replaced the
            # known-end predecessor as the only
            # judgement baseline - remaining rising
            # back up on the stream after a messages
            # trio scored 9/9 inside the very window
            # the completion/responses resets stated.
            # While a stated window end is still
            # ahead, the window has not rolled:
            # remaining books down from every figure
            # stated since that end, and a stated end
            # still meets it.
            _known = [(i, float(parts[3]))
                      for i, parts in enumerate(_rl_lines)
                      if parts[3] != "-"
                      and _rl_now < float(parts[3]) - 2]
            if _known:
                _k_index, _k_end = _known[-1]
                _floor = min(
                    int(parts[2])
                    for parts in _rl_lines[_k_index:])
                if int(remaining) > _floor - 1:
                    sys.exit(1)
                if _rl_end is not None \
                        and abs(_rl_end - _k_end) > 5:
                    sys.exit(1)
    if not _rl_rejudge:
        try:
            with open(_rl_file, "a") as _fh:
                _fh.write("%s %s %s %s\n" % (
                    surface, limit, remaining,
                    "-" if _rl_end is None else _rl_end))
        except Exception:
            pass
# A stated content-length is the body it rides on
# (wave 139 batch C): canonical, inside the
# proof's own download cap, never on the chunked
# stream, and equal to the captured body (the
# capture strips at most a trailing CRLF).
length_value = stated("content-length")
if length_value is not None:
    if surface == "stream" or not canonical_int(length_value) \
            or int(length_value) > 16777216:
        sys.exit(1)
    if len(sys.argv) > 4 and sys.argv[4].strip().isdigit():
        body_bytes = int(sys.argv[4])
        if not body_bytes <= int(length_value) <= body_bytes + 2:
            sys.exit(1)
PYEOF
}

json_get() { # stdin JSON, python expression over d
  # Duplicate keys never judge last-wins (wave 129
  # batch C): {"status":"error","status":"ok"} and
  # an error envelope overwritten by "error":null
  # beside a content_filter overwritten by "stop"
  # scored 9/9, because Python kept only the last
  # value. The router never emits a duplicate key;
  # a body that states one is malformed, not clean.
  PROOF_MODEL_VALUE="$MODEL" python3 -c "import sys,json,os,time,calendar
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj: raise ValueError('duplicate key')
        obj[key] = value
    return obj
try: d=json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception: sys.exit(3)
print($1)" 2>/dev/null
}

# Request bodies are built with json.dumps, the model
# travelling via the environment (wave 90 batch C): string
# interpolation broke on a model name carrying a quote or
# backslash, and could state a different body than intended.
json_body() { # kind: chat|responses|messages|stream
  PROOF_MODEL_VALUE="$MODEL" python3 -c '
import json, os, sys
model = os.environ["PROOF_MODEL_VALUE"]
prompt = "Reply with exactly: OK"
bodies = {
    "chat": {"model": model, "max_tokens": 512,
             "messages": [{"role": "user", "content": prompt}]},
    "responses": {"model": model, "input": prompt,
                  "max_output_tokens": 512},
    "messages": {"model": model, "max_tokens": 512,
                 "messages": [{"role": "user", "content": prompt}]},
    "stream": {"model": model, "stream": True, "max_tokens": 512,
               "messages": [{"role": "user", "content": prompt}]},
}
print(json.dumps(bodies[sys.argv[1]]))
' "$1"
}

# x-vibe-finish-reason-normalized states the router
# promoted a stop ending carrying a complete tool
# call to tool_calls (wave 134 batch C): beside a
# plain stop / end_turn ending with no tool call it
# contradicts the body it rides on, and scored 9/9.
normalized_ok() { # $1 = chat|responses|messages, body in $BODY
  grep -qi '^x-vibe-finish-reason-normalized:' "$HDRS" || return 0
  case "$1" in
    chat)
      [ "$(printf '%s' "$BODY" | json_get "d.get('choices',[{}])[0].get('finish_reason') if isinstance(d,dict) and isinstance(d.get('choices'),list) and d.get('choices') and isinstance(d['choices'][0],dict) else ''")" = tool_calls ]
      ;;
    responses)
      [ "$(printf '%s' "$BODY" | json_get "any(isinstance(o,dict) and o.get('type') in ('function_call','custom_tool_call') for o in d.get('output',[])) if isinstance(d,dict) and isinstance(d.get('output'),list) else False")" = True ]
      ;;
    messages)
      [ "$(printf '%s' "$BODY" | json_get "d.get('stop_reason') if isinstance(d,dict) else ''")" = tool_use ]
      ;;
  esac
}

# Wave 175 batch C: the proof presents no tools,
# no search, and no image/audio input (json_body
# above states a text prompt and a token cap
# only), yet a completion stating a tool call
# beside the OK text (finish tool_calls), a
# responses function_call item, a messages
# tool_use / server_tool_use block with a
# server_tool_use count of 999999, a messages
# text block carrying search citations, a stream
# tool delta, and chat usage stating 500000
# image/audio tokens all scored 9/9: every judge
# checked the call's shape and its ending label
# met it, but no judge asked whether this
# request ever earned a call (the logprobs
# precedent, waves 144/165: a figure the proof
# never requested is not a clean answer). Empty
# spellings stay honest (tool_calls [],
# annotations/citations [], zero modality or
# server-tool counts), as do thinking/reasoning
# blocks, which a text request does earn.
unearned_ok() { # chat body on stdin
  python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj: raise ValueError("duplicate key")
        obj[key] = value
    return obj
try:
    d = json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception:
    sys.exit(1)
if not isinstance(d, dict):
    sys.exit(1)
choices = d.get("choices")
if isinstance(choices, list):
    for choice in choices:
        if not isinstance(choice, dict):
            continue
        finish = choice.get("finish_reason")
        if isinstance(finish, str) and \
                finish.strip().lower() in (
                "tool_calls", "function_call"):
            sys.exit(1)
        # Wave 176 batch C: the proof presents no
        # stop sequences, yet a choice stating
        # stop_sequence "banana" (or the Anthropic
        # stop_reason pause_turn /
        # model_context_window_exceeded the
        # converter states beside a stop finish)
        # beside the OK text scored 9/9: a paused,
        # truncated, or sequence-ended turn read
        # as the clean stop it rode beside. A
        # stated end_turn / null sequence stays
        # honest.
        if choice.get("stop_sequence"):
            sys.exit(1)
        stop_reason = choice.get("stop_reason")
        if isinstance(stop_reason, str) and \
                stop_reason.strip().lower() in (
                "pause_turn",
                "model_context_window_exceeded",
                "stop_sequence", "tool_use",
                "refusal", "max_tokens", "length",
                "content_filter", "error"):
            sys.exit(1)
        # Wave 178 batch C: wave 177 judged a
        # responses item restating the top-level
        # id, but a chat choice (or its message)
        # restating the completion id scored 9/9;
        # one identity names one object. A
        # distinct nested id stays honest.
        if d.get("id") is not None and (
                choice.get("id") == d.get("id")
                or (isinstance(choice.get("message"),
                               dict)
                    and choice["message"].get("id")
                    == d.get("id"))):
            sys.exit(1)
        # Wave 179 batch C: wave 178 judged the
        # nested id against the top-level id
        # only, so a choice and its message
        # sharing one nested id (neither the
        # completion id) scored 9/9; one
        # identity names one object, distinct
        # nested ids stay honest.
        if choice.get("id") is not None and \
                isinstance(choice.get("message"),
                           dict) and \
                choice["message"].get("id") == \
                choice.get("id"):
            sys.exit(1)
        message = choice.get("message")
        if isinstance(message, dict) and (
                message.get("tool_calls")
                or message.get("function_call")
                or message.get("annotations")
                or message.get("audio")):
            sys.exit(1)
# Wave 180 batch C: the stated completion figure
# met the cost, the catalog, and the usage row,
# but never the output text it counts, so a
# completion stating 1 token beside 100000
# characters of content (or reasoning) scored
# 9/9 - the priced cost of the lie exact. The
# proof caps the request at 512 tokens; output
# text (visible plus reasoning, per choice)
# states at most a generous 1024 characters
# per stated token, or per capped token when
# no figure states. Honest text stays far
# inside the bound.
_usage = d.get("usage")
_stated = None
if isinstance(_usage, dict):
    for _key in ("completion_tokens",
                 "output_tokens"):
        if type(_usage.get(_key)) is int:
            _stated = _usage[_key]
            break
_bound = (_stated if _stated is not None
          else 512) * 1024
if isinstance(choices, list):
    for choice in choices:
        if not isinstance(choice, dict):
            continue
        message = choice.get("message")
        if not isinstance(message, dict):
            continue
        _chars = sum(
            len(message[_key])
            for _key in ("content",
                         "reasoning_content",
                         "reasoning")
            if isinstance(message.get(_key), str))
        if _chars > _bound:
            sys.exit(1)
usage = d.get("usage")
if isinstance(usage, dict):
    # Wave 176 batch C: side-operation unit
    # quantities (transcription seconds, rerank
    # search_units) beside a text completion
    # scored 9/9; no chat step earns either.
    # Zero stays honest.
    for key in ("seconds", "search_units"):
        if usage.get(key) not in (None, 0):
            sys.exit(1)
    for key in ("audio_tokens", "image_tokens"):
        value = usage.get(key)
        if value not in (None, 0):
            sys.exit(1)
    for det_key in ("prompt_tokens_details",
                    "completion_tokens_details",
                    "input_tokens_details",
                    "output_tokens_details"):
        det = usage.get(det_key)
        if isinstance(det, dict):
            for key in ("audio_tokens", "image_tokens"):
                if det.get(key) not in (None, 0):
                    sys.exit(1)
'
}

# Chat/stream usage relations (wave 145 batch C):
# wave 144 closed the terminal labels and left the
# usage object judged figure by figure, so a hostile
# stub scored 9/9 stating the input/output twin
# spellings beside prompt/completion (the usage
# normalizer drops the disagreeing twin), cache
# reads plus creations past the prompt side (each
# subset alone fit; the canonical clamp bounds
# their sum), top-level cache figures past the
# prompt, accepted plus rejected prediction tokens
# past the completion, and audio tokens for a
# text-only proof that presented no audio or
# prediction. Absent usage/fields stay tolerated.
chat_usage_ok() { # body on stdin
  python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj: raise ValueError("duplicate key")
        obj[key] = value
    return obj
try:
    d = json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception:
    sys.exit(1)
usage = d.get("usage") if isinstance(d, dict) else None
# Wave 164 batch C: the usage object itself stated
# null beside the stated cost header and usage row
# it must meet scored 9/9 (the responses/messages
# wave-162 twin); absent usage stays tolerated.
if isinstance(d, dict) and "usage" in d \
        and d["usage"] is None:
    sys.exit(1)
if usage is None:
    sys.exit(0)
if not isinstance(usage, dict):
    sys.exit(1)
# Wave 161 batch C: the router-injected cost
# figures stated null (cost / cost_micros beside
# the stated cost header they must meet), and a
# total stated null beside both stated sides
# (the normalizer recomputes a stated total from
# the sides), scored 9/9 because null read as
# absent at every meet. Cost is injected numeric
# or removed, never null; absent stays tolerated.
# Wave 164 batch C: the sides themselves stated
# null beside the stated total/cost/row figures
# (and the details objects/leaves, cache figures,
# and input/output twin spellings stated null
# beside their canonical sides) scored 9/9 the
# same way; the normalizer states figures or
# removes them, never null.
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
    if _key in usage and usage[_key] is None:
        sys.exit(1)
for _det_key in ("prompt_tokens_details",
                 "completion_tokens_details",
                 "input_tokens_details",
                 "output_tokens_details"):
    _det = usage.get(_det_key)
    if isinstance(_det, dict) and any(
            _k in _det and _det[_k] is None
            for _k in _det):
        sys.exit(1)
def count(value):
    return value if type(value) is int and value >= 0 else None
for canonical, twin in (("prompt_tokens", "input_tokens"),
                        ("completion_tokens", "output_tokens")):
    if usage.get(canonical) is not None \
            and usage.get(twin) is not None:
        sys.exit(1)
# Wave 173 batch C: wave 145 refused the twin
# spellings beside their canonical sides, but a
# usage stating ONLY the twins (input/output,
# the Anthropic spelling the relay passes
# through and the normalizer keeps) was read by
# nobody: zero sides, sides past the request
# caps, a total that is not the side sum, and
# figures contradicting the priced cost floor,
# the context fit, and the usage row all scored
# 9/9, every meet reading the absent canonical
# side as an absent figure. The twin states the
# same side (the Anthropic input excludes its
# top-level cache sides, so the canonical
# prompt adds them back, the payload reader
# rule); judge the effective sides, and the
# twin details objects beside them.
for _key in ("input_tokens", "output_tokens"):
    if usage.get(_key) is not None \
            and count(usage.get(_key)) is None:
        sys.exit(1)
details = usage.get("prompt_tokens_details")
details = details if isinstance(details, dict) else {}
input_details = usage.get("input_tokens_details")
input_details = input_details \
    if isinstance(input_details, dict) else {}
read = max([v for v in (count(usage.get(
    "cache_read_input_tokens")),
    count(details.get("cached_tokens")),
    count(input_details.get("cached_tokens")))
    if v is not None], default=None)
creation = max([v for v in (count(usage.get(
    "cache_creation_input_tokens")),
    count(usage.get("cache_write_tokens")),
    count(details.get("cache_write_tokens")),
    count(input_details.get("cache_write_tokens")))
    if v is not None], default=None)
for value in (usage.get("cache_read_input_tokens"),
              usage.get("cache_creation_input_tokens"),
              usage.get("cache_write_tokens")):
    if value is not None and count(value) is None:
        sys.exit(1)
prompt = count(usage.get("prompt_tokens"))
if prompt is None \
        and count(usage.get("input_tokens")) is not None:
    prompt = count(usage.get("input_tokens")) \
        + (count(usage.get(
            "cache_read_input_tokens")) or 0) \
        + (count(usage.get(
            "cache_creation_input_tokens")) or 0)
completion = count(usage.get("completion_tokens"))
if completion is None:
    completion = count(usage.get("output_tokens"))
# Wave 174 batch C: a subset figure stated
# without its side (cache reads/creations, a
# details leaf, a total) was read by nobody, so
# 500000 cache tokens beside no prompt side, or
# 9999 reasoning tokens beside no completion
# side, scored 9/9 on every surface: every meet
# read the absent side as an absent figure. A
# subset states a minimum for its side, so the
# request caps bound it even unstated, and
# usage_sides below extracts that minimum for
# the priced-floor and context meets. A small
# honest subset beside no side still passes.
if (read or 0) + (creation or 0) > \
        (prompt if prompt is not None else 1000000):
    sys.exit(1)
if prompt is not None and not 0 < prompt <= 1000000:
    sys.exit(1)
if completion is not None \
        and not 0 < completion <= 512:
    sys.exit(1)
for det_key, side, keys in (
        ("prompt_tokens_details",
         prompt if prompt is not None else 1000000,
         ("cached_tokens", "cache_write_tokens",
          "audio_tokens", "text_tokens")),
        ("input_tokens_details",
         prompt if prompt is not None else 1000000,
         ("cached_tokens", "cache_write_tokens",
          "audio_tokens", "text_tokens")),
        ("completion_tokens_details",
         completion if completion is not None else 512,
         ("reasoning_tokens", "audio_tokens",
          "text_tokens", "accepted_prediction_tokens",
          "rejected_prediction_tokens")),
        ("output_tokens_details",
         completion if completion is not None else 512,
         ("reasoning_tokens", "audio_tokens",
          "text_tokens", "accepted_prediction_tokens",
          "rejected_prediction_tokens"))):
    det = usage.get(det_key)
    if det is None:
        continue
    if not isinstance(det, dict):
        sys.exit(1)
    for key in keys:
        value = det.get(key)
        if value is not None and not (
                type(value) is int and value >= 0
                and value <= side):
            sys.exit(1)
    if det.get("audio_tokens") not in (None, 0):
        sys.exit(1)
    for key in ("accepted_prediction_tokens",
                "rejected_prediction_tokens"):
        if det.get(key) not in (None, 0):
            sys.exit(1)
# Wave 177 batch C: each details leaf fit its
# side alone, but the disjoint completion
# leaves summed past it - reasoning 1 plus
# text 1 beside completion 1 scored 9/9, the
# cache read+creation and accepted+rejected
# subset-sum twins. Reasoning and visible text
# are separate categories of the completion
# breakdown (the prompt text+cached pair stays
# tolerated: cached text overlaps by design).
# Wave 178 batch C: the sum was judged per
# spelling, so splitting the leaves across the
# twin details objects (reasoning 1 in
# completion_tokens_details, text 1 in
# output_tokens_details, beside completion 1;
# or the spellings disagreeing 2/0 against
# 0/2 beside completion 2) scored 9/9 again.
# The twins state one breakdown, so judge the
# effective leaves (per-leaf max, the cache
# spelling rule); a twin restating the same
# breakdown still passes.
_eff = {}
for det_key in ("completion_tokens_details",
                "output_tokens_details"):
    det = usage.get(det_key)
    if isinstance(det, dict):
        for _k in ("reasoning_tokens", "text_tokens"):
            if type(det.get(_k)) is int:
                _eff[_k] = max(det[_k],
                               _eff.get(_k, 0))
if sum(_eff.values()) > (completion
        if completion is not None else 512):
    sys.exit(1)
# Wave 146 batch C: a total below the one stated
# side (the normalizer raises it to that side)
# scored 9/9 beside the judged two-side sum.
# Wave 173 batch C: the sides are the effective
# ones, so a twin-stated total is recomputed
# from them like the normalizer recomputes it.
_total = count(usage.get("total_tokens"))
if _total is not None and _total > 1000512:
    sys.exit(1)
_sides = [v for v in (prompt, completion)
          if v is not None]
if _total is not None and len(_sides) == 2 \
        and _total != _sides[0] + _sides[1]:
    sys.exit(1)
if _total is not None and len(_sides) == 1 \
        and _total < _sides[0]:
    sys.exit(1)
'
}

# The served candidate is a catalog entry (wave 145
# batch C): assignment roles met the catalog in
# wave 136, but the served-model header never did,
# so a completion served by banana/model beside a
# one-entry catalog scored 9/9. A stated
# served-model (cache hits state "cache") names an
# entry the catalog step listed; an absent header
# or an unlisted catalog stays tolerated.
CATALOG_IDS="[]"
CATALOG_PRICES="{}"
ASSIGN_CONTEXTS="{}"
CATALOG_LIMITS="{}"
CATALOG_MEMBERS="{}"
CATALOG_CREATED=""
served_in_catalog() { # headers in $HDRS
  # Wave 170 batch C: the served model met the
  # catalog but never the chain it was routed
  # through, so a requested combo stating members
  # [x/y] beside a serve by stub/m scored 9/9.
  # Combo members are concrete provider/models
  # (wave 147) and an alias onto a combo copies
  # its member list (wave 146), so a stated
  # member list for the requested model bounds
  # the serve; a plain entry stating no members
  # (its failover chain is not stated), a cache
  # hit, and an absent header stay tolerated.
  CATALOG_IDS_VALUE="$CATALOG_IDS" \
  CATALOG_MEMBERS_VALUE="$CATALOG_MEMBERS" \
  PROOF_MODEL_VALUE="$MODEL" python3 - "$HDRS" <<'PYEOF'
import json, os, sys
try:
    ids = json.loads(os.environ.get("CATALOG_IDS_VALUE") or "[]")
    members = json.loads(
        os.environ.get("CATALOG_MEMBERS_VALUE") or "{}")
    raw = open(sys.argv[1], encoding="utf-8",
               errors="replace").read()
except Exception:
    sys.exit(0)
if not ids:
    sys.exit(0)
chain = members.get(os.environ.get("PROOF_MODEL_VALUE"))
for line in raw.splitlines():
    name, sep, value = line.partition(":")
    if sep and name.strip().lower() == \
            "x-vibe-router-served-model":
        served = value.strip()
        if served and served != "cache" and served not in ids:
            sys.exit(1)
        if served and served != "cache" \
                and isinstance(chain, list) and chain \
                and served not in chain:
            sys.exit(1)
PYEOF
}

# Wave 159 batch C: the cost figure met its
# header/body twins and the usage row, but never
# the catalog price that produced it. A priced
# catalog entry states prompt/completion micros
# per million tokens, so beside stated usage
# tokens the cost is exact (combined numerator,
# half-up, the storage Rates formula), yet a
# stub stating cost 999, or 0 on a priced model,
# scored 9/9 on every surface. The served
# candidate's catalog price judges (the requested
# model's when no served-model states); a cache
# HIT states a true 0 whatever the price, stated
# cache-read/creation tokens price at cache
# rates the catalog does not state (wave 162: the
# uncached side still floors the cost), and an
# absent price/cost figure stays tolerated like
# every absent figure. A free entry stating no
# price captures the zero price it declares.
priced_cost_ok() { # $1 prompt $2 completion $3 body cost $4 header cost $5 cache tokens $6 cache-in-prompt (1/0) $7 sides-exact (1/0)
  CATALOG_PRICES_VALUE="$CATALOG_PRICES" PROOF_MODEL_VALUE="$MODEL" python3 - "$HDRS" "$1" "$2" "$3" "$4" "${5:-}" "${6:-1}" "${7:-1}" <<'PYEOF'
import json, os, sys
try:
    prices = json.loads(os.environ.get(
        "CATALOG_PRICES_VALUE") or "{}")
    raw = open(sys.argv[1], encoding="utf-8",
               errors="replace").read()
except Exception:
    sys.exit(0)
if not prices:
    sys.exit(0)
served = None
cache = None
for line in raw.splitlines():
    name, sep, value = line.partition(":")
    if not sep:
        continue
    name = name.strip().lower()
    if name == "x-vibe-router-served-model" \
            and served is None:
        served = value.strip()
    if name == "x-vibe-router-cache" and cache is None:
        cache = value.strip()
if cache == "HIT":
    sys.exit(0)
key = served if served and served != "cache" \
    else os.environ.get("PROOF_MODEL_VALUE")
price = prices.get(key)
if not (isinstance(price, list) and len(price) == 2
        and all(type(x) is int and x >= 0
                for x in price)):
    sys.exit(0)
prompt, completion = sys.argv[2], sys.argv[3]
cost = sys.argv[4] if sys.argv[4].isdigit() \
    else sys.argv[5]
cache_tokens = sys.argv[6]
cache_in_prompt = len(sys.argv) > 7 and sys.argv[7] != "0"
# Wave 174 batch C: implied-minimum sides (a
# subset or total stated without its side) floor
# the cost but never state it exactly, so the
# exact figure below needs both sides stated.
sides_exact = len(sys.argv) > 8 and sys.argv[8] != "0"
if not cost.isdigit():
    sys.exit(0)
if not (prompt.isdigit() or completion.isdigit()):
    sys.exit(0)
_cache = int(cache_tokens) if cache_tokens.isdigit() else 0
if sides_exact and prompt.isdigit() \
        and completion.isdigit() and _cache == 0:
    expected = (int(prompt) * price[0]
                + int(completion) * price[1]
                + 500000) // 1000000
    sys.exit(0 if int(cost) == expected else 1)
# Wave 162 batch C: stated cache tokens exempted
# the priced cost whole, and a one-sided usage
# exempted it too, so cost 0 beside 99 uncached
# prompt tokens and 1 cache read (or beside a
# stated prompt side alone) scored 9/9 on a priced
# model. Cache sides price at rates the catalog
# does not state, but never below zero: the
# uncached prompt side (the Anthropic input side
# already excludes its cache sides) and the
# completion side state a floor the cost cannot
# undercut, beside the exact figure above.
_uncached = 0
if prompt.isdigit():
    _uncached = int(prompt) - (_cache if cache_in_prompt else 0)
    _uncached = max(_uncached, 0)
_floor = (_uncached * price[0]
          + (int(completion) if completion.isdigit() else 0)
          * price[1] + 500000) // 1000000
sys.exit(0 if int(cost) >= _floor else 1)
PYEOF
}

# Wave 160 batch C: the token figures met the cost
# and each other, but never the catalog limits they
# served inside. A stated context_length bounds
# prompt+completion and a stated max_output bounds
# completion, yet a stub serving 5+1 tokens inside
# a stated context of 5 (or 2 completion tokens
# past a stated max_output of 1) scored 9/9 on
# every surface. The served candidate's catalog
# limits judge (the requested model's when no
# served-model states); a cache HIT replays an
# earlier serve and stays exempt like the priced
# cost, and an absent limit/token figure stays
# tolerated like every absent figure.
context_fit_ok() { # $1 prompt $2 completion
  CATALOG_LIMITS_VALUE="$CATALOG_LIMITS" ASSIGN_CONTEXTS_VALUE="$ASSIGN_CONTEXTS" PROOF_MODEL_VALUE="$MODEL" python3 - "$HDRS" "$1" "$2" <<'PYEOF'
import json, os, sys
try:
    limits = json.loads(os.environ.get(
        "CATALOG_LIMITS_VALUE") or "{}")
    assign_contexts = json.loads(os.environ.get(
        "ASSIGN_CONTEXTS_VALUE") or "{}")
    raw = open(sys.argv[1], encoding="utf-8",
               errors="replace").read()
except Exception:
    sys.exit(0)
if not limits and not assign_contexts:
    sys.exit(0)
served = None
cache = None
for line in raw.splitlines():
    name, sep, value = line.partition(":")
    if not sep:
        continue
    name = name.strip().lower()
    if name == "x-vibe-router-served-model" \
            and served is None:
        served = value.strip()
    if name == "x-vibe-router-cache" and cache is None:
        cache = value.strip()
if cache == "HIT":
    sys.exit(0)
key = served if served and served != "cache" \
    else os.environ.get("PROOF_MODEL_VALUE")
entry = limits.get(key)
if isinstance(entry, list) and len(entry) == 2:
    context, max_output = entry
else:
    context, max_output = None, None
prompt, completion = sys.argv[2], sys.argv[3]
# Wave 168 batch C: the catalog limit judged the
# usage, but the assignment's own stated
# context_window for the requested (or served)
# model never met it, so roles stating a context
# of 4 beside a 5-token prompt served for that
# model scored 9/9. A stated assignment context
# bounds the same prompt+completion; a role
# model the proof did not request or get served
# by states nothing here, and a differing
# assignment/catalog figure alone stays
# tolerated (combo-declared vs member).
for _assign_key in {key, os.environ.get(
        "PROOF_MODEL_VALUE")}:
    _assign_ctx = assign_contexts.get(_assign_key)
    if type(_assign_ctx) is int and prompt.isdigit() \
            and int(prompt) > _assign_ctx:
        sys.exit(1)
    if type(_assign_ctx) is int and prompt.isdigit() \
            and completion.isdigit() \
            and int(prompt) + int(completion) \
            > _assign_ctx:
        sys.exit(1)
# Wave 162 batch C: the context fit needed both
# sides stated, so a prompt side alone past the
# stated context (completion unstated) scored
# 9/9; the prompt that served fits the context
# by itself before any completion joins it.
if type(context) is int and prompt.isdigit() \
        and int(prompt) > context:
    sys.exit(1)
if type(context) is int and prompt.isdigit() \
        and completion.isdigit() \
        and int(prompt) + int(completion) > context:
    sys.exit(1)
if type(max_output) is int and completion.isdigit() \
        and int(completion) > max_output:
    sys.exit(1)
sys.exit(0)
PYEOF
}

# Wave 174 batch C: the sides a usage states
# only by subset or total. Cache reads plus
# creations subset the prompt, a details leaf
# subsets its side, and a total states the side
# sum, so each states a minimum for a side it
# never names; extraction read the absent side
# as no figure and the priced floor, context
# fit, and max-output meets all skipped a
# 500000-token cache subset or a 500000 total
# beside cost 7. Print the effective sides
# raised to those minima, whether both sides
# were stated exactly (the priced exact figure
# needs that), and for the stream the largest
# cache figure any frame states. Absent usage
# still states nothing.
usage_sides() { # $1 chat|responses|messages|stream, body on stdin
  python3 -c '
import json, sys
surface = sys.argv[1]
def cnt(v):
    return v if type(v) is int and v >= 0 else None
def det(u, key):
    d = u.get(key)
    return d if isinstance(d, dict) else {}
def sides(u):
    if not isinstance(u, dict):
        return None, None, 0, 0
    if surface == "messages":
        # Wave 176 batch C: the cache sides are
        # distinct classes here (read + creation),
        # stated for the priced/context meets
        # like every other surface.
        return (cnt(u.get("input_tokens")),
                cnt(u.get("output_tokens")),
                1 if cnt(u.get("input_tokens")) is not None
                and cnt(u.get("output_tokens")) is not None
                else 0,
                sum(v for v in (
                    cnt(u.get("cache_read_input_tokens")),
                    cnt(u.get(
                        "cache_creation_input_tokens")))
                    if v is not None))
    if surface == "responses":
        prompt = cnt(u.get("input_tokens"))
        completion = cnt(u.get("output_tokens"))
        idet = det(u, "input_tokens_details")
        odet = det(u, "output_tokens_details")
        cache = sum(v for v in (cnt(idet.get("cached_tokens")),
                    cnt(idet.get("cache_write_tokens")))
                    if v is not None)
        pmin = cache
        cmin = cnt(odet.get("reasoning_tokens")) or 0
    else:
        prompt = cnt(u.get("prompt_tokens"))
        if prompt is None and cnt(u.get("input_tokens")) is not None:
            prompt = cnt(u.get("input_tokens")) + sum(
                v for v in (cnt(u.get("cache_read_input_tokens")),
                            cnt(u.get("cache_creation_input_tokens")))
                if v is not None)
        completion = cnt(u.get("completion_tokens"))
        if completion is None:
            completion = cnt(u.get("output_tokens"))
        read = max([v for v in (
            cnt(u.get("cache_read_input_tokens")),
            cnt(det(u, "prompt_tokens_details").get("cached_tokens")),
            cnt(det(u, "input_tokens_details").get("cached_tokens")))
            if v is not None], default=0)
        creation = max([v for v in (
            cnt(u.get("cache_creation_input_tokens")),
            cnt(u.get("cache_write_tokens")),
            cnt(det(u, "prompt_tokens_details").get("cache_write_tokens")),
            cnt(det(u, "input_tokens_details").get("cache_write_tokens")))
            if v is not None], default=0)
        cache = read + creation
        pmin = max([cache] + [
            cnt(det(u, k).get("text_tokens")) or 0
            for k in ("prompt_tokens_details",
                      "input_tokens_details")])
        cmin = max([0] + [
            cnt(det(u, k).get(f)) or 0
            for k in ("completion_tokens_details",
                      "output_tokens_details")
            for f in ("reasoning_tokens", "text_tokens")])
    total = cnt(u.get("total_tokens"))
    exact = 1 if prompt is not None and completion is not None else 0
    if total is not None:
        pmin = max(pmin, total - (completion
                   if completion is not None else 512), 0)
        cmin = max(cmin, total - (prompt
                   if prompt is not None else 1000000), 0)
    if prompt is None and (pmin or total is not None):
        prompt = pmin
    elif prompt is not None:
        prompt = max(prompt, pmin)
    if completion is None and (cmin or total is not None):
        completion = cmin
    elif completion is not None:
        completion = max(completion, cmin)
    return prompt, completion, exact, cache
try:
    raw = sys.stdin.read()
    if surface == "stream":
        best = [None, None, 0, 0]
        for line in raw.splitlines():
            line = line.strip()
            if not line.startswith("data:"):
                continue
            try:
                frame = json.loads(line[5:].strip())
            except Exception:
                continue
            if isinstance(frame, dict) and isinstance(
                    frame.get("usage"), dict):
                got = sides(frame["usage"])
                for i in (0, 1, 3):
                    if got[i] is not None and (
                            best[i] is None or got[i] > best[i]):
                        best[i] = got[i]
                best[2] = best[2] or got[2]
        print(best[0], best[1], best[2], best[3])
    else:
        d = json.loads(raw)
        u = d.get("usage") if isinstance(d, dict) else None
        prompt, completion, exact, cache = sides(u)
        print(prompt, completion, exact, cache)
except Exception:
    print(None, None, 0, 0)
' "$1"
}

echo "== Vibe Router proof: $DISPLAY_BASE model=$MODEL =="

# Closed body vocabulary (wave 141 batch C): wave
# 140 closed the header vocabulary, but the next
# layer scored a full 9/9 against a hostile stub
# stating invented body fields on the surfaces the
# router itself constructs - a credits/billing
# figure on health (and inside its checks /
# dependencies), assignment (top level, role,
# readiness, offer), catalog (top level, entry,
# price/unit/offer/policy/observed-limit), and the
# usage row (wrapper, row, route, attempt,
# affinity). A stated field the router never
# states is a figure no proof step earns, whatever
# it claims; absent fields stay tolerated for
# older stubs, and the inference bodies stay open
# (the router passes upstream fields through).
# The health set is the judged tolerance set
# plus live/name/service, live judged like alive.
health_keys_ok() { # body on stdin
  python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj: raise ValueError("duplicate key")
        obj[key] = value
    return obj
try:
    d = json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception:
    sys.exit(1)
known_health_keys = {
    "status", "error", "reason", "ok", "ready",
    "alive", "live", "healthy", "degraded",
    "draining", "up", "available", "down", "state",
    "status_code", "version", "uptime",
    "uptime_secs", "ready_count", "started_at",
    "started_at_unix", "build", "commit", "checks",
    "dependencies", "error_code", "code", "name",
    "service"}
known_check_keys = {
    "status", "healthy", "ok", "down", "error",
    "name"}
if not isinstance(d, dict) or not set(d) <= known_health_keys:
    sys.exit(1)
if d.get("live") is not None and d.get("live") is not True:
    sys.exit(1)
# Wave 161 batch C: the stated health figures
# stated null (started_at_unix / uptime_secs /
# version beside status ok) scored 9/9, because
# every judgement read null as absent. The probe
# body states exactly {"status": "ok"}; a stated
# figure is a claim, and null is not a figure the
# listing ever makes (the wave-160 assignment
# stated-null twin). Absent stays tolerated.
for _key in ("started_at_unix", "started_at",
             "uptime_secs", "uptime", "version",
             "build", "commit", "name", "service",
             "ready_count"):
    if _key in d and d[_key] is None:
        sys.exit(1)
# Wave 162 batch C: the boolean/state/check
# figures beside them stated null (ok / ready /
# alive / healthy / degraded / state /
# status_code / checks / dependencies beside
# status ok) scored 9/9 the same way; the probe
# body states exactly {"status": "ok"}, so a
# stated figure is a claim and null is not one
# the listing makes. The error spellings
# (error / reason / error_code / code) stay
# legitimately null beside ok.
for _key in ("ok", "ready", "alive", "live",
             "healthy", "degraded", "draining", "up",
             "available", "down", "state",
             "status_code", "checks",
             "dependencies"):
    if _key in d and d[_key] is None:
        sys.exit(1)
# Wave 142 batch C: name/service (and a check
# name) joined the closed vocabulary in wave 141
# but their values were never judged, so a stub
# stating name 123 / service "banana-bank" beside
# status ok scored 9/9. A stated label is a
# visible string, like build/commit beside it.
import unicodedata
invisible = set("\u00ad\u034f\u115f\u1160\u180e\u2800\u3164\uffa0")
def visible_label(value):
    return value is None or (isinstance(value, str) and any(
        not ch.isspace() and ch not in invisible
        and unicodedata.category(ch) != "Cf"
        and not 0xFE00 <= ord(ch) <= 0xFE0F
        and ord(ch) > 31 and ord(ch) != 127
        for ch in value))
# Wave 152 batch C: build/commit were judged only
# by strip() in the health lambda, so an
# invisible-only build ("\u200b") beside status ok
# scored 9/9 while name/service beside it were
# judged visible; a stated identity label states
# visible content, whichever field carries it.
if not visible_label(d.get("name")) \
        or not visible_label(d.get("service")) \
        or not visible_label(d.get("build")) \
        or not visible_label(d.get("commit")):
    sys.exit(1)
checks = d.get("checks")
if isinstance(checks, dict):
    for value in checks.values():
        if isinstance(value, dict) and (
                not set(value) <= known_check_keys
                or not visible_label(value.get("name"))):
            sys.exit(1)
dependencies = d.get("dependencies")
if isinstance(dependencies, list):
    for value in dependencies:
        if isinstance(value, dict) and (
                not set(value) <= known_check_keys
                or not visible_label(value.get("name"))):
            sys.exit(1)
'
}

# Closed vocabulary on the router-constructed
# inference surfaces (wave 143 batch C): wave 141
# closed the body vocabulary on health/assignment/
# catalog/usage and left the inference bodies open
# as upstream passthrough, but only chat/stream
# pass through - the responses body is a snapshot
# the router constructs field by field and the
# messages body is converter-built the same way.
# A hostile stub stating invented credits/billing
# fields on either (top level, inside usage, on
# the message item / text block), or echo fields
# the proof request never presented (a
# previous_response_id, store/background true,
# instructions/tools/metadata/top_logprobs/
# truncation/prompt-cache/safety echoes, a
# container on messages), scored a full 9/9: a
# server stating what this router never states
# proved nothing about this router. The key sets
# are the constructed shapes plus the tolerated
# output_text/completed_at/error spellings;
# absent fields stay tolerated for older stubs,
# and a stated echo field states the proof
# request (max_output_tokens 512) or the router
# default beside it. Cited text blocks ride
# verbatim from an Anthropic upstream, so a text
# block may state citations; the responses
# converter states annotations/logprobs empty.
constructed_keys_ok() { # $1 = responses|messages, body on stdin
  python3 -c '
import json, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj: raise ValueError("duplicate key")
        obj[key] = value
    return obj
try:
    d = json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception:
    sys.exit(1)
if not isinstance(d, dict):
    sys.exit(1)
usage = d.get("usage")
if sys.argv[1] == "responses":
    known_keys = {
        "id", "object", "created_at", "completed_at",
        "status", "background", "error",
        "incomplete_details", "instructions",
        "max_output_tokens", "model", "output",
        "output_text", "parallel_tool_calls",
        "previous_response_id", "reasoning", "store",
        "temperature", "text", "tool_choice", "tools",
        "top_logprobs", "top_p", "truncation", "usage",
        "metadata", "service_tier", "prompt_cache_key",
        "safety_identifier"}
    if not set(d) <= known_keys:
        sys.exit(1)
    # Wave 161 batch C: the converter-stated
    # figures stated null (created_at, model,
    # status beside the judged text; the tolerated
    # completed_at / output_text spellings stated
    # null beside the stamps and text they must
    # meet) scored 9/9, null reading as absent.
    # The converter states these numeric/string or
    # not at all; absent stays tolerated.
    for _key in ("id", "object", "created_at",
                 "completed_at", "status", "model",
                 "output_text"):
        if _key in d and d[_key] is None:
            sys.exit(1)
    # Wave 162 batch C: the constructed output
    # list and usage object stated null beside
    # the judged text scored 9/9 the same way;
    # the converter states both, never null.
    for _key in ("output", "usage"):
        if _key in d and d[_key] is None:
            sys.exit(1)
    if isinstance(usage, dict):
        for _key in ("input_tokens", "output_tokens",
                     "total_tokens", "cost",
                     "cost_micros"):
            if _key in usage and usage[_key] is None:
                sys.exit(1)
    echoes = {
        "background": False, "store": False,
        "previous_response_id": None,
        "instructions": None, "tools": [],
        "metadata": {}, "top_logprobs": 0,
        "truncation": "disabled",
        "prompt_cache_key": None,
        "safety_identifier": None,
        "parallel_tool_calls": True,
        "tool_choice": "auto", "temperature": 1,
        "top_p": 1, "max_output_tokens": 512,
        "service_tier": "default",
        "reasoning": {"effort": None, "summary": None},
        "text": {"format": {"type": "text"},
                 "verbosity": "medium"}}
    for key, want in echoes.items():
        if key not in d:
            continue
        # Type-exact where Python equates spellings
        # (True == 1, False == 0): a boolean
        # temperature is not the stated default.
        if type(want) in (bool, int) \
                and type(d[key]) is not type(want) \
                and not (type(want) is int
                         and type(d[key]) is float):
            sys.exit(1)
        if d[key] != want:
            sys.exit(1)
    if isinstance(usage, dict):
        if not set(usage) <= {
                "input_tokens", "input_tokens_details",
                "output_tokens", "output_tokens_details",
                "total_tokens", "cost", "cost_micros"}:
            sys.exit(1)
        # Wave 145 batch C: the converter constructs
        # the details field by field (cached /
        # cache_write in, reasoning out), yet audio /
        # text token figures it never states, and
        # cache reads plus writes past the input
        # side (the canonical clamp bounds their
        # sum), scored 9/9 beside them.
        for det_key, known_det in (
                ("input_tokens_details",
                 {"cached_tokens", "cache_write_tokens"}),
                ("output_tokens_details",
                 {"reasoning_tokens"})):
            details = usage.get(det_key)
            # Wave 162 batch C: the converter-built
            # details object (or its leaves) stated
            # null scored 9/9 beside the judged
            # sides; it states figures or nothing.
            if det_key in usage and details is None:
                sys.exit(1)
            if isinstance(details, dict) and (
                    not set(details) <= known_det
                    or any(details.get(_k) is None
                           and _k in details
                           for _k in known_det)):
                sys.exit(1)
        # Wave 146 batch C (chat twin): a total
        # below the one stated side scored 9/9.
        _total = usage.get("total_tokens")
        _sides = [usage.get(k) for k in
                  ("input_tokens", "output_tokens")
                  if type(usage.get(k)) is int]
        if type(_total) is int and len(_sides) == 1 \
                and _total < _sides[0]:
            sys.exit(1)
        det_in = usage.get("input_tokens_details")
        if isinstance(det_in, dict):
            cache_sum = sum(
                det_in.get(k) for k in
                ("cached_tokens", "cache_write_tokens")
                if type(det_in.get(k)) is int)
            # Wave 174 batch C: the cache subset
            # stated beside no input side is bounded
            # by the prompt cap it subsets.
            _bound = usage.get("input_tokens")
            if cache_sum > (_bound
                    if type(_bound) is int else 1000000):
                sys.exit(1)
    output = d.get("output")
    if isinstance(output, list):
        for item in output:
            if not isinstance(item, dict):
                sys.exit(1)
            # Wave 144 batch C: wave 143 closed the
            # message item only, so a web_search_call
            # item, a reasoning item stating credits /
            # an encrypted_content no include earned /
            # a source marker the converter never
            # states, a function_call item stating
            # credits beside numeric arguments, and a
            # "text" content block (the converter
            # states output_text) scored 9/9. The
            # converter constructs exactly four item
            # shapes; each states its own vocabulary.
            itype = item.get("type")
            # Wave 175 batch C: the proof presents
            # no tools/search/code, yet a
            # function_call item beside the message
            # scored 9/9 (the chat tool twin in
            # unearned_ok). Only the message and
            # reasoning items a text request earns
            # state here; every call item is a
            # figure no step earns.
            if itype not in ("message", "reasoning"):
                sys.exit(1)
            # Wave 162 batch C: the constructed
            # item identity stated null (id / type /
            # status / role / content on the message
            # item, type / text / annotations /
            # logprobs on its block) scored 9/9
            # beside the judged text.
            for _key in ("id", "type"):
                if _key in item and item[_key] is None:
                    sys.exit(1)
            # Wave 177 batch C: duplicate item ids
            # were judged (wave 134), but an item
            # restating the top-level id scored
            # 9/9; one identity names one object.
            if item.get("id") is not None \
                    and item.get("id") == d.get("id"):
                sys.exit(1)
            if itype == "message":
                for _key in ("status", "role", "content"):
                    if _key in item and item[_key] is None:
                        sys.exit(1)
                if not set(item) <= {
                        "id", "type", "status", "role",
                        "content"}:
                    sys.exit(1)
                content = item.get("content")
                if isinstance(content, list):
                    for block in content:
                        if not isinstance(block, dict):
                            sys.exit(1)
                        if block.get("type") == "output_text":
                            if not set(block) <= {
                                    "type", "text",
                                    "annotations", "logprobs"}:
                                sys.exit(1)
                            for _key in ("type", "text",
                                         "annotations",
                                         "logprobs"):
                                if _key in block \
                                        and block[_key] is None:
                                    sys.exit(1)
                            if block.get("annotations") \
                                    or block.get("logprobs"):
                                sys.exit(1)
                        elif block.get("type") == "refusal":
                            if not set(block) <= {
                                    "type", "refusal"}:
                                sys.exit(1)
                        else:
                            sys.exit(1)
            elif itype == "reasoning":
                if not set(item) <= {
                        "id", "type", "summary",
                        "x-vibe-reasoning-source",
                        "encrypted_content"}:
                    sys.exit(1)
                if item.get("encrypted_content") is not None:
                    sys.exit(1)
                if item.get("x-vibe-reasoning-source") \
                        not in (None,
                                "verbatim_upstream_reasoning"):
                    sys.exit(1)
                summary = item.get("summary")
                if summary is not None and (
                        not isinstance(summary, list)
                        or any(not isinstance(b, dict)
                               or set(b) > {"type", "text"}
                               or b.get("type")
                               not in (None, "summary_text")
                               or (b.get("text") is not None
                                   and not isinstance(
                                       b.get("text"), str))
                               for b in summary)):
                    sys.exit(1)
            elif itype in ("function_call",
                           "custom_tool_call"):
                if not set(item) <= {
                        "id", "type", "call_id", "name",
                        "arguments", "input", "namespace",
                        "status"}:
                    sys.exit(1)
                for key in ("call_id", "name", "namespace"):
                    value = item.get(key)
                    if value is not None and not (
                            isinstance(value, str)
                            and value.strip()):
                        sys.exit(1)
                for key in ("arguments", "input"):
                    value = item.get(key)
                    if value is not None and not isinstance(
                            value, str):
                        sys.exit(1)
            else:
                sys.exit(1)
else:
    known_keys = {
        "id", "type", "role", "content", "model",
        "stop_reason", "stop_sequence", "usage",
        "container", "error"}
    if not set(d) <= known_keys:
        sys.exit(1)
    # The proof presents no container or tools; a
    # stated container is an echo no step earns.
    if d.get("container") is not None:
        sys.exit(1)
    # Wave 161 batch C: the converter-stated
    # figures stated null (stop_reason beside the
    # clean text, model, and the usage sides/cost
    # beside the figures they must meet) scored
    # 9/9, null reading as absent (the responses
    # twin above). Absent stays tolerated.
    for _key in ("id", "type", "role", "model",
                 "stop_reason"):
        if _key in d and d[_key] is None:
            sys.exit(1)
    # Wave 162 batch C: the converter-stated usage
    # object and its service_tier / server_tool_use
    # / cache_creation figures (and the breakdown
    # leaves) stated null scored 9/9 beside the
    # judged text; inference_geo stays legitimately
    # null on this surface.
    if "usage" in d and d["usage"] is None:
        sys.exit(1)
    # Wave 175 batch C: the proof presents no
    # tools/search, yet a tool_use ending/block,
    # a server_tool_use block counting 999999
    # searches, and search citations on the text
    # block scored 9/9 (the chat tool twin).
    # Only text/thinking blocks state here;
    # empty citations and zero server-tool
    # counts stay honest.
    if isinstance(d.get("stop_reason"), str) and \
            d["stop_reason"].strip().lower() == "tool_use":
        sys.exit(1)
    # Wave 176 batch C: the proof presents no
    # stop sequences, yet a stop_sequence ending
    # stating the sequence it ended on scored
    # 9/9 (the chat twin in unearned_ok); only
    # the end_turn a text request earns states
    # here. A null sequence stays honest.
    if isinstance(d.get("stop_reason"), str) and \
            d["stop_reason"].strip().lower() == \
            "stop_sequence":
        sys.exit(1)
    if d.get("stop_sequence"):
        sys.exit(1)
    if isinstance(usage, dict):
        for _key in ("service_tier", "server_tool_use",
                     "cache_creation"):
            if _key in usage and usage[_key] is None:
                sys.exit(1)
        _breakdown = usage.get("cache_creation")
        if isinstance(_breakdown, dict):
            for _key in ("ephemeral_5m_input_tokens",
                         "ephemeral_1h_input_tokens"):
                if _key in _breakdown \
                        and _breakdown[_key] is None:
                    sys.exit(1)
    if isinstance(usage, dict):
        for _key in ("input_tokens", "output_tokens",
                     "cache_read_input_tokens",
                     "cache_creation_input_tokens",
                     "cost", "cost_micros"):
            if _key in usage and usage[_key] is None:
                sys.exit(1)
    if isinstance(usage, dict) and not set(usage) <= {
            "input_tokens", "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cache_creation", "server_tool_use",
            "service_tier", "inference_geo",
            "cost", "cost_micros"}:
        sys.exit(1)
    # Wave 145 batch C: the usage extras beside the
    # closed vocabulary were unjudged - a positive
    # cache_creation breakdown beside no stated
    # creation total (the normalizer clamps the
    # leaves to that total), server_tool_use counts
    # beside no server block, and a numeric
    # inference_geo scored 9/9.
    if isinstance(usage, dict):
        breakdown = usage.get("cache_creation")
        if isinstance(breakdown, dict):
            if not set(breakdown) <= {
                    "ephemeral_5m_input_tokens",
                    "ephemeral_1h_input_tokens"}:
                sys.exit(1)
            leaves = [breakdown.get(k) for k in (
                "ephemeral_5m_input_tokens",
                "ephemeral_1h_input_tokens")]
            total = usage.get("cache_creation_input_tokens")
            if any(type(v) is int and v > 0 for v in leaves) \
                    and not (type(total) is int
                             and sum(v for v in leaves
                                     if type(v) is int)
                             <= total):
                sys.exit(1)
        # Wave 174 batch C: the cache sides stated
        # beside no (or a small) input side state
        # the whole prompt between them, bounded
        # by the same prompt cap.
        _cache_sum = sum(
            usage[k] for k in (
                "cache_read_input_tokens",
                "cache_creation_input_tokens")
            if type(usage.get(k)) is int)
        _input = usage.get("input_tokens")
        if _cache_sum + (_input if type(_input) is int
                else 0) > 1000000:
            sys.exit(1)
        geo = usage.get("inference_geo")
        if geo is not None and not (
                isinstance(geo, str) and geo.strip()):
            sys.exit(1)
        server_use = usage.get("server_tool_use")
        if server_use is not None:
            if not isinstance(server_use, dict) or any(
                    type(v) is not int or v < 0
                    for v in server_use.values()):
                sys.exit(1)
            if any(v > 0 for v in server_use.values()):
                blocks = d.get("content")
                if not isinstance(blocks, list) or not any(
                        isinstance(b, dict) and b.get("type")
                        in ("server_tool_use",
                            "web_search_tool_result",
                            "web_fetch_tool_result",
                            "code_execution_tool_result",
                            "bash_code_execution_tool_result",
                            "text_editor_code_execution_tool_result",
                            "tool_search_tool_result")
                        for b in blocks):
                    sys.exit(1)
    content = d.get("content")
    if isinstance(content, list):
        # Wave 179 batch C: wave 178 judged a
        # block restating the top-level id, but
        # two blocks sharing one nested id
        # scored 9/9 (the responses duplicate
        # item twin); distinct block ids stay
        # honest.
        _block_ids = [b.get("id") for b in content
                      if isinstance(b, dict)
                      and b.get("id") is not None]
        if len(set(map(repr, _block_ids))) != \
                len(_block_ids):
            sys.exit(1)
        for block in content:
            if not isinstance(block, dict):
                continue
            if block.get("type") not in (
                    "text", "thinking",
                    "redacted_thinking"):
                sys.exit(1)
            # Wave 178 batch C: a thinking block
            # restating the top-level message id
            # scored 9/9 (the responses item twin,
            # wave 177); one identity names one
            # object, a distinct block id is honest.
            if d.get("id") is not None and \
                    block.get("id") == d.get("id"):
                sys.exit(1)
            if block.get("citations"):
                sys.exit(1)
            if block.get("type") == "text" \
                    and not set(block) <= {
                        "type", "text", "citations"}:
                sys.exit(1)
            # Wave 144 batch C: the tool_use block is
            # converter-built {type,id,name,input};
            # invented credits on it scored 9/9 beside
            # the closed text block. Thinking/server
            # blocks ride verbatim and stay open.
            if block.get("type") == "tool_use" \
                    and not set(block) <= {
                        "type", "id", "name", "input"}:
                sys.exit(1)
# Wave 180 batch C (chat twin in unearned_ok):
# the output text never met the stated output
# figure it counts, so a response/message
# stating 1 output token beside 100000
# characters of text (or reasoning summary /
# thinking) scored 9/9. The proof caps the
# request at 512 tokens; output text states
# at most a generous 1024 characters per
# stated token, or per capped token when no
# figure states. The responses output_text
# restates the message text and counts once.
_stated = usage.get("output_tokens") \
    if isinstance(usage, dict) else None
_bound = (_stated if type(_stated) is int
          else 512) * 1024
_chars = 0
if sys.argv[1] == "responses":
    _output = d.get("output")
    if isinstance(_output, list) and _output:
        for _item in _output:
            if not isinstance(_item, dict):
                continue
            _content = _item.get("content")
            if isinstance(_content, list):
                _chars += sum(
                    len(_block["text"])
                    for _block in _content
                    if isinstance(_block, dict)
                    and isinstance(
                        _block.get("text"), str))
            _summary = _item.get("summary")
            if isinstance(_summary, list):
                _chars += sum(
                    len(_block["text"])
                    for _block in _summary
                    if isinstance(_block, dict)
                    and isinstance(
                        _block.get("text"), str))
    elif isinstance(d.get("output_text"), str):
        _chars = len(d["output_text"])
else:
    _content = d.get("content")
    if isinstance(_content, list):
        _chars = sum(
            len(_block[_key])
            for _block in _content
            if isinstance(_block, dict)
            for _key in ("text", "thinking")
            if isinstance(_block.get(_key), str))
if _chars > _bound:
    sys.exit(1)
' "$1"
}

# 1. Health probes (unauthenticated by design). The
# body must state ok too (wave 122 batch C): a 200
# whose body says {"status":"error"} is some other
# server (or a broken one) on the port, and PASSing
# it proved nothing about this router. Wave 129
# batch C: a not-ready reason (draining /
# storage_unavailable) beside status ok is the same
# contradiction; the ready body states reason only
# with status not_ready. Wave 130 batch C: ok /
# ready / alive false beside status ok passed both
# probes too; the router states none of them, and a
# body contradicting itself proves nothing. Wave 131
# batch C: healthy false / degraded / draining true
# beside status ok was the same stub. Wave 132
# batch C: degraded/draining "banana" (not True, so
# it passed) with up/available false, down true,
# state "down" and status_code 500 beside status
# ok scored 9/9; stated contradictions are judged.
# Wave 133 batch C: the router's ready body is
# exactly {"status":"ok"}, yet a stub adding
# version 123, uptime_secs -5, checks stating
# storage "down" and a dependencies list stating
# a down database beside status ok scored 9/9;
# stated extra health fields are judged too.
# Wave 139 batch C: a version of "banana", a
# started_at in year 2999 (or a started_at_unix
# ahead of now, or contradicting the stated
# uptime), and invisible build/commit labels
# beside status ok scored 9/9 too. Wave 140
# batch C: the twin figures contradicted each
# other beside them - uptime against uptime_secs,
# started_at against started_at_unix (and against
# the uptime either spelling states) - scored
# 9/9; stated twins state one figure.
# Wave 134 batch C: an invisible-only version and
# a checks entry stating healthy false beside its
# ok status scored 9/9 beside them. Wave 135 batch
# C: error_code "banana" and code 500 beside status
# ok, a checks entry stating an error, and a
# dependency stating down/error scored 9/9 too.
# Wave 150 batch C (launch rehearsal): a stated
# version that is no semver at all (01.0.0,
# 1.0.0.0, 1.0.0-, a prerelease carrying spaces)
# scored 9/9 beside the banana wave 139 judged; a
# stated version is canonical semver. A valid older
# or prerelease version still passes (the proof is
# version-agnostic), so the stated version prints
# in the log below: a 9/9 against 0.1.0 or a beta
# must not read as a 1.0.0 launch proof.
BODY="$(req GET /health/live)"; STATUS="$(cat "$STATUS_FILE")"
# Wave 142 batch C: the two probes were judged
# apart, so live stating version 1.0.0 / one start
# instant and ready stating version 9.9.9 / another
# name scored 9/9 - one server states one identity.
# Capture the live identity; the ready probe must
# agree on every identity field both state.
HEALTH_IDENTITY="$(printf '%s' "$BODY" | json_get "json.dumps({k: d[k] for k in ('version','name','service','build','commit','started_at','started_at_unix','uptime','uptime_secs') if isinstance(d,dict) and d.get(k) is not None}) if isinstance(d,dict) else '{}'")"
# Wave 145 batch C: the health start instant and
# the catalog created figure are the one process
# start stated twice; capture it for the catalog
# step, where the two surfaces finally meet.
# Wave 155 batch C: a stated uptime states the start
# too (now minus uptime), yet anchored nothing, so an
# uptime of six days beside a catalog created stating
# now scored 9/9; the implied start anchors like the
# stated one. Absent both keeps the week bound.
HEALTH_STARTED="$(printf '%s' "$BODY" | json_get "d.get('started_at_unix') if isinstance(d,dict) and type(d.get('started_at_unix')) in (int,float) else (calendar.timegm((int(d['started_at'][:4]),int(d['started_at'][5:7]),int(d['started_at'][8:10]),int(d['started_at'][11:13]),int(d['started_at'][14:16]),int(d['started_at'][17:19]))) if isinstance(d,dict) and isinstance(d.get('started_at'),str) and len(d.get('started_at'))==20 and (d['started_at'][:4]+d['started_at'][5:7]+d['started_at'][8:10]+d['started_at'][11:13]+d['started_at'][14:16]+d['started_at'][17:19]).isdigit() else (time.time() - (d.get('uptime_secs') if type(d.get('uptime_secs')) in (int,float) else d.get('uptime')) if isinstance(d,dict) and (type(d.get('uptime_secs')) in (int,float) or type(d.get('uptime')) in (int,float)) else ''))")"
HEALTH_OK="$(printf '%s' "$BODY" | json_get "isinstance(d,dict) and d.get('status')=='ok' and not d.get('error') and not d.get('reason') and (d.get('ok') is None or d.get('ok') is True) and (d.get('ready') is None or d.get('ready') is True) and (d.get('alive') is None or d.get('alive') is True) and (d.get('healthy') is None or d.get('healthy') is True) and type(d.get('degraded')) in (bool,type(None)) and d.get('degraded') is not True and type(d.get('draining')) in (bool,type(None)) and d.get('draining') is not True and (d.get('up') is None or d.get('up') is True) and (d.get('available') is None or d.get('available') is True) and type(d.get('down')) in (bool,type(None)) and d.get('down') is not True and (d.get('state') is None or (isinstance(d.get('state'),str) and d.get('state').strip().lower() in ('ok','ready','healthy','up','alive'))) and (d.get('status_code') is None or d.get('status_code') == 200) and (lambda v: v is None or (isinstance(v,str) and (lambda core,pre,build: len(core)==3 and all(p.isdigit() and str(int(p))==p and int(p)<=9999 for p in core) and (pre is None or (pre and all(part and all(ch.isalnum() and ch.isascii() or ch=='-' for ch in part) and (not part.isdigit() or str(int(part))==part) for part in pre.split('.')))) and (build is None or (build and all(part and all(ch.isalnum() and ch.isascii() or ch=='-' for ch in part) for part in build.split('.')))))(v.split('+')[0].split('-')[0].split('.'), v.split('+')[0].split('-',1)[1] if '-' in v.split('+')[0] else None, v.split('+',1)[1] if '+' in v else None)))(d.get('version')) and (d.get('uptime_secs') is None or (type(d.get('uptime_secs')) in (int,float) and 0 <= d.get('uptime_secs') <= 3155760000)) and (d.get('uptime') is None or (type(d.get('uptime')) in (int,float) and 0 <= d.get('uptime') <= 3155760000)) and (d.get('ready_count') is None or (type(d.get('ready_count')) is int and 0 <= d.get('ready_count') <= 1000000)) and (lambda st,up: st is None or (type(st) in (int,float) and 946684800 <= st <= time.time()+300 and (type(up) not in (int,float) or abs(time.time()-st-up) <= 300)))(d.get('started_at_unix'), d.get('uptime_secs')) and (lambda s: s is None or (isinstance(s,str) and len(s)==20 and s[4]=='-' and s[7]=='-' and s[10]=='T' and s[13]==':' and s[16]==':' and s[19]=='Z' and (s[:4]+s[5:7]+s[8:10]+s[11:13]+s[14:16]+s[17:19]).isdigit() and 1<=int(s[5:7])<=12 and 1<=int(s[8:10])<=31 and int(s[11:13])<=23 and int(s[14:16])<=59 and int(s[17:19])<=60 and 946684800 <= calendar.timegm((int(s[:4]),int(s[5:7]),int(s[8:10]),int(s[11:13]),int(s[14:16]),int(s[17:19]))) <= time.time()+300))(d.get('started_at')) and (d.get('build') is None or (isinstance(d.get('build'),str) and d.get('build').strip())) and (d.get('commit') is None or (isinstance(d.get('commit'),str) and d.get('commit').strip())) and (d.get('checks') is None or (isinstance(d.get('checks'),dict) and all(v is True or (isinstance(v,str) and v.strip().lower() in ('ok','ready','healthy','up','pass','passing')) or (isinstance(v,dict) and (v.get('status') is None or (isinstance(v.get('status'),str) and v.get('status').strip().lower() in ('ok','ready','healthy','up','pass','passing'))) and (v.get('healthy') is None or v.get('healthy') is True) and (v.get('ok') is None or v.get('ok') is True) and type(v.get('down')) in (bool,type(None)) and v.get('down') is not True and not v.get('error')) for v in d.get('checks').values()))) and d.get('error_code') is None and d.get('code') in (None,200) and (d.get('dependencies') is None or (isinstance(d.get('dependencies'),list) and all(isinstance(x,dict) and (x.get('status') is None or (isinstance(x.get('status'),str) and x.get('status').strip().lower() in ('ok','ready','healthy','up','pass','passing'))) and (x.get('healthy') is None or x.get('healthy') is True) and (x.get('ok') is None or x.get('ok') is True) and type(x.get('down')) in (bool,type(None)) and x.get('down') is not True and not x.get('error') for x in d.get('dependencies')))) and (lambda sa,su,up,ups: (lambda epoch: (up is None or ups is None or type(up) not in (int,float) or type(ups) not in (int,float) or abs(up-ups) <= 2) and (epoch is None or su is None or type(su) not in (int,float) or abs(epoch-su) <= 2) and (epoch is None or all(type(u) not in (int,float) or abs(time.time()-epoch-u) <= 300 for u in (up,ups))) and (su is None or type(su) not in (int,float) or type(up) not in (int,float) or abs(time.time()-su-up) <= 300))(calendar.timegm((int(sa[:4]),int(sa[5:7]),int(sa[8:10]),int(sa[11:13]),int(sa[14:16]),int(sa[17:19]))) if isinstance(sa,str) and len(sa)==20 and (sa[:4]+sa[5:7]+sa[8:10]+sa[11:13]+sa[14:16]+sa[17:19]).isdigit() else None))(d.get('started_at'),d.get('started_at_unix'),d.get('uptime'),d.get('uptime_secs'))")"
if [ "$STATUS" = 200 ] && [ "$HEALTH_OK" = True ] && printf '%s' "$BODY" | health_keys_ok && headers_ok application/json health-live "$(printf '%s' "$BODY" | wc -c)"; then
  pass "health/live 200"
  STATED_VERSION="$(printf '%s' "$BODY" | json_get "d.get('version') if isinstance(d,dict) and isinstance(d.get('version'),str) else ''")"
  [ -z "$STATED_VERSION" ] || echo "     stated version: $(sanitize_display "$STATED_VERSION" | head -c 64)"
else
  fail "health/live status=$STATUS body=$(sanitize_display "$BODY")"
fi
BODY="$(req GET /health/ready)"; STATUS="$(cat "$STATUS_FILE")"
HEALTH_OK="$(printf '%s' "$BODY" | json_get "isinstance(d,dict) and d.get('status')=='ok' and not d.get('error') and not d.get('reason') and (d.get('ok') is None or d.get('ok') is True) and (d.get('ready') is None or d.get('ready') is True) and (d.get('alive') is None or d.get('alive') is True) and (d.get('healthy') is None or d.get('healthy') is True) and type(d.get('degraded')) in (bool,type(None)) and d.get('degraded') is not True and type(d.get('draining')) in (bool,type(None)) and d.get('draining') is not True and (d.get('up') is None or d.get('up') is True) and (d.get('available') is None or d.get('available') is True) and type(d.get('down')) in (bool,type(None)) and d.get('down') is not True and (d.get('state') is None or (isinstance(d.get('state'),str) and d.get('state').strip().lower() in ('ok','ready','healthy','up','alive'))) and (d.get('status_code') is None or d.get('status_code') == 200) and (lambda v: v is None or (isinstance(v,str) and (lambda core,pre,build: len(core)==3 and all(p.isdigit() and str(int(p))==p and int(p)<=9999 for p in core) and (pre is None or (pre and all(part and all(ch.isalnum() and ch.isascii() or ch=='-' for ch in part) and (not part.isdigit() or str(int(part))==part) for part in pre.split('.')))) and (build is None or (build and all(part and all(ch.isalnum() and ch.isascii() or ch=='-' for ch in part) for part in build.split('.')))))(v.split('+')[0].split('-')[0].split('.'), v.split('+')[0].split('-',1)[1] if '-' in v.split('+')[0] else None, v.split('+',1)[1] if '+' in v else None)))(d.get('version')) and (d.get('uptime_secs') is None or (type(d.get('uptime_secs')) in (int,float) and 0 <= d.get('uptime_secs') <= 3155760000)) and (d.get('uptime') is None or (type(d.get('uptime')) in (int,float) and 0 <= d.get('uptime') <= 3155760000)) and (d.get('ready_count') is None or (type(d.get('ready_count')) is int and 0 <= d.get('ready_count') <= 1000000)) and (lambda st,up: st is None or (type(st) in (int,float) and 946684800 <= st <= time.time()+300 and (type(up) not in (int,float) or abs(time.time()-st-up) <= 300)))(d.get('started_at_unix'), d.get('uptime_secs')) and (lambda s: s is None or (isinstance(s,str) and len(s)==20 and s[4]=='-' and s[7]=='-' and s[10]=='T' and s[13]==':' and s[16]==':' and s[19]=='Z' and (s[:4]+s[5:7]+s[8:10]+s[11:13]+s[14:16]+s[17:19]).isdigit() and 1<=int(s[5:7])<=12 and 1<=int(s[8:10])<=31 and int(s[11:13])<=23 and int(s[14:16])<=59 and int(s[17:19])<=60 and 946684800 <= calendar.timegm((int(s[:4]),int(s[5:7]),int(s[8:10]),int(s[11:13]),int(s[14:16]),int(s[17:19]))) <= time.time()+300))(d.get('started_at')) and (d.get('build') is None or (isinstance(d.get('build'),str) and d.get('build').strip())) and (d.get('commit') is None or (isinstance(d.get('commit'),str) and d.get('commit').strip())) and (d.get('checks') is None or (isinstance(d.get('checks'),dict) and all(v is True or (isinstance(v,str) and v.strip().lower() in ('ok','ready','healthy','up','pass','passing')) or (isinstance(v,dict) and (v.get('status') is None or (isinstance(v.get('status'),str) and v.get('status').strip().lower() in ('ok','ready','healthy','up','pass','passing'))) and (v.get('healthy') is None or v.get('healthy') is True) and (v.get('ok') is None or v.get('ok') is True) and type(v.get('down')) in (bool,type(None)) and v.get('down') is not True and not v.get('error')) for v in d.get('checks').values()))) and d.get('error_code') is None and d.get('code') in (None,200) and (d.get('dependencies') is None or (isinstance(d.get('dependencies'),list) and all(isinstance(x,dict) and (x.get('status') is None or (isinstance(x.get('status'),str) and x.get('status').strip().lower() in ('ok','ready','healthy','up','pass','passing'))) and (x.get('healthy') is None or x.get('healthy') is True) and (x.get('ok') is None or x.get('ok') is True) and type(x.get('down')) in (bool,type(None)) and x.get('down') is not True and not x.get('error') for x in d.get('dependencies')))) and (lambda sa,su,up,ups: (lambda epoch: (up is None or ups is None or type(up) not in (int,float) or type(ups) not in (int,float) or abs(up-ups) <= 2) and (epoch is None or su is None or type(su) not in (int,float) or abs(epoch-su) <= 2) and (epoch is None or all(type(u) not in (int,float) or abs(time.time()-epoch-u) <= 300 for u in (up,ups))) and (su is None or type(su) not in (int,float) or type(up) not in (int,float) or abs(time.time()-su-up) <= 300))(calendar.timegm((int(sa[:4]),int(sa[5:7]),int(sa[8:10]),int(sa[11:13]),int(sa[14:16]),int(sa[17:19]))) if isinstance(sa,str) and len(sa)==20 and (sa[:4]+sa[5:7]+sa[8:10]+sa[11:13]+sa[14:16]+sa[17:19]).isdigit() else None))(d.get('started_at'),d.get('started_at_unix'),d.get('uptime'),d.get('uptime_secs'))")"
# The health body is server-derived like the values
# wave 117 sanitised; printing it raw let a newline
# inject fake PASS lines (wave 118 batch C).
HEALTH_SAME="$(printf '%s' "$BODY" | HEALTH_IDENTITY_VALUE="${HEALTH_IDENTITY:-}" PROOF_TIMEOUT_VALUE="$TIMEOUT" python3 -c '
import calendar, json, os, sys
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj: raise ValueError("duplicate key")
        obj[key] = value
    return obj
try:
    live = json.loads(os.environ.get("HEALTH_IDENTITY_VALUE") or "{}")
    ready = json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception:
    print("False"); sys.exit(0)
if not isinstance(live, dict) or not isinstance(ready, dict):
    print("False"); sys.exit(0)
# Wave 154 batch C: the identity meet compared
# same-spelling fields only, so live stating
# started_at_unix=now beside ready stating
# started_at six days earlier (the same instant
# in the other spelling), and an uptime jumping
# six days between the two probes seconds apart,
# each scored 9/9. The start instant meets
# across spellings and the uptime figures cohere
# across probes (elapsed between them is at most
# the ready request bound, plus slack).
def _start(body):
    value = body.get("started_at_unix")
    if type(value) in (int, float):
        return float(value)
    stamp = body.get("started_at")
    if isinstance(stamp, str) and len(stamp) == 20 and \
            (stamp[:4] + stamp[5:7] + stamp[8:10]
             + stamp[11:13] + stamp[14:16]
             + stamp[17:19]).isdigit():
        return float(calendar.timegm((
            int(stamp[:4]), int(stamp[5:7]),
            int(stamp[8:10]), int(stamp[11:13]),
            int(stamp[14:16]), int(stamp[17:19]))))
    return None
def _uptime(body):
    for key in ("uptime_secs", "uptime"):
        if type(body.get(key)) in (int, float):
            return float(body[key])
    return None
_live_start, _ready_start = _start(live), _start(ready)
_live_up, _ready_up = _uptime(live), _uptime(ready)
try:
    _timeout = float(os.environ.get(
        "PROOF_TIMEOUT_VALUE", "120"))
except ValueError:
    _timeout = 120.0
print(all(ready.get(k) is None or ready.get(k) == v
          for k, v in live.items()
          if k not in ("uptime", "uptime_secs"))
      and (_live_start is None or _ready_start is None
           or abs(_live_start - _ready_start) <= 300)
      and (_live_up is None or _ready_up is None
           or -300 <= _ready_up - _live_up
           <= _timeout + 300))
')"
# Wave 154 batch C: the stated-start anchor was
# captured from the live probe alone, so a start
# stated only by the ready probe anchored
# nothing: a completion created (or a refreshed_at
# an hour before that start) six days off beside
# it scored 9/9. Either probe stating the start
# anchors every later surface, like either
# surface stating it in waves 151-153.
if [ -z "${HEALTH_STARTED:-}" ]; then
  HEALTH_STARTED="$(printf '%s' "$BODY" | json_get "d.get('started_at_unix') if isinstance(d,dict) and type(d.get('started_at_unix')) in (int,float) else (calendar.timegm((int(d['started_at'][:4]),int(d['started_at'][5:7]),int(d['started_at'][8:10]),int(d['started_at'][11:13]),int(d['started_at'][14:16]),int(d['started_at'][17:19]))) if isinstance(d,dict) and isinstance(d.get('started_at'),str) and len(d.get('started_at'))==20 and (d['started_at'][:4]+d['started_at'][5:7]+d['started_at'][8:10]+d['started_at'][11:13]+d['started_at'][14:16]+d['started_at'][17:19]).isdigit() else (time.time() - (d.get('uptime_secs') if type(d.get('uptime_secs')) in (int,float) else d.get('uptime')) if isinstance(d,dict) and (type(d.get('uptime_secs')) in (int,float) or type(d.get('uptime')) in (int,float)) else ''))")"
fi
# Wave 168 batch C: a ready probe stating
# ready_count 0 beside status ok scored 9/9; the
# ready verdict and a stated zero ready count
# contradict each other on this probe (the live
# probe stating zero stays honest: alive with
# nothing ready yet).
READY_COUNT_OK="$(printf '%s' "$BODY" | json_get "not isinstance(d,dict) or d.get('ready_count') is None or (type(d.get('ready_count')) is int and d.get('ready_count') >= 1)")"
if [ "$STATUS" = 200 ] && [ "$HEALTH_OK" = True ] && [ "$HEALTH_SAME" = True ] && [ "$READY_COUNT_OK" = True ] && printf '%s' "$BODY" | health_keys_ok && headers_ok application/json health-ready "$(printf '%s' "$BODY" | wc -c)"; then
  pass "health/ready 200"
else
  fail "health/ready status=$STATUS body=$(sanitize_display "$BODY")"
fi

# 2. Assignment: every role named and ready, readiness basis stated.
ASSIGN_MODELS=""
ASSIGN_ROLES="{}"
ASSIGN_CONTEXTS="{}"
ASSIGN_REFRESHED=""
BODY="$(req GET /v1/assignment)"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" != 200 ]; then
  fail "assignment status=$STATUS"
else
  SUMMARY="$(printf '%s' "$BODY" | json_get "','.join(f\"{r}={v.get('model') if isinstance(v,dict) else '?'}[{v.get('status') if isinstance(v,dict) else '?'}/{(v.get('readiness') or {}).get('basis') if isinstance(v,dict) and isinstance(v.get('readiness'),dict) else '?'}]\" for r,v in sorted(d.get('roles',{}).items())) if isinstance(d,dict) and isinstance(d.get('roles'),dict) else ''")"
  # An error envelope beside ready roles is not a
  # pass (wave 122 batch C, the completion twin).
  # The router always states exactly the four roles
  # boss/code/debug/chat (wave 124 batch C): a stub
  # answering one ready role scored "all roles ready"
  # and a full 9/9, proving nothing about assignment.
  # Wave 127 batch C: the subset check still let a
  # fifth invented ready role ride beside the four;
  # exactly the four roles is the router's contract.
  # Wave 128 batch C: offline_fallback_recommended
  # true beside four ready roles is a combination
  # the router never emits (the flag is true only
  # when core roles are down), so a stub stating it
  # proved nothing about assignment. Wave 129 batch
  # C: the readiness basis was judged by
  # non-emptiness, so basis banana (or cooling with
  # a retry-after) beside status ready scored 9/9;
  # a ready role only ever carries
  # observed_success /
  # observed_success_not_ready_member /
  # evidence_unavailable / never_observed and no
  # retry-after, and its tier/quality_score are
  # stated figures (tier banana / quality 99 beside
  # ready passed too), judged like the catalog's.
  # Wave 130 batch C: the role's other stated
  # figures were unjudged beside them —
  # context_window "banana", a non-boolean
  # context_window_defaulted (true on debug/chat,
  # which never default), and offer "banana" beside
  # four ready roles scored 9/9. Wave 131 batch C:
  # offline_fallback "banana" (not True, so it
  # passed), catalog_replay_pending "banana",
  # refreshed_at numeric, negative readiness ages,
  # a numeric ticket size / offer note, and an
  # invisible-only role model scored 9/9 beside them.
  # Wave 132 batch C: refreshed_at "banana", a
  # never_observed basis stating a last-success age
  # (the router states that age null on that basis),
  # and invisible-only name/class/ticket/offer-note
  # scored 9/9 beside them. Wave 133 batch C:
  # refreshed_at "9999-99-99T99:99:99Z" (digit-shaped,
  # no such instant), a recommended_ticket_size on
  # boss/debug/chat (only code states one), and a
  # context_window_defaulted true beside a context
  # that is not the documented default scored 9/9.
  # Wave 134 batch C: refreshed_at on 31 February
  # and a grant_tokens_total riding a free_tier
  # offer (a grant states only on one-time credit,
  # and never zero) scored 9/9 beside them. Wave 135
  # batch C: refreshed_at in year 2999 with second 60
  # and a "banana" suffix (the stamp is exactly
  # YYYY-MM-DDTHH:MM:SSZ, now), a quality_score of
  # 0.1234 (scores state in milli steps) scored 9/9.
  # Wave 146 batch C: a last_error_status of 200
  # (an error that succeeded) and a status stated
  # beside a null age (the pair states together or
  # not at all) scored 9/9 beside them.
  READY="$(printf '%s' "$BODY" | json_get "(lambda vis: isinstance(d,dict) and not d.get('error') and type(d.get('offline_fallback_recommended')) in (bool,type(None)) and d.get('offline_fallback_recommended') is not True and type(d.get('catalog_replay_pending')) in (bool,type(None)) and (lambda ts: ts is None or (isinstance(ts,str) and len(ts) == 20 and ts[4] == '-' and ts[7] == '-' and ts[10] == 'T' and ts[13] == ':' and ts[16] == ':' and ts[19] == 'Z' and time.time() - 86400 <= calendar.timegm((int(ts[:4]),int(ts[5:7]),int(ts[8:10]),int(ts[11:13]),int(ts[14:16]),int(ts[17:19]))) <= time.time() + 604800 and ts[:4].isdigit() and ts[5:7].isdigit() and ts[8:10].isdigit() and ts[11:13].isdigit() and ts[14:16].isdigit() and ts[17:19].isdigit() and 1 <= int(ts[5:7]) <= 12 and 1 <= int(ts[8:10]) <= 31 and int(ts[11:13]) <= 23 and int(ts[14:16]) <= 59 and int(ts[17:19]) <= 59 and int(ts[8:10]) <= (29 if int(ts[5:7]) == 2 and int(ts[:4]) % 4 == 0 and (int(ts[:4]) % 100 != 0 or int(ts[:4]) % 400 == 0) else 28 if int(ts[5:7]) == 2 else 30 if int(ts[5:7]) in (4,6,9,11) else 31)))(d.get('refreshed_at')) and isinstance(d.get('roles'),dict) and set(d.get('roles',{})) == {'boss','code','debug','chat'} and all(isinstance(v,dict) and isinstance(v.get('model'),str) and v.get('model').strip(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0') and v.get('status')=='ready' and isinstance(v.get('readiness'),dict) and v['readiness'].get('basis') in ('observed_success','observed_success_not_ready_member','evidence_unavailable','never_observed') and v['readiness'].get('retry_after_secs') is None and not (v['readiness'].get('basis') in ('never_observed','evidence_unavailable','observed_success_not_ready_member') and v['readiness'].get('last_success_age_secs') is not None) and (v['readiness'].get('last_success_age_secs') is None or (type(v['readiness'].get('last_success_age_secs')) is int and 0 <= v['readiness'].get('last_success_age_secs') <= 3155760000)) and (v['readiness'].get('last_error_age_secs') is None or (type(v['readiness'].get('last_error_age_secs')) is int and 0 <= v['readiness'].get('last_error_age_secs') <= 3155760000)) and (('last_error_status' not in v['readiness'] or 'last_error_age_secs' not in v['readiness']) or (v['readiness'].get('last_error_status') is None) == (v['readiness'].get('last_error_age_secs') is None)) and (v['readiness'].get('last_error_status') is None or (type(v['readiness'].get('last_error_status')) is int and 300 <= v['readiness'].get('last_error_status') <= 599)) and v.get('tier') in (None,'weak','standard','strong') and (v.get('quality_score') is None or (type(v.get('quality_score')) in (int,float) and 0 <= v.get('quality_score') <= 1 and abs(v.get('quality_score') * 1000 - round(v.get('quality_score') * 1000)) < 0.000001)) and (v.get('context_window') is None or (type(v.get('context_window')) is int and 0 < v.get('context_window') <= 1000000000)) and type(v.get('context_window_defaulted')) in (bool,type(None)) and (r in ('boss','code') or v.get('context_window_defaulted') is not True) and vis(v.get('name')) and vis(v.get('class')) and vis(v.get('recommended_ticket_size')) and (r == 'code' or v.get('recommended_ticket_size') is None) and (v.get('context_window_defaulted') is not True or v.get('context_window') == (131072 if r == 'boss' else 65536)) and (v.get('offer') is None or (isinstance(v.get('offer'),dict) and v['offer'].get('type') in ('one_time_credit','free_tier','card_or_deposit','unknown') and (v['offer'].get('grant_tokens_total') is None or (v['offer'].get('type') == 'one_time_credit' and type(v['offer'].get('grant_tokens_total')) is int and 0 < v['offer'].get('grant_tokens_total') <= 1000000000000000)) and vis(v['offer'].get('note')))) for r,v in d.get('roles',{}).items()))(lambda s: s is None or (isinstance(s,str) and (not s or bool(set(s) - set(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0')))))")"
  # Closed assignment vocabulary (wave 141 batch
  # C, health_keys_ok twin): invented top-level /
  # role / readiness / offer fields scored 9/9.
  ASSIGN_KEYS="$(printf '%s' "$BODY" | json_get "isinstance(d,dict) and set(d) <= {'roles','refreshed_at','offline_fallback_recommended','catalog_replay_pending','error'} and isinstance(d.get('roles'),dict) and all(isinstance(v,dict) and set(v) <= {'model','name','class','tier','quality_score','offer','context_window','context_window_defaulted','recommended_ticket_size','status','readiness'} and (v.get('readiness') is None or (isinstance(v.get('readiness'),dict) and set(v['readiness']) <= {'basis','last_success_age_secs','last_error_status','last_error_age_secs','retry_after_secs'})) and (v.get('offer') is None or (isinstance(v.get('offer'),dict) and set(v['offer']) <= {'type','grant_tokens_total','note'})) for v in d.get('roles',{}).values())")"
  echo "     $(sanitize_display "$SUMMARY")"
  # Wave 136 batch C: the assignment and catalog
  # steps never met, so ready roles naming a model
  # no catalog entry states (and a catalog with no
  # entry for the model being proved) scored 9/9.
  ASSIGN_MODELS="$(printf '%s' "$BODY" | json_get "'\\n'.join(sorted({v.get('model') for v in d.get('roles',{}).values() if isinstance(v,dict) and isinstance(v.get('model'),str)})) if isinstance(d,dict) and isinstance(d.get('roles'),dict) else ''")"
  ASSIGN_ROLES="$(printf '%s' "$BODY" | json_get "json.dumps({k: {f: v[f] for f in ('model', 'name', 'tier', 'quality_score', 'offer', 'status', 'readiness') if f in v} for k, v in d.get('roles', {}).items() if isinstance(v, dict)}) if isinstance(d, dict) and isinstance(d.get('roles'), dict) else '{}'")"
  # Wave 168 batch C: capture each role model's
  # stated context_window for the context fit
  # below (the assignment figure beside the
  # catalog limit, judged where usage meets it).
  # Wave 169 batch C: the capture was a dict by
  # model, so when several roles named the same
  # model the last role's figure silently won -
  # boss/code stating a context of 4 beside
  # debug/chat stating 128000 for the same model
  # scored 9/9 against a 5-token prompt, while
  # the same figure on debug/chat failed. The
  # smallest stated figure for a model is the
  # one usage must fit, whichever role states it.
  ASSIGN_CONTEXTS="$(printf '%s' "$BODY" | json_get "json.dumps((lambda pairs: {m: min(c for mm, c in pairs if mm == m) for m in {mm for mm, c in pairs}})([(v['model'], v['context_window']) for v in d.get('roles',{}).values() if isinstance(v,dict) and isinstance(v.get('model'),str) and type(v.get('context_window')) is int])) if isinstance(d,dict) and isinstance(d.get('roles'),dict) else '{}'")"
  ASSIGN_REFRESHED="$(printf '%s' "$BODY" | json_get "calendar.timegm((int(d['refreshed_at'][:4]),int(d['refreshed_at'][5:7]),int(d['refreshed_at'][8:10]),int(d['refreshed_at'][11:13]),int(d['refreshed_at'][14:16]),int(d['refreshed_at'][17:19]))) if isinstance(d,dict) and isinstance(d.get('refreshed_at'),str) and len(d.get('refreshed_at'))==20 and (d['refreshed_at'][:4]+d['refreshed_at'][5:7]+d['refreshed_at'][8:10]+d['refreshed_at'][11:13]+d['refreshed_at'][14:16]+d['refreshed_at'][17:19]).isdigit() else ''")"
  # Wave 151 batch C: refreshed_at is this process's
  # catalog refresh, so it cannot precede the process
  # start health states; wave 145 judged that floor
  # only through the catalog created figure, so a
  # catalog stating no created beside a refresh an
  # hour before the stated start scored 9/9. The
  # 300s slack matches the wave-145 meet.
  if [ -n "${HEALTH_STARTED:-}" ] && [ -n "$ASSIGN_REFRESHED" ] \
      && ! awk -v r="$ASSIGN_REFRESHED" -v h="$HEALTH_STARTED" \
          'BEGIN { exit !(r >= h - 300) }'; then
    READY=False
  fi
  # Wave 152 batch C: the floor above had no ceiling
  # twin. A stated start anchors the router clock to
  # this clock (health judges the start at most 300s
  # ahead), so a refreshed_at six days in the future
  # beside that start is not this process's refresh,
  # yet scored 9/9 inside the generic week bound.
  # Absent start keeps the week bound (older stubs
  # state no anchor, clock skew stays tolerated).
  if [ -n "${HEALTH_STARTED:-}" ] && [ -n "$ASSIGN_REFRESHED" ] \
      && ! awk -v r="$ASSIGN_REFRESHED" -v n="$(date +%s)" \
          'BEGIN { exit !(r <= n + 300) }'; then
    READY=False
  fi
  # Wave 155 batch C: readiness ages are in-process
  # health evidence (persisted success states a null
  # age), so a last-success/last-error age past the
  # process age the stated/implied start states is a
  # figure no ready role here can carry, yet a six-day
  # age beside a process started now scored 9/9.
  if [ -n "${HEALTH_STARTED:-}" ]; then
    ASSIGN_MAX_AGE="$(printf '%s' "$BODY" | json_get "max([v['readiness'].get(k) for v in d.get('roles',{}).values() if isinstance(v,dict) and isinstance(v.get('readiness'),dict) for k in ('last_success_age_secs','last_error_age_secs') if type(v['readiness'].get(k)) is int] or ['']) if isinstance(d,dict) and isinstance(d.get('roles'),dict) else ''")"
    if [ -n "$ASSIGN_MAX_AGE" ] && ! awk -v a="$ASSIGN_MAX_AGE" -v h="$HEALTH_STARTED" -v n="$(date +%s)" \
        'BEGIN { exit !(a <= n - h + 300) }'; then
      READY=False
    fi
  fi
  # Wave 160 batch C: the always-stated assignment
  # figures stated null scored 9/9 beside the judged
  # ones - boss/code context_window (always numeric
  # beside a present model, the documented default
  # included), the code recommended_ticket_size,
  # class, context_window_defaulted, refreshed_at,
  # and the two top-level flags. A stated null is a
  # claim the router never makes (wave 149 pattern);
  # an absent field stays tolerated for older stubs,
  # and debug/chat context_window null stays honest
  # (unknown context states null there).
  ASSIGN_STATED="$(printf '%s' "$BODY" | json_get "(lambda roles: isinstance(d,dict) and all(d.get(k) is not None for k in ('refreshed_at','offline_fallback_recommended','catalog_replay_pending') if k in d) and isinstance(roles,dict) and all(isinstance(v,dict) and ('class' not in v or (isinstance(v.get('class'),str) and bool(v.get('class').strip()))) and ('context_window_defaulted' not in v or type(v.get('context_window_defaulted')) is bool) and (r not in ('boss','code') or 'context_window' not in v or (type(v.get('context_window')) is int and v.get('context_window') > 0)) and (r != 'code' or 'recommended_ticket_size' not in v or (isinstance(v.get('recommended_ticket_size'),str) and bool(v.get('recommended_ticket_size').strip()))) for r,v in roles.items()))(d.get('roles') if isinstance(d,dict) else None)")"
  BODY_STAMP="$ASSIGN_REFRESHED"; BODY_STAMP_KIND="refresh"
  [ "$READY" = True ] && [ "$ASSIGN_KEYS" = True ] && [ "$ASSIGN_STATED" = True ] && headers_ok application/json plain-assignment "$(printf '%s' "$BODY" | wc -c)" && pass "assignment all roles ready" || fail "assignment roles not all ready"
fi

# 3. Catalog counts: models, stated tier, stated latency.
BODY="$(req GET /v1/models)"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" != 200 ]; then
  fail "models status=$STATUS"
else
  # Presence, not truthiness (wave 101 batch C): a measured
  # p50 of 0 ms (sub-millisecond local model) is a stated
  # figure, and `if m.get(...)` silently uncounted it —
  # unknown is null, never zero. Wave 127 batch C:
  # presence alone counted junk as stated figures
  # (tier false/{}/"" and latency "fast"/-5/true all
  # counted, and duplicate ids inflated the model
  # count), so the printed counts a launch quote
  # would cite were numbers no catalog stated. Only
  # a real tier name and a finite non-negative
  # latency count (wave 128 batch C: Infinity
  # parses in Python json and inf >= 0, so a junk
  # figure counted as stated), and a stated-but-invalid figure
  # or a duplicate id fails the catalog step below.
  COUNTS="$(printf '%s' "$BODY" | json_get "f\"{len(d.get('data',[])) if isinstance(d,dict) and isinstance(d.get('data'),list) else 0} models, tier {sum(1 for m in d.get('data',[]) if isinstance(m,dict) and m.get('tier') in ('weak','standard','strong')) if isinstance(d,dict) and isinstance(d.get('data'),list) else 0}, latency {sum(1 for m in d.get('data',[]) if isinstance(m,dict) and type(m.get('latency_p50_ms')) is int and m.get('latency_p50_ms') >= 0) if isinstance(d,dict) and isinstance(d.get('data'),list) else 0}\"")"
  echo "     $COUNTS"
  # Every entry must carry a real id and no error
  # envelope may ride beside the list (wave 122
  # batch C): junk entries counted toward a PASS
  # the catalog never earned. Wave 130 batch C:
  # only tier/latency were judged, so an entry
  # stating object "banana", quality_score 99,
  # success_rate 5, samples -3 (successes above
  # samples), context_length -1, free "banana" and
  # negative prices scored 9/9 — stated figures no
  # catalog states, the assignment twin wave 129
  # judged for tier/quality. Wave 131 batch C: the
  # top-level object "banana" / has_more "banana",
  # numeric owned_by/name/quality_source, string
  # capabilities/effort_levels, numeric combo
  # members, negative unit prices, a string
  # data_policy, negative observed-limit figures,
  # and an invisible-only id scored 9/9 beside them.
  # Wave 132 batch C: has_more true on the
  # unpaginated fetch (a truncated catalog) with
  # first/last ids naming other entries, invented
  # or duplicated capabilities/effort levels, blank
  # or duplicated combo members, max_output above
  # context_length, a success_rate contradicting
  # success_samples/samples, remaining above the
  # observed limit, a data_policy stating training
  # "banana" / retention "banana" / empty regions,
  # and an empty unit_price_micros object scored
  # 9/9 beside them. Wave 133 batch C: capabilities
  # stating tools/vision beside supports_tools /
  # supports_vision false (the router strips exactly
  # that contradiction), free true beside a positive
  # price or a one-time-credit offer (a known price
  # wins over the free flag; a grant is never
  # known-free), a combo naming itself as a member,
  # and a combo entry stating effort_levels / name /
  # quality_source (combos advertise none of the
  # three) scored 9/9 beside them.
  CATALOG_OK="$(printf '%s' "$BODY" | json_get "(lambda rate,count,pos,flag,vis: isinstance(d,dict) and not d.get('error') and d.get('object') in (None,'list') and d.get('has_more') is not True and type(d.get('has_more')) in (bool,type(None)) and (d.get('first_id') is None or isinstance(d.get('first_id'),str)) and (d.get('last_id') is None or isinstance(d.get('last_id'),str)) and isinstance(d.get('data'),list) and bool(d.get('data')) and (d.get('first_id') is None or (isinstance(d['data'][0],dict) and d.get('first_id') == d['data'][0].get('id'))) and (d.get('last_id') is None or (isinstance(d['data'][-1],dict) and d.get('last_id') == d['data'][-1].get('id'))) and len({m.get('id') for m in d.get('data',[]) if isinstance(m,dict)}) == len(d.get('data',[])) and all(isinstance(m,dict) and isinstance(m.get('id'),str) and m.get('id').strip(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0') and m.get('object') in (None,'model') and m.get('tier') in (None,'weak','standard','strong') and (m.get('latency_p50_ms') is None or (type(m.get('latency_p50_ms')) is int and m.get('latency_p50_ms') >= 0)) and rate(m.get('quality_score')) and rate(m.get('success_rate')) and count(m.get('samples')) and count(m.get('success_samples')) and not (type(m.get('samples')) is int and type(m.get('success_samples')) is int and m.get('success_samples') > m.get('samples')) and not (type(m.get('context_length')) is int and type(m.get('max_output')) is int and m.get('max_output') > m.get('context_length')) and not (type(m.get('samples')) is int and m.get('samples') > 0 and type(m.get('success_samples')) is int and type(m.get('success_rate')) in (int,float) and abs(m.get('success_rate') - m.get('success_samples') / m.get('samples')) > 0.001) and pos(m.get('context_length')) and pos(m.get('max_output')) and flag(m.get('free')) and flag(m.get('supports_tools')) and flag(m.get('supports_vision')) and count(m.get('created')) and pos(m.get('ttft_samples')) and pos(m.get('throughput_samples')) and count(m.get('rpm_used')) and pos(m.get('rpm_limit')) and count(m.get('rpm_reset_after_ms')) and (m.get('ttft_p50_ms') is None or (type(m.get('ttft_p50_ms')) is int and m.get('ttft_p50_ms') >= 0)) and (m.get('throughput_p50_tps_milli') is None or (type(m.get('throughput_p50_tps_milli')) is int and m.get('throughput_p50_tps_milli') >= 0)) and (m.get('price_micros') is None or (isinstance(m.get('price_micros'),dict) and count(m['price_micros'].get('prompt')) and m['price_micros'].get('prompt') is not None and count(m['price_micros'].get('completion')) and m['price_micros'].get('completion') is not None)) and (m.get('offer') is None or (isinstance(m.get('offer'),dict) and m['offer'].get('type') in ('one_time_credit','free_tier','card_or_deposit','unknown') and count(m['offer'].get('grant_tokens_total')) and vis(m['offer'].get('note')))) and (m.get('owned_by') is None or (vis(m.get('owned_by')) and m.get('owned_by') != '')) and vis(m.get('name')) and vis(m.get('quality_source')) and not (m.get('supports_tools') is False and isinstance(m.get('capabilities'),list) and 'tools' in m.get('capabilities')) and not (m.get('supports_vision') is False and isinstance(m.get('capabilities'),list) and 'vision' in m.get('capabilities')) and not (m.get('free') is True and isinstance(m.get('price_micros'),dict) and any(type(m['price_micros'].get(k)) is int and m['price_micros'].get(k) > 0 for k in ('prompt','completion'))) and not (m.get('free') is True and isinstance(m.get('offer'),dict) and m['offer'].get('type') == 'one_time_credit') and not (isinstance(m.get('models'),list) and m.get('id') in m.get('models')) and (m.get('owned_by') != 'combo' or (isinstance(m.get('models'),list) and bool(m.get('models')) and m.get('effort_levels') is None and m.get('name') is None and m.get('quality_source') is None)) and (m.get('capabilities') is None or (isinstance(m.get('capabilities'),list) and all(x in ('tools','vision','audio_input','video_input','pdf','embeddings','rerank','moderations','audio_speech','audio_transcriptions','audio_translations','images_generations','images_edits') for x in m.get('capabilities')) and len(set(m.get('capabilities'))) == len(m.get('capabilities')))) and (m.get('effort_levels') is None or (isinstance(m.get('effort_levels'),list) and all(x in ('minimal','low','medium','high','xhigh') for x in m.get('effort_levels')) and len(set(m.get('effort_levels'))) == len(m.get('effort_levels')))) and (m.get('models') is None or (isinstance(m.get('models'),list) and all(isinstance(x,str) and x != '' and x == x.strip() and vis(x) for x in m.get('models')) and len(set(m.get('models'))) == len(m.get('models')))) and (m.get('unit_price_micros') is None or (isinstance(m.get('unit_price_micros'),dict) and all(k in m['unit_price_micros'] and count(m['unit_price_micros'].get(k)) for k in ('image','speech_char','transcription_second','search_unit')))) and (m.get('data_policy') is None or (isinstance(m.get('data_policy'),dict) and type(m['data_policy'].get('training')) in (bool,type(None)) and m['data_policy'].get('retention') in (None,'zero','safety_only','retained') and pos(m['data_policy'].get('retention_days')) and (m['data_policy'].get('retention_days') is None or m['data_policy'].get('retention') == 'retained') and (m['data_policy'].get('regions') is None or (isinstance(m['data_policy'].get('regions'),list) and bool(m['data_policy'].get('regions')) and all(isinstance(x,str) and x and len(x) <= 64 and all(ch.isalnum() and ch.isascii() or ch in '-_.' for ch in x) for x in m['data_policy'].get('regions')) and len(set(m['data_policy'].get('regions'))) == len(m['data_policy'].get('regions')))) and vis(m['data_policy'].get('source')) and (m['data_policy'].get('as_of') is None or (isinstance(m['data_policy'].get('as_of'),str) and len(m['data_policy'].get('as_of')) == 10 and m['data_policy'].get('as_of')[4] == '-' and m['data_policy'].get('as_of')[7] == '-' and m['data_policy'].get('as_of')[:4].isdigit() and m['data_policy'].get('as_of')[5:7].isdigit() and m['data_policy'].get('as_of')[8:].isdigit())) and m['data_policy'].get('declared_by') in (None,'operator'))) and (m.get('observed_limit') is None or (isinstance(m.get('observed_limit'),dict) and all(count(m['observed_limit'].get(k)) for k in ('limit_requests','remaining_requests','limit_tokens','remaining_tokens','reset_after_ms','reset_tokens_after_ms','retry_after_ms','reset_in_ms','age_ms','observed_at_ms')) and type(m['observed_limit'].get('reset_clamped')) in (bool,type(None)) and type(m['observed_limit'].get('reset_tokens_clamped')) in (bool,type(None)) and not (type(m['observed_limit'].get('limit_requests')) is int and type(m['observed_limit'].get('remaining_requests')) is int and m['observed_limit'].get('remaining_requests') > m['observed_limit'].get('limit_requests')) and not (type(m['observed_limit'].get('limit_tokens')) is int and type(m['observed_limit'].get('remaining_tokens')) is int and m['observed_limit'].get('remaining_tokens') > m['observed_limit'].get('limit_tokens')))) for m in d.get('data',[])))(lambda x: x is None or (type(x) in (int,float) and 0 <= x <= 1), lambda x: x is None or (type(x) is int and x >= 0), lambda x: x is None or (type(x) is int and x > 0), lambda x: type(x) in (bool,type(None)), lambda s: s is None or (isinstance(s,str) and (not s or bool(set(s) - set(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0')))))")"
  # Wave 134 batch C: the relations between catalog
  # entries and between an entry's own figures were
  # unjudged beside them, and a stub stating ids out
  # of the sorted order the listing emits, entries
  # disagreeing on `created` (one process start), an
  # owned_by that is not the id's provider prefix, a
  # combo naming a member no entry states (or a
  # concrete entry stating members), capabilities
  # tools beside supports_tools null (the listing
  # folds the capability into the tri-state), free
  # null/false beside a zero price or free null
  # beside a positive one, a grant on a free-tier
  # offer, ttft_samples with no ttft p50 (or a p50
  # with no sample count), a combo stating rpm /
  # observed-limit figures (combos state null;
  # members carry their own), an rpm reset with no
  # limit, effort levels out of ladder order, a
  # data-policy as_of on 31 February, and a combo
  # whose context/tier/quality/capabilities/free/
  # price contradict the guarantee aggregation over
  # the members it names scored a full 9/9. Wave 135
  # batch C: a created in year 2286 (the process
  # start), a quality_score off the milli grid, a
  # fractional latency p50 (figures state whole), a
  # success_samples with no success_rate beside it
  # (measured figures state whole-block), ttft
  # figures with no measured samples behind them,
  # and an rpm reset past the 60s window scored 9/9.
  CATALOG_REL="$(printf '%s' "$BODY" | PROOF_MODEL_VALUE="$MODEL" ASSIGN_MODELS_VALUE="$ASSIGN_MODELS" ASSIGN_ROLES_VALUE="$ASSIGN_ROLES" HEALTH_STARTED_VALUE="${HEALTH_STARTED:-}" ASSIGN_REFRESHED_VALUE="${ASSIGN_REFRESHED:-}" python3 -c '
import calendar, json, os, sys, time
try:
    d = json.load(sys.stdin)
    data = d["data"]
    assert isinstance(data, list) and data
    ids = [m["id"] for m in data]
    assert ids == sorted(ids), ids
    # Closed catalog vocabulary (wave 141 batch C,
    # health_keys_ok twin): invented top-level /
    # entry / nested fields (an rpm_remaining or
    # credits figure the listing never states)
    # scored 9/9 beside the judged figures.
    assert set(d) <= {"object", "data", "has_more",
                      "first_id", "last_id", "error"}, d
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
    for m in data:
        assert set(m) <= known_catalog_keys, m
        for field, known in known_nested_keys.items():
            nested = m.get(field)
            assert nested is None or (
                isinstance(nested, dict)
                and set(nested) <= known), m
    # Wave 149 batch B (stranger rehearsal): the
    # always-stated identity fields stated null, a
    # padded catalog id, a provenance-only data
    # policy, and a figure-less observed limit each
    # scored 9/9. The listing always states object
    # "list" / entry object "model", a numeric
    # created (the process start), a string owned_by,
    # and a capabilities list; ids never carry
    # padding or control characters (combo members
    # already judge the same); a data policy states
    # at least one routing field (training /
    # retention / regions - source/as_of alone is
    # provenance, rejected at declaration) with
    # declared_by "operator"; and an observed limit
    # always states observed_at_ms beside at least
    # one limit/remaining/reset figure (a header set
    # stating none parses to no observation at all).
    # Absent fields stay tolerated for older stubs;
    # a stated null is a claim the listing never
    # makes (the wave-148 rpm_used rule).
    if "object" in d:
        assert d["object"] == "list", d
    for m in data:
        assert m["id"] == m["id"].strip(), m
        assert all(ord(ch) >= 32 and ord(ch) != 127
                   for ch in m["id"]), m
        if "object" in m:
            assert m["object"] == "model", m
        if "created" in m:
            assert type(m["created"]) is int, m
        if "owned_by" in m:
            assert isinstance(m["owned_by"], str) \
                and m["owned_by"].strip(), m
        if "capabilities" in m:
            assert isinstance(m["capabilities"], list), m
        # Wave 162 batch C: free is an always-stated
        # boolean in the listing; stated null beside
        # no price scored 9/9 (the price relations
        # below judge it only beside a stated price).
        if "free" in m:
            assert type(m["free"]) is bool, m
        _policy = m.get("data_policy")
        if isinstance(_policy, dict):
            assert (_policy.get("training") is not None
                    or _policy.get("retention") is not None
                    or _policy.get("regions")), m
            if "declared_by" in _policy:
                assert _policy["declared_by"] == "operator", m
        _observed = m.get("observed_limit")
        if isinstance(_observed, dict):
            assert type(_observed.get("observed_at_ms")) \
                is int, m
            assert any(
                type(_observed.get(_k)) is int
                for _k in ("limit_requests",
                           "remaining_requests",
                           "limit_tokens",
                           "remaining_tokens",
                           "reset_after_ms",
                           "reset_tokens_after_ms",
                           "retry_after_ms")), m
    # The catalog states the model being proved
    # (the full id, which may itself carry a
    # `:free` suffix, or a variant suffix naming
    # its base entry; a role name is addressed
    # through assignment)
    # and every ready role model (wave 136).
    want = os.environ["PROOF_MODEL_VALUE"]
    assert want in ids or want.split(":", 1)[0] in ids \
        or want in ("boss", "code", "debug", "chat"), ids
    for role_model in filter(None, os.environ.get(
            "ASSIGN_MODELS_VALUE", "").splitlines()):
        assert role_model in ids, role_model
    # The stated tier / quality / offer / name of a
    # role are its catalog entry figures (an alias
    # reports its target figures; wave 137 batch C:
    # a role stating tier weak / quality 0.111 / a
    # one-time offer / another name beside the
    # strong / 0.999 / no offer / real name scored
    # 9/9, because the steps only met on the model
    # id). A field the role omits stays tolerated
    # for older stubs; a stated one must agree.
    try:
        assign_roles = json.loads(os.environ.get(
            "ASSIGN_ROLES_VALUE", "{}"))
    except Exception:
        assign_roles = {}
    catalog_by_id = {m["id"]: m for m in data}
    for role in assign_roles.values():
        if not isinstance(role, dict):
            continue
        entry = catalog_by_id.get(role.get("model"))
        if entry is None:
            continue
        resolved = entry
        members = entry.get("models")
        if (entry.get("owned_by") == "alias"
                and isinstance(members, list) and members
                and members[0] in catalog_by_id):
            resolved = catalog_by_id[members[0]]
        for field in ("tier", "quality_score"):
            if field in role:
                assert role[field] == resolved.get(field), \
                    (field, role, resolved)
        if "offer" in role:
            def offer_shape(offer):
                if not isinstance(offer, dict):
                    return offer
                return {key: offer.get(key) for key in (
                    "type", "grant_tokens_total", "note")}
            assert offer_shape(role["offer"]) == \
                offer_shape(resolved.get("offer")), \
                (role, resolved)
        if "name" in role:
            assert role["name"] in (
                entry.get("name"), resolved.get("name")), \
                (role, entry, resolved)
        # Wave 148 batch C (upstream-instability
        # labelling): the assignment readiness basis and
        # the catalog live figures never met, so a
        # ready role claiming never_observed /
        # evidence_unavailable beside a measured
        # trailing-24h success block on the same model
        # (or a combo member), and a ready role whose
        # every member stated an exhausted rpm window
        # (the all-free-cooling shape), scored 9/9. A
        # measured success grounds observed success; an
        # rpm-exhausted member is rate-limited, never
        # the ready member. Absent figures stay
        # tolerated for older stubs.
        _members = entry.get("models")
        if isinstance(_members, list) and _members:
            _pool = [catalog_by_id[x] for x in _members
                     if x in catalog_by_id]
        else:
            _pool = [entry]
        _basis = (role.get("readiness") or {}).get("basis") \
            if isinstance(role.get("readiness"), dict) else None
        if _basis in ("never_observed",
                      "evidence_unavailable"):
            assert not any(
                type(x.get("success_samples")) is int
                and x["success_samples"] > 0
                for x in _pool + [entry]), (role, entry)
        if role.get("status") == "ready" and _pool:
            assert not all(
                type(x.get("rpm_used")) is int
                and type(x.get("rpm_limit")) is int
                and x["rpm_limit"] > 0
                and x["rpm_used"] >= x["rpm_limit"]
                for x in _pool), (role, entry)
    assert len({m.get("created") for m in data
                if m.get("created") is not None}) <= 1
    # Wave 150 batch C: created is the process start,
    # yet a catalog stating created 0 (epoch, decades
    # before the router existed) scored 9/9 beside the
    # upper bound wave 135 judged; the completion and
    # health-start figures already floor at 2000.
    # Wave 153 batch C: that upper bound stayed at the
    # generic week while the health-stated start is
    # judged at most 300s ahead, so a catalog stating
    # the process start six days in the future (health
    # stating no start, every other figure future
    # beside it) scored 9/9; a stated start states the
    # same bound whichever surface states it.
    assert all(m.get("created") is None
               or 946684800 <= m["created"]
               <= time.time() + 300
               for m in data)
    # Wave 145 batch C: created is the process
    # start, the same instant health states as
    # started_at and the floor the assignment
    # refreshed_at cannot precede; the surfaces
    # never met, so a catalog created a month
    # before the health start (or an assignment
    # refreshed an hour before the process
    # started) scored 9/9.
    created_values = {m.get("created") for m in data
                      if type(m.get("created")) is int}
    if len(created_values) == 1:
        created = next(iter(created_values))
        for env_key, slack in (
                ("HEALTH_STARTED_VALUE", 300),):
            stated = os.environ.get(env_key) or ""
            if stated.replace(".", "", 1).isdigit():
                assert abs(float(stated) - created) <= slack, \
                    (env_key, stated, created)
        # Wave 155 batch C (assignment twin): readiness
        # ages past the process age the catalog created
        # figure states, health stating no start.
        for _role in assign_roles.values():
            if not isinstance(_role, dict):
                continue
            _readiness = _role.get("readiness")
            if not isinstance(_readiness, dict):
                continue
            for _key in ("last_success_age_secs",
                         "last_error_age_secs"):
                _age = _readiness.get(_key)
                if type(_age) is int:
                    assert _age <= time.time() - created + 300, \
                        (_key, _age, created)
        refreshed = os.environ.get(
            "ASSIGN_REFRESHED_VALUE") or ""
        if refreshed.isdigit():
            assert int(refreshed) >= created - 300, \
                (refreshed, created)
            # Wave 153 batch C: ceiling twin of the
            # floor above; the assignment step judges
            # the refreshed ceiling only beside a
            # health-stated start (it runs before the
            # catalog), so a refreshed_at six days
            # ahead beside a catalog created stating
            # the start scored 9/9.
            assert int(refreshed) <= time.time() + 300, \
                (refreshed, created)
    by_id = {m["id"]: m for m in data}
    ladder = ["minimal", "low", "medium", "high", "xhigh"]
    for m in data:
        owned = m.get("owned_by")
        if owned not in (None, "combo", "alias"):
            assert m["id"].startswith(owned + "/"), m
        members = m.get("models")
        if members is not None:
            assert owned in ("combo", "alias"), m
            assert all(x in by_id for x in members), m
            # Wave 147 batch C: a combo member is a
            # concrete provider/model, never another
            # combo or an alias (validation rejects
            # both, and the generated auto chains are
            # combos), yet a combo naming either as
            # its member scored 9/9.
            if owned == "combo":
                assert all(
                    by_id[x].get("owned_by")
                    not in ("combo", "alias")
                    for x in members), m
        caps = m.get("capabilities") or []
        if "tools" in caps:
            assert m.get("supports_tools") is True, m
        if "vision" in caps:
            assert m.get("supports_vision") is True, m
        price = m.get("price_micros")
        offer = m.get("offer") or {}
        if isinstance(price, dict):
            sides = [price.get("prompt"), price.get("completion")]
            if any(type(x) is int and x > 0 for x in sides):
                assert m.get("free") is False, m
            elif all(x == 0 for x in sides):
                assert offer.get("type") not in (
                    "one_time_credit", "unknown"), m
                assert m.get("free") is True, m
        if offer.get("grant_tokens_total") is not None:
            assert offer.get("type") == "one_time_credit", m
            assert offer["grant_tokens_total"] > 0, m
        for p50, count in (("ttft_p50_ms", "ttft_samples"),
                           ("throughput_p50_tps_milli",
                            "throughput_samples")):
            assert (m.get(p50) is None) == (m.get(count) is None), m
            # Wave 146 batch C: ttft/throughput are
            # measured-only figures, yet they rode a
            # stated block (samples/success stated,
            # success_samples null) and scored 9/9;
            # a measured aggregate always states its
            # success_samples beside them.
            if m.get(p50) is not None:
                assert m.get("success_samples") is not None, m
            if type(m.get(count)) is int and type(m.get("samples")) is int:
                assert m[count] <= m["samples"], m
        if owned == "combo":
            for key in ("rpm_used", "rpm_limit",
                        "rpm_reset_after_ms", "observed_limit"):
                assert m.get(key) is None, m
        if m.get("rpm_reset_after_ms") is not None:
            assert m.get("rpm_limit") is not None, m
            assert m["rpm_reset_after_ms"] <= 60000, m
            assert type(m.get("rpm_used")) is int \
                and m["rpm_used"] >= 1, m
        # rpm_used states 0 with no configured limit,
        # so a positive count states its limit beside
        # it (wave 136 batch C).
        if type(m.get("rpm_used")) is int \
                and m["rpm_used"] > 0:
            assert m.get("rpm_limit") is not None, m
        # Observed-limit figures state clamped to the
        # 600s horizon, the clamped flag only true at
        # that horizon, and no status-only computed
        # age/reset_in fields ride the catalog (wave
        # 136 batch C).
        observed = m.get("observed_limit")
        if isinstance(observed, dict):
            assert observed.get("age_ms") is None, m
            assert observed.get("reset_in_ms") is None, m
            at = observed.get("observed_at_ms")
            # Wave 150 batch C: an observation taken at
            # epoch 0 stating a million-request window
            # left scored 9/9; a stated observation
            # instant floors at 2000 like created.
            assert at is None or (
                type(at) is int
                and 946684800000 <= at
                <= (time.time() + 604800) * 1000), m
            # Wave 151 batch C: the observation is this
            # process reading, so it cannot
            # precede the process start health states
            # (or the catalog created figure beside
            # it); an observation an hour before the
            # stated start, stating a million-request
            # window left, scored 9/9. An old
            # observation with no reset hint still
            # stands when no start is stated (it never
            # expires by the router rule).
            _started = os.environ.get(
                "HEALTH_STARTED_VALUE") or ""
            _floors = [float(_started)] if \
                _started.replace(".", "", 1).isdigit() \
                else []
            if len(created_values) == 1:
                _floors.append(
                    float(next(iter(created_values))))
            if type(at) is int and _floors:
                assert at >= (max(_floors) - 300) * 1000, m
            # Wave 152 batch C: ceiling twin of the
            # floor above; an observation stamped six
            # days ahead beside a stated start (which
            # anchors the router clock within 300s of
            # this one) scored 9/9. Wave 153 batch C:
            # the catalog created figure states that
            # same start, yet the ceiling keyed only
            # on the health figure, so the observation
            # six days ahead beside created alone
            # scored 9/9.
            if type(at) is int and (_started.replace(
                    ".", "", 1).isdigit()
                    or len(created_values) == 1):
                assert at <= (time.time() + 300) * 1000, m
            for key in ("reset_after_ms",
                        "reset_tokens_after_ms",
                        "retry_after_ms"):
                value = observed.get(key)
                assert value is None or (
                    type(value) is int
                    and value <= 600000), m
            for flag, key in (
                    ("reset_clamped", "reset_after_ms"),
                    ("reset_tokens_clamped",
                     "reset_tokens_after_ms")):
                assert observed.get(flag) in (None, True), m
                if observed.get(flag) is True:
                    assert observed.get(key) == 600000, m
        # Stated catalog figures state bounded facts
        # (wave 138 batch C): a p50 past a day, a
        # context past a billion, sample/price/grant
        # counts past any measured catalog, a policy
        # as_of in year 2999, or retention past a
        # century scored 9/9 beside the bounded
        # figures waves 134-137 judged.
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
                type(value) is int and value <= bound), m
        if isinstance(price, dict):
            assert all(type(price.get(k)) is not int
                       or price[k] <= 1000000000000
                       for k in ("prompt", "completion")), m
        unit = m.get("unit_price_micros")
        if isinstance(unit, dict):
            assert all(type(v) is not int
                       or v <= 1000000000000
                       for v in unit.values()), m
        grant = offer.get("grant_tokens_total")
        assert grant is None or (
            type(grant) is int
            and grant <= 1000000000000000), m
        retention_days = (m.get("data_policy") or {}).get("retention_days")
        assert retention_days is None or (
            type(retention_days) is int
            and retention_days <= 36500), m
        if isinstance(observed, dict):
            for key in ("limit_requests",
                        "remaining_requests",
                        "limit_tokens",
                        "remaining_tokens"):
                value = observed.get(key)
                assert value is None or (
                    type(value) is int
                    and value <= 1000000000000), m
        quality = m.get("quality_score")
        if quality is not None:
            assert abs(quality * 1000
                       - round(quality * 1000)) < 0.000001, m
        if m.get("success_samples") is not None:
            assert type(m.get("samples")) is int \
                and m["samples"] >= 1, m
            assert m.get("success_rate") is not None, m
        # Wave 147 batch C: the measured/stated block
        # boundary itself was unjudged beside the
        # figures inside each block, so a measured
        # block stating successes beside a null
        # latency (the median of those successes) or
        # zero successes beside a stated latency, a
        # stated block with a zero p50 (dropped at
        # ingest, never advertised), a success rate
        # off the milli grid stated rates state on,
        # samples resting on no figure or on zero
        # evidence, a quality source beside no tier
        # or score it could source, regions outside
        # the trimmed/lowercase/sorted normal form,
        # and supports_tools/vision true beside a
        # capability list stating neither (ingest
        # folds the tri-state into the list) each
        # scored 9/9. A combo/alias may state samples
        # alone (members stating different figures
        # aggregate to samples only), so that one
        # relation judges concrete entries only.
        if type(m.get("success_samples")) is int:
            assert (m["success_samples"] > 0) == (
                m.get("latency_p50_ms") is not None), m
        else:
            assert m.get("latency_p50_ms") != 0, m
            _rate = m.get("success_rate")
            if type(_rate) in (int, float):
                assert abs(_rate * 1000
                           - round(_rate * 1000)) < 0.000001, m
            assert m.get("samples") != 0, m
            if owned not in ("combo", "alias"):
                assert not (
                    m.get("samples") is not None
                    and m.get("latency_p50_ms") is None
                    and _rate is None), m
        if m.get("quality_source") is not None:
            assert m.get("tier") is not None or \
                m.get("quality_score") is not None, m
        _regions = (m.get("data_policy") or {}).get("regions")
        if isinstance(_regions, list):
            assert _regions == sorted({
                str(r).strip().lower() for r in _regions}), m
            assert all(r == str(r).strip().lower()
                       for r in _regions), m
        if isinstance(m.get("capabilities"), list):
            if m.get("supports_tools") is True:
                assert "tools" in m["capabilities"], m
            if m.get("supports_vision") is True:
                assert "vision" in m["capabilities"], m
        # Wave 148 batch C (upstream-instability
        # labelling): free true beside an unknown offer
        # (unrecognized vocabulary reads unknown, never
        # known-free) and free null beside a one-time
        # grant (a finite grant reads known-paid),
        # throughput samples above the ttft samples
        # they are a subset of (or stated beside no
        # ttft), an exhausted rpm window stating no
        # reset, a concrete entry stating a null
        # rpm_used (concrete entries always state the
        # number), and an observed limit whose stated
        # horizon already expired (expired limits are
        # not advertised) each scored 9/9.
        if offer.get("type") == "unknown":
            assert m.get("free") is not True, m
        if offer.get("type") == "one_time_credit" \
                and "free" in m:
            assert m.get("free") is False, m
        if type(m.get("throughput_samples")) is int:
            assert type(m.get("ttft_samples")) is int \
                and m["throughput_samples"] \
                <= m["ttft_samples"], m
        if type(m.get("rpm_used")) is int \
                and type(m.get("rpm_limit")) is int \
                and m["rpm_limit"] > 0 \
                and m["rpm_used"] >= m["rpm_limit"] \
                and "rpm_reset_after_ms" in m:
            assert m.get("rpm_reset_after_ms") is not None, m
        if owned not in ("combo", "alias") \
                and "rpm_used" in m:
            assert type(m.get("rpm_used")) is int, m
        if isinstance(observed, dict):
            _at = observed.get("observed_at_ms")
            _horizons = [observed.get(k) for k in (
                "reset_after_ms", "reset_tokens_after_ms",
                "retry_after_ms")
                if type(observed.get(k)) is int]
            if type(_at) is int and _horizons:
                assert _at + max(_horizons) \
                    > (time.time() - 300) * 1000, m
        if (m.get("ttft_p50_ms") is not None
                or m.get("throughput_p50_tps_milli")
                is not None):
            assert type(m.get("samples")) is int \
                and m["samples"] >= 1, m
        levels = m.get("effort_levels") or []
        ranks = [ladder.index(x) for x in levels]
        assert ranks == sorted(ranks), m
        policy = m.get("data_policy") or {}
        as_of = policy.get("as_of")
        if isinstance(as_of, str) and len(as_of) == 10:
            year, month, day = (int(as_of[:4]), int(as_of[5:7]),
                                int(as_of[8:]))
            leap = year % 4 == 0 and (year % 100 != 0
                                      or year % 400 == 0)
            days = [31, 29 if leap else 28, 31, 30, 31, 30,
                    31, 31, 30, 31, 30, 31]
            assert 1 <= month <= 12 and 1 <= day <= days[month - 1], m
            assert calendar.timegm(
                (year, month, day, 0, 0, 0)) \
                <= time.time() + 31622400, m
        if owned == "combo" and members:
            mem = [by_id[x] for x in members]
            for key in ("context_length", "max_output",
                        "quality_score"):
                vals = [x.get(key) for x in mem]
                want = min(vals) if all(v is not None for v in vals) else None
                assert m.get(key) == want, (key, m)
            tiers = [x.get("tier") for x in mem]
            order = ["weak", "standard", "strong"]
            want = (min(tiers, key=order.index)
                    if all(t is not None for t in tiers) else None)
            assert m.get("tier") == want, m
            inter = set(mem[0].get("capabilities") or [])
            for x in mem[1:]:
                inter &= set(x.get("capabilities") or [])
            assert set(caps) == inter, m
            for key in ("supports_tools", "supports_vision", "free"):
                vals = [x.get(key) for x in mem]
                want = (False if any(v is False for v in vals)
                        else True if all(v is True for v in vals)
                        else None)
                assert m.get(key) == want, (key, m)
            prices = [x.get("price_micros") for x in mem]
            want = (prices[0] if prices and all(
                        p == prices[0] for p in prices) else None)
            unit_priced = any(
                isinstance(x.get("unit_price_micros"), dict)
                and any(type(v) is int and v > 0
                        for v in x["unit_price_micros"].values())
                for x in mem)
            assert price == want or (price is None and unit_priced), m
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
            assert _shape(m.get("offer")) == _want_offer, m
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
                m.get("unit_price_micros")) == _want_unit, m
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
                m.get("data_policy")) == _want_policy, m
            if all(x.get("success_samples") is None
                   for x in mem) and \
                    m.get("success_samples") is None:
                _lats = [x.get("latency_p50_ms") for x in mem]
                _want_lat = (max(_lats) if all(
                    type(v) is int for v in _lats) else None)
                assert m.get("latency_p50_ms") == _want_lat, m
                _rates = [x.get("success_rate") for x in mem]
                _want_rate = (min(_rates) if all(
                    type(v) in (int, float)
                    for v in _rates) else None)
                assert m.get("success_rate") == _want_rate, m
                _samples = [x.get("samples") for x in mem]
                _want_samples = (min(_samples) if all(
                    type(v) is int for v in _samples) else None)
                assert m.get("samples") == _want_samples, m
    # Wave 146 batch C: an alias stating members is
    # an alias onto a combo (its models copy the
    # combo members, its figures copy the combo figures,
    # and its rpm/observed figures state null like
    # the combo); an alias naming a concrete entry
    # as its member list, stating rpm beside a combo
    # target, or stating figures contradicting that
    # combo scored 9/9.
    _combos = [x for x in data
               if x.get("owned_by") == "combo"]
    for m in data:
        if m.get("owned_by") != "alias":
            continue
        _members = m.get("models")
        if _members is None:
            # Wave 147 batch C: an alias stating no
            # members resolves to a concrete target
            # (a combo target copies its member list
            # above), and the alias of a concrete target
            # reads its rpm state as a number; copied
            # figures beside a null rpm_used state a
            # target that both resolved and did not,
            # and scored 9/9. A dangling alias states
            # no copied figures at all.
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
                    "samples")), m
                assert not m.get("capabilities"), m
                # Wave 149 batch B: the rpm/observed
                # figures beside that null were
                # unjudged, so an alias stating an
                # rpm_limit or an observed limit
                # beside a null rpm_used (a target
                # that both resolved to a combo,
                # whose figures state null, and to a
                # concrete health entry) scored 9/9.
                for _key in ("rpm_limit",
                             "rpm_reset_after_ms",
                             "observed_limit"):
                    assert m.get(_key) is None, m
            continue
        _target = next(
            (c for c in _combos
             if c.get("models") == _members), None)
        assert _target is not None, m
        for _key in ("rpm_used", "rpm_limit",
                     "rpm_reset_after_ms", "observed_limit"):
            assert m.get(_key) is None, m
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
                    (_field, m, _target)
        # Wave 149 batch B: the stated latency /
        # success-rate / samples block copies the
        # combo target like the figures above, but
        # was unjudged beside them, so an alias
        # stating a latency, rate, or sample count
        # contradicting its combo scored 9/9. Judged
        # only when both state the stated block
        # (success_samples null): a measured alias
        # aggregate is booked under the alias name
        # and may honestly differ from the combo figure.
        if m.get("success_samples") is None and \
                _target.get("success_samples") is None:
            for _field in ("latency_p50_ms",
                           "success_rate", "samples"):
                if _field in m:
                    assert m[_field] == \
                        _target.get(_field), \
                        (_field, m, _target)
    print("True")
except Exception:
    print("False")
')"
  CATALOG_IDS="$(printf '%s' "$BODY" | json_get "json.dumps([m['id'] for m in d.get('data',[]) if isinstance(m,dict) and isinstance(m.get('id'),str)]) if isinstance(d,dict) and isinstance(d.get('data'),list) else '[]'")"
  # Wave 162 batch C: a free entry stating no
  # price declares the zero price; capturing only
  # stated price_micros left its cost unjudged, so
  # cost 7 on a free model scored 9/9.
  CATALOG_PRICES="$(printf '%s' "$BODY" | json_get "json.dumps({m['id']: ([m['price_micros']['prompt'], m['price_micros']['completion']] if isinstance(m.get('price_micros'),dict) and type(m['price_micros'].get('prompt')) is int and type(m['price_micros'].get('completion')) is int else [0, 0]) for m in d.get('data',[]) if isinstance(m,dict) and isinstance(m.get('id'),str) and ((isinstance(m.get('price_micros'),dict) and type(m['price_micros'].get('prompt')) is int and type(m['price_micros'].get('completion')) is int) or m.get('free') is True)}) if isinstance(d,dict) and isinstance(d.get('data'),list) else '{}'")"
  CATALOG_LIMITS="$(printf '%s' "$BODY" | json_get "json.dumps({m['id']: [m.get('context_length') if type(m.get('context_length')) is int else None, m.get('max_output') if type(m.get('max_output')) is int else None] for m in d.get('data',[]) if isinstance(m,dict) and isinstance(m.get('id'),str) and (type(m.get('context_length')) is int or type(m.get('max_output')) is int)}) if isinstance(d,dict) and isinstance(d.get('data'),list) else '{}'")"
  # Wave 170 batch C: capture each combo/alias
  # entry's stated member list for the served
  # meet above.
  CATALOG_MEMBERS="$(printf '%s' "$BODY" | json_get "json.dumps({m['id']: m['models'] for m in d.get('data',[]) if isinstance(m,dict) and isinstance(m.get('id'),str) and m.get('owned_by') in ('combo','alias') and isinstance(m.get('models'),list) and m.get('models') and all(isinstance(x,str) for x in m['models'])}) if isinstance(d,dict) and isinstance(d.get('data'),list) else '{}'")"
  CATALOG_CREATED="$(printf '%s' "$BODY" | json_get "next((m['created'] for m in d.get('data',[]) if isinstance(m,dict) and type(m.get('created')) is int), '') if isinstance(d,dict) and isinstance(d.get('data'),list) else ''")"
  BODY_STAMP="$(printf '%s' "$BODY" | json_get "max([m['observed_limit']['observed_at_ms'] // 1000 for m in d.get('data',[]) if isinstance(m,dict) and isinstance(m.get('observed_limit'),dict) and type(m['observed_limit'].get('observed_at_ms')) is int] or ['']) if isinstance(d,dict) and isinstance(d.get('data'),list) else ''")"
  BODY_STAMP_KIND="refresh"
  [ "$CATALOG_OK" = True ] && [ "$CATALOG_REL" = True ] && headers_ok application/json plain-catalog "$(printf '%s' "$BODY" | wc -c)" && pass "catalog non-empty" || fail "catalog empty or malformed"
fi

# Wave 151 batch C: the stated process start (health
# started_at, or the catalog created figure stating
# the same instant) floors every timestamp the
# inference steps state; a completion/responses/
# stream created years before the stated start is a
# replayed answer, yet scored 9/9 beside the epoch
# floor wave 150 judged. Absent start stays
# tolerated (older stubs state neither figure), and
# the 300s slack covers an upstream clock skew.
# Wave 152 batch C: the ceiling twin - beside a
# health-stated start (judged at most 300s ahead of
# this clock, so the router clock is anchored), a
# completion/responses/stream created, an assignment
# refreshed_at, a catalog observed_at_ms, or a usage
# ts_ms six days in the future scored 9/9 inside the
# generic week bound each figure also carries. Those
# ceilings now sit at this clock plus 300s when the
# start is stated; absent start keeps the week bound.
# Wave 153 batch C: the floor keyed on either stated
# start figure (health started_at or the catalog
# created stating the same instant) but the ceiling
# keyed on health alone, so with health stating no
# start a catalog created at now beside a completion/
# responses/stream created, an assignment
# refreshed_at, a catalog observed_at_ms, or a usage
# ts_ms six days ahead scored 9/9. The ceiling now
# keys on the same stated start as the floor.
PROCESS_STARTED="$(HEALTH_STARTED_VALUE="${HEALTH_STARTED:-}" CATALOG_CREATED_VALUE="${CATALOG_CREATED:-}" python3 -c '
import os
vals = []
for key in ("HEALTH_STARTED_VALUE", "CATALOG_CREATED_VALUE"):
    raw = os.environ.get(key) or ""
    if raw.replace(".", "", 1).isdigit():
        vals.append(float(raw))
print(max(vals) if vals else "")
')"

# 4. One real completion. max_tokens is generous on purpose: a
# reasoning model can spend a tiny cap thinking and return empty
# content with finish_reason=length, which proves nothing.
REQ_ID=""
SERVED=""
COMP_CACHE=""; COMP_FAILOVERS=""; COMP_SERVED_MODEL=""
COMP_STRATEGY=""; COMP_AFFINITY=""; COST_HDR=""
COMP_PROMPT=""
COMP_COMPLETION=""
COMP_CREATED=""
COMP_LATENCY=""
COMP_ELAPSED=""
BODY="$(req POST /v1/chat/completions "$(json_body chat)")"; STATUS="$(cat "$STATUS_FILE")"
COMPLETION_STATUS="$STATUS"
REQ_ID="$(grep -i '^x-vibe-request-id:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
if [ "$STATUS" = 200 ]; then
  # An error envelope, a finish_reason of "error",
  # or a non-string content beside a 200 is not a
  # completion (wave 122 batch C): the stub that
  # answered all three scored a full PASS. Wave 123
  # batch C: the same stub with content_filter (or
  # length/refusal/failed) beside plausible content,
  # a per-choice error, or a message refusal also
  # PASSed; only a clean terminal label counts.
  # Wave 125 batch C: the message role was never
  # judged, so a stub echoing the prompt back as a
  # user-role message (plausible content, clean
  # finish) scored a full PASS on every surface.
  # Only an assistant message is a completion.
  # Wave 128 batch C: the denylist let an invented
  # finish_reason ("banana") beside content PASS;
  # only the clean labels this surface emits count.
  # Wave 127 batch C: only choices[0] was judged, so
  # a second choice stating error/content_filter
  # beside a clean first scored a full PASS; every
  # stated choice must be a clean assistant finish.
  # Wave 130 batch C: object "banana", negative
  # usage figures, and a second choice whose
  # content is a number beside a clean first all
  # scored 9/9; the object label and stated usage
  # are judged, and every choice's content must be
  # text or null (tool-call shape). Wave 131 batch
  # C: numeric id/model, created -1, a usage total
  # that is not prompt+completion (the router
  # recomputes it), negative usage cost, a negative
  # choice index, and tool_calls "banana" scored
  # 9/9; a served completion with no
  # x-vibe-router-provider header passed too (the
  # wave-127 request-id twin). Wave 133 batch C: a
  # single choice stating index 5, usage.cost 999
  # beside cost_micros 0 (cost is micros/1e6, the
  # same figure the header carries), and a
  # cost-micros header contradicting the body's
  # usage.cost_micros scored 9/9 beside them.
  # Wave 134 batch C: a body stating a different
  # model than the one requested (the router
  # rewrites `model` to the requested name on every
  # surface) scored 9/9 beside them. Wave 135 batch
  # C: a created in year 2286 and a service_tier of
  # "banana" scored 9/9 too. Wave 136 batch C: a
  # second clean choice for a one-choice request
  # and zero prompt/completion usage beside
  # content scored 9/9 too (the responses/messages
  # zero-side twins beside them). Wave 144 batch
  # C: a choice stating the internal
  # _vibe_finish_locked marker (stripped on every
  # client-bound body/frame), logprobs the proof
  # never requested, or a tool_calls/function_call
  # finish beside no call at all scored 9/9. Wave
  # 162 batch C: the identity figures stated null
  # (id / object / created / choice index beside
  # the judged content) scored 9/9, null reading
  # as absent (the wave-161 model twin); a usage
  # stated null stays the legitimate no-usage
  # spelling the normalizer keeps. Wave 166
  # batch C: the converse of wave 144 - a stop
  # finish beside a stated tool_calls /
  # function_call scored 9/9; the router
  # promotes a stop carrying a complete call to
  # tool_calls, so the label and the call state
  # the same ending or neither is the router's.
  CONTENT="$(printf '%s' "$BODY" | PROCESS_STARTED_VALUE="$PROCESS_STARTED" json_get "(lambda c,vis,det,tc: c[0]['message']['content'] if isinstance(d,dict) and not d.get('error') and ('object' not in d or d.get('object') == 'chat.completion') and ('id' not in d or (isinstance(d.get('id'),str) and vis(d.get('id')) and d.get('id') != '')) and ('model' not in d or d.get('model') == os.environ['PROOF_MODEL_VALUE']) and vis(d.get('system_fingerprint')) and d.get('service_tier') in (None,'auto','default','flex','priority','scale') and d.get('_vibe_stated_prompt') is None and ('created' not in d or (type(d.get('created')) is int and 946684800 <= d.get('created') <= time.time() + 604800 and (not os.environ.get('PROCESS_STARTED_VALUE','').replace('.','',1).isdigit() or d.get('created') >= float(os.environ['PROCESS_STARTED_VALUE']) - 300) and (not os.environ.get('PROCESS_STARTED_VALUE','').replace('.','',1).isdigit() or d.get('created') <= time.time() + 300))) and (d.get('usage') is None or (isinstance(d.get('usage'),dict) and d['usage'].get('cost_details') is None and all(d['usage'].get(k) is None or (type(d['usage'].get(k)) is int and d['usage'].get(k) >= 0) for k in ('prompt_tokens','completion_tokens','total_tokens','cost_micros')) and all(d['usage'].get(k) is None or d['usage'].get(k) > 0 for k in ('prompt_tokens','completion_tokens')) and (d['usage'].get('prompt_tokens') is None or d['usage'].get('prompt_tokens') <= 1000000) and (d['usage'].get('completion_tokens') is None or d['usage'].get('completion_tokens') <= 512) and (d['usage'].get('total_tokens') is None or d['usage'].get('total_tokens') <= 1000512) and (d['usage'].get('cost_micros') is None or d['usage'].get('cost_micros') <= 1000000000000) and (d['usage'].get('cost') is None or (type(d['usage'].get('cost')) in (int,float) and 0 <= d['usage'].get('cost') < float('inf'))) and det(d['usage'].get('prompt_tokens_details'), d['usage'].get('prompt_tokens'), ('cached_tokens','cache_write_tokens','audio_tokens','text_tokens')) and det(d['usage'].get('completion_tokens_details'), d['usage'].get('completion_tokens'), ('reasoning_tokens','audio_tokens','text_tokens','accepted_prediction_tokens','rejected_prediction_tokens'), 512) and not (type(d['usage'].get('prompt_tokens')) is int and type(d['usage'].get('completion_tokens')) is int and type(d['usage'].get('total_tokens')) is int and d['usage'].get('total_tokens') != d['usage'].get('prompt_tokens') + d['usage'].get('completion_tokens')) and not (type(d['usage'].get('cost_micros')) is int and type(d['usage'].get('cost')) in (int,float) and abs(d['usage'].get('cost') * 1000000 - d['usage'].get('cost_micros')) > 1))) and isinstance(c,list) and len(c)==1 and isinstance(c[0],dict) and isinstance(c[0].get('message'),dict) and c[0]['message'].get('role')=='assistant' and isinstance(c[0]['message'].get('content'),str) and not c[0].get('error') and not c[0]['message'].get('refusal') and isinstance(c[0].get('finish_reason'),str) and c[0].get('finish_reason').strip() and c[0].get('finish_reason').strip().lower() in ('stop','tool_calls','function_call') and len({x.get('index') for x in c if isinstance(x,dict) and x.get('index') is not None}) == sum(1 for x in c if isinstance(x,dict) and x.get('index') is not None) and (any(not (type(x.get('index')) is int) for x in c if isinstance(x,dict)) or sorted(x.get('index') for x in c if isinstance(x,dict)) == list(range(len(c)))) and all(isinstance(x,dict) and ('index' not in x or (type(x.get('index')) is int and x.get('index') >= 0)) and isinstance(x.get('message'),dict) and x['message'].get('role')=='assistant' and (x['message'].get('content') is None or isinstance(x['message'].get('content'),str)) and tc(x['message'].get('tool_calls'),vis) and x.get('_vibe_finish_locked') is None and x.get('logprobs') is None and (x['message'].get('function_call') is None or isinstance(x['message'].get('function_call'),dict)) and (not isinstance(x.get('finish_reason'),str) or ((x.get('finish_reason').strip().lower() == 'stop') != bool(x['message'].get('tool_calls') or x['message'].get('function_call')))) and not x.get('error') and not x['message'].get('refusal') and isinstance(x.get('finish_reason'),str) and x.get('finish_reason').strip() and x.get('finish_reason').strip().lower() in ('stop','tool_calls','function_call') for x in c) else '')(d.get('choices') if isinstance(d,dict) else None, lambda s: s is None or (isinstance(s,str) and (not s or bool(set(s) - set(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0')))), lambda det,side,keys,cap=1000000: det is None or (isinstance(det,dict) and all(det.get(k) is None or (type(det.get(k)) is int and det.get(k) >= 0 and det.get(k) <= (side if type(side) is int else cap)) for k in keys)), lambda t,vis: t is None or (isinstance(t,list) and all(isinstance(e,dict) and (e.get('id') is None or (vis(e.get('id')) and e.get('id') != '')) and e.get('type') in (None,'function') and (e.get('function') is None or (isinstance(e.get('function'),dict) and (e.get('function').get('name') is None or (vis(e.get('function').get('name')) and e.get('function').get('name') != '')) and (e.get('function').get('arguments') is None or isinstance(e.get('function').get('arguments'),str)))) for e in t)))")"
  SERVED="$(grep -i '^x-vibe-router-provider:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COMP_CACHE="$(grep -i '^x-vibe-router-cache:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COMP_FAILOVERS="$(grep -i '^x-vibe-router-failovers:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COMP_SERVED_MODEL="$(grep -i '^x-vibe-router-served-model:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COMP_STRATEGY="$(grep -i '^x-vibe-router-combo-strategy:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COMP_AFFINITY="$(grep -i '^x-vibe-router-affinity:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COST_HDR="$(grep -i '^x-vibe-router-cost-micros:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  USAGE_COST="$(printf '%s' "$BODY" | json_get "d.get('usage',{}).get('cost_micros') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else ''")"
  # Wave 173 batch C: the extracted figures are
  # the effective sides chat_usage_ok judges, so
  # a twin-stated usage meets the priced floor,
  # the context fit, and the usage row instead
  # of reading as no figure stated.
  COMP_PROMPT="$(printf '%s' "$BODY" | json_get "(lambda u: u.get('prompt_tokens') if type(u.get('prompt_tokens')) is int else (u.get('input_tokens') + sum(v for v in (u.get('cache_read_input_tokens'), u.get('cache_creation_input_tokens')) if type(v) is int) if type(u.get('input_tokens')) is int else ''))(d.get('usage') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else {})")"
  COMP_COMPLETION="$(printf '%s' "$BODY" | json_get "(lambda u: u.get('completion_tokens') if type(u.get('completion_tokens')) is int else (u.get('output_tokens') if type(u.get('output_tokens')) is int else ''))(d.get('usage') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else {})")"
  COMP_CREATED="$(printf '%s' "$BODY" | json_get "d.get('created') if isinstance(d,dict) and type(d.get('created')) is int else ''")"
  # Wave 176 batch C: the canonical cache
  # figures the body states (max of spellings),
  # for the usage-row meet below.
  COMP_CACHE_READ="$(printf '%s' "$BODY" | json_get "(lambda u: max([v for v in (u.get('cache_read_input_tokens'), (u.get('prompt_tokens_details') or {}).get('cached_tokens') if isinstance(u.get('prompt_tokens_details'),dict) else None, (u.get('input_tokens_details') or {}).get('cached_tokens') if isinstance(u.get('input_tokens_details'),dict) else None) if type(v) is int], default=''))(d.get('usage') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else {})")"
  COMP_CACHE_CREATION="$(printf '%s' "$BODY" | json_get "(lambda u: max([v for v in (u.get('cache_creation_input_tokens'), u.get('cache_write_tokens'), (u.get('prompt_tokens_details') or {}).get('cache_write_tokens') if isinstance(u.get('prompt_tokens_details'),dict) else None, (u.get('input_tokens_details') or {}).get('cache_write_tokens') if isinstance(u.get('input_tokens_details'),dict) else None) if type(v) is int], default=''))(d.get('usage') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else {})")"
  COMP_LATENCY="$(grep -i '^x-vibe-router-latency-ms:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  COMP_ELAPSED="$(cat "$ELAPSED_FILE" 2>/dev/null)"
  BODY_STAMP="$COMP_CREATED"; BODY_STAMP_KIND="inference"
  COST_OK=1
  if [ -n "$COST_HDR" ] && [ -n "$USAGE_COST" ] && [ "$USAGE_COST" != None ] && [ "$COST_HDR" != "$USAGE_COST" ]; then
    COST_OK=0
  fi
  # Wave 174 batch C: the priced/context meets
  # read the implied-minimum sides, so a subset
  # or total stated without its side meets them;
  # COMP_PROMPT/COMP_COMPLETION above stay the
  # stated figures the usage row must equal.
  # Wave 176 batch C: the cache figure is the
  # canonical one usage_sides states (read and
  # creation each the max of their spellings,
  # the payload reader rule). Summing every
  # spelling double-counted one cache figure
  # stated top-level and in details, so cost 7
  # beside 50 uncached priced tokens scored
  # 9/9; and cache_write_tokens stated alone
  # was summed by nobody, so an honest
  # cache-creation cost failed the exact figure.
  COMP_SIDES="$(printf '%s' "$BODY" | usage_sides chat)"
  COMP_SIDE_PROMPT="${COMP_SIDES%% *}"
  COMP_SIDES_REST="${COMP_SIDES#* }"
  COMP_SIDE_COMPLETION="${COMP_SIDES_REST%% *}"
  COMP_SIDES_REST="${COMP_SIDES_REST#* }"
  COMP_SIDES_EXACT="${COMP_SIDES_REST%% *}"
  COMP_CACHE_TOKENS="${COMP_SIDES_REST##* }"
  priced_cost_ok "$COMP_SIDE_PROMPT" "$COMP_SIDE_COMPLETION" "$USAGE_COST" "$COST_HDR" "$COMP_CACHE_TOKENS" 1 "$COMP_SIDES_EXACT" || COST_OK=0
  context_fit_ok "$COMP_SIDE_PROMPT" "$COMP_SIDE_COMPLETION" || COST_OK=0
  CONTENT_DISPLAY="$(printf '%s' "$CONTENT" | head -c 60)"
  echo "     served_by=$(sanitize_display "${SERVED:-?}") request_id=$(sanitize_display "${REQ_ID:-?}") content=$(sanitize_display "$CONTENT_DISPLAY")"
  if has_text "$CONTENT" && [ -n "$SERVED" ] && [ "$COST_OK" = 1 ] && printf '%s' "$BODY" | chat_usage_ok && printf '%s' "$BODY" | unearned_ok && served_in_catalog && headers_ok application/json chat "$(printf '%s' "$BODY" | wc -c)" && normalized_ok chat; then
    pass "completion 200 with content"
  elif has_text "$CONTENT" && { ! headers_ok application/json chat "$(printf '%s' "$BODY" | wc -c)" || [ "$COST_OK" = 0 ] || ! normalized_ok chat || ! printf '%s' "$BODY" | chat_usage_ok || ! printf '%s' "$BODY" | unearned_ok || ! served_in_catalog; }; then
    fail "completion 200 carried malformed stated headers"
  elif has_text "$CONTENT"; then
    fail "completion 200 carried no x-vibe-router-provider header"
  else
    fail "completion 200 but empty content"
  fi
else
  CODE="$(printf '%s' "$BODY" | json_get "d.get('error',{}).get('code') or d.get('error',{}).get('type') or '?'")"
  fail "completion status=$STATUS code=$(sanitize_display "${CODE:-?}") (upstream quota/auth is not a router pass)"
fi

RESP_CREATED=""; RESP_COMPLETED=""
# 5. Responses surface (Codex path).
BODY="$(req POST /v1/responses "$(json_body responses)")"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" = 200 ]; then
  # A failed status, an error envelope, or a
  # non-string output_text is not a response
  # (wave 122 batch C, the completion twin).
  # Wave 123 batch C: status incomplete with
  # incomplete_details content_filter beside
  # output_text PASSed too; only completed (or an
  # unstated status) with no incomplete_details
  # is a finished response. Wave 125 batch C: text
  # was gathered from any output item whatever its
  # role or block type, so a user-role message (or a
  # reasoning summary) beside a completed status
  # PASSed; only assistant output_text counts, and
  # a wrong-role message or refusal block anywhere
  # in the output fails the step. Wave 129 batch C:
  # an output item stating status incomplete beside
  # a completed top level and output_text passed;
  # the final item status mirrors the top level, so
  # no item may state a non-completed status.
  # Wave 131 batch C: numeric id/model, created_at
  # -1, a usage total that is not input+output, an
  # invented output item / content block type, a
  # numeric text block beside a clean one, and an
  # output_text contradicting the output items all
  # scored 9/9. Wave 133 batch C: temperature 999 /
  # top_p 99 (outside the ranges this surface
  # states), max_output_tokens -5, an output_text
  # beside an explicitly empty output list, an
  # invented service_tier, and usage.cost
  # contradicting cost_micros scored 9/9 beside them.
  # Wave 134 batch C: reasoning effort / tool_choice
  # / truncation "banana", a completed_at before
  # created_at, duplicate output item ids, an
  # invented annotation type, and a model naming
  # another model than requested scored 9/9. Wave
  # 135 batch C: a created_at in year 2286 and a
  # max_output_tokens past the 512 cap the proof
  # requested (the echo states the requested cap)
  # scored 9/9 too. Wave 154 batch C: a stated
  # duration of six days (created_at at an old
  # process start, completed_at now) beside the
  # bounded proof request scored 9/9; the stated
  # span meets the per-request timeout.
  TEXT="$(printf '%s' "$BODY" | PROCESS_STARTED_VALUE="$PROCESS_STARTED" PROOF_TIMEOUT_VALUE="$TIMEOUT" json_get "(lambda out,vis,det: (d.get('output_text') if isinstance(d.get('output_text'),str) and d.get('output_text').strip() else ''.join(c['text'] for o in out if isinstance(o,dict) and o.get('type')=='message' and o.get('role')=='assistant' for c in o.get('content',[]) if isinstance(c,dict) and c.get('type') in ('output_text','text') and isinstance(c.get('text'),str))) if isinstance(d,dict) and not d.get('error') and d.get('object') in (None,'response') and (d.get('id') is None or (vis(d.get('id')) and d.get('id') != '')) and ('model' not in d or d.get('model') == os.environ['PROOF_MODEL_VALUE']) and type(d.get('parallel_tool_calls')) in (bool,type(None)) and (d.get('temperature') is None or (type(d.get('temperature')) in (int,float) and 0 <= d.get('temperature') <= 2)) and (d.get('top_p') is None or (type(d.get('top_p')) in (int,float) and 0 <= d.get('top_p') <= 1)) and (d.get('max_output_tokens') is None or (type(d.get('max_output_tokens')) is int and 0 < d.get('max_output_tokens') <= 512)) and d.get('service_tier') in (None,'auto','default','flex','priority','scale') and d.get('truncation') in (None,'auto','disabled') and (d.get('tool_choice') is None or d.get('tool_choice') in ('auto','none','required') or isinstance(d.get('tool_choice'),dict)) and (d.get('reasoning') is None or (isinstance(d.get('reasoning'),dict) and d['reasoning'].get('effort') in (None,'none','minimal','low','medium','high','xhigh','max') and d['reasoning'].get('summary') in (None,'auto','concise','detailed'))) and type(d.get('store')) in (bool,type(None)) and type(d.get('background')) in (bool,type(None)) and not (type(d.get('created_at')) is int and type(d.get('completed_at')) is int and (d.get('completed_at') < d.get('created_at') or d.get('completed_at') - d.get('created_at') > float(os.environ.get('PROOF_TIMEOUT_VALUE','120')) + 300)) and d.get('_vibe_stated_prompt') is None and (d.get('completed_at') is None or (type(d.get('completed_at')) is int and 946684800 <= d.get('completed_at') <= time.time() + 604800 and (not os.environ.get('PROCESS_STARTED_VALUE','').replace('.','',1).isdigit() or d.get('completed_at') >= float(os.environ['PROCESS_STARTED_VALUE']) - 300) and (not os.environ.get('PROCESS_STARTED_VALUE','').replace('.','',1).isdigit() or d.get('completed_at') <= time.time() + 300))) and not (isinstance(d.get('output'),list) and not d.get('output') and isinstance(d.get('output_text'),str) and d.get('output_text').strip()) and (d.get('created_at') is None or (type(d.get('created_at')) is int and 946684800 <= d.get('created_at') <= time.time() + 604800 and (not os.environ.get('PROCESS_STARTED_VALUE','').replace('.','',1).isdigit() or d.get('created_at') >= float(os.environ['PROCESS_STARTED_VALUE']) - 300) and (not os.environ.get('PROCESS_STARTED_VALUE','').replace('.','',1).isdigit() or d.get('created_at') <= time.time() + 300))) and (d.get('usage') is None or (isinstance(d.get('usage'),dict) and d['usage'].get('cost_details') is None and all(d['usage'].get(k) is None or (type(d['usage'].get(k)) is int and d['usage'].get(k) >= 0) for k in ('input_tokens','output_tokens','total_tokens','cost_micros')) and all(d['usage'].get(k) is None or d['usage'].get(k) > 0 for k in ('input_tokens','output_tokens')) and (d['usage'].get('input_tokens') is None or d['usage'].get('input_tokens') <= 1000000) and (d['usage'].get('output_tokens') is None or d['usage'].get('output_tokens') <= 512) and (d['usage'].get('total_tokens') is None or d['usage'].get('total_tokens') <= 1000512) and (d['usage'].get('cost_micros') is None or d['usage'].get('cost_micros') <= 1000000000000) and (d['usage'].get('cost') is None or (type(d['usage'].get('cost')) in (int,float) and 0 <= d['usage'].get('cost') < float('inf'))) and det(d['usage'].get('input_tokens_details'), d['usage'].get('input_tokens'), ('cached_tokens','cache_write_tokens','audio_tokens','text_tokens'), 1000000) and det(d['usage'].get('output_tokens_details'), d['usage'].get('output_tokens'), ('reasoning_tokens','audio_tokens','text_tokens'), 512) and not (type(d['usage'].get('input_tokens')) is int and type(d['usage'].get('output_tokens')) is int and type(d['usage'].get('total_tokens')) is int and d['usage'].get('total_tokens') != d['usage'].get('input_tokens') + d['usage'].get('output_tokens')) and not (type(d['usage'].get('cost_micros')) is int and type(d['usage'].get('cost')) in (int,float) and abs(d['usage'].get('cost') * 1000000 - d['usage'].get('cost_micros')) > 1))) and d.get('status') in (None,'completed') and not d.get('incomplete_details') and not any(isinstance(o,dict) and (o.get('error') or (o.get('id') is not None and not (vis(o.get('id')) and o.get('id') != '')) or o.get('status') not in (None,'completed') or o.get('type') in ('error','refusal') or (o.get('type')=='message' and o.get('role')!='assistant') or o.get('type') not in ('message','reasoning','function_call','function_call_output','custom_tool_call','custom_tool_call_output','web_search_call','file_search_call','computer_call','code_interpreter_call','image_generation_call','local_shell_call','shell_call','apply_patch_call','mcp_call','mcp_list_tools','mcp_approval_request','compaction','tool_search_call','tool_search_output','shell_call_output','local_shell_call_output','apply_patch_call_output') or (o.get('type')=='message' and (not isinstance(o.get('content'),list) or any(not isinstance(c,dict) or c.get('type') not in ('output_text','text','refusal') or (c.get('type') in ('output_text','text') and not isinstance(c.get('text'),str)) or (c.get('annotations') is not None and not (isinstance(c.get('annotations'),list) and all(isinstance(a,dict) and a.get('type') in ('url_citation','file_citation','container_file_citation','file_path') for a in c.get('annotations')))) for c in o.get('content',[])))) or any(isinstance(c,dict) and c.get('type')=='refusal' for c in o.get('content',[]) if isinstance(o.get('content'),list))) for o in out) and len({o.get('id') for o in out if isinstance(o,dict) and o.get('id') is not None}) == sum(1 for o in out if isinstance(o,dict) and o.get('id') is not None) and not (isinstance(d.get('output_text'),str) and d.get('output_text').strip() and out and d.get('output_text') != ''.join(c['text'] for o in out if isinstance(o,dict) and o.get('type')=='message' and o.get('role')=='assistant' for c in o.get('content',[]) if isinstance(c,dict) and c.get('type') in ('output_text','text') and isinstance(c.get('text'),str))) else '')(d.get('output') if isinstance(d,dict) and isinstance(d.get('output'),list) else [], lambda s: s is None or (isinstance(s,str) and (not s or bool(set(s) - set(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0')))), lambda det,side,keys,cap=1000000: det is None or (isinstance(det,dict) and all(det.get(k) is None or (type(det.get(k)) is int and det.get(k) >= 0 and det.get(k) <= (side if type(side) is int else cap)) for k in keys)))")"
  # Wave 136 batch C: the cost header contradicting
  # the body's usage.cost_micros was judged only on
  # the completion surface; responses/messages
  # stated the same figure twice unchecked.
  RESP_CREATED="$(printf '%s' "$BODY" | json_get "d.get('created_at') if isinstance(d,dict) and type(d.get('created_at')) is int else ''")"
  RESP_COMPLETED="$(printf '%s' "$BODY" | json_get "d.get('completed_at') if isinstance(d,dict) and type(d.get('completed_at')) is int else ''")"
  BODY_STAMP="${RESP_COMPLETED:-$RESP_CREATED}"; BODY_STAMP_KIND="inference"
  # Wave 155 batch C: the inference stamps of one
  # proof run never met, so a responses surface
  # created/completed at an old process start (or a
  # completion six days ahead with no start stated)
  # beside the other surface stating now scored 9/9;
  # the stamps meet inside the bounded requests
  # between them, whatever the serving clock offset.
  RESP_MEET=1
  stamps_meet "$COMP_CREATED" "$RESP_CREATED" 2 || RESP_MEET=0
  stamps_meet "$COMP_CREATED" "$RESP_COMPLETED" 3 || RESP_MEET=0
  RESP_COST_HDR="$(grep -i '^x-vibe-router-cost-micros:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  RESP_COST="$(printf '%s' "$BODY" | json_get "d.get('usage',{}).get('cost_micros') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else ''")"
  # Wave 174 batch C: implied-minimum sides
  # (details/total without their side), the
  # chat twin above.
  RESP_SIDES="$(printf '%s' "$BODY" | usage_sides responses)"
  RESP_PROMPT="${RESP_SIDES%% *}"
  RESP_SIDES_REST="${RESP_SIDES#* }"
  RESP_COMPLETION="${RESP_SIDES_REST%% *}"
  RESP_SIDES_REST="${RESP_SIDES_REST#* }"
  RESP_SIDES_EXACT="${RESP_SIDES_REST%% *}"
  RESP_CACHE_TOKENS="${RESP_SIDES_REST##* }"
  COST_OK=1
  if [ -n "$RESP_COST_HDR" ] && [ -n "$RESP_COST" ] && [ "$RESP_COST" != None ] && [ "$RESP_COST_HDR" != "$RESP_COST" ]; then COST_OK=0; fi
  priced_cost_ok "$RESP_PROMPT" "$RESP_COMPLETION" "$RESP_COST" "$RESP_COST_HDR" "$RESP_CACHE_TOKENS" 1 "$RESP_SIDES_EXACT" || COST_OK=0
  context_fit_ok "$RESP_PROMPT" "$RESP_COMPLETION" || COST_OK=0
  has_text "$TEXT" && [ "$COST_OK" = 1 ] && [ "$RESP_MEET" = 1 ] && printf '%s' "$BODY" | constructed_keys_ok responses && served_in_catalog && headers_ok application/json responses "$(printf '%s' "$BODY" | wc -c)" && normalized_ok responses && pass "responses 200 with text" || fail "responses 200 but empty text"
else
  CODE="$(printf '%s' "$BODY" | json_get "d.get('error',{}).get('code') or d.get('error',{}).get('type') or '?'")"
  fail "responses status=$STATUS code=$(sanitize_display "${CODE:-?}")"
fi

# 6. Anthropic surface (Claude Code path).
BODY_STAMP=""; BODY_STAMP_KIND=""
BODY="$(req POST /v1/messages "$(json_body messages)")"; STATUS="$(cat "$STATUS_FILE")"
if [ "$STATUS" = 200 ]; then
  # type:error (or any non-message type) beside
  # text blocks is not a message (wave 122 batch
  # C, the completion twin). Wave 123 batch C:
  # stop_reason refusal (or max_tokens/pause_turn/
  # model_context_window_exceeded) beside text
  # PASSed too; that is a refused/truncated turn,
  # not a finished message. Wave 125 batch C: the
  # role and block type were never judged, so a
  # user-role message carrying a thinking block's
  # text PASSed; only an assistant message's text
  # blocks count. Wave 128 batch C: an invented
  # stop_reason ("banana") and an error block
  # beside a text block both PASSed; only clean
  # stop labels count and no error block may ride.
  # Wave 131 batch C: numeric id/model/stop_sequence
  # and a numeric text block beside a clean one
  # scored 9/9. Wave 133 batch C: a cache_creation
  # breakdown summing to 2 beside
  # cache_creation_input_tokens 10, a stated
  # stop_sequence beside stop_reason tool_use (the
  # sequence is stated only on a stop_sequence
  # ending), and usage.cost contradicting
  # cost_micros scored 9/9 beside them. Wave 134
  # batch C: a model naming another model than
  # requested scored 9/9 beside them. Wave 135 batch
  # C: a usage service_tier of "banana" (the surface
  # states standard/priority) scored 9/9 too.
  # Wave 144 batch C: stop_reason tool_use beside
  # no tool_use block (the converter states the
  # label only when a callable block rides) and
  # stop_sequence beside no stated sequence
  # scored 9/9 beside them. Wave 166 batch C:
  # the converse - end_turn beside a tool_use
  # block scored 9/9 (the chat stop twin); a
  # client tool block states the tool_use
  # ending, server_tool_use beside end_turn
  # stays honest.
  TEXT="$(printf '%s' "$BODY" | json_get "(lambda vis: ''.join(b['text'] for b in d.get('content',[]) if isinstance(b,dict) and b.get('type')=='text' and isinstance(b.get('text'),str)) if isinstance(d,dict) and not d.get('error') and (d.get('id') is None or (vis(d.get('id')) and d.get('id') != '')) and ('model' not in d or d.get('model') == os.environ['PROOF_MODEL_VALUE']) and vis(d.get('stop_sequence')) and d.get('_vibe_stated_prompt') is None and (d.get('usage') is None or (isinstance(d.get('usage'),dict) and d['usage'].get('cost_details') is None and all(d['usage'].get(k) is None or (type(d['usage'].get(k)) is int and d['usage'].get(k) >= 0) for k in ('input_tokens','output_tokens','cache_read_input_tokens','cache_creation_input_tokens','cost_micros')) and all(d['usage'].get(k) is None or d['usage'].get(k) > 0 for k in ('input_tokens','output_tokens')) and (d['usage'].get('input_tokens') is None or d['usage'].get('input_tokens') <= 1000000) and (d['usage'].get('output_tokens') is None or d['usage'].get('output_tokens') <= 512) and all(d['usage'].get(k) is None or d['usage'].get(k) <= 1000000 for k in ('cache_read_input_tokens','cache_creation_input_tokens')) and (d['usage'].get('cost_micros') is None or d['usage'].get('cost_micros') <= 1000000000000) and (d['usage'].get('cost') is None or (type(d['usage'].get('cost')) in (int,float) and 0 <= d['usage'].get('cost') < float('inf'))) and (d['usage'].get('cache_creation') is None or (isinstance(d['usage'].get('cache_creation'),dict) and all(d['usage']['cache_creation'].get(k) is None or (type(d['usage']['cache_creation'].get(k)) is int and d['usage']['cache_creation'].get(k) >= 0) for k in ('ephemeral_5m_input_tokens','ephemeral_1h_input_tokens')))) and d['usage'].get('service_tier') in (None,'standard','priority') and not (type(d['usage'].get('cost_micros')) is int and type(d['usage'].get('cost')) in (int,float) and abs(d['usage'].get('cost') * 1000000 - d['usage'].get('cost_micros')) > 1) and not (isinstance(d['usage'].get('cache_creation'),dict) and type(d['usage'].get('cache_creation_input_tokens')) is int and type(d['usage']['cache_creation'].get('ephemeral_5m_input_tokens')) is int and type(d['usage']['cache_creation'].get('ephemeral_1h_input_tokens')) is int and d['usage']['cache_creation'].get('ephemeral_5m_input_tokens') + d['usage']['cache_creation'].get('ephemeral_1h_input_tokens') != d['usage'].get('cache_creation_input_tokens')))) and d.get('type')=='message' and d.get('role')=='assistant' and isinstance(d.get('content'),list) and all(isinstance(b,dict) and b.get('type') in ('text','thinking','redacted_thinking','tool_use','server_tool_use','web_search_tool_result','web_fetch_tool_result','code_execution_tool_result','bash_code_execution_tool_result','text_editor_code_execution_tool_result','tool_search_tool_result','mcp_tool_use','mcp_tool_result','container_upload','compaction') and not b.get('error') and (b.get('type') != 'text' or isinstance(b.get('text'),str)) and (b.get('thinking') is None or isinstance(b.get('thinking'),str)) and (b.get('type') != 'tool_use' or ((b.get('id') is None or (vis(b.get('id')) and b.get('id') != '')) and (b.get('name') is None or (vis(b.get('name')) and b.get('name') != '')) and (b.get('input') is None or isinstance(b.get('input'),dict)))) for b in d.get('content',[])) and (d.get('stop_reason') is None or (isinstance(d.get('stop_reason'),str) and d.get('stop_reason').strip().lower() in ('end_turn','stop_sequence','tool_use'))) and (not d.get('stop_sequence') or d.get('stop_reason') == 'stop_sequence') and (d.get('stop_reason') is None or d.get('stop_reason').strip().lower() != 'tool_use' or any(isinstance(b,dict) and b.get('type')=='tool_use' for b in d.get('content',[]))) and (d.get('stop_reason') is None or d.get('stop_reason').strip().lower() == 'tool_use' or not any(isinstance(b,dict) and b.get('type')=='tool_use' for b in d.get('content',[]))) and (d.get('stop_reason') is None or d.get('stop_reason').strip().lower() != 'stop_sequence' or bool(d.get('stop_sequence'))) else '')(lambda s: s is None or (isinstance(s,str) and (not s or bool(set(s) - set(' \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f\ufeff\uffa0')))))")"
  MSG_COST_HDR="$(grep -i '^x-vibe-router-cost-micros:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
  MSG_COST="$(printf '%s' "$BODY" | json_get "d.get('usage',{}).get('cost_micros') if isinstance(d,dict) and isinstance(d.get('usage'),dict) else ''")"
  MSG_SIDES="$(printf '%s' "$BODY" | usage_sides messages)"
  MSG_PROMPT="${MSG_SIDES%% *}"
  MSG_SIDES_REST="${MSG_SIDES#* }"
  MSG_COMPLETION="${MSG_SIDES_REST%% *}"
  MSG_SIDES_REST="${MSG_SIDES_REST#* }"
  MSG_SIDES_EXACT="${MSG_SIDES_REST%% *}"
  MSG_CACHE_TOKENS="${MSG_SIDES_REST##* }"
  COST_OK=1
  if [ -n "$MSG_COST_HDR" ] && [ -n "$MSG_COST" ] && [ "$MSG_COST" != None ] && [ "$MSG_COST_HDR" != "$MSG_COST" ]; then COST_OK=0; fi
  priced_cost_ok "$MSG_PROMPT" "$MSG_COMPLETION" "$MSG_COST" "$MSG_COST_HDR" "$MSG_CACHE_TOKENS" 0 "$MSG_SIDES_EXACT" || COST_OK=0
  # Wave 161 batch C: the Anthropic input side
  # excludes the cache sides (input + cache_read +
  # cache_creation is the prompt that served), so
  # the wave-160 context fit judged a prompt
  # smaller than the one stated - input 5 beside
  # cache_read 999999 inside a stated context of
  # 128000 scored 9/9. The context fit meets the
  # whole stated prompt; the priced cost above
  # keeps its cache-rate exemption.
  # Wave 174 batch C: cache sides stated beside
  # no input side still state most of the prompt
  # that served, so they meet the context alone.
  [ "$MSG_PROMPT" = None ] && MSG_PROMPT=""
  MSG_CONTEXT_PROMPT="$MSG_PROMPT"
  case "$MSG_PROMPT:$MSG_CACHE_TOKENS" in
    *[!0-9:]*|*:) ;;
    :*) MSG_CONTEXT_PROMPT="$MSG_CACHE_TOKENS" ;;
    *) MSG_CONTEXT_PROMPT=$((MSG_PROMPT + MSG_CACHE_TOKENS)) ;;
  esac
  context_fit_ok "$MSG_CONTEXT_PROMPT" "$MSG_COMPLETION" || COST_OK=0
  has_text "$TEXT" && [ "$COST_OK" = 1 ] && printf '%s' "$BODY" | constructed_keys_ok messages && served_in_catalog && headers_ok application/json messages "$(printf '%s' "$BODY" | wc -c)" && normalized_ok messages && pass "messages 200 with text" || fail "messages 200 but empty text"
else
  CODE="$(printf '%s' "$BODY" | json_get "d.get('error',{}).get('type') or '?'")"
  fail "messages status=$STATUS type=$(sanitize_display "${CODE:-?}")"
fi

# 7. Streaming: content arrives AND the stream terminates
# cleanly. Wave 90 batch C: any content chunk used to PASS,
# so a truncated stream and a stream that errored after
# first content both proved nothing. PASS now requires
# HTTP 200, curl success (a timeout is a FAIL, never a
# partial pass), at least one content delta, a finish
# reason or [DONE], and no error frame anywhere.
STREAM_OUT="$(curl_config_for_key "$API_KEY" | curl -sS -m "$TIMEOUT" --max-filesize 4194304 -N -K - -D "$HDRS" -H 'Content-Type: application/json' \
  -d "$(json_body stream)" -o "$STREAM_FILE" -w '%{http_code} %{time_total}' \
  "$BASE/v1/chat/completions" 2>/dev/null)"
STREAM_CURL=$?
STREAM_STATUS="${STREAM_OUT%% *}"
case "$STREAM_OUT" in
  *' '*) printf '%s' "${STREAM_OUT#* }" > "$ELAPSED_FILE" ;;
  *) printf '' > "$ELAPSED_FILE" ;;
esac
STREAM_VERDICT="$(PROOF_MODEL_VALUE="$MODEL" PROCESS_STARTED_VALUE="$PROCESS_STARTED" PROOF_TIMEOUT_VALUE="$TIMEOUT" python3 - "$STREAM_FILE" <<'PYEOF2'
import json, os, sys, time
try:
    text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
except Exception:
    print("unreadable"); sys.exit(0)
content_text = ""
# Wave 180 batch C (chat twin): accumulated
# output characters (content plus reasoning
# deltas) and the largest stated completion
# figure, judged against each other below.
output_chars = 0
stated_completion = None
finish = done = error = False
frame_identity = {}
seen_indexes = set()
tool_indexes = set()
stream_cost = None
# One leading BOM is not part of the first field
# name (wave 127 batch C, the SSE spec's own rule):
# a BOM glued to an opening `data: {"error":...}`
# event made the field unrecognisable, the error
# frame was skipped as an unknown field, and the
# hostile stub scored a full 9/9.
if text.startswith("\ufeff"):
    text = text[1:]
# SSE events, not lines (wave 126 batch C): consecutive
# `data:` lines join with a newline into ONE event, so an
# error object split across two data lines
# (`data: {"error":` / `data: {...}}`) is a single error
# frame every real SSE client reports. Judging lines one
# by one skipped both halves as unparseable and the stub
# scored a full 9/9. A non-JSON data payload is likewise
# a stated frame this surface never sends, not a frame
# to skip, and any data event after [DONE] means the
# stream did not terminate where it claimed to.
event_type = ""
data_lines = []

def dispatch():
    global done, error, finish, content_text, frame_identity, stream_cost
    global output_chars, stated_completion
    if not data_lines and not event_type:
        return
    payload = "\n".join(data_lines).strip()
    # An SSE `event: error` frame is a stream
    # failure even when its data carries content
    # and [DONE] follows (wave 123 batch C: only
    # data: lines were judged, so it PASSed).
    if event_type.strip().lower() == "error":
        error = True
    # Wave 131 batch C: content under an invented
    # SSE event name (event: banana) is never
    # delivered to a message listener, yet it
    # counted as stream content and scored 9/9.
    # This surface sends unnamed events only.
    if payload and event_type.strip().lower() not in ("", "message"):
        error = True
    if payload == "[DONE]":
        if done:
            error = True
        done = True
        return
    if not payload:
        return
    if done:
        error = True
    try:
        # Duplicate keys never judge last-wins (wave
        # 129 batch C, the json_get twin): an error
        # frame overwritten by "error":null beside
        # content and [DONE] is not a clean stream.
        def strict_object(pairs):
            obj = {}
            for key, value in pairs:
                if key in obj:
                    raise ValueError("duplicate key")
                obj[key] = value
            return obj
        frame = json.loads(payload, object_pairs_hook=strict_object)
    except Exception:
        error = True
        return
    if not isinstance(frame, dict):
        error = True
        return
    if frame.get("error") or frame.get("type") == "error":
        error = True
    # Wave 142 batch C: the internal stated-prompt
    # marker never reaches a client (the relay
    # strips it); a frame stating it is not this
    # router, however clean the content beside it.
    if frame.get("_vibe_stated_prompt") is not None:
        error = True
    # Wave 130 batch C: a frame stating object
    # "banana" beside content and [DONE] PASSed;
    # this surface's frames are chat.completion.chunk.
    if frame.get("object") not in (None, "chat.completion.chunk"):
        error = True
    # Wave 162 batch C: the frame identity stated
    # null (id / object / created beside the judged
    # content) scored 9/9, null reading as absent
    # (the wave-161 model twin); usage stated null
    # stays the legitimate include_usage spelling.
    for _key in ("id", "object", "created"):
        if _key in frame and frame[_key] is None:
            error = True
    # Wave 131 batch C: numeric frame id/model,
    # created -1, a stated frame type, and negative
    # usage figures on the empty-choices usage frame
    # after the finish all scored 9/9.
    if frame.get("type") is not None:
        error = True
    # Wave 146 batch C: a frame service_tier outside
    # the vocabulary the chat body judges scored 9/9.
    if frame.get("service_tier") not in (
            None, "auto", "default", "flex",
            "priority", "scale"):
        error = True
    # Wave 172 batch C: the tier joined the frame
    # identity the fingerprint joined in wave 142 -
    # one completion is served at one tier, so a
    # stream restating it default-then-priority
    # spliced a replayed frame onto a live head and
    # scored 9/9. The same tier restated, or stated
    # on one frame only, stays honest.
    if frame.get("service_tier") is not None:
        if frame_identity.setdefault(
                "service_tier",
                frame.get("service_tier")) \
                != frame.get("service_tier"):
            error = True
    # Wave 132 batch C: frames restating a different
    # id/model/created mid-stream, an invisible-only
    # id/model, a numeric system_fingerprint, usage
    # details above their side, and junk tool_call
    # entries beside clean content scored 9/9; one
    # stream is one completion, stated consistently.
    # Wave 133 batch C: an invisible-only
    # system_fingerprint, two choices stating the
    # same index in one frame, and a usage frame
    # whose cost contradicts its cost_micros scored
    # 9/9 beside clean content. (A restated created
    # is not judged: an honest upstream stamps it
    # per chunk and a second boundary moves it.)
    # Wave 161 batch C: a frame model stated null
    # scored 9/9; the relay rewrites the model on
    # every frame, so a stated model is the
    # requested name or the frame is not this
    # router's (absent stays tolerated).
    if "model" in frame and frame.get("model") is None:
        error = True
    if frame.get("model") is not None and \
            frame.get("model") != os.environ["PROOF_MODEL_VALUE"]:
        error = True
    # Wave 142 batch C: system_fingerprint joined
    # the frame identity - it names the backend
    # config of the one completion, so a stream
    # restating it differently mid-flight scored
    # 9/9. (created is not identity: upstreams
    # stamp it per chunk.)
    for key in ("id", "model", "system_fingerprint"):
        value = frame.get(key)
        if key == "system_fingerprint":
            if value is not None:
                if frame_identity.setdefault(key, value) != value:
                    error = True
            continue
        if value is not None and not (
            isinstance(value, str) and value.strip(
                " \t\r\n\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d"
                "\u200e\u200f\u202a\u202b\u202c\u202d\u202e\u2060\u2061"
                "\u2062\u2063\u2064\u206a\u206b\u206c\u206d\u206e\u206f"
                "\u2800\u3164\ufe00\ufe01\ufe02\ufe03\ufe04\ufe05\ufe06"
                "\ufe07\ufe08\ufe09\ufe0a\ufe0b\ufe0c\ufe0d\ufe0e\ufe0f"
                "\ufeff\uffa0")
        ):
            error = True
        if value is not None:
            if frame_identity.setdefault(key, value) != value:
                error = True
    if frame.get("system_fingerprint") is not None and not (
        isinstance(frame.get("system_fingerprint"), str)
        and frame.get("system_fingerprint").strip(
            " \t\r\n\u00ad\u200b\u200c\u200d\ufeff")
    ):
        error = True
    created = frame.get("created")
    # Wave 151 batch C: a frame created before the
    # stated process start is a replayed stream.
    # Wave 152 batch C: a frame created six days
    # ahead beside that start scored 9/9; the stated
    # start anchors the clock within 300s. Wave 153
    # batch C: that start may be stated by the
    # catalog created figure alone.
    _started = os.environ.get(
        "PROCESS_STARTED_VALUE") or ""
    if created is not None and not (
        type(created) is int
        and 946684800 <= created <= time.time() + 604800
        and (not _started.replace(".", "", 1).isdigit()
             or created >= float(_started) - 300)
        and (not _started.replace(".", "", 1).isdigit()
             or created <= time.time() + 300)
    ):
        error = True
    # Wave 170 batch C: the frames of one stream
    # never met each other, so a first frame
    # stating created=now (meeting the other
    # surfaces, wave 155) beside a second frame
    # stating created an hour earlier scored 9/9 -
    # a replayed tail spliced onto a live head.
    # A restated created is still not identity
    # (per-chunk stamps move across a second
    # boundary, wave 133), but one stream is one
    # bounded request: its stated stamps span at
    # most the request timeout plus the usual
    # 300s slack.
    if type(created) is int:
        _lo = frame_identity.setdefault(
            "_created_min", created)
        _hi = frame_identity.setdefault(
            "_created_max", created)
        frame_identity["_created_min"] = min(_lo, created)
        frame_identity["_created_max"] = max(_hi, created)
        try:
            _timeout = float(os.environ.get(
                "PROOF_TIMEOUT_VALUE") or 120)
        except Exception:
            _timeout = 120
        if frame_identity["_created_max"] \
                - frame_identity["_created_min"] \
                > _timeout + 300:
            error = True
    usage = frame.get("usage")
    if usage is not None:
        if not isinstance(usage, dict):
            error = True
        else:
            # Wave 142 batch C: usage.cost_details is
            # stripped on every surface (the only cost
            # a client sees is the router figure); a
            # chunk stating the upstream breakdown
            # beside it scored 9/9.
            if usage.get("cost_details") is not None:
                error = True
            # Wave 161 batch C: the router-injected
            # cost figures stated null, and a total
            # stated null beside both stated sides
            # (the normalizer recomputes it), scored
            # 9/9 (the chat twin in chat_usage_ok).
            # Wave 164 batch C: the sides, details
            # objects/leaves, cache figures, and twin
            # spellings stated null beside the stated
            # total/cost scored 9/9 the same way
            # (usage itself stated null stays the
            # legitimate include_usage spelling).
            for _key in ("prompt_tokens",
                         "completion_tokens",
                         "total_tokens", "cost",
                         "cost_micros", "input_tokens",
                         "output_tokens",
                         "cache_read_input_tokens",
                         "cache_creation_input_tokens",
                         "cache_write_tokens",
                         "prompt_tokens_details",
                         "completion_tokens_details",
                         "input_tokens_details",
                         "output_tokens_details"):
                if _key in usage and usage[_key] is None:
                    error = True
            for _det_key in ("prompt_tokens_details",
                             "completion_tokens_details",
                             "input_tokens_details",
                             "output_tokens_details"):
                _det = usage.get(_det_key)
                if isinstance(_det, dict) and any(
                        _k in _det and _det[_k] is None
                        for _k in _det):
                    error = True
            for key in ("prompt_tokens", "completion_tokens",
                        "input_tokens", "output_tokens",
                        "total_tokens", "cost_micros"):
                value = usage.get(key)
                if value is not None and not (type(value) is int and value >= 0):
                    error = True
            cost = usage.get("cost")
            if cost is not None and not (
                type(cost) in (int, float) and 0 <= cost < float("inf")
            ):
                error = True
            if (type(usage.get("cost_micros")) is int
                    and type(cost) in (int, float)
                    and abs(cost * 1000000
                            - usage.get("cost_micros")) > 1):
                error = True
            # Wave 173 batch C (chat twin): a frame
            # stating only the twin sides was read by
            # nobody, so zero or over-cap twin sides,
            # a twin total that is not the side sum,
            # and twin figures restated or running
            # backward across frames scored 9/9.
            # Judge the effective sides (the
            # Anthropic input adds its top-level
            # cache sides back) everywhere below.
            def _side_count(value):
                return value if type(value) is int \
                    and value >= 0 else None
            _eff_prompt = _side_count(
                usage.get("prompt_tokens"))
            if _eff_prompt is None and _side_count(
                    usage.get("input_tokens")) is not None:
                _eff_prompt = _side_count(
                    usage.get("input_tokens")) \
                    + (_side_count(usage.get(
                        "cache_read_input_tokens")) or 0) \
                    + (_side_count(usage.get(
                        "cache_creation_input_tokens"))
                       or 0)
            _eff_completion = _side_count(
                usage.get("completion_tokens"))
            if _eff_completion is None:
                _eff_completion = _side_count(
                    usage.get("output_tokens"))
            # Zero sides beside streamed content and a
            # frame cost contradicting the cost header
            # scored 9/9 (wave 136 batch C, the
            # completion twins).
            if _eff_prompt == 0 or _eff_completion == 0:
                error = True
            # The stream answers the same capped
            # request (wave 138 batch C): usage past
            # the 512 cap / a million prompt tokens /
            # a million dollars scored 9/9.
            if _eff_prompt is not None \
                    and _eff_prompt > 1000000:
                error = True
            if _eff_completion is not None and (
                    stated_completion is None
                    or _eff_completion
                    > stated_completion):
                stated_completion = _eff_completion
            if _eff_completion is not None \
                    and _eff_completion > 512:
                error = True
            if (type(usage.get("total_tokens")) is int
                    and usage["total_tokens"] > 1000512):
                error = True
            if (type(usage.get("cost_micros")) is int
                    and usage["cost_micros"]
                    > 1000000000000):
                error = True
            if type(usage.get("cost_micros")) is int:
                stream_cost = usage.get("cost_micros")
            # Wave 172 batch C: the usage figures of
            # one stream never met each other, so a
            # first frame stating prompt 5 beside a
            # second stating prompt 6 (the prompt is
            # fixed for the request), or a
            # completion/total/cost figure running
            # backward mid-stream (cumulative figures
            # only grow), spliced a replayed frame
            # onto a live head and scored 9/9, every
            # figure meeting the catalog, headers,
            # and other surfaces beside it. Cumulative
            # usage restated honestly (same prompt,
            # growing completion) stays a pass; a
            # figure stated on one frame only is not
            # judged here.
            _prompt = _eff_prompt
            if type(_prompt) is int:
                if frame_identity.setdefault(
                        "_usage_prompt", _prompt) \
                        != _prompt:
                    error = True
            for _key, _value in (
                    ("completion_tokens", _eff_completion),
                    ("total_tokens",
                     usage.get("total_tokens")),
                    ("cost_micros",
                     usage.get("cost_micros"))):
                if type(_value) is int:
                    _prev = frame_identity.get(
                        "_usage_" + _key)
                    if _prev is not None \
                            and _value < _prev:
                        error = True
                    frame_identity["_usage_" + _key] = \
                        _value
            sides = [_eff_prompt, _eff_completion,
                     usage.get("total_tokens")]
            if all(type(v) is int for v in sides) and sides[2] != sides[0] + sides[1]:
                error = True
            # Wave 146 batch C (chat twin): a total
            # below the one stated side scored 9/9.
            _stated_sides = [v for v in sides[:2]
                             if type(v) is int]
            if (type(sides[2]) is int
                    and len(_stated_sides) == 1
                    and sides[2] < _stated_sides[0]):
                error = True
            # Wave 174 batch C: a details leaf
            # stated without its side is bounded by
            # the request cap it subsets (chat twin).
            for det_key, side, keys in (
                ("prompt_tokens_details",
                 sides[0] if type(sides[0]) is int else 1000000,
                 ("cached_tokens", "cache_write_tokens",
                  "audio_tokens", "text_tokens")),
                ("completion_tokens_details",
                 sides[1] if type(sides[1]) is int else 512,
                 ("reasoning_tokens", "audio_tokens", "text_tokens",
                  "accepted_prediction_tokens",
                  "rejected_prediction_tokens")),
                ("input_tokens_details",
                 sides[0] if type(sides[0]) is int else 1000000,
                 ("cached_tokens", "cache_write_tokens",
                  "audio_tokens", "text_tokens")),
                ("output_tokens_details",
                 sides[1] if type(sides[1]) is int else 512,
                 ("reasoning_tokens", "audio_tokens", "text_tokens",
                  "accepted_prediction_tokens",
                  "rejected_prediction_tokens")),
            ):
                details = usage.get(det_key)
                if details is None:
                    continue
                if not isinstance(details, dict):
                    error = True
                    continue
                for key in keys:
                    value = details.get(key)
                    if value is not None and not (
                        type(value) is int and value >= 0
                        and value <= side
                    ):
                        error = True
            # Wave 145 batch C (chat twin): twin
            # usage spellings beside the canonical
            # sides, cache subsets summing past the
            # prompt, and audio/prediction tokens
            # no text-only stream earns scored 9/9.
            for canonical, twin in (
                    ("prompt_tokens", "input_tokens"),
                    ("completion_tokens", "output_tokens")):
                if usage.get(canonical) is not None \
                        and usage.get(twin) is not None:
                    error = True
            def _count(value):
                return value if type(value) is int \
                    and value >= 0 else None
            _det = usage.get("prompt_tokens_details")
            _det = _det if isinstance(_det, dict) else {}
            _idet = usage.get("input_tokens_details")
            _idet = _idet if isinstance(_idet, dict) else {}
            _read = max([v for v in (
                _count(usage.get("cache_read_input_tokens")),
                _count(_det.get("cached_tokens")),
                _count(_idet.get("cached_tokens")))
                if v is not None], default=None)
            _creation = max([v for v in (
                _count(usage.get(
                    "cache_creation_input_tokens")),
                _count(usage.get("cache_write_tokens")),
                _count(_det.get("cache_write_tokens")),
                _count(_idet.get("cache_write_tokens")))
                if v is not None], default=None)
            for _value in (
                    usage.get("cache_read_input_tokens"),
                    usage.get("cache_creation_input_tokens"),
                    usage.get("cache_write_tokens")):
                if _value is not None \
                        and _count(_value) is None:
                    error = True
            if (_read or 0) + (_creation or 0) > (
                    _eff_prompt if _eff_prompt is not None
                    else 1000000):
                error = True
            _cdet = usage.get("completion_tokens_details")
            _cdet = _cdet if isinstance(_cdet, dict) else {}
            _odet = usage.get("output_tokens_details")
            _odet = _odet if isinstance(_odet, dict) else {}
            for _d in (_det, _idet, _cdet, _odet):
                if _d.get("audio_tokens") not in (None, 0):
                    error = True
            # Wave 176 batch C (chat twin): image
            # tokens (details leaf or top-level)
            # and side-operation unit quantities
            # beside a text stream scored 9/9; the
            # chat surface judged them, the stream
            # frame never did. Zero stays honest.
            for _d in (_det, _idet, _cdet, _odet):
                if _d.get("image_tokens") not in (None, 0):
                    error = True
            for _key in ("audio_tokens", "image_tokens",
                         "seconds", "search_units"):
                if usage.get(_key) not in (None, 0):
                    error = True
            for _key in ("accepted_prediction_tokens",
                         "rejected_prediction_tokens"):
                if _cdet.get(_key) not in (None, 0) \
                        or _odet.get(_key) not in (None, 0):
                    error = True
            # Wave 177 batch C (chat twin): the
            # disjoint reasoning+text leaves summed
            # past the completion side scored 9/9.
            # Wave 178 batch C (chat twin): judged
            # per spelling, the leaves split across
            # the twin details objects scored 9/9
            # again; judge the effective leaves
            # (per-leaf max across the twins).
            _eff = {}
            for _d in (_cdet, _odet):
                for _k in ("reasoning_tokens",
                           "text_tokens"):
                    if type(_d.get(_k)) is int:
                        _eff[_k] = max(
                            _d[_k], _eff.get(_k, 0))
            if sum(_eff.values()) > (
                    sides[1]
                    if type(sides[1]) is int
                    else 512):
                error = True
    choices = frame.get("choices")
    if choices is not None and not isinstance(choices, list):
        # A stated choices that is not a list (wave
        # 127 batch C) iterated as dict keys / string
        # characters and every entry skipped as
        # non-dict, so a malformed frame beside honest
        # content scored a full PASS.
        error = True
        choices = []
    frame_indexes = [c.get("index") for c in choices or []
                     if isinstance(c, dict)
                     and c.get("index") is not None]
    if len(set(map(repr, frame_indexes))) != len(frame_indexes):
        error = True
    # Wave 171 batch C: the proof asks for one
    # choice, but two choices in one frame (indexed
    # or not) spliced a second answer into the
    # stream and scored 9/9, the completion twin
    # (wave 136) already refusing a second choice
    # for the same request. One frame states at
    # most one choice; an empty-choices usage frame
    # stays honest.
    if len(choices or []) > 1:
        error = True
    for position, choice in enumerate(choices or []):
        if not isinstance(choice, dict):
            error = True
            continue
        # Wave 144 batch C: the internal
        # _vibe_finish_locked marker (stripped on
        # every client-bound frame) and logprobs
        # the proof never requested scored 9/9
        # beside clean content (the chat twins).
        if choice.get("_vibe_finish_locked") is not None:
            error = True
        if choice.get("logprobs") is not None:
            error = True
        # Wave 178 batch C (chat twin): a frame
        # choice (or its delta) restating the
        # frame id scored 9/9; one identity names
        # one object, a distinct nested id honest.
        if frame.get("id") is not None and (
                choice.get("id") == frame.get("id")
                or (isinstance(choice.get("delta"),
                               dict)
                    and choice["delta"].get("id")
                    == frame.get("id"))):
            error = True
        # Wave 179 batch C (chat twin): a frame
        # choice and its delta sharing one
        # nested id scored 9/9 the same way.
        if choice.get("id") is not None and \
                isinstance(choice.get("delta"),
                           dict) and \
                choice["delta"].get("id") == \
                choice.get("id"):
            error = True
        # Wave 176 batch C (chat twin): a frame
        # choice stating a stop_sequence the
        # proof never presented, or a non-clean
        # Anthropic stop_reason beside the stop
        # finish, scored 9/9.
        if choice.get("stop_sequence"):
            error = True
        _stop_reason = choice.get("stop_reason")
        if isinstance(_stop_reason, str) and \
                _stop_reason.strip().lower() in (
                "pause_turn",
                "model_context_window_exceeded",
                "stop_sequence", "tool_use",
                "refusal", "max_tokens", "length",
                "content_filter", "error"):
            error = True
        # A per-choice error, or finish_reason "error", is
        # a stream failure even beside content and [DONE]
        # (wave 92 batch C: finish_reason "error" counted
        # as a clean finish, so an errored stream PASSed).
        if choice.get("error"):
            error = True
        index = choice.get("index")
        # Wave 162 batch C: the choice index / delta
        # stated null beside clean content scored
        # 9/9 (the chat index twin).
        if "index" in choice and index is None:
            error = True
        if "delta" in choice and choice["delta"] is None:
            error = True
        if index is not None and not (type(index) is int and index >= 0):
            error = True
        elif index is not None:
            seen_indexes.add(index)
        delta = choice.get("delta")
        # Wave 130 batch C: content arriving after a
        # clean finish_reason (a second stated ending
        # the stream then continued past) PASSed
        # beside [DONE]; the finish is terminal, like
        # [DONE]. An empty-choices usage frame after
        # the finish stays honest and is not judged
        # here (it states no choice).
        if finish and isinstance(delta, dict) and (
            (isinstance(delta.get("content"), str) and delta["content"])
            or delta.get("tool_calls") or delta.get("refusal")
        ):
            error = True
        if delta is not None and not isinstance(delta, dict):
            error = True
            delta = {}
        delta = delta or {}
        if isinstance(delta, dict):
            # A stated delta role that is not assistant
            # is an echoed prompt, not a completion
            # stream (wave 125 batch C, the completion
            # twin). Later deltas state no role.
            # Wave 165 batch C: the delta role stated
            # null beside clean content scored 9/9
            # (the wave-162 index/delta stated-null
            # twin); a later delta states no role at
            # all, never a null one.
            if "role" in delta and delta.get("role") != "assistant":
                error = True
            # Wave 131 batch C: a numeric delta content
            # beside a clean frame was silently ignored
            # and scored 9/9; stated content is text.
            if delta.get("content") is not None and not isinstance(
                delta.get("content"), str
            ):
                error = True
            if delta.get("tool_calls") is not None and not isinstance(
                delta.get("tool_calls"), list
            ):
                error = True
            if isinstance(delta.get("tool_calls"), list):
                for entry in delta["tool_calls"]:
                    if not isinstance(entry, dict):
                        error = True
                        continue
                    if entry.get("index") is not None and not (
                        type(entry.get("index")) is int
                        and entry.get("index") >= 0
                    ):
                        error = True
                    if entry.get("id") is not None and not (
                        isinstance(entry.get("id"), str)
                        and entry.get("id").strip()
                    ):
                        error = True
                    if entry.get("type") not in (None, "function"):
                        error = True
                    function = entry.get("function")
                    if function is not None and not (
                        isinstance(function, dict)
                        and (function.get("name") is None
                             or isinstance(function.get("name"), str))
                        and (function.get("arguments") is None
                             or isinstance(function.get("arguments"), str))
                    ):
                        error = True
            # Wave 175 batch C: the stream request
            # presents no tools, yet a tool delta
            # beside the OK text scored 9/9 (the
            # chat tool twin in unearned_ok).
            if delta.get("tool_calls") or delta.get("function_call"):
                error = True
                tool_indexes.add(
                    index if type(index) is int else position)
            if isinstance(delta.get("content"), str):
                content_text += delta["content"]
                output_chars += len(delta["content"])
            for _key in ("reasoning_content",
                         "reasoning"):
                if isinstance(delta.get(_key), str):
                    output_chars += len(delta[_key])
            if delta.get("error") or delta.get("refusal"):
                error = True
            # Wave 176 batch C: search annotations
            # or an audio delta beside the OK text
            # scored 9/9 (the chat message twin).
            if delta.get("annotations") \
                    or delta.get("audio"):
                error = True
        reason = choice.get("finish_reason")
        # content_filter/length/refusal beside
        # content is a filtered/truncated stream,
        # not a clean finish (wave 123 batch C).
        # Wave 128 batch C: an invented finish label
        # ("banana") beside content and [DONE] read
        # as a clean finish; only the clean labels
        # this surface emits terminate cleanly.
        if isinstance(reason, str) and reason.strip().lower() in (
            "stop",
        ):
            # Wave 144 batch C: a tool_calls /
            # function_call finish beside no tool
            # delta at all scored 9/9 (the chat
            # twin); the label states a call.
            # Wave 166 batch C: the converse - a
            # stop finish beside a stated tool
            # delta scored 9/9 (the chat stop
            # twin); the label and the call state
            # the same ending.
            if reason.strip().lower() != "stop" and (
                index if type(index) is int else position
            ) not in tool_indexes:
                error = True
            if reason.strip().lower() == "stop" and (
                index if type(index) is int else position
            ) in tool_indexes:
                error = True
            if finish:
                error = True
            finish = True
        elif isinstance(reason, str) and reason.strip():
            error = True
        elif reason is not None:
            # A numeric/blank finish_reason is not a
            # clean finish (wave 122 batch C): it
            # PASSed a stream that never terminated
            # in any stated way.
            error = True

for raw_line in text.splitlines():
    line = raw_line.rstrip("\r")
    if not line:
        dispatch()
        event_type = ""
        data_lines = []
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
        # Wave 142 batch C: id:/retry: (or any other
        # framing field) beside the data scored 9/9;
        # the router states data frames and comment
        # keep-alives only, never a reconnect field.
        # Mark it through event_type so dispatch
        # judges the frame an error.
        event_type = "error"
dispatch()
# Wave 180 batch C (chat twin): the streamed
# output text never met the stated completion
# figure it counts, so 100000 characters
# beside a stated 1 token (or past the
# 512-token request cap beside no figure)
# scored 9/9. A generous 1024 characters per
# token bounds it; honest text stays inside.
if output_chars > (stated_completion
        if stated_completion is not None
        else 512) * 1024:
    error = True
# Wave 134 batch C: a single choice stating index 5
# (the proof asks for one choice; indexes state
# 0..n-1) and frames naming another model than
# requested scored 9/9 beside clean content.
# Wave 171 batch C: contiguity was not the bound -
# index 1 arriving beside index 0 (or carrying the
# finish empty) is a second choice the one-choice
# request never asked for, and scored 9/9. The
# only stated index is 0.
if seen_indexes and seen_indexes != {0}:
    error = True
# Invisible-only stream content is not content
# (wave 129 batch C, the has_text twin): a ZWSP
# delta beside a clean finish and [DONE] PASSed.
# Wave 130 batch C: format controls, variation
# selectors, braille blank and Hangul fillers are
# the same stub (the has_text twin).
import unicodedata
invisible = set("\u00ad\u034f\u115f\u1160\u180e\u2800\u3164\uffa0")
content = any(
    not ch.isspace() and ch not in invisible
    and unicodedata.category(ch) != "Cf"
    and not 0xFE00 <= ord(ch) <= 0xFE0F
    and not 0xE0100 <= ord(ch) <= 0xE01EF
    and ord(ch) > 31 and ord(ch) != 127
    for ch in content_text)
if error:
    print("error-frame")
elif content and (finish or done):
    print("ok" if stream_cost is None
          else f"ok:{stream_cost}")
elif content:
    print("truncated")
elif finish or done:
    print("no-content")
else:
    print("empty")
PYEOF2
)"
# Wave 155 batch C (responses twin): a stream created
# at an old process start beside the completion and
# responses stating now scored 9/9; its stamp meets
# theirs inside the bounded requests between them.
STREAM_CREATED="$(python3 - "$STREAM_FILE" <<'PYEOF3'
import json, sys
try:
    text = open(sys.argv[1], encoding="utf-8",
                errors="replace").read()
except Exception:
    print(""); sys.exit(0)
for line in text.splitlines():
    line = line.strip()
    if line.startswith("data:"):
        payload = line[5:].strip()
        try:
            frame = json.loads(payload)
        except Exception:
            continue
        if isinstance(frame, dict) and \
                type(frame.get("created")) is int:
            print(frame["created"]); sys.exit(0)
print("")
PYEOF3
)"
BODY_STAMP="$STREAM_CREATED"; BODY_STAMP_KIND="inference"
STREAM_MEET=1
stamps_meet "$COMP_CREATED" "$STREAM_CREATED" 4 || STREAM_MEET=0
stamps_meet "$RESP_CREATED" "$STREAM_CREATED" 3 || STREAM_MEET=0
# Wave 174 batch C: the extracted figures are
# the implied-minimum sides usage_sides states
# (twin, subset, and total spellings included,
# largest across frames), so they meet the
# priced floor and the context fit.
STREAM_USAGE="$(usage_sides stream < "$STREAM_FILE")"
STREAM_PROMPT="${STREAM_USAGE%% *}"
STREAM_REST="${STREAM_USAGE#* }"
STREAM_COMPLETION="${STREAM_REST%% *}"
STREAM_REST="${STREAM_REST#* }"
STREAM_SIDES_EXACT="${STREAM_REST%% *}"
STREAM_CACHE_TOKENS="${STREAM_REST##* }"
STREAM_COST_HDR="$(grep -i '^x-vibe-router-cost-micros:' "$HDRS" | tr -d '\r' | awk '{print $2}')"
case "$STREAM_VERDICT" in
  ok:*) STREAM_BODY_COST="${STREAM_VERDICT#ok:}" ;;
  *) STREAM_BODY_COST="" ;;
esac
priced_cost_ok "$STREAM_PROMPT" "$STREAM_COMPLETION" "$STREAM_BODY_COST" "$STREAM_COST_HDR" "$STREAM_CACHE_TOKENS" 1 "$STREAM_SIDES_EXACT" || STREAM_MEET=0
context_fit_ok "$STREAM_PROMPT" "$STREAM_COMPLETION" || STREAM_MEET=0
if [ "$STREAM_CURL" -ne 0 ]; then
  fail "stream curl exit=$STREAM_CURL status=${STREAM_STATUS:-000} verdict=${STREAM_VERDICT:-?} (timeout/transport failure is not a pass)"
elif [ "$STREAM_STATUS" != 200 ]; then
  fail "stream status=$STREAM_STATUS verdict=${STREAM_VERDICT:-?}"
elif case "$STREAM_VERDICT" in ok|ok:*) true;; *) false;; esac && [ "$STREAM_MEET" = 1 ] && served_in_catalog && headers_ok text/event-stream stream "$(wc -c < "$STREAM_FILE")" && { [ -z "$STREAM_COST_HDR" ] || [ "$STREAM_VERDICT" = ok ] || [ "$STREAM_COST_HDR" = "${STREAM_VERDICT#ok:}" ]; }; then
  pass "stream delivered content and terminated cleanly"
else
  fail "stream verdict=${STREAM_VERDICT:-?} (want content + finish/[DONE], no error frame)"
fi

BODY_STAMP=""; BODY_STAMP_KIND=""
# 8. Usage row recorded for the completion request-id.
if [ -z "$REQ_ID" ] && [ "$COMPLETION_STATUS" = 200 ]; then
  # Wave 127 batch C: a 200 completion with no
  # x-vibe-request-id header SKIPped the usage step
  # and the proof still exited 0, so a stub omitting
  # the header the router always mints scored a
  # pass without any usage row being checked. The
  # admin-unreachable SKIP below stays honest; a
  # missing request-id on a served completion is a
  # failure of the thing being proved.
  fail "usage row (completion 200 carried no x-vibe-request-id header)"
elif [ -z "$REQ_ID" ]; then
  skip "usage row (no request-id captured)"
else
  UOUT="$(curl_config_for_key "$ADMIN_KEY" | curl -sS -m 10 --max-filesize 16777216 -K - -D "$HDRS" -w $'\n%{http_code}' \
    "$BASE/api/usage/recent?request_id=$REQ_ID" 2>/dev/null)" || UOUT=$'\n000'
  USTATUS="${UOUT##*$'\n'}"
  UBODY="${UOUT%$'\n'*}"
  # Exact request-id match (wave 91 batch C L3): a
  # substring/regex grep passed on a longer id merely
  # containing this one. Parse and compare the field.
  # Wave 123 batch C: the matching row must also be
  # the successful completion's row — a row stating
  # status 500 / error_code beside the id PASSed,
  # proving a failure was recorded, not the proof.
  if [ "$USTATUS" = 200 ] && headers_ok application/json plain-usage "$(printf '%s' "$UBODY" | wc -c)" && printf '%s' "$UBODY" | REQ_ID_VALUE="$REQ_ID" PROOF_MODEL_VALUE="$MODEL" SERVED_VALUE="$SERVED" COMP_PROMPT_VALUE="$COMP_PROMPT" COMP_COMPLETION_VALUE="$COMP_COMPLETION" COMP_CACHE_VALUE="$COMP_CACHE" COMP_FAILOVERS_VALUE="$COMP_FAILOVERS" COMP_SERVED_MODEL_VALUE="$COMP_SERVED_MODEL" COMP_STRATEGY_VALUE="$COMP_STRATEGY" COMP_AFFINITY_VALUE="$COMP_AFFINITY" COMP_COST_VALUE="$COST_HDR" COMP_CACHE_READ_VALUE="${COMP_CACHE_READ:-}" COMP_CACHE_CREATION_VALUE="${COMP_CACHE_CREATION:-}" COMP_CREATED_VALUE="$COMP_CREATED" COMP_LATENCY_VALUE="$COMP_LATENCY" COMP_ELAPSED_VALUE="$COMP_ELAPSED" CATALOG_IDS_VALUE="$CATALOG_IDS" CATALOG_PRICES_VALUE="$CATALOG_PRICES" CATALOG_LIMITS_VALUE="$CATALOG_LIMITS" CATALOG_CREATED_VALUE="${CATALOG_CREATED:-}" HEALTH_STARTED_VALUE="${HEALTH_STARTED:-}" PROOF_TIMEOUT_VALUE="$TIMEOUT" python3 -c '
import json, os, sys, time
want = os.environ["REQ_ID_VALUE"]
def strict_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("duplicate key")
        obj[key] = value
    return obj
try:
    # Duplicate keys never judge last-wins (wave 129
    # batch C, the json_get twin).
    data = json.load(sys.stdin, object_pairs_hook=strict_object)
except Exception:
    sys.exit(1)
rows = data if isinstance(data, list) else data.get("rows") or data.get("data") or [data]
# Closed usage vocabulary (wave 141 batch C,
# health_keys_ok twin): invented wrapper / row /
# route / attempt / affinity fields scored 9/9.
# The row set is the recent-row shape plus the
# export spellings judged above as stated figures.
known_usage_keys = {
    "id", "request_id", "trace_id", "tags", "ts_ms",
    "requested_model", "served_model", "provider",
    "combo", "status", "streamed", "prompt_tokens",
    "completion_tokens", "cache_read_input_tokens",
    "cache_creation_input_tokens", "images_returned",
    "speech_input_chars", "transcription_millis",
    "search_units_micro", "usage_estimated",
    "latency_ms", "ttft_ms", "failovers",
    "error_code", "cached", "operation", "route",
    "total_tokens", "cost_micros", "cost", "unpriced",
    "role", "combo_strategy", "sticky_limit"}
known_route_keys = {
    "v", "combo", "chain_len", "served",
    "fell_back_past", "failovers", "truncated",
    "combo_strategy", "sticky_limit",
    "deadline_source", "deadline_ms",
    "deadline_exhausted", "affinity", "attempts"}
known_attempt_keys = {
    "candidate", "provider", "model", "index",
    "outcome", "status", "contacted", "verdict",
    "cooldown_ms", "blocked_for_ms", "sends",
    "member_budget_exhausted"}
known_affinity_keys = {
    "outcome", "source", "promoted_from_index"}
# Wave 130 batch C: the matching row could state a
# different requested_model, an embeddings
# operation, and negative token/latency/failover
# figures beside status 200 and still PASS; that
# is not the completion row this step proves.
def clean_row(r):
    # Wave 131 batch C: status 200.0 (== 200 in
    # Python), a negative row id, numeric
    # served_model/provider/combo/trace_id, string
    # tags, negative unit quantities, a string
    # route, streamed true (this completion did not
    # stream), and cache reads above the prompt
    # total they are a subset of all scored 9/9,
    # beside a second row for the same request_id
    # stating status 500 / an error code.
    if not (isinstance(r, dict) and r.get("request_id") == want
            and type(r.get("status")) is int and r.get("status") == 200
            and not r.get("error_code")):
        return False
    if not set(r) <= known_usage_keys:
        return False
    # Wave 161 batch C: the row figures the router
    # always states numeric/string/bool (the record
    # fields, plus the export cost/total/unpriced
    # spellings) stated null scored 9/9, because
    # every header/body meet read null as absent -
    # a row stating provider / served_model /
    # operation / requested_model / prompt_tokens /
    # cost_micros null beside the completion that
    # stated them all still recorded the request.
    # Absent stays tolerated for older stubs; the
    # legitimately-null fields (combo, trace_id,
    # tags, ttft_ms, error_code, route, role, unit
    # quantities) stay null-tolerated.
    for _key in ("id", "ts_ms", "requested_model",
                 "served_model", "provider", "status",
                 "streamed", "prompt_tokens",
                 "completion_tokens",
                 "cache_read_input_tokens",
                 "cache_creation_input_tokens",
                 "usage_estimated", "latency_ms",
                 "failovers", "cached", "operation",
                 "cost_micros", "total_tokens", "cost",
                 "unpriced"):
        if _key in r and r[_key] is None:
            return False
    route_keys = r.get("route")
    if isinstance(route_keys, dict):
        if not set(route_keys) <= known_route_keys:
            return False
        # Wave 162 batch C: the route trail figures
        # the record always states (v / chain_len /
        # served / failovers / truncated / attempts,
        # the attempt identity, the affinity outcome)
        # stated null scored 9/9 beside the judged
        # row; the legitimately-null route fields
        # (combo / affinity / deadline / strategy on
        # a direct serve, verdict / cooldown /
        # status on an uncontacted attempt) stay
        # tolerated.
        for _key in ("v", "chain_len", "served",
                     "failovers", "truncated",
                     "attempts"):
            if _key in route_keys \
                    and route_keys[_key] is None:
                return False
        affinity_keys = route_keys.get("affinity")
        if isinstance(affinity_keys, dict):
            for _key in ("outcome", "source"):
                if _key in affinity_keys \
                        and affinity_keys[_key] is None:
                    return False
        if isinstance(affinity_keys, dict) and \
                not set(affinity_keys) <= known_affinity_keys:
            return False
        attempts_keys = route_keys.get("attempts")
        if isinstance(attempts_keys, list):
            for attempt_keys in attempts_keys:
                if isinstance(attempt_keys, dict):
                    for _key in ("candidate", "provider",
                                 "model", "index",
                                 "outcome",
                                 "contacted", "sends"):
                        if _key in attempt_keys \
                                and attempt_keys[_key] is None:
                            return False
                if isinstance(attempt_keys, dict) and \
                        not set(attempt_keys) <= known_attempt_keys:
                    return False
    if r.get("streamed") is True:
        return False
    # Wave 136 batch C: a trace_id, tags, and a role
    # for a request that presented no trace context,
    # tags, or role header, a ttft on this
    # non-streamed row, and side-operation unit
    # quantities on a chat row scored 9/9 beside
    # them (the header never-earned twins).
    if r.get("trace_id") is not None:
        return False
    if r.get("tags"):
        return False
    if r.get("role") is not None:
        return False
    if r.get("ttft_ms") is not None:
        return False
    for key in ("images_returned", "speech_input_chars",
                "transcription_millis",
                "search_units_micro"):
        if r.get(key) not in (None, 0):
            return False
    # The row records the completion above, whose
    # headers stated the same cache verdict,
    # failover count, served model, combo strategy,
    # affinity outcome, and cost (wave 136 batch C:
    # each contradicting the header scored 9/9).
    comp_cache = os.environ.get("COMP_CACHE_VALUE") or ""
    if comp_cache in ("HIT", "MISS") and isinstance(
            r.get("cached"), bool):
        if r.get("cached") != (comp_cache == "HIT"):
            return False
    for env_key, row_key in (
            ("COMP_FAILOVERS_VALUE", "failovers"),
            ("COMP_COST_VALUE", "cost_micros")):
        stated = os.environ.get(env_key) or ""
        if stated.isdigit() and type(r.get(row_key)) is int \
                and r.get(row_key) != int(stated):
            return False
    comp_served = os.environ.get(
        "COMP_SERVED_MODEL_VALUE") or ""
    if comp_served and r.get("served_model") not in (
            None, comp_served):
        return False
    comp_strategy = os.environ.get(
        "COMP_STRATEGY_VALUE") or ""
    if comp_strategy and r.get("combo_strategy") not in (
            None, comp_strategy):
        return False
    # Wave 166 batch C: the route trail
    # failovers figure evaded the header meet
    # above (only the flat row figure was met),
    # so a trail stating failovers 2 beside a
    # header stating 0 scored 9/9; both state the
    # one recorded failover count. A stated
    # attempts list left empty beside the served
    # candidate, untruncated, scored 9/9 beside
    # it; the trail that served states its serve.
    _route_meet = r.get("route")
    if isinstance(_route_meet, dict):
        _hdr_failovers = os.environ.get(
            "COMP_FAILOVERS_VALUE") or ""
        if (_hdr_failovers.isdigit()
                and type(_route_meet.get("failovers")) is int
                and _route_meet.get("failovers")
                != int(_hdr_failovers)):
            return False
        if (_route_meet.get("attempts") == []
                and _route_meet.get("truncated") is not True
                and _route_meet.get("served") is not None):
            return False
    comp_affinity = os.environ.get(
        "COMP_AFFINITY_VALUE") or ""
    route_affinity = None
    if isinstance(r.get("route"), dict) and isinstance(
            r["route"].get("affinity"), dict):
        route_affinity = r["route"]["affinity"].get(
            "outcome")
    if comp_affinity and route_affinity not in (
            None, comp_affinity):
        return False
    for key in ("served_model", "provider", "combo", "trace_id", "role"):
        if r.get(key) is not None and not isinstance(r.get(key), str):
            return False
    tags = r.get("tags")
    if tags is not None and not (
        isinstance(tags, list) and all(isinstance(t, str) for t in tags)
    ):
        return False
    # Wave 132 batch C: a row naming a different
    # provider than the completion header stated, an
    # invisible-only served_model, ts_ms 0, ttft
    # above latency, and a route object stating
    # v "banana" / attempts "banana" / failovers
    # contradicting the row scored 9/9 beside them.
    # Wave 134 batch C: a row whose total_tokens
    # contradicts prompt+completion, a cached row
    # naming a non-cache provider/served_model, a
    # served_model prefix naming another provider, a
    # ttft_ms of 0 (null is unknown, never zero),
    # non-canonical tags, a malformed trace_id, and
    # a route stating combo_strategy "fallback"
    # (only round_robin states), fell_back_past past
    # its chain, attempt outcome/verdict "banana"
    # with an index past the chain, and affinity
    # outcome/source "banana" scored 9/9 beside them.
    # Wave 135 batch C: a ts_ms in year 2286, an
    # unpriced row stating a positive cost, flat
    # combo_strategy "banana" with sticky_limit -3, a
    # deadline trail for a deadline the proof never
    # presented, a served attempt stating verdict
    # fallback beside status 500, and an affinity
    # promoted_from_index past its chain scored 9/9.
    # Wave 133 batch C: a row whose prompt/completion
    # token figures contradict the completion usage
    # they record, a negative total_tokens /
    # cost_micros or a string cost, a cached row
    # stating failovers, and a route whose attempts
    # outnumber its chain_len, whose served prefix
    # names another provider, or whose combo
    # contradicts the row combo scored 9/9 beside
    # them.
    served = os.environ.get("SERVED_VALUE") or ""
    if served and r.get("provider") not in (None, served):
        return False
    invisible = set(
        "\u00ad\u034f\u115f\u1160\u180e\u200b\u200c\u200d\u200e\u200f"
        "\u202a\u202b\u202c\u202d\u202e\u2060\u2061\u2062\u2063\u2064"
        "\u206a\u206b\u206c\u206d\u206e\u206f\u2800\u3164\ufeff\uffa0")
    for key in ("served_model", "provider", "combo"):
        value = r.get(key)
        if value is not None and not (
            isinstance(value, str) and value
            and set(value) - invisible - set(" \t\r\n")
        ):
            return False
    # The row records the completion this proof just
    # made: a ts_ms from years ago, or a latency
    # past the bounded proof timeout, is not the
    # row of that completion (wave 137 batch C; a
    # day of clock-skew slack stays tolerated).
    if r.get("ts_ms") is not None and not (
        type(r.get("ts_ms")) is int and r.get("ts_ms") > 0
        and (time.time() - 86400) * 1000 <= r.get("ts_ms")
        and r.get("ts_ms") <= (time.time() + 604800) * 1000
    ):
        return False
    try:
        timeout_ms = float(os.environ.get(
            "PROOF_TIMEOUT_VALUE", "120")) * 1000
    except ValueError:
        timeout_ms = 120000
    if (type(r.get("latency_ms")) is int
            and r.get("latency_ms") > timeout_ms + 5000):
        return False
    if (type(r.get("ttft_ms")) is int
            and type(r.get("latency_ms")) is int
            and r.get("ttft_ms") > r.get("latency_ms")):
        return False
    route = r.get("route")
    if route is not None:
        if not isinstance(route, dict):
            return False
        if route.get("v") not in (None, 1):
            return False
        for key in ("combo", "served", "deadline_source"):
            if route.get(key) is not None and not isinstance(
                route.get(key), str
            ):
                return False
        for key in ("chain_len", "fell_back_past", "failovers",
                    "sticky_limit", "deadline_ms"):
            value = route.get(key)
            if value is not None and not (
                type(value) is int and value >= 0
            ):
                return False
        for key in ("truncated", "deadline_exhausted"):
            if type(route.get(key)) not in (bool, type(None)):
                return False
        if route.get("combo_strategy") not in (None, "round_robin"):
            return False
        if route.get("sticky_limit") is not None and not (
                route.get("combo_strategy") == "round_robin"
                and type(route.get("sticky_limit")) is int
                and route.get("sticky_limit") > 0):
            return False
        # The proof presents no deadline, so no
        # deadline trail states on its row (wave 135
        # batch C, the header twin).
        if (route.get("deadline_source") is not None
                or route.get("deadline_ms") is not None
                or route.get("deadline_exhausted") is not None):
            return False
        if (type(route.get("fell_back_past")) is int
                and type(route.get("chain_len")) is int
                and route.get("fell_back_past") >= route.get("chain_len")):
            return False
        if (type(route.get("fell_back_past")) is int
                and type(route.get("failovers")) is int
                and route.get("served") is not None
                and route.get("fell_back_past") != route.get("failovers")):
            return False
        if (type(route.get("failovers")) is int
                and type(r.get("failovers")) is int
                and route.get("failovers") != r.get("failovers")):
            return False
        attempts = route.get("attempts")
        if attempts is not None:
            if not isinstance(attempts, list):
                return False
            indexes = [a.get("index") for a in attempts
                       if isinstance(a, dict)
                       and type(a.get("index")) is int]
            if len(set(indexes)) != len(indexes):
                return False
            for attempt in attempts:
                if not isinstance(attempt, dict):
                    return False
                for key in ("candidate", "provider", "model",
                            "outcome", "verdict"):
                    if attempt.get(key) is not None and not isinstance(
                        attempt.get(key), str
                    ):
                        return False
                for key in ("index", "cooldown_ms",
                            "blocked_for_ms", "sends"):
                    value = attempt.get(key)
                    if value is not None and not (
                        type(value) is int and value >= 0
                    ):
                        return False
                if attempt.get("status") is not None and not (
                    type(attempt.get("status")) is int
                    and 100 <= attempt.get("status") <= 599
                ):
                    return False
                for key in ("contacted", "member_budget_exhausted"):
                    if type(attempt.get(key)) not in (bool, type(None)):
                        return False
                if attempt.get("outcome") not in (
                        None, "served", "failed", "client_error",
                        "context_overflow", "blocked_cooldown",
                        "blocked_rate_limited", "demoted_capability",
                        "demoted_context", "demoted_modality",
                        "skipped_budget", "skipped_capability",
                        "skipped_data_policy", "skipped_price_ceiling",
                        "skipped_provider_preference",
                        "skipped_require_parameters", "malformed",
                        "format_mismatch", "budget_blocked",
                        "not_tried_attempt_cap", "not_tried_deadline"):
                    return False
                if attempt.get("verdict") not in (
                        None, "success", "fallback", "client_error",
                        "failover_no_cooldown", "context_overflow",
                        "timed_out"):
                    return False
                candidate = attempt.get("candidate")
                if isinstance(candidate, str) and "/" in candidate:
                    if attempt.get("provider") not in (
                            None, candidate.split("/", 1)[0]):
                        return False
                    if attempt.get("model") not in (
                            None, candidate.split("/", 1)[1]):
                        return False
                if (type(attempt.get("index")) is int
                        and type(route.get("chain_len")) is int
                        and route.get("chain_len") > 0
                        and attempt.get("index") >= route.get("chain_len")):
                    return False
                if attempt.get("contacted") is True and (
                        type(attempt.get("sends")) is int
                        and attempt.get("sends") == 0):
                    return False
                if attempt.get("contacted") is False and (
                        type(attempt.get("sends")) is int
                        and attempt.get("sends") != 0):
                    return False
                if attempt.get("cooldown_ms") is not None and (
                        attempt.get("verdict") not in (None, "fallback")):
                    return False
                if attempt.get("blocked_for_ms") is not None and (
                        attempt.get("outcome") not in (
                            None, "blocked_cooldown",
                            "blocked_rate_limited", "budget_blocked")):
                    return False
                if attempt.get("outcome") == "served" and (
                        attempt.get("verdict") not in (None, "success")
                        or attempt.get("contacted") is False
                        or (type(attempt.get("status")) is int
                            and not 200 <= attempt.get("status") <= 299)):
                    return False
        affinity = route.get("affinity")
        if affinity is not None:
            if not isinstance(affinity, dict):
                return False
            for key in ("outcome", "source"):
                if affinity.get(key) is not None and not isinstance(
                    affinity.get(key), str
                ):
                    return False
            if affinity.get("outcome") not in (
                    None, "hit", "promoted", "failed", "miss",
                    "blocked", "spilled"):
                return False
            if affinity.get("source") not in (
                    None, "session_header", "prompt_cache_key",
                    "prefix"):
                return False
            promoted = affinity.get("promoted_from_index")
            if promoted is not None and not (
                type(promoted) is int and promoted >= 0
            ):
                return False
            if (type(promoted) is int
                    and type(route.get("chain_len")) is int
                    and promoted >= route.get("chain_len")):
                return False
            if promoted is not None and (
                    affinity.get("outcome") != "promoted"
                    or promoted < 1):
                return False
    if r.get("requested_model") not in (None, os.environ["PROOF_MODEL_VALUE"]):
        return False
    # Wave 167 batch C: the flat row combo named a
    # combo the proof never requested ("other"
    # beside requested_model "m", no route trail)
    # and scored 9/9; the row combo is the requested
    # combo/alias itself or null on a direct serve
    # (the route combo meet above only tied the
    # trail to the flat figure, never to the request).
    if r.get("combo") not in (None, os.environ["PROOF_MODEL_VALUE"]):
        return False
    _route_combo = r.get("route")
    if isinstance(_route_combo, dict) and _route_combo.get(
            "combo") not in (None, os.environ["PROOF_MODEL_VALUE"]):
        return False
    # The row records the completion above: its token
    # figures are the usage figures of that completion
    # (an estimated row is the one honest exception).
    if r.get("usage_estimated") is not True:
        for key, env_key in (
                ("prompt_tokens", "COMP_PROMPT_VALUE"),
                ("completion_tokens", "COMP_COMPLETION_VALUE")):
            stated = os.environ.get(env_key) or ""
            if (stated.isdigit() and type(r.get(key)) is int
                    and r.get(key) != int(stated)):
                return False
        # Wave 176 batch C: the row cache figures
        # never met the body cache figures they
        # record, so a row stating cache_read 5
        # beside a body stating 0 scored 9/9 (and
        # the row priced floor read the lie).
        # Absent on either side stays tolerated.
        for key, env_key in (
                ("cache_read_input_tokens",
                 "COMP_CACHE_READ_VALUE"),
                ("cache_creation_input_tokens",
                 "COMP_CACHE_CREATION_VALUE")):
            stated = os.environ.get(env_key) or ""
            if (stated.isdigit() and type(r.get(key)) is int
                    and r.get(key) != int(stated)):
                return False
    for key in ("total_tokens", "cost_micros"):
        value = r.get(key)
        if value is not None and not (type(value) is int and value >= 0):
            return False
    cost = r.get("cost")
    if cost is not None and not (
            type(cost) in (int, float) and 0 <= cost < float("inf")):
        return False
    if (type(r.get("cost_micros")) is int
            and type(cost) in (int, float)
            and abs(cost * 1000000 - r.get("cost_micros")) > 1):
        return False
    if type(r.get("unpriced")) not in (bool, type(None)):
        return False
    if r.get("unpriced") is True and (
            type(r.get("cost_micros")) is int
            and r.get("cost_micros") > 0):
        return False
    # Wave 159 batch C: the row cost meets the
    # catalog price beside its tokens, the
    # completion twin above (a row stating 999
    # beside a priced catalog scored 9/9 when the
    # completion stated no cost to meet). A cached
    # row states a true 0; stated cache tokens
    # price at rates the catalog does not state.
    # Wave 174 batch C (row twin): cache sides or
    # a total stated beside no prompt/completion
    # side state minima for them, so the priced
    # and context meets below read the implied
    # sides like every other surface.
    _row_cache = sum(
        v for v in (r.get("cache_read_input_tokens"),
                    r.get("cache_creation_input_tokens"))
        if type(v) is int)
    _row_total = r.get("total_tokens") \
        if type(r.get("total_tokens")) is int else None
    _row_prompt = r.get("prompt_tokens") \
        if type(r.get("prompt_tokens")) is int else None
    _row_completion = r.get("completion_tokens") \
        if type(r.get("completion_tokens")) is int else None
    _pmin = _row_cache
    _cmin = 0
    if _row_total is not None:
        _pmin = max(_pmin, _row_total - (
            _row_completion
            if _row_completion is not None else 512), 0)
        _cmin = max(_cmin, _row_total - (
            _row_prompt
            if _row_prompt is not None else 1000000), 0)
    if _row_prompt is None and (_pmin or _row_total is not None):
        _row_prompt = _pmin
    elif _row_prompt is not None:
        _row_prompt = max(_row_prompt, _pmin)
    if _row_completion is None and (_cmin or _row_total is not None):
        _row_completion = _cmin
    elif _row_completion is not None:
        _row_completion = max(_row_completion, _cmin)
    if r.get("cached") is not True:
        try:
            _prices = json.loads(os.environ.get(
                "CATALOG_PRICES_VALUE") or "{}")
        except Exception:
            _prices = {}
        _key = r.get("served_model") or os.environ.get(
            "COMP_SERVED_MODEL_VALUE") or os.environ.get(
            "PROOF_MODEL_VALUE")
        _price = _prices.get(_key)
        _cache_tokens = sum(
            v for v in (
                r.get("cache_read_input_tokens"),
                r.get("cache_creation_input_tokens"))
            if type(v) is int)
        if (isinstance(_price, list) and len(_price) == 2
                and all(type(x) is int and x >= 0
                        for x in _price)
                and type(r.get("cost_micros")) is int
                and (_row_prompt is not None
                     or _row_completion is not None)):
            _prompt = _row_prompt
            _completion = _row_completion
            if (_cache_tokens == 0
                    and type(r.get("prompt_tokens")) is int
                    and type(r.get("completion_tokens"))
                    is int):
                if r["cost_micros"] != (
                        _prompt * _price[0]
                        + _completion * _price[1]
                        + 500000) // 1000000:
                    return False
            else:
                # Wave 162 batch C (priced_cost_ok
                # twin): stated cache tokens (or a
                # one-sided row) exempted the row cost
                # whole; the uncached side floors it.
                _uncached = max(
                    (_prompt or 0) - _cache_tokens, 0)
                _floor = (_uncached * _price[0]
                          + (_completion or 0) * _price[1]
                          + 500000) // 1000000
                if r["cost_micros"] < _floor:
                    return False
    # Wave 160 batch C (usage-row twin): the row
    # token figures meet the served entry stated
    # context_length / max_output like every other
    # surface; a cache row replays an earlier serve
    # and stays exempt.
    if r.get("cached") is not True:
        try:
            _limits = json.loads(os.environ.get(
                "CATALOG_LIMITS_VALUE") or "{}")
        except Exception:
            _limits = {}
        _lkey = r.get("served_model") or os.environ.get(
            "COMP_SERVED_MODEL_VALUE") or os.environ.get(
            "PROOF_MODEL_VALUE")
        _entry = _limits.get(_lkey)
        if isinstance(_entry, list) and len(_entry) == 2:
            _context, _max_output = _entry
            if type(_context) is int \
                    and _row_prompt is not None \
                    and _row_prompt > _context:
                return False
            if type(_context) is int \
                    and _row_prompt is not None \
                    and _row_completion is not None \
                    and _row_prompt + _row_completion \
                    > _context:
                return False
            if type(_max_output) is int \
                    and _row_completion is not None \
                    and _row_completion > _max_output:
                return False
    if r.get("combo_strategy") not in (None, "round_robin"):
        return False
    if r.get("sticky_limit") is not None and not (
            r.get("combo_strategy") == "round_robin"
            and type(r.get("sticky_limit")) is int
            and r.get("sticky_limit") > 0):
        return False
    if r.get("role") not in (None, "boss", "code", "debug", "chat"):
        return False
    if r.get("cached") is True and r.get("failovers") not in (None, 0):
        return False
    route = r.get("route")
    if isinstance(route, dict):
        attempts = route.get("attempts")
        chain_len = route.get("chain_len")
        if (isinstance(attempts, list)
                and type(chain_len) is int
                and len(attempts) > chain_len):
            return False
        served_route = route.get("served")
        # Wave 142 batch C: route.served naming a
        # different candidate than the row
        # served_model scored 9/9; both state the
        # one candidate that served (cache exempt,
        # its row states the cache label).
        if (isinstance(served_route, str)
                and isinstance(r.get("served_model"), str)
                and r.get("provider") != "cache"
                and r.get("served_model") != "cache"
                and served_route != r.get("served_model")):
            return False
        if (isinstance(served_route, str) and "/" in served_route
                and r.get("provider") not in (None, "cache")
                and served_route.split("/", 1)[0] != r.get("provider")):
            return False
        if (route.get("combo") is not None
                and r.get("combo") is not None
                and route.get("combo") != r.get("combo")):
            return False
    if all(type(r.get(k)) is int for k in
           ("prompt_tokens", "completion_tokens", "total_tokens")):
        if r["total_tokens"] != r["prompt_tokens"] + r["completion_tokens"]:
            return False
    if r.get("cached") is True and (
            r.get("provider") not in (None, "cache")
            or r.get("served_model") not in (None, "cache")):
        return False
    if (r.get("provider") == "cache"
            or r.get("served_model") == "cache") \
            and r.get("cached") is not True:
        return False
    served_model = r.get("served_model")
    if (isinstance(served_model, str) and "/" in served_model
            and r.get("provider") not in (None, "cache")
            and served_model.split("/", 1)[0] != r.get("provider")):
        return False
    if r.get("ttft_ms") is not None and not (
            type(r.get("ttft_ms")) is int and r.get("ttft_ms") > 0):
        return False
    tags = r.get("tags")
    if tags is not None:
        import re as _re
        if not (isinstance(tags, list)
                and tags == sorted(set(tags))
                and all(isinstance(t, str)
                        and _re.fullmatch(r"[A-Za-z0-9._:/=-]{1,64}", t)
                        for t in tags)):
            return False
    trace_id = r.get("trace_id")
    if trace_id is not None and not (
            isinstance(trace_id, str) and len(trace_id) == 32
            and all(c in "0123456789abcdef" for c in trace_id)
            and trace_id != "0" * 32):
        return False
    route = r.get("route")
    if isinstance(route, dict) and isinstance(route.get("attempts"), list):
        attempts = route["attempts"]
        if attempts and route.get("truncated") is not True:
            last = attempts[-1]
            if isinstance(last, dict) and last.get("outcome") not in (
                    None, "served"):
                return False
            if (isinstance(last, dict)
                    and route.get("served") is not None
                    and last.get("candidate") not in (
                        None, route.get("served"))):
                return False
    # Wave 145 batch C: the served candidate on the row
    # is a catalog entry and its timestamp cannot
    # precede the process start the catalog states
    # as created; both scored 9/9 unchecked.
    try:
        catalog_ids = json.loads(
            os.environ.get("CATALOG_IDS_VALUE") or "[]")
    except Exception:
        catalog_ids = []
    if catalog_ids and r.get("served_model") not in (
            None, "cache") \
            and r.get("served_model") not in catalog_ids:
        return False
    # Wave 154 batch C: the route trail beside that
    # row was never met with the catalog, so a
    # route.served / attempt candidate naming a
    # model no catalog entry states scored 9/9; the
    # chain that served is catalog entries. The
    # same request figures meet too: a completion
    # created six days before its usage row ts_ms
    # (both inside their own bounds beside an old
    # process start), and a latency header of 60s
    # beside a row latency of 1ms (the header is
    # stamped after the row records, cache hits
    # state 0 beside a small row figure), each
    # scored 9/9.
    if catalog_ids and isinstance(route, dict):
        _route_served = route.get("served")
        if _route_served not in (None, "cache") \
                and _route_served not in catalog_ids:
            return False
        _attempts = route.get("attempts")
        if isinstance(_attempts, list):
            for _attempt in _attempts:
                if isinstance(_attempt, dict) \
                        and _attempt.get("candidate") \
                        not in (None, "cache") \
                        and _attempt.get("candidate") \
                        not in catalog_ids:
                    return False
    _comp_created = os.environ.get(
        "COMP_CREATED_VALUE") or ""
    if _comp_created.isdigit() \
            and type(r.get("ts_ms")) is int \
            and abs(r["ts_ms"] / 1000
                    - int(_comp_created)) \
            > timeout_ms / 1000 + 300:
        return False
    _comp_latency = os.environ.get(
        "COMP_LATENCY_VALUE") or ""
    if _comp_latency.isdigit() \
            and type(r.get("latency_ms")) is int \
            and abs(int(_comp_latency)
                    - r["latency_ms"]) > 5000:
        return False
    # Wave 155 batch C: a usage-row latency of 60s
    # beside an instant measured completion (no
    # latency header to meet) scored 9/9; the row
    # latency meets the measured elapsed like the
    # header figure does.
    _comp_elapsed = os.environ.get(
        "COMP_ELAPSED_VALUE") or ""
    try:
        _comp_elapsed_ms = float(_comp_elapsed) * 1000
    except ValueError:
        _comp_elapsed_ms = None
    if _comp_elapsed_ms is not None \
            and type(r.get("latency_ms")) is int \
            and r["latency_ms"] > _comp_elapsed_ms + 5000:
        return False
    catalog_created = os.environ.get(
        "CATALOG_CREATED_VALUE") or ""
    if catalog_created.isdigit() \
            and type(r.get("ts_ms")) is int \
            and r["ts_ms"] < (int(catalog_created) - 300) * 1000:
        return False
    # Wave 151 batch C: the same floor from the
    # health-stated start, for a catalog stating no
    # created figure; a usage row timestamped an
    # hour before the process started scored 9/9.
    health_started = os.environ.get(
        "HEALTH_STARTED_VALUE") or ""
    if health_started.replace(".", "", 1).isdigit() \
            and type(r.get("ts_ms")) is int \
            and r["ts_ms"] < \
            (float(health_started) - 300) * 1000:
        return False
    # Wave 152 batch C: ceiling twin; a row stamped
    # six days ahead beside the stated start scored
    # 9/9 inside the generic week bound. Wave 153
    # batch C: the catalog created figure states
    # that same start, so it anchors the ceiling
    # beside the health figure.
    if (health_started.replace(".", "", 1).isdigit()
            or catalog_created.isdigit()) \
            and type(r.get("ts_ms")) is int \
            and r["ts_ms"] > (time.time() + 300) * 1000:
        return False
    if r.get("operation") not in (None, "chat"):
        return False
    for key in ("id", "prompt_tokens", "completion_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens", "latency_ms",
                "ttft_ms", "failovers", "ts_ms",
                "images_returned", "speech_input_chars",
                "transcription_millis", "search_units_micro"):
        value = r.get(key)
        if value is not None and not (type(value) is int and value >= 0):
            return False
    for key in ("streamed", "cached", "usage_estimated"):
        if type(r.get(key)) not in (bool, type(None)):
            return False
    # The row records the same capped completion
    # (wave 138 batch C): token/cost/failover/route
    # figures past the bounds of the request scored
    # 9/9 when the completion stated no usage to
    # cross-check against.
    for key, bound in (
            ("prompt_tokens", 1000000),
            ("completion_tokens", 512),
            ("total_tokens", 1000512),
            ("cache_read_input_tokens", 1000000),
            ("cache_creation_input_tokens", 1000000),
            ("cost_micros", 1000000000000),
            ("failovers", 100000)):
        value = r.get(key)
        if type(value) is int and value > bound:
            return False
    route = r.get("route")
    if isinstance(route, dict):
        for key in ("chain_len", "fell_back_past",
                    "failovers", "sticky_limit"):
            value = route.get(key)
            if type(value) is int and value > 100000:
                return False
        attempts = route.get("attempts")
        if isinstance(attempts, list):
            for attempt in attempts:
                if not isinstance(attempt, dict):
                    continue
                if (type(attempt.get("sends")) is int
                        and attempt["sends"] > 100000):
                    return False
                for key in ("cooldown_ms",
                            "blocked_for_ms"):
                    value = attempt.get(key)
                    if (type(value) is int
                            and value > 86400000):
                        return False
    prompt = r.get("prompt_tokens")
    _bound = prompt if type(prompt) is int else 1000000
    for key in ("cache_read_input_tokens",
                "cache_creation_input_tokens"):
        value = r.get(key)
        if type(value) is int and value > _bound:
            return False
    # Wave 146 batch C: cache reads plus
    # creations past the prompt they subset
    # (each alone fit; the canonical clamp
    # bounds their sum) scored 9/9.
    _cache_sum = sum(
        r[key] for key in (
            "cache_read_input_tokens",
            "cache_creation_input_tokens")
        if type(r.get(key)) is int)
    if _cache_sum > _bound:
        return False
    # Wave 146 batch C: two served attempts, a
    # success verdict on a failed attempt, and a
    # served attempt stating zero sends scored 9/9
    # beside the judged last-attempt relations; one
    # request serves once, through a real send.
    route = r.get("route")
    if isinstance(route, dict) and isinstance(
            route.get("attempts"), list):
        _attempts = [a for a in route["attempts"]
                     if isinstance(a, dict)]
        if sum(1 for a in _attempts
               if a.get("outcome") == "served") > 1:
            return False
        for a in _attempts:
            if a.get("verdict") == "success" and \
                    a.get("outcome") not in (None, "served"):
                return False
            if a.get("outcome") == "served" and \
                    type(a.get("sends")) is int and \
                    a["sends"] < 1:
                return False
    # Wave 147 batch C: the attempt outcome was
    # judged as a label beside its own fields, so a
    # blocked/skipped/demoted attempt stating it
    # contacted upstream (with sends, a status, or
    # a verdict no no-contact entry books), a
    # verdict naming the health booking of another outcome
    # booking (client_error on a failed attempt,
    # fallback on a client error), a serve after a
    # terminal client error or a not-tried tail
    # entry, a member_budget_exhausted stated
    # false (serialized only when true) or true on
    # the served attempt (the bound ended that
    # attempt), a chain_len of zero beside the
    # candidate that served, and a combo strategy
    # beside no combo it could strategize each
    # scored 9/9.
    route = r.get("route")
    if isinstance(route, dict):
        if route.get("chain_len") == 0 and (
                route.get("served") is not None
                or route.get("attempts")):
            return False
        if route.get("combo_strategy") is not None and \
                route.get("combo") is None and \
                r.get("combo") is None:
            return False
        if isinstance(route.get("attempts"), list):
            _no_contact = (
                "blocked_cooldown", "blocked_rate_limited",
                "skipped_budget", "skipped_capability",
                "skipped_data_policy",
                "skipped_price_ceiling",
                "skipped_provider_preference",
                "skipped_require_parameters",
                "demoted_capability", "demoted_context",
                "demoted_modality",
                "not_tried_attempt_cap",
                "not_tried_deadline")
            _verdicts = {
                "served": (None, "success"),
                "failed": (None, "fallback",
                           "failover_no_cooldown",
                           "timed_out"),
                "client_error": (None, "client_error"),
                "context_overflow": (None,
                                     "context_overflow"),
                "malformed": (None,),
                "format_mismatch": (None,),
            }
            _terminal = False
            for a in route["attempts"]:
                if not isinstance(a, dict):
                    continue
                outcome = a.get("outcome")
                if _terminal and outcome == "served":
                    return False
                if outcome in ("client_error",
                               "not_tried_attempt_cap",
                               "not_tried_deadline"):
                    _terminal = True
                if outcome in _no_contact:
                    if a.get("contacted") is True:
                        return False
                    if type(a.get("sends")) is int and \
                            a["sends"] != 0:
                        return False
                    if a.get("status") is not None:
                        return False
                    if a.get("verdict") is not None:
                        return False
                elif outcome in _verdicts:
                    if a.get("verdict") not in \
                            _verdicts[outcome]:
                        return False
                if a.get("member_budget_exhausted") \
                        is False:
                    return False
                if a.get("member_budget_exhausted") \
                        is True and outcome == "served":
                    return False
    if r.get("combo_strategy") is not None and \
            r.get("combo") is None and not (
                isinstance(route, dict)
                and route.get("combo") is not None):
        return False
    if isinstance(route, dict) and \
            r.get("combo_strategy") is not None and \
            route.get("combo_strategy") is not None and \
            r.get("combo_strategy") != \
            route.get("combo_strategy"):
        return False
    return True
matching = [r for r in rows
            if isinstance(r, dict) and r.get("request_id") == want]
sys.exit(0 if not (isinstance(data, dict) and data.get("error"))
         and not (isinstance(data, dict)
                  and "rows" in data and "data" in data)
         and not (isinstance(data, dict)
                  and not set(data) <= {"rows", "data", "error"}
                  and ("rows" in data or "data" in data))
         and len(matching) == 1 and clean_row(matching[0]) else 1)
'; then
    pass "usage row recorded for $(sanitize_display "$REQ_ID")"
  elif [ "$USTATUS" = 401 ] || [ "$USTATUS" = 403 ] || [ "$USTATUS" = 000 ]; then
    skip "usage row (admin API status=$USTATUS; set VIBE_ROUTER_ADMIN_KEY)"
  else
    fail "usage row lookup status=$USTATUS"
  fi
fi

echo "== proof: $PASS pass, $FAIL fail, $SKIP skip =="
[ "$FAIL" -eq 0 ]
