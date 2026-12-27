#!/bin/sh
# Vibe Router container entrypoint.
#
# Fresh-start fix (wave 80 batch C): the image CMD passes
# `--config /data/vibe-router.toml`, which a fresh volume
# does not have, and an explicit missing config is a loud
# error outside Docker — so the documented fresh
# `docker run` exited immediately. When (and only when)
# a SERVE command names that config path and no file is
# there, create the zero-provider default below so the
# dashboard onboarding starts as the README claims. An
# existing or operator-mounted config is never
# overwritten, and a broken symlink is left in place for
# the binary to refuse loudly. Any other command runs
# untouched.
#
# Serve-only gate (wave 84 batch C): the scan used to
# create the open default config (0.0.0.0 +
# allow_open_non_loopback) for ANY command naming the
# path — `config validate`, `models`, `status` on a fresh
# volume silently planted a serve-open config a later
# serve would pick up. Creation now requires a serve
# invocation: explicit `serve`, the image CMD form
# (`serve --host 0.0.0.0 --port 20128 --config ...`), or
# the implicit-serve flag form (`--config ... --host ...`
# with no subcommand). --help/--version and unknown flags
# never create. The file is created restrictively
# (umask 077 + chmod 600): it invites literal keys.
#
# No-config serve (wave 124 batch C): a CMD override
# naming no config at all (`docker run vibe-router
# serve`, bare flags, or no arguments) planted nothing,
# so the binary fell back to its minimal empty config
# on loopback — the published port stayed dead while
# the healthcheck (probing loopback) stayed green, and
# a mounted /data config was silently ignored from any
# other working directory. A valid serve form with no
# --config and no ./vibe-router.toml in the working
# directory (a config there is the operator's and wins
# untouched) now plants the same default and appends
# --config for it, exactly as the CMD form names it.
#
# The default config opts in explicitly with
# allow_open_non_loopback = true because the container
# binds 0.0.0.0 internally: anyone who can reach the
# published port can use the server until inference keys
# are set. Keep the published port on loopback
# (-p 127.0.0.1:20128:20128) until then, and remove the
# opt-in when you set server.api_keys.
set -eu

config=/data/vibe-router.toml
# Wave 85 batch B: only a VALID serve form may plant the
# open default. The scan mirrors the binary's own refusal
# set for the serve flags: `serve` at most once and only
# as the first argument (flags before it belong to the
# top level, which refuses them combined with a
# subcommand), each flag at most once, no --json (serve
# has no JSON form), a real port (1-65535), a known
# profile (trimmed, as the binary trims it — wave 88
# batch A), a non-empty host, and no missing flag values.
# The default config path is recognised under dotted /
# double-slashed spellings too (same wave).
# Anything else — subcommands, --help/--version, unknown
# flags, duplicates — runs untouched and the binary
# refuses it by name without a config having appeared.
is_serve=1
want_default=0
expect=""
seen_serve=0
seen_config=0
seen_host=0
seen_port=0
seen_profile=0
position=0

valid_port() {
    # The binary's clap u16 parser accepts one leading
    # `+` (`--port +20128` serves; wave 113 batch C):
    # refusing it here planted no default config on a
    # fresh volume and serve died on the missing
    # explicit config. Exactly one `+` strips; a second
    # one fails the digit check, as it does in clap.
    _port=${1#+}
    case "$_port" in
        '' | *[!0-9]*) return 1 ;;
    esac
    # Strip leading zeros (POSIX arithmetic reads them as
    # octal) and bound the length before comparing.
    while [ "${#_port}" -gt 1 ]; do
        case "$_port" in
            0*) _port=${_port#0} ;;
            *) break ;;
        esac
    done
    [ "${#_port}" -le 5 ] && [ "$_port" -ge 1 ] && [ "$_port" -le 65535 ]
}

# Trim surrounding whitespace, mirroring the binary's
# profile parser (`s.trim()` in RuntimeProfile::from_str):
# `--profile " vps "` is a valid serve form there, so the
# gate must not refuse to plant for it (wave 88 batch A).
trim_whitespace() {
    _trimmed=$1
    while case "$_trimmed" in [[:space:]]*) true ;; *) false ;; esac; do
        _trimmed=${_trimmed#?}
    done
    while case "$_trimmed" in *[[:space:]]) true ;; *) false ;; esac; do
        _trimmed=${_trimmed%?}
    done
    printf '%s' "$_trimmed"
}

