# syntax=docker/dockerfile:1
# Controlled verification hosts. No publication credentials, daemon sockets or build outputs.
ARG RUST_IMAGE=rust:1.99.1-bookworm@sha256:e12566d5abc17a0da741628782cdb504b68b8961f5bfcf677936bf3e8b32de29
FROM ${RUST_IMAGE} AS compiler
ARG TARGETARCH
RUN rustup component add clippy rustfmt rust-src && \
    rustup target add aarch64-unknown-linux-gnu

FROM node:22.21.1-bookworm-slim@sha256:25b3eb23a00590b7499f2a2ce939322727fcce1b15fdd69754fcd09536a3ae2c AS node
FROM docker:29.8.2-cli@sha256:35cfcf893c20f2931f4909151b5407aaaeab711277de7ce8b8f521f095d54c32 AS cli
FROM python:3.13.13-slim-bookworm@sha256:355bfa66770995d7e9a0da4b3473b44d0cb451f6b56f5615ad9c39e3c4eca03f AS control-interpreter

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS tools
ARG TARGETARCH
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential binutils ca-certificates cmake curl file git jq libpcap0.8-dev libssl-dev libsasl2-dev \
    openssl perl pkg-config protobuf-compiler ruby strace time util-linux xz-utils zlib1g-dev && \
    pkg-config --exists libpcap && \
    rm -rf /var/lib/apt/lists/* && \
    test -z "$(find /usr -type f \( -name 'python[0-9]*' -o -name 'libpython*.so*' \) -print -quit)" && \
    groupadd -g 21004 verifier && useradd -m -u 21004 -g verifier verifier && \
    install -d -m 0700 -o verifier -g verifier /data /work /cargo /opt/manager
COPY --from=compiler /usr/local/rustup /usr/local/rustup
COPY --from=compiler /usr/local/cargo/bin /usr/local/cargo/bin
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/corepack /usr/local/lib/node_modules/corepack
COPY --from=cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=cli /usr/local/libexec/docker/cli-plugins/docker-compose /usr/local/libexec/docker/cli-plugins/docker-compose
ENV CARGO_HOME=/cargo RUSTUP_HOME=/usr/local/rustup PATH=/usr/local/cargo/bin:${PATH}
ENV HOME=/home/verifier COREPACK_HOME=/opt/manager CARGO_BUILD_JOBS=2 CI=true
RUN ln -s ../lib/node_modules/corepack/dist/corepack.js /usr/local/bin/corepack && corepack enable pnpm && \
    case "$TARGETARCH" in \
      arm64) digest=9e1064f5de43745bdedbff2722a1674d0397bc4b4d8d8196d52a2b730909fe62 ;; \
      amd64) digest=759c656fbd9c11e6a47784ecbeac6ad1eb16a9e76d202e51163ab78504848862 ;; \
      *) exit 1 ;; \
    esac && \
    curl -q -fsSL --proto '=https' --proto-redir '=https' --max-time 120 --max-filesize 67108864 \
      "https://get.helm.sh/helm-v3.19.4-linux-$TARGETARCH.tar.gz" -o /tmp/helm.tar.gz && \
    echo "$digest  /tmp/helm.tar.gz" | sha256sum --check && \
    tar -xzf /tmp/helm.tar.gz -C /usr/local/bin --strip-components 1 "linux-$TARGETARCH/helm" && rm /tmp/helm.tar.gz
USER verifier
WORKDIR /work
RUN corepack prepare pnpm@10.28.2 --activate && pnpm --version && node --version && \
    docker compose version && helm version --short && cargo --version && rustc -vV && strace -V

# Only dependency acquisition may access the public registries. Compiler output starts empty.
FROM tools AS inputs
COPY --chown=verifier:verifier source/ /work/
COPY --chown=verifier:verifier ui.tar libxml2.tar.xz /data/
RUN --mount=type=cache,target=/download,uid=21004,gid=21004,sharing=locked \
    export CARGO_HOME=/download && test ! -e target && test ! -e ng-gateway-xtask/semantic/target && \
    cargo fetch --locked && cargo fetch --locked --manifest-path ng-gateway-xtask/semantic/Cargo.toml && \
    for manifest in ng-gateway-xtask/tests/fixtures/policy/*/*/Cargo.lock; do \
        cargo fetch --locked --manifest-path "${manifest%/*}/Cargo.toml" || exit 1; \
    done && cp -a /download/registry /cargo/ && \
    mkdir /data/ui /data/fixture && tar -xf /data/ui.tar -C /data/ui && \
    fixture=ng-gateway-xtask/tests/fixtures/policy/CT007/directional_schema && cp "$fixture/package.json" "$fixture/pnpm-lock.yaml" /data/fixture/ && \
    cd /data/fixture && corepack pnpm@10.28.2 install --frozen-lockfile --ignore-scripts && \
    rm -r node_modules
# The contract generator loads ESLint from the selected UI workspace. Keep
# package acquisition separate from the offline execution of the formatter.
RUN --mount=type=cache,target=/ui-download,uid=21004,gid=21004,sharing=locked \
    pnpm --dir ng-gateway-ui --filter ng-gateway-ui --filter @vben/eslint-config \
      --filter @vben/prettier-config --filter @vben/tailwind-config install --ignore-scripts --frozen-lockfile \
      --store-dir=/ui-download --package-import-method=copy --registry=https://registry.npmjs.org
ENV CARGO_NET_OFFLINE=true COREPACK_ENABLE_NETWORK=0
FROM inputs AS plain
FROM inputs AS control
USER root
COPY --from=control-interpreter /usr/local/bin/python3.13 /usr/local/bin/python3.13
COPY --from=control-interpreter /usr/local/lib/libpython3.13.so.1.0 /usr/local/lib/
COPY --from=control-interpreter /usr/local/lib/python3.13 /usr/local/lib/python3.13
RUN ldconfig && ln -s python3.13 /usr/local/bin/python3 && ln -s python3.13 /usr/local/bin/python
USER verifier
