# Vibe Router — minimal container image.
# Build:  docker build -t vibe-router .
# Run:    docker run -d --name vibe-router -p 127.0.0.1:20128:20128 \
#           -v vibe-router-data:/data vibe-router
# The dashboard/API then live at http://127.0.0.1:20128/.
# Fresh start: docker-entrypoint.sh creates
# /data/vibe-router.toml in the volume when none is mounted
# (zero providers, dashboard onboarding), with an explicit
# server.allow_open_non_loopback = true because the
# container binds 0.0.0.0 internally. WARNING: anyone who
# can reach the published port can use the server until
# server.api_keys is set in that config — keep the
# published port on loopback until then, and remove the
# opt-in when you set keys. Mounting your own config over
# /data/vibe-router.toml replaces the default entirely
# (the entrypoint never overwrites an existing file); a
# mounted config must set server.api_keys (and admin_keys)
# or the same explicit opt-in, or serving open on the
# non-loopback container bind is refused.
# See the open-auth warning in README.md.

# Wave 100 batch C: pin build and runtime to the same
# Debian suite. `rust:1-slim` floats to the newest
# suite (trixie, glibc 2.41) while the runtime was
# bookworm (glibc 2.36): the binary could require a
# newer glibc than the runtime image ships and die at
# exec. Both bookworm now; bump both together.
FROM rust:1-slim-bookworm AS build
WORKDIR /src
RUN apt-get update \
 && apt-get install -y --no-install-recommends gcc libc6-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --release --locked \
 && strip target/release/vibe-router

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --home-dir /data --shell /usr/sbin/nologin vibe \
 && mkdir -p /data && chown vibe:vibe /data
COPY --from=build /src/target/release/vibe-router /usr/local/bin/vibe-router
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
COPY --chmod=755 docker-healthcheck.sh /usr/local/bin/docker-healthcheck.sh
COPY vibe-router.toml.example /data/vibe-router.toml.example
USER vibe
WORKDIR /data
VOLUME ["/data"]
EXPOSE 20128
# Readiness, not /v1/models: the probe is unauthenticated, so the
# healthcheck keeps working when server.api_keys/admin_keys are set
# (the keyed listing 401'd forever and restart-looped a healthy
# gateway). Readiness = process + storage + not draining, plus
# a bounded catalog-replay gate (503 catalog_replay_pending
# for at most 60s after startup while the first snapshot
# replay is pending; with start-period 10s / interval 30s /
# retries 3 that gate alone never marks the container
# unhealthy, and zero-provider onboarding never sets it).
# A green HEALTHCHECK still does NOT mean inference can
# serve (zero providers configured or dead upstreams stay
# green by design). The probe script follows
# the configured bind (--port/--host on the server command line,
# else server.port/server.host in the config, else the defaults)
# instead of hardcoding 20128, so an overridden port does not
# report unhealthy forever while serving fine (wave 104 batch C).
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/docker-healthcheck.sh"]
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["serve", "--host", "0.0.0.0", "--port", "20128", "--config", "/data/vibe-router.toml"]
