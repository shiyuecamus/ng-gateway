# Dockerfile for NG Gateway using XTask pattern
# This Dockerfile uses xtask to build one host and module cohort.

# Pin the Rust toolchain version used by the build stages.
# Must stay in sync with `rust-toolchain.toml` and `[workspace.package].rust-version`
# in the repository root `Cargo.toml`. The verified multi-platform digest retains
# the exact compiler image for both Linux amd64 and arm64 builds.
ARG RUST_VERSION=1.99.1-bookworm@sha256:e12566d5abc17a0da741628782cdb504b68b8961f5bfcf677936bf3e8b32de29
ARG BASE_IMAGE=debian:bookworm-slim
ARG PNPM_VERSION=10.28.2

# Optional proxy settings (forwarded from deploy scripts via `--build-arg`).
# We map them to ENV in stages that perform network access so tools like
# pnpm/apt/cargo can pick them up automatically.
ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY

# ==============================================================================
# STAGE - UI Builder (web-antd)
# Build frontend dist once on the BUILDPLATFORM (host arch), then copy into target image.
# This avoids running Node.js via QEMU emulation on ARM, which is extremely slow.
# ==============================================================================
FROM --platform=$BUILDPLATFORM node:22-alpine AS ui-builder

ARG PNPM_VERSION
ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY
ENV HTTP_PROXY="${HTTP_PROXY}" \
    HTTPS_PROXY="${HTTPS_PROXY}" \
    NO_PROXY="${NO_PROXY}" \
    http_proxy="${HTTP_PROXY}" \
    https_proxy="${HTTPS_PROXY}" \
    no_proxy="${NO_PROXY}"

ENV PNPM_HOME=/pnpm
ENV PATH="${PNPM_HOME}:${PATH}"

# Ensure pnpm is available inside the container even if the host has no pnpm.
RUN corepack enable && corepack prepare "pnpm@${PNPM_VERSION}" --activate

# Use a stable, cache-mounted pnpm store path for faster incremental builds.
RUN pnpm config set store-dir /pnpm/store

WORKDIR /app/ng-gateway-ui

# Copy frontend workspace
COPY ng-gateway-ui/ ./

# Install deps + build (cache pnpm store + node_modules for BuildKit incremental builds)
RUN --mount=type=cache,target=/pnpm/store \
    --mount=type=cache,target=/app/ng-gateway-ui/node_modules \
    pnpm install --frozen-lockfile --prefer-offline

ENV NODE_OPTIONS=--max-old-space-size=8192
RUN --mount=type=cache,target=/pnpm/store \
    --mount=type=cache,target=/app/ng-gateway-ui/node_modules \
    pnpm run build --filter=@vben/web-antd

RUN ls -lh /app/ng-gateway-ui/apps/web-antd/dist/ || (echo "Build failed: dist directory not found" && exit 1)

