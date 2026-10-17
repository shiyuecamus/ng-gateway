#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LOG_TAG="[boot-artifact-test]"
source "${SCRIPT_DIR}/../../shared/_common.sh"

test_dir="$(mktemp -d)"
trap 'rm -rf "${test_dir}"' EXIT
image="${test_dir}/ng-gateway-boot.img"
manifest="$(boot_manifest_path "${image}")"
printf 'boot image fixture\n' > "${image}"
hash="$(sha256sum "${image}" | awk '{print $1}')"
printf '%s  %s\n' "${hash}" "$(basename "${image}")" > "${image}.sha256"
jq -n --arg hash "${hash}" \
  '{boot_contract:"boot",root_partnum:2,compression:"none",sha256_raw:$hash}' > "${manifest}"
verify_boot_image_artifact "${image}" "${manifest}"

expect_rejection() {
  if (verify_boot_image_artifact "${image}" "${manifest}" >/dev/null 2>&1); then
    echo "accepted invalid boot artifact: $1" >&2
    exit 1
  fi
}

jq '.boot_contract="old"' "${manifest}" > "${manifest}.changed"
mv "${manifest}.changed" "${manifest}"
expect_rejection "old contract"
jq -n --arg hash "${hash}" \
  '{boot_contract:"boot",root_partnum:2,compression:"gzip",sha256_raw:$hash}' > "${manifest}"
expect_rejection "wrong compression"
jq -n --arg hash "${hash}" \
  '{boot_contract:"boot",root_partnum:0,compression:"none",sha256_raw:$hash}' > "${manifest}"
expect_rejection "invalid root partition"
jq -n --arg hash "${hash}" \
  '{boot_contract:"boot",root_partnum:2,compression:"none",sha256_raw:$hash}' > "${manifest}"
wrong_hash="$(printf 'f%.0s' {1..64})"
jq --arg hash "${wrong_hash}" '.sha256_raw=$hash' "${manifest}" > "${manifest}.changed"
mv "${manifest}.changed" "${manifest}"
expect_rejection "manifest digest mismatch"
jq -n --arg hash "${hash}" \
  '{boot_contract:"boot",root_partnum:2,compression:"none",sha256_raw:$hash}' > "${manifest}"
printf '%s  %s\n' "${wrong_hash}" "$(basename "${image}")" > "${image}.sha256"
expect_rejection "sidecar digest mismatch"
printf '%s  %s\n' "${hash}" "another.img" > "${image}.sha256"
expect_rejection "wrong sidecar target"
printf '%s  %s\n' "${hash}" "$(basename "${image}")" > "${image}.sha256"
rm "${image}.sha256"
expect_rejection "missing checksum"

compressed="${test_dir}/ng-gateway-boot.img.zst"
printf 'compressed fixture bytes\n' > "${compressed}"
compressed_hash="$(sha256sum "${compressed}" | awk '{print $1}')"
printf '%s  %s\n' "${compressed_hash}" "$(basename "${compressed}")" > "${compressed}.sha256"
jq -n --arg hash "${compressed_hash}" --arg raw_hash "${hash}" \
  '{boot_contract:"boot",root_partnum:2,compression:"zstd",sha256_raw:$raw_hash,sha256_compressed:$hash}' > "${manifest}"
verify_boot_image_artifact "${compressed}" "${manifest}"

echo "boot artifact validation passed"
