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
    case "$1" in
        '' | *[!0-9]*) return 1 ;;
    esac
    # Strip leading zeros (POSIX arithmetic reads them as
    # octal) and bound the length before comparing.
    _port=$1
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

valid_host() {
    case "$1" in
        '' | -* | *[!A-Za-z0-9._:\[\]-]*) return 1 ;;
        *) return 0 ;;
    esac
}

# Judge one flag value; $1 = flag kind, $2 = value.
check_value() {
    case "$1" in
        config)
            [ "$seen_config" = 0 ] || is_serve=0
            seen_config=1
            if [ "$(normalize_dotted_path "$2")" = "$(normalize_dotted_path "$config")" ]; then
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
            check_value config "${arg#-c}"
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
            check_value port "${arg#-p}"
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

exec vibe-router "$@"