# Collapse `.` and empty path segments, so a dotted or
# double-slashed spelling of the default config path
# (`/data/./vibe-router.toml`, `/data//vibe-router.toml`)
# is recognised as that path for planting (wave 88 batch
# A): the binary loads either spelling as the same file,
# so refusing to plant left serve dying on the missing
# explicit config. `..` segments are NOT collapsed —
# through a symlinked directory they can name a different
# file, and only the binary's own open may judge that.
normalize_dotted_path() {
    _rest=$1
    case "$_rest" in
        /*) _absolute=1 ;;
        *) _absolute=0 ;;
    esac
    _norm=""
    while [ -n "$_rest" ]; do
        case "$_rest" in
            */*)
                _seg=${_rest%%/*}
                _rest=${_rest#*/}
                ;;
            *)
                _seg=$_rest
                _rest=""
                ;;
        esac
        case "$_seg" in
            "" | .) ;;
            *) _norm="$_norm/$_seg" ;;
        esac
    done
    if [ "$_absolute" = 1 ]; then
        printf '%s' "${_norm:-/}"
    elif [ -n "$_norm" ]; then
        printf '%s' "${_norm#/}"
    else
        printf '.'
    fi
}

valid_profile() {
    _profile=$(trim_whitespace "$1" | tr '[:upper:]' '[:lower:]')
    case "$_profile" in
        auto | vps | low-ram | disk-first | portable | ram-first | usb | \
        workstation | desktop | server) return 0 ;;
        *) return 1 ;;
    esac
}

# Strict IPv4: four labels, 1-3 digits, no leading zeros,
# each <= 255, matching the binary's IpAddr parse.
valid_ipv4() {
    _rest=$1
    _labels=0
    while :; do
        _more=0
        case "$_rest" in
            *.*)
                _label=${_rest%%.*}
                _rest=${_rest#*.}
                _more=1
                ;;
            *)
                _label=$_rest
                _rest=""
                ;;
        esac
        _labels=$((_labels + 1))
        case "$_label" in
            '' | 0?* | *[!0-9]*) return 1 ;;
        esac
        [ "${#_label}" -le 3 ] && [ "$_label" -le 255 ] || return 1
        [ "$_more" = 1 ] || break
    done
    [ "$_labels" -eq 4 ]
}

# Strict IPv6, matching the binary's Ipv6Addr parse: at
# most one :: compression, 1-4 hex digits per group, an
# optional strict-IPv4 tail counting as two groups, and
# exactly 8 groups uncompressed (at most 7 written groups
# with ::, which stands for at least one zero group).
valid_ipv6() {
    case "$1" in
        '' | *[!0-9A-Fa-f:.]* | *:::*) return 1 ;;
    esac
    _double=0
    case "$1" in
        *::*)
            _double=1
            _after=${1#*::}
            case "$_after" in
                *::*) return 1 ;;
            esac
            ;;
    esac
    # A lone leading or trailing colon is not compression.
    case "$1" in
        :[!:]*) return 1 ;;
        *[!:]:) return 1 ;;
    esac
    _rest=$1
    _groups=0
    while :; do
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
        if [ -n "$_label" ]; then
            case "$_label" in
                *.*)
                    # IPv4 tail only as the final group.
                    [ "$_more" = 0 ] || return 1
                    valid_ipv4 "$_label" || return 1
                    _groups=$((_groups + 2))
                    ;;
                *)
                    [ "${#_label}" -le 4 ] || return 1
                    _groups=$((_groups + 1))
                    ;;
            esac
        fi
        [ "$_more" = 1 ] || break
    done
    if [ "$_double" = 1 ]; then
        [ "$_groups" -le 7 ]
    else
        [ "$_groups" -eq 8 ]
    fi
}

