# syntax=docker/dockerfile:1

# BuildKit caches npm/Cargo downloads and Rust build artifacts between local builds.
# Stage 1: Build Modern React UI
FROM node:22-alpine AS ui-builder
WORKDIR /app/web
COPY web/package*.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY web/ ./
RUN npm run build

# Stage 2: Build Rust Backend Binary
FROM rust:1.94-slim-bookworm AS rust-builder
WORKDIR /app
RUN apt-get update && apt-get install -y pkg-config libssl-dev protobuf-compiler curl make && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock build.rs ./
COPY proto/ ./proto/
COPY crates/ ./crates/
COPY src/ ./src/
COPY --from=ui-builder /app/web/dist ./web/dist
# jemalloc bakes in the page size. ARM boards differ (Raspberry Pi 5: 16 KB, some servers: 64 KB),
# so ARM builds use 64 KB, which also runs on 4 KB and 16 KB kernels.
# Cargo's registry and target directory are BuildKit cache mounts so local rebuilds only recompile
# changed crates; the binary is copied out of the cache mount into the stage layer for stage 3.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    if [ "$(uname -m)" = "aarch64" ]; then export JEMALLOC_SYS_WITH_LG_PAGE=16; fi; \
    cargo build --release --locked && \
    cp /app/target/release/conduit /app/conduit-built

# Stage 3: Minimal Production Container with Integrated Nginx Reverse Proxy
FROM debian:bookworm-slim
WORKDIR /app
RUN apt-get update && apt-get install -y \
    ca-certificates \
    tzdata \
    curl \
    nginx \
    openssl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=rust-builder /app/conduit-built /app/conduit
COPY docker/entrypoint.sh /app/entrypoint.sh
RUN sed -i 's/\r$//' /app/entrypoint.sh && chmod +x /app/entrypoint.sh

ENV CONDUIT_BIND="0.0.0.0"
ENV CONDUIT_PORT=4242
ENV CONDUIT_HTTP_PORT=4242
ENV CONDUIT_HTTPS_PORT=443
ENV CONDUIT_INTERNAL_PORT=42420
ENV CONDUIT_SSL_ENABLED=auto
ENV CONDUIT_CONFIG="/data/config.json"
ENV CONDUIT_DB="/data/db.sqlite"

VOLUME ["/data", "/queue", "/store"]

EXPOSE 80 443 4242 42420

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
  CMD curl -f http://127.0.0.1:42420/api/health || curl -f http://127.0.0.1:4242/api/health || exit 1

ENTRYPOINT ["/app/entrypoint.sh"]
