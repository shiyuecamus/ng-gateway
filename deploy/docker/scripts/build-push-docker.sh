#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

# Ensure BuildKit is enabled
export DOCKER_BUILDKIT="${DOCKER_BUILDKIT:-1}"

# Configuration
REGISTRY="${REGISTRY:-}"
NAMESPACE="${NAMESPACE:-}" # e.g. your dockerhub username
IMAGE_PREFIX="${IMAGE_PREFIX:-ng}"
PUSH="${PUSH:-false}"
case "$PUSH" in true|false) ;; *) echo "PUSH must be true or false" >&2; exit 2 ;; esac
release_args=()
if [[ "$PUSH" == true ]]; then
  tag="$(git -C "$REPO_ROOT" describe --tags --exact-match --match 'v[0-9]*' HEAD)"
  release_args=(--release-tag "$tag")
fi
release="$(cd "$REPO_ROOT" && cargo run --quiet --locked -p ng-gateway-xtask -- package version ${release_args[@]+"${release_args[@]}"})"
product="$(jq -er '.version' <<< "$release")"
if [[ "${VERSION:-$product}" != "$product" ]]; then
  echo "Expected the selected Gateway version $product" >&2
  exit 1
fi
VERSION="$product"
if [[ "$PUSH" == true ]]; then
  PLATFORM="${PLATFORM:-linux/amd64,linux/arm64}"
else
  PLATFORM="${PLATFORM:-}"
fi
if [[ -n "${TAG_LATEST:-}" ]]; then
  echo "Floating Gateway tags are not supported" >&2
  exit 2
fi
BUILDER_NAME="${BUILDER_NAME:-ng-builder}"

# Construct Image Name
# Priority: REGISTRY > NAMESPACE > (empty)
if [[ -n "$REGISTRY" ]]; then
  # Remove trailing slash if present to avoid double slashes
  REGISTRY="${REGISTRY%/}"
  IMAGE_BASE="${REGISTRY}/${IMAGE_PREFIX}-gateway"
elif [[ -n "$NAMESPACE" ]]; then
  IMAGE_BASE="${NAMESPACE}/${IMAGE_PREFIX}-gateway"
else
  # If pushing to docker hub root (official) or local only
  if [[ "$PUSH" == "true" ]]; then
     echo "Error: PUSH is enabled but neither REGISTRY nor NAMESPACE is set."
     echo "For Docker Hub, set NAMESPACE=your_username."
     echo "For Private Registry, set REGISTRY=registry.example.com/repo"
     exit 1
  fi
  IMAGE_BASE="${IMAGE_PREFIX}-gateway"
fi

gateway_image="${IMAGE_BASE}:${VERSION}"

if [[ "$PUSH" == true ]]; then
  check="$(mktemp)"
  rc=0
  docker buildx imagetools inspect "$gateway_image" > /dev/null 2>"$check" || rc=$?
  if [[ "$rc" == 0 ]] || ! grep -Fq "$gateway_image" "$check" || ! grep -Eq 'manifest unknown|: not found$' "$check"; then
    rm -- "$check"
    echo "Publication requires confirmed absence of $gateway_image" >&2
    exit 1
  fi
  rm -- "$check"
fi
build_opts=()
if [[ -n "$PLATFORM" ]]; then
  build_opts+=(--platform "$PLATFORM")
fi

# Proxy args
proxy_args=()
if [[ -n "${HTTP_PROXY:-}" ]]; then
  proxy_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY}")
  proxy_args+=(--build-arg "http_proxy=${HTTP_PROXY}")
fi
if [[ -n "${HTTPS_PROXY:-}" ]]; then
  proxy_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY}")
  proxy_args+=(--build-arg "https_proxy=${HTTPS_PROXY}")
fi
if [[ -n "${NO_PROXY:-}" ]]; then
  proxy_args+=(--build-arg "NO_PROXY=${NO_PROXY}")
  proxy_args+=(--build-arg "no_proxy=${NO_PROXY}")
fi

echo "[setup] Setting up Docker Buildx..."
# Ensure we have a builder that supports multi-arch
if ! docker buildx inspect "$BUILDER_NAME" >/dev/null 2>&1; then
  echo "  Creating new builder: $BUILDER_NAME"
  # Pass proxy config to buildx driver if needed
  driver_opt=()
  if [[ -n "${HTTP_PROXY:-}" ]]; then
    driver_opt+=(--driver-opt "env.http_proxy=${HTTP_PROXY}")
    driver_opt+=(--driver-opt "env.HTTP_PROXY=${HTTP_PROXY}")
  fi
  if [[ -n "${HTTPS_PROXY:-}" ]]; then
    driver_opt+=(--driver-opt "env.https_proxy=${HTTPS_PROXY}")
    driver_opt+=(--driver-opt "env.HTTPS_PROXY=${HTTPS_PROXY}")
  fi
  if [[ -n "${NO_PROXY:-}" ]]; then
    driver_opt+=(--driver-opt "env.no_proxy=${NO_PROXY}")
    driver_opt+=(--driver-opt "env.NO_PROXY=${NO_PROXY}")
  fi

  docker buildx create --name "$BUILDER_NAME" --driver docker-container ${driver_opt[@]+"${driver_opt[@]}"}
  trap 'docker buildx rm "$BUILDER_NAME"' EXIT
  docker buildx inspect "$BUILDER_NAME" --bootstrap
else
  echo "  Using existing builder: $BUILDER_NAME"
fi

echo "[build] Building and Pushing gateway image..."
echo "  Target: $gateway_image"
echo "  Platform: $PLATFORM"

action="--load"
if [[ "$PUSH" == "true" ]]; then
  action="--push"
  echo "  Action: Push to registry"
else
  echo "  Action: Load to local docker daemon (only works for single platform usually)"
  # If multi-platform, --load often fails. Warn user.
  if [[ "$PLATFORM" == *","* ]]; then
     echo "WARNING: Multi-platform build with --load might fail. Use PUSH=true or single platform."
  fi
fi

# Build command
docker buildx build \
  --builder "$BUILDER_NAME" \
  --build-arg "GATEWAY_VERSION=$VERSION" \
  "$action" \
  ${build_opts[@]+"${build_opts[@]}"} \
  ${proxy_args[@]+"${proxy_args[@]}"} \
  --tag "$gateway_image" \
  -f "$REPO_ROOT/deploy/docker/gateway.Dockerfile" \
  "$REPO_ROOT"

echo "[done] Build and push completed."
