#!/usr/bin/env bash
set -euo pipefail
umask 077

[[ $# == 3 ]] || { echo "Usage: initialize-config.sh DIRECTORY LEGACY_TOML TEMPLATE" >&2; exit 2; }
config_dir="$1"
legacy="$2"
template="$3"
active="${config_dir}/gateway.toml"

[[ ! -L "$config_dir" ]] || { echo "Gateway configuration directory is a symbolic link" >&2; exit 1; }
mkdir -p -- "$config_dir"
chmod 0700 -- "$config_dir"

if [[ ! -e "$active" && ! -L "$active" ]]; then
  source="$template"
  if [[ -e "$legacy" || -L "$legacy" ]]; then
    source="$legacy"
  fi
  [[ -f "$source" ]] || { echo "Gateway configuration source is unavailable" >&2; exit 1; }
  candidate="$(mktemp "${config_dir}/.gateway-toml.XXXXXXXX")"
  trap 'rm -f -- "$candidate"' EXIT
  cat -- "$source" > "$candidate"
  sync -- "$candidate"
  # A package retry or an installer that has already published the file wins.
  mv -nT -- "$candidate" "$active"
fi

[[ -f "$active" && ! -L "$active" ]] || {
  echo "Gateway configuration must be a regular file" >&2
  exit 1
}
chmod 0600 -- "$active"
sync -- "$active" "$config_dir" "$(dirname -- "$config_dir")"
