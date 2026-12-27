# syntax=docker/dockerfile:1
# Madhyamas Docker Image
# Multi-stage build — single unified binary with embedded web UI
#
# NOTE: builds fetch the private licensing-core git dependency
# (github.com/ShristiLabs/licensing) — workspace resolution needs it in
# every tier. Provide a read token via a BuildKit secret:
#   docker compose build ...            (compose files pass the secret;
#                                        set LICENSING_TOKEN in .env)
#   docker build --secret id=licensing_token,env=LICENSING_TOKEN ...
# The token is a fine-grained PAT with Contents:read on ShristiLabs/licensing
# (never baked into the image; used only inside the mounted RUN).

# Frontend build stage
FROM node:20-alpine AS frontend-builder

WORKDIR /app/web

# Copy frontend files
COPY web/package.json web/package-lock.json ./
RUN npm ci

COPY web/ ./
RUN npm run build

# Backend build stage
# BUILD_TIER build-arg selects the feature set:
#   enterprise (default) — cargo build --release -p madhyamas
#   oss                  — cargo build --release --no-default-features -p madhyamas
FROM rust:1.101-alpine AS builder

ARG BUILD_TIER=enterprise

RUN apk add --no-cache musl-dev openssl-dev openssl openssl-libs-static pkgconf build-base git

# Fetch the private licensing-core git dependency with the build's
# read-only token (BuildKit secret; not persisted in any layer).
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

WORKDIR /app

# Copy workspace files
COPY Cargo.toml Cargo.lock ./

# Fail fast with a clear message if Cargo.lock was copied in its local-dev
# [patch] state (licensing-core resolved as a path, no git source). That
# happens when the tree was built with .cargo/config.toml active — restore
# the committed lock first: git checkout -- Cargo.lock
RUN grep -A2 'name = "licensing-core"' Cargo.lock | grep -q 'source = "git+' || \
    { echo "ERROR: Cargo.lock's licensing-core entry has no git source (local [patch] flip-flop)."; \
      echo "Run: git checkout -- Cargo.lock  and rebuild."; exit 1; }

COPY crates/madhyamas/Cargo.toml ./crates/madhyamas/
COPY crates/madhyamas-core/Cargo.toml ./crates/madhyamas-core/
COPY crates/madhyamas-api/Cargo.toml ./crates/madhyamas-api/
COPY crates/madhyamas-cli/Cargo.toml ./crates/madhyamas-cli/
COPY crates/madhyamas-mcp/Cargo.toml ./crates/madhyamas-mcp/
COPY crates/madhyamas-plugin-sdk/Cargo.toml ./crates/madhyamas-plugin-sdk/
COPY crates/madhyamas-enterprise/Cargo.toml ./crates/madhyamas-enterprise/
COPY crates/madhyamas-test-utils/Cargo.toml ./crates/madhyamas-test-utils/

# Create dummy files to build dependencies
RUN mkdir -p crates/madhyamas/src crates/madhyamas-core/src crates/madhyamas-api/src crates/madhyamas-cli/src crates/madhyamas-mcp/src crates/madhyamas-plugin-sdk/src crates/madhyamas-enterprise/src crates/madhyamas-test-utils/src
RUN echo "fn main() {}" > crates/madhyamas/src/main.rs
RUN echo "fn main() {}" > crates/madhyamas-core/src/lib.rs
RUN echo "fn main() {}" > crates/madhyamas-api/src/lib.rs
RUN echo "fn main() {}" > crates/madhyamas-cli/src/main.rs
RUN echo "pub fn dummy() {}" > crates/madhyamas-cli/src/lib.rs
RUN echo "pub fn dummy() {}" > crates/madhyamas-mcp/src/lib.rs
RUN echo "fn main() {}" > crates/madhyamas-mcp/src/main.rs
RUN echo "pub fn dummy() {}" > crates/madhyamas-plugin-sdk/src/lib.rs
RUN echo "pub fn dummy() {}" > crates/madhyamas-enterprise/src/lib.rs
RUN echo "pub fn dummy() {}" > crates/madhyamas-test-utils/src/lib.rs