# Mirror the binary's valid_bind_host (wave 89 batch C):
# underscore labels are valid LAN/hosts-file names
# (my_host, _service.local) and one trailing root dot is
# allowed (localhost.), but empty labels (a..b,
# .localhost, localhost..), hyphen-edged labels, and
# all-numeric dotted strings that are not a real IPv4
# address (999.1.1.1, 1.2.3) are forms the binary refuses,
# so they must not plant the open default either.
valid_host() {
    _host=$1
    case "$_host" in
        '' | -* | *[!A-Za-z0-9._:\[\]-]*) return 1 ;;
    esac
    # Bracketed form only as a whole, and only for IPv6.
    case "$_host" in
        \[*\])
            _inner=${_host#\[}
            _inner=${_inner%\]}
            case "$_inner" in
                *:*) ;;
                *) return 1 ;;
            esac
            _host=$_inner
            ;;
        *\[* | *\]*)
            return 1
            ;;
    esac
    # Bare IPv6 literal: strict group rules, as the
    # binary's Ipv6Addr parse (:::, nine groups, or a
    # 5-hex-digit group must not plant the default).
    case "$_host" in
        *:*)
            valid_ipv6 "$_host"
            return
            ;;
    esac
    [ "${#_host}" -le 254 ] || return 1
    # All-numeric dotted: must be a real IPv4 address
    # (four labels, 1-3 digits, no leading zeros, <= 255),
    # matching the binary's IpAddr parse. Judged before
    # the trailing-dot allowance below: the binary
    # rejects 1.2.3.4. even though localhost. is fine.
    case "$_host" in
        *[!0-9.]*)
            ;;
        *)
            valid_ipv4 "$_host"
            return
            ;;
    esac
    # One trailing root dot is allowed; a second one
    # leaves an empty final label and fails.
    case "$_host" in
        *.) _host=${_host%.} ;;
    esac
    case "$_host" in
        '' | *.) return 1 ;;
    esac
    # The binary caps the stripped hostname at 253.
    [ "${#_host}" -le 253 ] || return 1
    # Hostname: dot-joined labels, none empty, none
    # hyphen-edged, each at most 63 characters.
    _rest=$_host
    while :; do
        case "$_rest" in
            *.*)
                _label=${_rest%%.*}
                _rest=${_rest#*.}
                ;;
            *)
                _label=$_rest
                _rest=""
                ;;
        esac
        case "$_label" in
            '' | -* | *-) return 1 ;;
        esac
        [ "${#_label}" -le 63 ] || return 1
        [ -n "$_rest" ] || break
    done
    return 0
}

