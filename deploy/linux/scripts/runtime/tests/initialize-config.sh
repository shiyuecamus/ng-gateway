#!/usr/bin/env bash
set -euo pipefail
runtime="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
test_root="$(mktemp -d)"
trap 'rm -rf -- "$test_root"' EXIT

template="$test_root/template.toml"
legacy="$test_root/legacy.toml"
printf '[web]\nport=8978\n' > "$template"
printf '[web]\nport=18333\n# Keep operator comments and spacing.\n' > "$legacy"

bash "$runtime/initialize-config.sh" "$test_root/fresh" "$test_root/missing" "$template"
cmp "$template" "$test_root/fresh/gateway.toml"
test "$(stat -c '%a' "$test_root/fresh")" = 700
test "$(stat -c '%a' "$test_root/fresh/gateway.toml")" = 600

# A failed file sync must leave the legacy bytes intact and the active path absent.
printf 'sync() { return 42; }\n' > "$test_root/fail-sync.bash"
if BASH_ENV="$test_root/fail-sync.bash" bash "$runtime/initialize-config.sh" \
    "$test_root/import" "$legacy" "$template"; then
  echo "Initialization accepted a failed sync" >&2
  exit 1
fi
test ! -e "$test_root/import/gateway.toml"

bash "$runtime/initialize-config.sh" "$test_root/import" "$legacy" "$template"
cmp "$legacy" "$test_root/import/gateway.toml"
printf '# operator update\n' >> "$test_root/import/gateway.toml"
cp "$test_root/import/gateway.toml" "$test_root/before-reinstall"
bash "$runtime/initialize-config.sh" "$test_root/import" "$legacy" "$template"
cmp "$test_root/before-reinstall" "$test_root/import/gateway.toml"
test "$(wc -l < "$legacy" | tr -d ' ')" = 3

mkdir "$test_root/invalid"
ln -s "$legacy" "$test_root/invalid/gateway.toml"
if bash "$runtime/initialize-config.sh" "$test_root/invalid" "$legacy" "$template"; then
  echo "Initialization accepted an active symlink" >&2
  exit 1
fi