# Copy web dist for rust-embed (needed at compile time)
COPY --from=frontend-builder /app/web/dist ./web/dist

# Build dependencies (only the madhyamas package, not all crates).
# The private licensing-core git dep is fetched with a read-only token
# supplied as the licensing_token BuildKit secret. The token is passed via
# GIT_CONFIG_* env vars scoped to this RUN only — never written to the
# image's ~/.gitconfig or any layer.
# Tier-aware: oss disables default features (drops the enterprise crate).
# --features embedded-assets embeds the web UI (web/dist) into the binary
# via rust-embed so the runtime image doesn't need web/dist on disk.
RUN --mount=type=secret,id=licensing_token,required=true \
    export GIT_CONFIG_COUNT=1 \
           GIT_CONFIG_KEY_0="url.https://x-access-token:$(cat /run/secrets/licensing_token)@github.com/.insteadOf" \
           GIT_CONFIG_VALUE_0="https://github.com/" && \
    if [ "$BUILD_TIER" = "oss" ]; then \
      cargo build --release --no-default-features --features embedded-assets -p madhyamas --locked; \
    else \
      cargo build --release --features embedded-assets -p madhyamas --locked; \
    fi

# Copy actual source files
COPY crates/madhyamas/src ./crates/madhyamas/src
COPY crates/madhyamas-core/src ./crates/madhyamas-core/src
COPY crates/madhyamas-api/src ./crates/madhyamas-api/src
COPY crates/madhyamas-cli/src ./crates/madhyamas-cli/src
COPY crates/madhyamas-mcp/src ./crates/madhyamas-mcp/src
COPY crates/madhyamas-plugin-sdk/src ./crates/madhyamas-plugin-sdk/src
COPY crates/madhyamas-enterprise/src ./crates/madhyamas-enterprise/src
COPY crates/madhyamas-test-utils/src ./crates/madhyamas-test-utils/src
COPY crates/madhyamas-core/tests ./crates/madhyamas-core/tests

# Touch source files to invalidate cache and force rebuild
RUN find crates -name "*.rs" -exec touch {} \;

# Build the unified binary (includes proxy + web UI + MCP + CLI)
# Tier-aware: oss disables default features (drops enterprise crate).
# Secret mounted again in case cargo needs to re-resolve the git dep.
RUN --mount=type=secret,id=licensing_token,required=true \
    export GIT_CONFIG_COUNT=1 \
           GIT_CONFIG_KEY_0="url.https://x-access-token:$(cat /run/secrets/licensing_token)@github.com/.insteadOf" \
           GIT_CONFIG_VALUE_0="https://github.com/" && \
    if [ "$BUILD_TIER" = "oss" ]; then \
      cargo build --release --no-default-features --features embedded-assets -p madhyamas --locked; \
    else \
      cargo build --release --features embedded-assets -p madhyamas --locked; \
    fi

# Runtime stage
FROM alpine:3.21

RUN apk add --no-cache ca-certificates openssl

# Create non-root user
RUN addgroup -S madhyamas && adduser -S madhyamas -G madhyamas

WORKDIR /app

# Copy the single unified binary (web UI is embedded)
COPY --from=builder /app/target/release/madhyamas /usr/local/bin/madhyamas

# Create directories for data
RUN mkdir -p /data/certs /data/sessions && chown -R madhyamas:madhyamas /data

USER madhyamas

# Expose ports
EXPOSE 3001 8888

# Health check
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD wget --no-verbose --tries=1 --spider http://localhost:3001/health || exit 1

# Default configuration
ENV MADHYAMAS_HOST=0.0.0.0
ENV MADHYAMAS_PROXY_PORT=8888
ENV MADHYAMAS_API_PORT=3001
ENV MADHYAMAS_DATA_DIR=/data
ENV RUST_LOG=info

ENTRYPOINT ["madhyamas"]
CMD []