# ==============================================================================
# STAGE 0: Build Base - Common build dependencies (libclang, etc.)
# This base image is reused by planner/cacher/builder to avoid repeating apt installs
# ==============================================================================
FROM rust:${RUST_VERSION} AS build-base
ARG CARGO_BUILD_JOBS=2

ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY
ENV HTTP_PROXY="${HTTP_PROXY}" \
    HTTPS_PROXY="${HTTPS_PROXY}" \
    NO_PROXY="${NO_PROXY}" \
    http_proxy="${HTTP_PROXY}" \
    https_proxy="${HTTPS_PROXY}" \
    no_proxy="${NO_PROXY}"

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      pkg-config \
      protobuf-compiler \
      clang \
      libclang-dev \
      libpcap0.8-dev \
      libsasl2-dev \
      # OpenSSL is built vendored via openssl-sys (ssl-vendored).
      # Keep perl available (commonly required by OpenSSL source build toolchain).
      perl \
      cmake \
      curl && \
    rm -rf /var/lib/apt/lists/*

# Install cargo-chef once in the shared build base to avoid repeating it per stage.
# Cache cargo registry/git downloads for faster rebuilds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo install cargo-chef --locked

WORKDIR /app

# ==============================================================================
# STAGE 1: Planner - Determine dependency fingerprint
# This stage calculates a "recipe" of your dependencies using cargo-chef
# ==============================================================================
FROM build-base AS planner

# Copy entire workspace (stable + simple).
# Note: we intentionally do NOT attempt to exclude UI here to keep `cargo metadata`
# and `cargo-chef` working reliably for the full workspace graph.
COPY . .

# Prepare build recipe (including xtask)
RUN cargo chef prepare --recipe-path recipe.json

# ==============================================================================
# STAGE 2: Cacher - Build and cache dependencies
# This stage builds only the dependencies based on the recipe from the planner
# ==============================================================================
FROM build-base AS cacher
WORKDIR /app

# Copy recipe from planner
COPY --from=planner /app/recipe.json recipe.json

# Build dependencies (includes xtask dependencies)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo chef cook --release --recipe-path recipe.json

# ==============================================================================
# STAGE 3: Builder - Build and stage the application and modules
# ==============================================================================
FROM build-base AS builder
ARG TARGETARCH
ARG CARGO_BUILD_JOBS=2
ARG XSD_VALIDATOR_SOURCE_ARCHIVE
ARG XSD_VALIDATOR_CMAKE_TOOLCHAIN
WORKDIR /app

# Copy entire workspace (stable + simple).
COPY . .

# Copy cached dependencies from cacher stage
COPY --from=cacher /app/target target
COPY --from=cacher /usr/local/cargo /usr/local/cargo

# Set build flags for smaller binary
ENV RUSTFLAGS="-C strip=symbols"

# Publish the completed frontend through the same canonical host producer.
COPY --from=ui-builder /app/ng-gateway-ui/apps/web-antd/dist/ /tmp/ng-ui-dist/
RUN cargo xtask stage-ui --dist-dir /tmp/ng-ui-dist --out-dir ng-gateway-web/ui-dist
RUN cargo xtask verify-ui --dir ng-gateway-web/ui-dist

# The image uses the immutable filesystem UI tree from /app/ui.
RUN workdir="$(mktemp -d)" && \
    trap 'rm -rf "$workdir"' EXIT && \
    cargo xtask build \
    --profile release \
    --without-ui \
    --no-deploy \
    --cohort-path-file "$workdir/cohort" \
    -- --locked && \
    IFS= read -r cohort < "$workdir/cohort" && \
    target="$(rustc -vV | sed -n 's/^host: //p')" && \
    case "${TARGETARCH}:${target}" in amd64:x86_64-unknown-linux-gnu|arm64:aarch64-unknown-linux-gnu) ;; *) exit 1 ;; esac && \
    set -- package stage --cohort "$cohort" --kind full \
      --output /app/gateway-release --target "$target" --cache-dir "/app/target/xsd-validator/$target/build" && \
    if [ -n "$XSD_VALIDATOR_SOURCE_ARCHIVE" ]; then set -- "$@" --source-archive "$XSD_VALIDATOR_SOURCE_ARCHIVE"; fi && \
    if [ -n "$XSD_VALIDATOR_CMAKE_TOOLCHAIN" ]; then set -- "$@" --cmake-toolchain "$XSD_VALIDATOR_CMAKE_TOOLCHAIN"; fi && \
    cargo xtask "$@" && \
    /bin/bash deploy/linux/scripts/runtime/verify-builtin.sh --package-only /app/gateway-release

# Build the SDK reference independently so only its two modules enter its release cohort.
FROM build-base AS sdk-reference-builder
ARG TARGETARCH
ARG SDK_VERSION
ARG CARGO_BUILD_JOBS=2
ARG XSD_VALIDATOR_SOURCE_ARCHIVE
ARG XSD_VALIDATOR_CMAKE_TOOLCHAIN
WORKDIR /app
COPY . .
COPY --from=ui-builder /app/ng-gateway-ui/apps/web-antd/dist/ /tmp/ng-ui-dist/
ENV RUSTFLAGS="-C strip=symbols"
# Keep Cargo intermediates out of the image layer and reuse them for this architecture.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=ng-gateway-sdk-reference-${TARGETARCH},target=/app/target,sharing=locked \
    test -n "$SDK_VERSION" && \
    workdir="$(mktemp -d)" && trap 'rm -r -- "$workdir"' EXIT && \
    cargo xtask stage-ui --dist-dir /tmp/ng-ui-dist --out-dir ng-gateway-web/ui-dist && \
    cargo xtask verify-ui --dir ng-gateway-web/ui-dist && \
    cargo xtask build --sdk-reference --profile release --without-ui --no-deploy \
      --cohort-path-file "$workdir/cohort" -- --locked && \
    IFS= read -r cohort < "$workdir/cohort" && \
    target="$(rustc -vV | sed -n 's/^host: //p')" && \
    case "${TARGETARCH}:${target}" in amd64:x86_64-unknown-linux-gnu|arm64:aarch64-unknown-linux-gnu) ;; *) exit 1 ;; esac && \
    set -- package stage --cohort "$cohort" --kind sdk-reference --sdk-version "$SDK_VERSION" \
      --output /app/sdk-reference-release --target "$target" --cache-dir "/app/target/xsd-validator/$target/build" && \
    if [ -n "$XSD_VALIDATOR_SOURCE_ARCHIVE" ]; then set -- "$@" --source-archive "$XSD_VALIDATOR_SOURCE_ARCHIVE"; fi && \
    if [ -n "$XSD_VALIDATOR_CMAKE_TOOLCHAIN" ]; then set -- "$@" --cmake-toolchain "$XSD_VALIDATOR_CMAKE_TOOLCHAIN"; fi && \
    cargo xtask "$@"

# This disposable test output is never inherited by a distribution image.
FROM sdk-reference-builder AS systemd-probe-builder
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=ng-gateway-sdk-reference-${TARGETARCH},target=/app/target,sharing=locked \
    cargo build --locked -j "$CARGO_BUILD_JOBS" -p ng-gateway-verification-peer --bin ng-gateway-verification-peer && \
    install -m 0500 target/debug/ng-gateway-verification-peer /app/service-probe

FROM scratch AS systemd-verification
COPY --from=systemd-probe-builder /app/service-probe /ng-gateway-verification-peer
COPY --from=sdk-reference-builder /app/sdk-reference-release/bin/ng-gateway-bin /ng-gateway-bin
COPY --from=sdk-reference-builder /app/sdk-reference-release/libexec/xmllint /xmllint
COPY deploy/linux/systemd/ng-gateway.service /ng-gateway.service

FROM ${BASE_IMAGE} AS sdk-reference
ARG SDK_VERSION
LABEL org.opencontainers.image.title="NG Gateway SDK reference host" \
      org.opencontainers.image.version="${SDK_VERSION}"
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates util-linux && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=sdk-reference-builder /app/sdk-reference-release/ ./
# The SDK operator may run as a non-root UID even when the build context has a private umask.
COPY --chmod=0644 deploy/docker/resources/sdk-reference.toml /app/gateway.toml
COPY --chmod=0644 LICENSE /app/LICENSE
EXPOSE 5678
CMD ["./bin/ng-gateway-bin", "--config", "/app/gateway.toml"]

# ==============================================================================
# STAGE 4: Runtime - Create the final minimal image
# This stage copies the compiled binary and drivers into a minimal base image
# ==============================================================================
FROM ${BASE_IMAGE} AS runtime
ARG GATEWAY_VERSION
LABEL org.opencontainers.image.version="${GATEWAY_VERSION}"

ARG HTTP_PROXY
ARG HTTPS_PROXY
ARG NO_PROXY
ENV HTTP_PROXY="${HTTP_PROXY}" \
    HTTPS_PROXY="${HTTPS_PROXY}" \
    NO_PROXY="${NO_PROXY}" \
    http_proxy="${HTTP_PROXY}" \
    https_proxy="${HTTPS_PROXY}" \
    no_proxy="${NO_PROXY}"

# Install runtime dependencies
# - ca-certificates: core runtime data (TLS roots)
# - curl, telnet: convenient utilities for in-container debugging
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      telnet \
      util-linux \
      libpcap0.8 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Ensure PKI directory structure exists and is writable for OPC UA client
RUN mkdir -p /app/pki/own /app/pki/private

# Copy the verified host, builtin modules and their common build manifest.
COPY --from=builder --chmod=755 /app/gateway-release/bin/ng-gateway-bin ./ng-gateway-bin
COPY --from=builder /app/gateway-release/drivers/builtin/ /app/drivers/builtin/
COPY --from=builder /app/gateway-release/plugins/builtin/ /app/plugins/builtin/
COPY --from=builder /app/gateway-release/libexec/ /app/libexec/

COPY deploy/docker/resources/gateway.toml /app/gateway.toml

# Copy only a verified immutable filesystem resource source.
COPY --from=builder /app/ng-gateway-web/ui-dist/ /app/ui/

# Check the actual executable before exporting any runtime image.
RUN test -n "$GATEWAY_VERSION" && test "$(./ng-gateway-bin --version)" = "ng-gateway $GATEWAY_VERSION"

# Set environment variables
ENV RUST_LOG=info

# Runtime defaults live in the public Docker config copied above. Keeping TLS
# mode-specific defaults out of ENV allows strict provided/managed overlays to
# replace the disabled policy without retaining fields from another mode.

# Expose default ports
# HTTP is enabled by the public config; HTTPS listens only after explicit identity selection.
EXPOSE 5678
EXPOSE 5679

# Health check (optional - adjust endpoint as needed)
# HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
#   CMD curl -f http://localhost:8878/health/ready || exit 1

# Set the entrypoint for the container
CMD ["./ng-gateway-bin"]