# Judge one flag value; $1 = flag kind, $2 = value.
check_value() {
    case "$1" in
        config)
            [ "$seen_config" = 0 ] || is_serve=0
            seen_config=1
            # A trailing slash or `/.` after the file
            # name is a spelling the binary cannot open
            # (Not a directory), so it must not plant the
            # open default (wave 112 batch C).
            case "$2" in
                */ | */.) is_serve=0 ;;
            esac
            # A relative spelling names the default file
            # when it resolves there from the working
            # directory (wave 112 batch C): the image
            # WORKDIR is /data, so `--config
            # vibe-router.toml` is the same file as the
            # CMD's absolute path, but planted nothing
            # and serve died on the missing explicit
            # config. `..` segments stay uncollapsed
            # (symlink caution in normalize_dotted_path).
            _candidate=$2
            case "$_candidate" in
                /*) ;;
                *) _candidate="$(pwd -P)/$_candidate" ;;
            esac
            if [ "$(normalize_dotted_path "$_candidate")" = "$(normalize_dotted_path "$config")" ]; then
                want_default=1
            fi
            ;;
        host)
            [ "$seen_host" = 0 ] || is_serve=0
            seen_host=1
            valid_host "$2" || is_serve=0
            ;;
        port)
            [ "$seen_port" = 0 ] || is_serve=0
            seen_port=1
            valid_port "$2" || is_serve=0
            ;;
        profile)
            [ "$seen_profile" = 0 ] || is_serve=0
            seen_profile=1
            valid_profile "$2" || is_serve=0
            ;;
    esac
}

for arg in "$@"; do
    position=$((position + 1))
    if [ -n "$expect" ]; then
        check_value "$expect" "$arg"
        expect=""
        continue
    fi
    case "$arg" in
        serve)
            # Only as the first argument, only once: a
            # second `serve` is an unexpected positional,
            # and flags before it are top-level flags the
            # binary refuses to combine with a subcommand.
            if [ "$position" != 1 ] || [ "$seen_serve" = 1 ]; then
                is_serve=0
            fi
            seen_serve=1
            ;;
        --config | -c)
            expect=config
            ;;
        --config=*)
            check_value config "${arg#--config=}"
            ;;
        -c?*)
            # Clap accepts -c=path as well as -cpath; the
            # leading = is syntax, not part of the value.
            _value=${arg#-c}
            check_value config "${_value#=}"
            ;;
        --host)
            expect=host
            ;;
        --host=*)
            check_value host "${arg#--host=}"
            ;;
        --port | -p)
            expect=port
            ;;
        --port=*)
            check_value port "${arg#--port=}"
            ;;
        -p?*)
            _value=${arg#-p}
            check_value port "${_value#=}"
            ;;
        --profile)
            expect=profile
            ;;
        --profile=*)
            check_value profile "${arg#--profile=}"
            ;;
        *)
            # Subcommand, --json, --help/--version, `--`,
            # or an unknown flag the binary will refuse:
            # never plant the open default config for it.
            is_serve=0
            ;;
    esac
done
# A trailing flag with no value is a clap error, not serve.
if [ -n "$expect" ]; then
    is_serve=0
fi

# No-config serve (wave 124 batch C, header above):
# plant the Docker default and name it explicitly,
# unless the working directory already carries the
# operator's own ./vibe-router.toml (file, directory,
# or broken symlink — the binary judges it loudly).
append_config=0
if [ "$is_serve" = 1 ] && [ "$seen_config" = 0 ] \
    && [ ! -e ./vibe-router.toml ] && [ ! -L ./vibe-router.toml ]; then
    want_default=1
    append_config=1
fi

if [ "$is_serve" = 1 ] && [ "$want_default" = 1 ] && [ ! -e "$config" ] && [ ! -L "$config" ]; then
    echo "vibe-router: no config at $config; creating the Docker default" >&2
    echo "vibe-router: WARNING: serving open (no inference keys) on the" >&2
    echo "vibe-router: container bind; anyone who can reach the published" >&2
    echo "vibe-router: port can use it until server.api_keys is set in" >&2
    echo "vibe-router: $config. Keep the published port on loopback." >&2
    # Noclobber creation (wave 87 batch C): the existence
    # check above is a TOCTOU — a config appearing between
    # it and the redirect (a second container sharing the
    # volume, an operator mounting one) was truncated and
    # replaced with the open default. `set -C` makes the
    # redirect fail instead; a file that now exists is
    # left exactly as found (no chmod either) and serve
    # continues with it.
    created=0
    if (
        set -C
        umask 077
        cat > "$config" <<'EOF_CONFIG'
# Created by docker-entrypoint.sh on first start because no
# config was mounted. Zero providers: open the dashboard
# and follow the onboarding paths, or edit this file.
# This file is mode 600; keep it that way if you put
# literal keys in it, or prefer api_key_env/admin_key_env
# naming environment variables instead.
#
# WARNING: allow_open_non_loopback = true below serves
# with no inference keys on the container's 0.0.0.0 bind,
# so anyone who can reach the published port can use this
# server. Keep the published port on loopback
# (-p 127.0.0.1:20128:20128) until you set server.api_keys
# (and server.admin_keys) here, then remove the opt-in.
[server]
host = "0.0.0.0"
port = 20128
allow_open_non_loopback = true
# api_keys = ["replace-with-a-long-random-key"]
# admin_keys = ["replace-with-a-different-long-random-key"]

[storage]
sqlite_path = "/data/vibe-router.db"
EOF_CONFIG
    ); then
        created=1
    elif [ -e "$config" ] || [ -L "$config" ]; then
        echo "vibe-router: $config appeared while starting; leaving it as found" >&2
    else
        echo "vibe-router: cannot create $config (is /data writable?)" >&2
        exit 1
    fi
    if [ "$created" = 1 ] && ! chmod 600 "$config"; then
        echo "vibe-router: cannot restrict $config to mode 600" >&2
        exit 1
    fi
fi

if [ "$append_config" = 1 ]; then
    exec vibe-router "$@" --config "$config"
fi
exec vibe-router "$@"
