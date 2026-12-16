#!/usr/bin/env bash
set -euo pipefail

# stage-rootfs.sh
#
# Build NG Gateway for a given target triple and stage a Linux rootfs directory
# that matches the desired install layout:
# - /opt/ng-gateway (read-only install area)
# - /etc/ng-gateway (config)
# - /var/lib/ng-gateway (runtime working directory)
#
# This script is intended to be called from CI packaging jobs (deb/rpm).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"

TARGET_TRIPLE="${TARGET_TRIPLE:-}"
PROFILE="${PROFILE:-release}"
ROOTFS_DIR="${ROOTFS_DIR:-}"

if [[ -z "${TARGET_TRIPLE}" ]]; then
  echo "error: missing TARGET_TRIPLE (e.g. x86_64-unknown-linux-gnu)"
  exit 1
fi
if [[ -z "${ROOTFS_DIR}" ]]; then
  echo "error: missing ROOTFS_DIR (staging directory path)"
  exit 1
fi
cd "${REPO_ROOT}"
opt_root="${ROOTFS_DIR}/opt"
if [[ -e "${opt_root}/ng-gateway" || -L "${opt_root}/ng-gateway" ]]; then
  echo "error: package payload already exists in ${opt_root}/ng-gateway" >&2
  exit 1
fi


# CI supplies an immutable public tree. Verify its complete identity before building.
cargo xtask verify-ui --dir ng-gateway-web/ui-dist

echo "=========================================="
echo "Linux staging rootfs"
echo "=========================================="
echo "TARGET_TRIPLE: ${TARGET_TRIPLE}"
echo "PROFILE:       ${PROFILE}"
echo "ROOTFS_DIR:    ${ROOTFS_DIR}"
echo "=========================================="
echo ""

# Build one host and module cohort for the given target.
# - We skip the frontend build because the selected UI tree was verified above.
# - We enable `ui-embedded` so Linux packages contain embedded UI by default.
mkdir -p "${opt_root}"
staging_dir="$(mktemp -d "${opt_root}/.ng-gateway-stage.XXXXXXXX")"
trap 'rm -r -- "${staging_dir}"' EXIT
staging_dir="$(cd "$staging_dir" && pwd -P)"
cargo xtask build \
  --profile "${PROFILE}" \
  --without-ui \
  --no-deploy \
  --cohort-path-file "${staging_dir}/cohort" \
  -- \
  --locked \
  --target "${TARGET_TRIPLE}" \
  --features ng-gateway-bin/ui-embedded
IFS= read -r cohort < "${staging_dir}/cohort"

target_dir="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
opt_dir="${staging_dir}/ng-gateway"
# Stage native images and the pinned validator into one exclusively published payload.
stage=(package stage --cohort "$cohort" --kind full --target "${TARGET_TRIPLE}" --output "${opt_dir}"
  --cache-dir "${target_dir}/xsd-validator/${TARGET_TRIPLE}/build")
if [[ -n "${XSD_VALIDATOR_SOURCE_ARCHIVE:-}" ]]; then
  stage+=(--source-archive "${XSD_VALIDATOR_SOURCE_ARCHIVE}")
fi
if [[ -n "${XSD_VALIDATOR_CMAKE_TOOLCHAIN:-}" ]]; then
  stage+=(--cmake-toolchain "${XSD_VALIDATOR_CMAKE_TOOLCHAIN}")
fi
cargo xtask "${stage[@]}"
bash "${REPO_ROOT}/deploy/linux/scripts/runtime/verify-builtin.sh" --package-only "${opt_dir}"
mkdir -p "${opt_dir}/data"

# Config and runtime directories (/etc/ng-gateway, /var/lib/ng-gateway) are
# created by postinstall.sh at install time — NOT included in the package
# payload. This avoids dpkg claiming ownership of parent directories like
# /opt and /etc, which causes "not empty" warnings on purge.

echo "[stage] default config"
install -m 0644 "${REPO_ROOT}/deploy/linux/resources/gateway.toml" "${opt_dir}/gateway.toml"

# These are public package inputs. A private checkout must not change the installed modes.
echo "[stage] runtime scripts"
install -d -m 0755 "${opt_dir}/systemd" "${opt_dir}/scripts"
for unit in ng-gateway.service ng-gateway-{ap-bootstrap,ap-setup,hostapd,dnsmasq,ap-auto,first-boot,installation}.service; do
  install -m 0644 "${REPO_ROOT}/deploy/linux/systemd/${unit}" "${opt_dir}/systemd/${unit}"
done
install -m 0755 "${REPO_ROOT}/deploy/linux/scripts/shared/_common.sh" "${opt_dir}/scripts/_common.sh"
for script in verify-builtin.sh initialize-config.sh init-network.sh ap-setup.sh ap-teardown.sh ap-auto-provision.sh first-boot-resize.sh verify-image.sh; do
  install -m 0755 "${REPO_ROOT}/deploy/linux/scripts/runtime/${script}" "${opt_dir}/scripts/${script}"
done

mv "${opt_dir}" "${opt_root}/"
echo "[ok] staged rootfs at: ${ROOTFS_DIR}"
