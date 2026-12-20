#!/usr/bin/env bash
# Populate Cargo's registry cache only. Published::prepare independently builds
# and verifies the four archives offline in a fresh directory.
set -euo pipefail

stage=$(mktemp -d "${TMPDIR:-/tmp}/ng-sdk-fetch.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT

# Cargo drops workspace patches when packaging. Resolve the published dependency
# graph without compiling it here or using a previously published sibling.
siblings=(ng-gateway-error ng-gateway-models ng-gateway-plugin-wire)
cargo package --locked --registry crates-io --no-verify --target-dir "$stage" \
  "${siblings[@]/#/--package=}" -p ng-gateway-sdk

for name in "${siblings[@]}" ng-gateway-sdk; do
  mkdir "$stage/$name"
  tar -xzf "$stage/package/$name-"*.crate -C "$stage/$name" --strip-components=1
done

# Only the disposable SDK lock may rebind the staged siblings to local paths.
# The other registry dependencies retain the versions in the archive lock.
mkdir "$stage/.cargo"
for name in "${siblings[@]}"; do
  printf '[patch.crates-io.%s]\npath = "%s"\n' "$name" "$name"
done > "$stage/.cargo/config.toml"
cargo fetch --config "$stage/.cargo/config.toml" --manifest-path "$stage/ng-gateway-sdk/Cargo.toml"
