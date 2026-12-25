#!/bin/sh
# Vibe Router container HEALTHCHECK probe (wave 104 batch C).
#
# The image HEALTHCHECK used to curl a hardcoded
# http://127.0.0.1:20128/health/ready, so a container
# started with an overridden --port (or a config port and
# no --port) reported unhealthy forever while serving
# fine. This probe follows the configured bind instead:
#
#   1. --port/-p and --host on the server process command
#      line (/proc/1/cmdline; the entrypoint execs the
#      binary, so PID 1 is the server). CLI flags override
#      the config in the binary, so they win here too.
#   2. server.port / server.host in the config file named
#      by --config/-c on that command line, else
#      /data/vibe-router.toml. Both the [server] table and
#      the dotted server.port spelling are read.
#   3. The documented defaults (127.0.0.1:20128).
#
# A wildcard bind (0.0.0.0 / ::) is probed on loopback.
# Readiness semantics are unchanged: /health/ready is
# unauthenticated and green means process + storage + not
# draining only, never that inference can serve.
#
# The two environment overrides exist so the script can be
# exercised outside a container (tests); they only choose
# which files are read, and the probed host/port are
# validated before they reach the URL.
set -u

cmdline_file="${VIBE_ROUTER_HEALTHCHECK_CMDLINE_FILE:-/proc/1/cmdline}"
config_file="${VIBE_ROUTER_HEALTHCHECK_CONFIG:-/data/vibe-router.toml}"

cli_host=""
cli_port=""
cli_config=""

# Parse the server argv (NUL-separated) when PID 1 really
# is the router; a foreign command line is not parsed for
# flags that happen to share a spelling.
if [ -r "$cmdline_file" ]; then
    argv0=""
    expect=""
    # tr turns the NUL separators into newlines; argument
    # values with embedded newlines are not valid serve
    # flags, so line-wise reading is safe here.
    args="$(tr '\0' '\n' < "$cmdline_file" 2>/dev/null)"
    old_ifs="$IFS"
    IFS='
'
    set -f
    # shellcheck disable=SC2086
    set -- $args
    IFS="$old_ifs"
    set +f
    if [ "$#" -gt 0 ]; then
        argv0="${1##*/}"
    fi
    case "$argv0" in
        vibe-router|vibe-router.exe)
            shift
            for arg in "$@"; do
                if [ -n "$expect" ]; then
                    case "$expect" in
                        host) cli_host="$arg" ;;
                        port) cli_port="$arg" ;;
                        config) cli_config="$arg" ;;
                    esac
                    expect=""
                    continue
                fi
                case "$arg" in
                    --host) expect=host ;;
                    --host=*) cli_host="${arg#--host=}" ;;
                    --port|-p) expect=port ;;
                    --port=*) cli_port="${arg#--port=}" ;;
                    -p=*) cli_port="${arg#-p=}" ;;
                    -p?*) cli_port="${arg#-p}" ;;
                    --config|-c) expect=config ;;
                    --config=*) cli_config="${arg#--config=}" ;;
                    -c=*) cli_config="${arg#-c=}" ;;
                    -c?*) cli_config="${arg#-c}" ;;
                esac
            done
            ;;
    esac
fi

# A config named on the command line is the one the server
# loaded; the environment override (tests) wins over both.
if [ -z "${VIBE_ROUTER_HEALTHCHECK_CONFIG:-}" ] && [ -n "$cli_config" ]; then
    config_file="$cli_config"
fi

