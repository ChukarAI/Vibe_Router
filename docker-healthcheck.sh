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
# /health/ready is unauthenticated; green means process +
# storage + not draining and no catalog replay pending
# inside its 60s cap, never that inference can serve.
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
        # TOML basic-string escapes (wave 112 batch C):
        # host = "local\u0068ost", an escaped "ho\u0073t"
        # key, and a ["serv\u0065r"] table are spellings
        # the binary accepts; reading them literally made
        # the probe refuse the host (or miss the key) and
        # report a healthy gateway unhealthy forever.
        # Control escapes decode to a \001 sentinel: a
        # host or key never legitimately carries one, and
        # the sentinel fails the shell charset check
        # without echoing raw control bytes into the log.
        function hex_val(s,   n, i, d) {
            n = 0
            for (i = 1; i <= length(s); i++) {
                d = index("0123456789abcdef", tolower(substr(s, i, 1))) - 1
                if (d < 0) return -1
                n = n * 16 + d
            }
            return n
        }
        function decode_basic(s,   out, i, c, e, hex, cp) {
            out = ""
            for (i = 1; i <= length(s); i++) {
                c = substr(s, i, 1)
                if (c != "\\") { out = out c; continue }
                e = substr(s, i + 1, 1)
                i++
                if (e == "u" || e == "U") {
                    hex = substr(s, i + 1, (e == "u") ? 4 : 8)
                    cp = hex_val(hex)
                    if (cp < 0 || length(hex) < ((e == "u") ? 4 : 8)) {
                        out = out "\001"
                        continue
                    }
                    i += length(hex)
                    if (cp < 32 || cp == 127) out = out "\001"
                    else if (cp < 128) out = out sprintf("%c", cp)
                    else if (cp < 2048)
                        out = out sprintf("%c%c", 192 + int(cp / 64), 128 + (cp % 64))
                    else if (cp < 65536)
                        out = out sprintf("%c%c%c", 224 + int(cp / 4096), \
                            128 + int((cp % 4096) / 64), 128 + (cp % 64))
                    else
                        out = out sprintf("%c%c%c%c", 240 + int(cp / 262144), \
                            128 + int((cp % 262144) / 4096), \
                            128 + int((cp % 4096) / 64), 128 + (cp % 64))
                } else if (e == "\"" || e == "\\") out = out e
                else out = out "\001"
            }
            return out
        }
        # Multiline strings (wave 112 batch C): the
        # first newline is trimmed, a line-ending
        # backslash joins lines, and any remaining
        # newline is a control sentinel (a host value
        # carrying one is invalid to the binary too).
        function multiline_basic(s) {
            if (substr(s, 1, 2) == "\r\n") s = substr(s, 3)
            else if (substr(s, 1, 1) == "\n") s = substr(s, 2)
            gsub(/\\[ \t]*\r?\n[ \t\r\n]*/, "", s)
            gsub(/\r/, "\001", s)
            gsub(/\n/, "\001", s)
            return decode_basic(s)
        }
        function multiline_literal(s) {
            if (substr(s, 1, 2) == "\r\n") s = substr(s, 3)
            else if (substr(s, 1, 1) == "\n") s = substr(s, 2)
            gsub(/\r/, "\001", s)
            gsub(/\n/, "\001", s)
            return s
        }
        function unquote(s,   rest, end, i, c) {
            s = trim(s)
            if (substr(s, 1, 3) == "\"\"\"") {
                rest = substr(s, 4)
                end = index(rest, "\"\"\"")
                if (!end) return ""
                return multiline_basic(substr(rest, 1, end - 1))
            }
            if (substr(s, 1, 3) == "\x27\x27\x27") {
                rest = substr(s, 4)
                end = index(rest, "\x27\x27\x27")
                if (!end) return ""
                return multiline_literal(substr(rest, 1, end - 1))
            }
            if (substr(s, 1, 1) == "\"") {
                for (i = 2; i <= length(s); i++) {
                    c = substr(s, i, 1)
                    if (c == "\\") i++
                    else if (c == "\"") return decode_basic(substr(s, 2, i - 2))
                }
                return ""
            }
            if (substr(s, 1, 1) == "\x27") {
                end = index(substr(s, 2), "\x27")
                if (!end) return ""
                return substr(s, 2, end - 1)
            }
            return ""
        }
        # An unclosed multiline delimiter in a value:
        # the string continues on following lines, which
        # must be consumed as string content, never
        # parsed as keys or table headers (a description
        # quoting "[server]" must not hijack the probe).
        function unclosed_delim(v,   dq, sq, nxt) {
            dq = index(v, "\"\"\"")
            while (dq > 1 && substr(v, dq - 1, 1) == "\\") {
                nxt = index(substr(v, dq + 3), "\"\"\"")
                dq = nxt ? dq + 3 + nxt - 1 : 0
            }
            if (dq && index(substr(v, dq + 3), "\"\"\"")) dq = 0
            sq = index(v, "\x27\x27\x27")
            if (sq && index(substr(v, sq + 3), "\x27\x27\x27")) sq = 0
            if (dq && (!sq || dq < sq)) return "\"\"\""
            if (sq) return "\x27\x27\x27"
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
                    if (part ~ /^".*"$/) {
                        part = decode_basic(substr(part, 2, length(part) - 2))
                    } else if (part ~ /^\x27.*\x27$/) {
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
        pending_delim != "" {
            # Multiline string content (wave 112 batch
            # C): consume until the closing delimiter;
            # only a host value is kept, the rest is
            # discarded so quoted text cannot pose as
            # keys or a [server] header.
            end = index($0, pending_delim)
            if (!end) {
                pending_buf = pending_buf "\n" $0
                next
            }
            content = pending_buf "\n" substr($0, 1, end - 1)
            if (pending_target == "host")
                host = (pending_delim == "\"\"\"") \
                    ? multiline_basic(content) : multiline_literal(content)
            pending_delim = ""
            pending_buf = ""
            pending_target = ""
            next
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
            delim = unclosed_delim(value)
            if (delim != "") {
                pending_delim = delim
                pending_buf = substr(value, index(value, delim) + 3)
                pending_target = ((in_server && key == "host") || \
                    (!seen_table && key == "server.host")) ? "host" : ""
                next
            }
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
# A CLI `--port +20128` is a spelling the binary serves
# (clap u16, wave 113 batch C); refusing it reported a
# healthy gateway unhealthy forever. Strip exactly one
# leading `+` (a config port already normalises in awk
# above). After the defaulting, so a bare `+` still
# fails the digit check instead of probing the default.
port="${port#+}"

case "$port" in
    ''|*[!0-9]*)
        # Never echo a control-carrying value (wave 112
        # batch C): it would inject fake lines / escape
        # sequences into the container log.
        case "$port" in
            *[[:cntrl:]]*)
                echo "healthcheck: configured port (control-carrying value) is not a port number" >&2
                ;;
            *)
                echo "healthcheck: configured port '$port' is not a port number" >&2
                ;;
        esac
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
        case "$host" in
            *[[:cntrl:]]*)
                echo "healthcheck: configured host (control-carrying value) is not a hostname or IP literal" >&2
                ;;
            *)
                echo "healthcheck: configured host '$host' is not a hostname or IP literal" >&2
                ;;
        esac
        exit 1
        ;;
