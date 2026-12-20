#!/usr/bin/env bash
# Seal the exact three engineering outputs after the worker has exited successfully.
set -euo pipefail

# Match RunIdentity::hosted without converting a u64 to signed shell arithmetic.
export LC_ALL=C
valid_workflow_number() {
  local value=$1 limit=18446744073709551616
  # A shared prefix makes the equal-width comparison explicitly lexical.
  [[ $value =~ ^[1-9][0-9]*$ ]] &&
    [[ ${#value} -lt ${#limit} || ( ${#value} -eq ${#limit} && "u64:$value" < "u64:$limit" ) ]]
}

valid_workflow_number "${GITHUB_RUN_ID-}" || { echo 'Invalid GITHUB_RUN_ID' >&2; exit 1; }
valid_workflow_number "${GITHUB_RUN_ATTEMPT-}" || { echo 'Invalid GITHUB_RUN_ATTEMPT' >&2; exit 1; }
[[ ${NG_GATEWAY_QUALIFICATION_TOOL_SHA256-} =~ ^[0-9a-f]{64}$ ]] || {
  echo 'Invalid NG_GATEWAY_QUALIFICATION_TOOL_SHA256' >&2
  exit 1
}

tool=target/qualification-tool/ng-gateway-xtask
manifest=target/qualification-tool/manifest.json
terminal=target/qualification/engineering.json
for file in "$tool" "$manifest" "$terminal"; do
  [[ -s $file && -f $file && ! -L $file ]] || { echo "Missing or redirected engineering input $file" >&2; exit 1; }
done

tool_digest="$(shasum -a 256 "$tool" | cut -c1-64)"
[[ $tool_digest == "$NG_GATEWAY_QUALIFICATION_TOOL_SHA256" ]] || { echo 'Engineering verifier changed' >&2; exit 1; }
manifest_digest="$(shasum -a 256 "$manifest" | cut -c1-64)"
terminal_digest="$(shasum -a 256 "$terminal" | cut -c1-64)"
{
  printf 'engineering-terminal=%s/%s/engineering/%s\n' "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" "$terminal_digest"
  printf 'sha256=%s\nmanifest=%s\n' "$tool_digest" "$manifest_digest"
} >> "$GITHUB_OUTPUT"
