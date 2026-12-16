#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
CHART_DIR="$REPO_ROOT/deploy/helm/ng-gateway"
DIST_DIR="$REPO_ROOT/target/helm-dist"

# Configuration
REGISTRY="${REGISTRY:-}" # e.g. oci://registry-1.docker.io/myuser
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

# Proxy handling for Helm
# Helm respects HTTP_PROXY, HTTPS_PROXY, and NO_PROXY env vars automatically.
# We ensure they are exported just in case they were passed as inline vars.
export HTTP_PROXY="${HTTP_PROXY:-}"
export HTTPS_PROXY="${HTTPS_PROXY:-}"
export NO_PROXY="${NO_PROXY:-}"
export http_proxy="${HTTP_PROXY:-}"
export https_proxy="${HTTPS_PROXY:-}"
export no_proxy="${NO_PROXY:-}"

if [[ -z "$REGISTRY" ]] && [[ "$PUSH" == "true" ]]; then
  echo "Error: REGISTRY environment variable is required for pushing (e.g. 'oci://registry-1.docker.io/myuser')."
  echo "Usage: REGISTRY=oci://registry-1.docker.io/username ./package-push-helm.sh"
  exit 1
fi

chart_name="$(yq -er '.name' "$CHART_DIR/Chart.yaml")"
chart_version="$(yq -er '.version' "$CHART_DIR/Chart.yaml")"
test "$chart_name" = ng-gateway-chart
test "$(yq -er '.appVersion' "$CHART_DIR/Chart.yaml")" = "$VERSION"
mkdir -p "$DIST_DIR"
PACKAGE_FILE="$DIST_DIR/$chart_name-$chart_version.tgz"
if [[ -e "$PACKAGE_FILE" || -L "$PACKAGE_FILE" ]];then
  echo "Refusing to replace $PACKAGE_FILE" >&2
  exit 1
fi
helm lint "$CHART_DIR"
helm package "$CHART_DIR" --destination "$DIST_DIR"
test -f "$PACKAGE_FILE" && test ! -L "$PACKAGE_FILE"
test "$(helm show chart "$PACKAGE_FILE" | yq -er '.version')" = "$chart_version"
test "$(helm show chart "$PACKAGE_FILE" | yq -er '.appVersion')" = "$VERSION"
if [[ "$PUSH" == true ]]; then
  [[ "$REGISTRY" == oci://* ]] || { echo "An OCI registry is required" >&2; exit 1; }
  destination="${REGISTRY%/}/$chart_name"
  diagnostic="$(mktemp)"
  trap 'rm -- "$diagnostic"' EXIT
  if helm show chart "$destination" --version "$chart_version" >/dev/null 2>"$diagnostic" ||
      ! grep -Eq 'MANIFEST_UNKNOWN|manifest unknown|: not found$' "$diagnostic"; then
    echo "Could not establish that $destination:$chart_version is absent" >&2
    exit 1
  fi
  helm push "$PACKAGE_FILE" "$REGISTRY"
fi