esac
case "$host" in
    0.0.0.0) host="127.0.0.1" ;;
    ::|\[::\]) host="[::1]" ;;
    *:*)
        # An expanded/padded unspecified bind
        # ([0:0:0:0:0:0:0:0], 0000::, ::0.0.0.0) is
        # the same wildcard as :: (wave 127 batch C):
        # only the exact :: spelling mapped to
        # loopback, so the probe curled the
        # unspecified address itself and timed out
        # against a healthy gateway. Every written
        # group must be zero (an IPv4 tail counts as
        # two), eight groups uncompressed or at most
        # seven written beside one ::.
        _inner=$host
        case "$_inner" in
            \[*\])
                _inner=${_inner#\[}
                _inner=${_inner%\]}
                ;;
        esac
        _unspec=1
        case "$_inner" in
            ''|*[!0:.]*|*:::*|:[!:]*) _unspec=0 ;;
        esac
        _double=0
        case "$_inner" in
            *::*)
                _double=1
                case "${_inner#*::}" in
                    *::*) _unspec=0 ;;
                esac
                ;;
        esac
        case "$_inner" in
            *[!:]:) _unspec=0 ;;
        esac
        _groups=0
        _rest=$_inner
        while [ "$_unspec" = 1 ]; do
            _more=0
            case "$_rest" in
                *:*)
                    _label=${_rest%%:*}
                    _rest=${_rest#*:}
                    _more=1
                    ;;
                *)
                    _label=$_rest
                    _rest=""
                    ;;
            esac
            case "$_label" in
                '') ;;
                0|00|000|0000) _groups=$((_groups + 1)) ;;
                0.0.0.0)
                    [ "$_more" = 0 ] || _unspec=0
                    _groups=$((_groups + 2))
                    ;;
                *) _unspec=0 ;;
            esac
            [ "$_more" = 1 ] || break
        done
        if [ "$_double" = 1 ]; then
            [ "$_groups" -le 7 ] || _unspec=0
        else
            [ "$_groups" -eq 8 ] || _unspec=0
        fi
        if [ "$_unspec" = 1 ]; then
            host="[::1]"
        else
            # Bare IPv6 literal: bracket it for the URL.
            case "$host" in
                \[*\]) ;;
                *) host="[$host]" ;;
            esac
        fi
        ;;
