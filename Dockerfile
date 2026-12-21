# Vibe Router — minimal container image.
# Build:  docker build -t vibe-router .
# Run:    docker run -d --name vibe-router -p 127.0.0.1:20128:20128 \
#           -v vibe-router-data:/data vibe-router
# The dashboard/API then live at http://127.0.0.1:20128/.
# Config: mount your own vibe-router.toml over /data/vibe-router.toml,
# or pass provider keys via -e and edit the config in the volume.
# Keep the published port on loopback unless you set server.api_keys
# (and admin_keys). The container binds 0.0.0.0 internally and
# serving open on a non-loopback bind is refused, so the mounted
# config must set server.api_keys or — only while the published
# port stays on loopback — server.allow_open_non_loopback = true.
# See the open-auth warning in README.md.

FROM rust:1-slim AS build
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
COPY vibe-router.toml.example /data/vibe-router.toml.example
USER vibe
WORKDIR /data
VOLUME ["/data"]
EXPOSE 20128
# Readiness, not /v1/models: the probe is unauthenticated, so the
# healthcheck keeps working when server.api_keys/admin_keys are set
# (the keyed listing 401'd forever and restart-looped a healthy
# gateway). Readiness = process + storage + not draining only.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:20128/health/ready >/dev/null || exit 1
ENTRYPOINT ["vibe-router"]
CMD ["serve", "--host", "0.0.0.0", "--port", "20128", "--config", "/data/vibe-router.toml"]
