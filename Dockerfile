# syntax=docker/dockerfile:1

ARG BUN_VERSION=1.5.0
ARG RUST_VERSION=1

# ---------------------------------------------------------------------------
# Stage 1: Build embedded Vite dashboard for the full `kvist` server
# ---------------------------------------------------------------------------
FROM oven/bun:${BUN_VERSION}-slim AS web-builder
WORKDIR /src/web

COPY web/package.json web/bun.lock ./
RUN bun install --frozen-lockfile

COPY web/ ./
RUN bun run build

# ---------------------------------------------------------------------------
# Stage 2: Shared Rust workspace sources
# ---------------------------------------------------------------------------
FROM rust:${RUST_VERSION}-bookworm AS rust-base
WORKDIR /src

COPY .cargo/ .cargo/
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY server/ server/
COPY cli/ cli/
COPY .sqlx/ .sqlx/

# ---------------------------------------------------------------------------
# Stage 3: Build standalone `kvistdb` binary
# ---------------------------------------------------------------------------
FROM rust-base AS kvistdb-builder
ARG TARGETARCH
RUN --mount=type=cache,id=kvist-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=kvist-cargo-git-${TARGETARCH},target=/usr/local/cargo/git \
    --mount=type=cache,id=kvistdb-target-${TARGETARCH},target=/src/target \
    cargo build --release --locked -p kvist-db --bin kvistdb \
    && mkdir -p /out \
    && cp /src/target/release/kvistdb /out/kvistdb \
    && strip /out/kvistdb

# ---------------------------------------------------------------------------
# Stage 4: Build full `kvist` server (`app` + embedded `web/` dashboard)
# ---------------------------------------------------------------------------
FROM rust-base AS kvist-builder
ARG TARGETARCH
COPY --from=web-builder /src/web/dist /src/web/dist
ENV SQLX_OFFLINE=true
RUN --mount=type=cache,id=kvist-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=kvist-cargo-git-${TARGETARCH},target=/usr/local/cargo/git \
    --mount=type=cache,id=kvist-target-${TARGETARCH},target=/src/target \
    cargo build --release --locked -p server --bin app \
    && mkdir -p /out \
    && cp /src/target/release/app /out/app \
    && strip /out/app

# ---------------------------------------------------------------------------
# Stage 5: Minimal non-root runtime base
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime-base
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 --system kvist \
    && useradd --uid 10001 --gid 10001 --system --home-dir /data --shell /usr/sbin/nologin kvist \
    && mkdir -p /data \
    && chown kvist:kvist /data

# ---------------------------------------------------------------------------
# Target: `kvistdb` — standalone PostgreSQL-compatible branching database
#   docker build --target kvistdb -t kvistdb .
# ---------------------------------------------------------------------------
FROM runtime-base AS kvistdb
LABEL org.opencontainers.image.title="kvistdb" \
      org.opencontainers.image.description="KvistDB standalone PostgreSQL-compatible branching database" \
      org.opencontainers.image.source="https://github.com/elitan/kvist" \
      org.opencontainers.image.licenses="MIT"

COPY --from=kvistdb-builder /out/kvistdb /usr/local/bin/kvistdb

USER kvist
WORKDIR /data
VOLUME ["/data"]
EXPOSE 5432

HEALTHCHECK --interval=15s --timeout=5s --start-period=10s --retries=3 \
    CMD ["kvistdb", "--data-dir", "/data", "branch", "list"]

ENTRYPOINT ["kvistdb"]
CMD ["--data-dir", "/data", "--listen", "0.0.0.0:5432"]

# ---------------------------------------------------------------------------
# Target: `kvist` (default) — full server (dashboard, REST API, wire proxy)
#   docker build -t kvist .
# ---------------------------------------------------------------------------
FROM runtime-base AS kvist
LABEL org.opencontainers.image.title="kvist" \
      org.opencontainers.image.description="Kvist PostgreSQL branching database, REST API, proxy, and dashboard" \
      org.opencontainers.image.source="https://github.com/elitan/kvist" \
      org.opencontainers.image.licenses="MIT"

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data/kvist \
    && chown -R kvist:kvist /data

COPY --from=kvist-builder /out/app /usr/local/bin/kvist
RUN ln -s /usr/local/bin/kvist /usr/local/bin/app

ENV HOST=0.0.0.0 \
    PORT=3000 \
    DATABASE_URL=sqlite:/data/app.db \
    KVIST_DATA_DIR=/data/kvist \
    KVIST_PROXY_HOST=0.0.0.0 \
    KVIST_PROXY_PORT=54320 \
    LOG_FORMAT=json \
    RUST_LOG=info

USER kvist
WORKDIR /data
VOLUME ["/data"]
EXPOSE 3000 54320

HEALTHCHECK --interval=15s --timeout=5s --start-period=15s --retries=3 \
    CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${PORT:-3000}/api/v1/health >/dev/null"]

ENTRYPOINT ["kvist"]