esac

# --noproxy: the probe target is this container's own
# bind; a proxy from the container environment must
# never see it (wave 105 batch C: http_proxy set with
# no no_proxy made a healthy gateway report unhealthy
# forever, the proxy refusing the loopback target).
# The body must state readiness too (wave 123 batch
# C): status-only judged any 200 on the port healthy,
# including another server answering
# {"status":"ok","error":...} or an error page. The
# router's ready body is exactly {"status":"ok"}
# (503 {"status":"not_ready",...} already fails -f);
# whitespace spelling aside, nothing else is ready.
# The body itself is never echoed on mismatch: it is
# server-derived and could carry control characters
# into the container log.
# Bounded (wave 126 batch C): the probe curl carried no
# timeout or size cap, so outside Docker's own 5s
# HEALTHCHECK kill a stalled or endlessly-streaming
# wrong server on the port hung the probe (and filled
# memory with its body). The ready body is 15 bytes;
# 4s/64KiB is generous and inside the Docker timeout.
body="$(curl -fsS -m 4 --max-filesize 65536 --noproxy '*' "http://${host}:${port}/health/ready")" || exit $?
# Whitespace is stripped only OUTSIDE JSON strings
# (wave 125 batch C): deleting every space turned
# {"status":"o k"} — a different body from another
# server — into the exact ready body and reported
# healthy. A newline inside a string is not valid
# JSON either; it compacts to a sentinel that can
# never match.
compact="$(printf '%s' "$body" | awk '
    BEGIN { in_string = 0; escaped = 0 }
    NR > 1 && in_string { printf "\001" }
    {
        for (i = 1; i <= length($0); i++) {
            c = substr($0, i, 1)
            if (in_string) {
                printf "%s", c
                if (escaped) escaped = 0
                else if (c == "\\") escaped = 1
                else if (c == "\"") in_string = 0
            } else if (c == "\"") {
                in_string = 1
                printf "%s", c
            } else if (c != " " && c != "\t" && c != "\r") {
                printf "%s", c
            }
        }
    }
')"
if [ "$compact" != '{"status":"ok"}' ]; then
    echo "healthcheck: /health/ready answered without the ready body" >&2
    exit 1
fi
printf '%s\n' "$body"
