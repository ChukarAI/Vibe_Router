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
# No positional argument = implicit serve; any positional
# other than `serve` itself is a subcommand.
is_serve=1
want_default=0
expect_value=0
config_next=0
for arg in "$@"; do
    if [ "$config_next" = 1 ]; then
        if [ "$arg" = "$config" ]; then
            want_default=1
        fi
        config_next=0
        continue
    fi
    if [ "$expect_value" = 1 ]; then
        expect_value=0
        continue
    fi
    case "$arg" in
        --config | -c)
            config_next=1
            ;;
        --config=*)
            if [ "${arg#--config=}" = "$config" ]; then
                want_default=1
            fi
            ;;
        -c?*)
            if [ "${arg#-c}" = "$config" ]; then
                want_default=1
            fi
            ;;
        --host | --port | -p | --profile)
            expect_value=1
            ;;
        --host=* | --port=* | --profile=* | -p?* | --json)
            ;;
        serve)
            ;;
        *)
            # Subcommand, --help/--version, `--`, or an
            # unknown flag the binary will refuse: never
            # plant the open default config for it.
            is_serve=0
            ;;
    esac
done

if [ "$is_serve" = 1 ] && [ "$want_default" = 1 ] && [ ! -e "$config" ] && [ ! -L "$config" ]; then
    echo "vibe-router: no config at $config; creating the Docker default" >&2
    echo "vibe-router: WARNING: serving open (no inference keys) on the" >&2
    echo "vibe-router: container bind; anyone who can reach the published" >&2
    echo "vibe-router: port can use it until server.api_keys is set in" >&2
    echo "vibe-router: $config. Keep the published port on loopback." >&2
    if ! (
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
        echo "vibe-router: cannot create $config (is /data writable?)" >&2
        exit 1
    fi
    if ! chmod 600 "$config"; then
        echo "vibe-router: cannot restrict $config to mode 600" >&2
        exit 1
    fi
fi

exec vibe-router "$@"
