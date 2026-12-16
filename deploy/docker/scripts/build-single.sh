#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

# This project Dockerfiles rely on BuildKit features (e.g. `RUN --mount=type=cache`).
# Ensure BuildKit is enabled so `docker build` works consistently across environments.
export DOCKER_BUILDKIT="${DOCKER_BUILDKIT:-1}"

# Config via env with sane defaults
REGISTRY="${REGISTRY:-}"
IMAGE_PREFIX="${IMAGE_PREFIX:-ng}"
release="$(cd "$REPO_ROOT" && cargo run --quiet --locked -p ng-gateway-xtask -- package version)"
product="$(jq -er '.version' <<< "$release")"
if [[ "${VERSION:-$product}" != "$product" ]]; then
  echo "Expected the selected Gateway version $product" >&2
  exit 1
fi
VERSION="$product"
PLATFORM="${PLATFORM:-}"
if [[ -n "${TAG_LATEST:-}" ]]; then
  echo "Floating Gateway tags are not supported" >&2
  exit 2
fi

gateway_image="${REGISTRY:+$REGISTRY/}${IMAGE_PREFIX}-gateway:${VERSION}"

build_opts=()
if [[ -n "$PLATFORM" ]]; then
  build_opts+=(--platform "$PLATFORM")
fi

# If proxy envs are set, forward them to Docker build as build args.
# This keeps behavior consistent with `package-helm-offline.sh`.
proxy_args=()
if [[ -n "${HTTP_PROXY:-}" ]]; then
  proxy_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY}")
fi
if [[ -n "${HTTPS_PROXY:-}" ]]; then
  proxy_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY}")
fi
if [[ -n "${NO_PROXY:-}" ]]; then
  proxy_args+=(--build-arg "NO_PROXY=${NO_PROXY}")
fi

echo "[build] gateway (all-in-one, includes UI) -> $gateway_image"
# Bash 3.2 compatibility: in `set -u`, expanding an empty array like "${arr[@]}"
# triggers "unbound variable". Use the `${arr[@]+"${arr[@]}"}`
# idiom to expand only when the array has elements.
docker build \
  --build-arg "GATEWAY_VERSION=$VERSION" \
  ${build_opts[@]+"${build_opts[@]}"} \
  ${proxy_args[@]+"${proxy_args[@]}"} \
  -t "$gateway_image" \
  -f "$REPO_ROOT/deploy/docker/gateway.Dockerfile" \
  "$REPO_ROOT"


echo "[done] Image built:"
echo "  $gateway_image"
