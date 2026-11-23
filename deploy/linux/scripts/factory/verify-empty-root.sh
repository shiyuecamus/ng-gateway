#!/usr/bin/env bash
set -euo pipefail

root="${1:?Provide the mounted golden-image root}"
root="${root%/}"
runtime="${root}/var/lib/ng-gateway"
old_config="${root}/etc/ng-gateway"
active_config="${runtime}/config/gateway.toml"
package_config="${root}/opt/ng-gateway/gateway.toml"

fail() { echo "Golden root: $*" >&2; exit 1; }

[[ -d "$runtime" && ! -L "$runtime" && -d "$old_config" && ! -L "$old_config" ]] ||
  fail "missing or linked gateway state directory"
[[ -f "$active_config" && ! -L "$active_config" && -f "$package_config" && ! -L "$package_config" ]] ||
  fail "missing regular gateway configuration"
cmp -s -- "$active_config" "$package_config" || fail "active TOML differs from the package template"
[[ -f "${runtime}/.ap-bootstrap-pending" && ! -L "${runtime}/.ap-bootstrap-pending" ]] ||
  fail "first-boot AP initialization is not armed"

# Check all entries, including hidden database sidecars and crash-recovery state.
for directory in data certs pki logs ap drivers/custom plugins/custom; do
  path="${runtime}/${directory}"
  [[ ! -L "$path" ]] || fail "linked ${directory} directory"
  if [[ -e "$path" ]]; then
    [[ -d "$path" ]] || fail "invalid ${directory} directory"
    residual=$(find "$path" -mindepth 1 ! -type d -print -quit)
    [[ -z "$residual" ]] || fail "per-device material remains in ${directory}"
  fi
done

shopt -s nullglob
for path in "${runtime}/ng-gateway.db"* "${runtime}/.first-boot-done" \
  "${old_config}/gateway.toml" "${old_config}/env" "${old_config}/ap-env" \
  "${old_config}/hostapd.conf" "${old_config}/dnsmasq-ap.conf" "${old_config}/.ap-config.intent" \
  "${old_config}/.ap-bootstrap."* "${root}/etc/ssh/ssh_host_"*; do
  [[ ! -e "$path" && ! -L "$path" ]] || fail "per-device file remains at ${path#"$root"}"
done

[[ ! -s "${root}/etc/machine-id" ]] || fail "machine identity remains"
for profile in "${root}/etc/NetworkManager/system-connections/"*.nmconnection; do
  [[ -f "$profile" && ! -L "$profile" ]] || fail "invalid NetworkManager connection"
  if grep -Eq '(^type=wifi$|^\[wifi\])' "$profile"; then
    fail "saved Wi-Fi connection remains"
  fi
done

echo "Golden root contains the package TOML and no retained gateway device identity"