config_host=""
config_port=""
if [ -r "$config_file" ]; then
    # Bounded TOML read: only the [server] table's host /
    # port and the dotted server.host / server.port keys.
    # Comments and other sections' keys are ignored. This
    # is a probe, not a parser: anything it cannot read
    # plainly falls back to the defaults below, and a
    # plainly invalid port fails the check by name.
    parsed="$(awk '
        function trim(s) { gsub(/^[ \t\r]+|[ \t\r]+$/, "", s); return s }
        function unquote(s) {
            s = trim(s)
            if (s ~ /^"[^"]*"/) { sub(/^"/, "", s); sub(/".*$/, "", s); return s }
            if (s ~ /^\x27[^\x27]*\x27/) { sub(/^\x27/, "", s); sub(/\x27.*$/, "", s); return s }
            return ""
        }
        # A TOML comment starts at a # outside any string,
        # glued to the value or not (`port=20198#x` is
        # valid TOML the binary accepts; wave 108 batch C:
        # requiring whitespace before the # read the port
        # as `20198#x` and reported unhealthy forever).
        function strip_comment(s,   out, i, c, in_dq, in_sq) {
            out = ""
            for (i = 1; i <= length(s); i++) {
                c = substr(s, i, 1)
                if (in_dq && c == "\\") {
                    out = out c substr(s, i + 1, 1)
                    i++
                    continue
                }
                if (c == "\"" && !in_sq) in_dq = !in_dq
                else if (c == "\x27" && !in_dq) in_sq = !in_sq
                else if (c == "#" && !in_dq && !in_sq) break
                out = out c
            }
            return out
        }
        # Normalise a TOML key (wave 109 batch C): quoted
        # parts (`"port"`, server . \x27host\x27) and
        # spaces around the dots are spellings the binary
        # accepts; reading only the bare spelling probed
        # the default port and reported unhealthy
        # forever. A dot inside quotes is part of the
        # quoted name, not a separator.
        function norm_key(s,   out, part, i, c, in_dq, in_sq) {
            s = trim(s)
            out = ""
            part = ""
            for (i = 1; i <= length(s) + 1; i++) {
                c = (i <= length(s)) ? substr(s, i, 1) : "."
                if (c == "\"" && !in_sq) in_dq = !in_dq
                else if (c == "\x27" && !in_dq) in_sq = !in_sq
                if (c == "." && !in_dq && !in_sq) {
                    part = trim(part)
                    if ((part ~ /^".*"$/) || (part ~ /^\x27.*\x27$/)) {
                        part = substr(part, 2, length(part) - 2)
                    }
                    out = (out == "") ? part : out "." part
                    part = ""
                } else {
                    part = part c
                }
            }
            return out
        }
        # TOML integer spellings (wave 109 batch C):
        # +9090, 0x2382, 0o21602, 0b10001110000010 and
        # 9_090 are all port 9090 to the binary; the
        # probe refused the first four as not-a-number.
        # Anything unrecognised is returned untouched so
        # the shell refuses it by name below.
        function port_value(v,   s, sign, base, digits, i, c, n, d) {
            s = trim(v)
            gsub(/_/, "", s)
            sign = 1
            if (s ~ /^\+/) s = substr(s, 2)
            else if (s ~ /^-/) { sign = -1; s = substr(s, 2) }
            base = 10
            digits = s
            if (s ~ /^0x/) { base = 16; digits = substr(s, 3) }
            else if (s ~ /^0o/) { base = 8; digits = substr(s, 3) }
            else if (s ~ /^0b/) { base = 2; digits = substr(s, 3) }
            if (digits == "") return v
            n = 0
            for (i = 1; i <= length(digits); i++) {
                c = substr(digits, i, 1)
                d = index("0123456789abcdef", tolower(c)) - 1
                if (d < 0 || d >= base) return v
                n = n * base + d
                if (n > 999999) return n
            }
            return sign * n
        }
        # Inline server table (wave 109 batch C):
        # server = { host = "...", port = 9090 } is a
        # spelling the binary accepts; split its entries
        # on top-level commas (quotes and nested
        # brackets respected) and read host/port.
        function inline_server(v,   inner, i, c, in_dq, in_sq, depth, entry, eq, k, val) {
            inner = trim(v)
            if (substr(inner, 1, 1) != "{") return
            sub(/^\{/, "", inner)
            sub(/\}[ \t\r]*$/, "", inner)
            entry = ""
            depth = 0
            for (i = 1; i <= length(inner) + 1; i++) {
                c = (i <= length(inner)) ? substr(inner, i, 1) : ","
                if (in_dq && c == "\\") {
                    entry = entry c substr(inner, i + 1, 1)
                    i++
                    continue
                }
                if (c == "\"" && !in_sq) in_dq = !in_dq
                else if (c == "\x27" && !in_dq) in_sq = !in_sq
                else if (!in_dq && !in_sq && (c == "{" || c == "[")) depth++
                else if (!in_dq && !in_sq && (c == "}" || c == "]")) depth--
                if (c == "," && !in_dq && !in_sq && depth == 0) {
                    eq = index(entry, "=")
                    if (eq > 0) {
                        k = norm_key(substr(entry, 1, eq - 1))
                        val = trim(substr(entry, eq + 1))
                        if (k == "host") host = unquote(val)
                        else if (k == "port") port = port_value(val)
                    }
                    entry = ""
                } else {
                    entry = entry c
                }
            }
        }
        NR == 1 {
            # A UTF-8 BOM (wave 109 batch C) is accepted
            # by the binary; left in place it hid the
            # first table header from this probe.
            if (substr($0, 1, 3) == "\357\273\277") $0 = substr($0, 4)
        }
        /^[ \t\r]*#/ { next }
        /^[ \t\r]*\[/ {
            line = trim(strip_comment($0))
            seen_table = 1
            in_server = 0
            if (line !~ /^\[\[/) {
                sub(/^\[/, "", line)
                sub(/\].*$/, "", line)
                in_server = (norm_key(line) == "server")
            }
            next
        }
        {
            line = strip_comment($0)
            eq = index(line, "=")
            if (eq == 0) next
            key = norm_key(substr(line, 1, eq - 1))
            value = trim(substr(line, eq + 1))
            if (in_server && key == "host") host = unquote(value)
            else if (in_server && key == "port") port = port_value(value)
            else if (!seen_table && key == "server.host") host = unquote(value)
            else if (!seen_table && key == "server.port") port = port_value(value)
            else if (!seen_table && key == "server") inline_server(value)
        }
        END { printf "%s\n%s\n", host, port }
    ' "$config_file" 2>/dev/null)"
    config_host="$(printf '%s\n' "$parsed" | sed -n '1p')"
    config_port="$(printf '%s\n' "$parsed" | sed -n '2p')"
fi

host="${cli_host:-$config_host}"
port="${cli_port:-$config_port}"
# TOML integers may carry underscores (9_090).
port="$(printf '%s' "$port" | tr -d '_')"
[ -n "$host" ] || host="127.0.0.1"
[ -n "$port" ] || port="20128"

case "$port" in
    ''|*[!0-9]*)
        echo "healthcheck: configured port '$port' is not a port number" >&2
        exit 1
        ;;
esac
# Strip leading zeros before comparing (POSIX arithmetic
# reads them as octal) and bound the length first.
while [ "${#port}" -gt 1 ]; do
    case "$port" in
        0*) port="${port#0}" ;;
        *) break ;;
    esac
done
if [ "${#port}" -gt 5 ] || [ "$port" -lt 1 ] || [ "$port" -gt 65535 ]; then
    echo "healthcheck: configured port '$port' is outside 1-65535" >&2
    exit 1
fi

# The host reaches a URL, so it must be a plain hostname
# or IP literal spelling, nothing else.
case "$host" in
    ''|*[!A-Za-z0-9._:\[\]-]*)
        echo "healthcheck: configured host '$host' is not a hostname or IP literal" >&2
        exit 1
        ;;
esac
case "$host" in
    0.0.0.0) host="127.0.0.1" ;;
    ::|\[::\]) host="[::1]" ;;
    *:*)
        # Bare IPv6 literal: bracket it for the URL.
        case "$host" in
            \[*\]) ;;
            *) host="[$host]" ;;
        esac
        ;;
esac

# --noproxy: the probe target is this container's own
# bind; a proxy from the container environment must
# never see it (wave 105 batch C: http_proxy set with
# no no_proxy made a healthy gateway report unhealthy
# forever, the proxy refusing the loopback target).
exec curl -fsS --noproxy '*' "http://${host}:${port}/health/ready"
