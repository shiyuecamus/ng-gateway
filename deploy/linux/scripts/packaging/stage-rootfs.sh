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
trap 'rm -rf -- "${staging_dir}"' EXIT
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
python3 -B "${REPO_ROOT}/scripts/stage-build-cohort.py" \
  --source "$cohort" --output "${opt_dir}" --target "${TARGET_TRIPLE}"
mkdir -p "${opt_dir}/data"

# Build directly into this package's private payload, sharing only the pinned archive.
xsd_cache="${target_dir}/xsd-validator/${TARGET_TRIPLE}/build"
xsd_arguments=(--target "${TARGET_TRIPLE}" --output "${opt_dir}/libexec" --cache-dir "${xsd_cache}")
if [[ -n "${XSD_VALIDATOR_SOURCE_ARCHIVE:-}" ]]; then
  xsd_arguments+=(--source-archive "${XSD_VALIDATOR_SOURCE_ARCHIVE}")
fi
if [[ -n "${XSD_VALIDATOR_CMAKE_TOOLCHAIN:-}" ]]; then
  xsd_arguments+=(--cmake-toolchain "${XSD_VALIDATOR_CMAKE_TOOLCHAIN}")
fi
python3 -B "${REPO_ROOT}/scripts/build-xsd-validator.py" "${xsd_arguments[@]}"

# Config and runtime directories (/etc/ng-gateway, /var/lib/ng-gateway) are
# created by postinstall.sh at install time — NOT included in the package
# payload. This avoids dpkg claiming ownership of parent directories like
# /opt and /etc, which causes "not empty" warnings on purge.

echo "[stage] default config"
linux_cfg="${REPO_ROOT}/deploy/linux/resources/gateway.toml"
repo_cfg="${REPO_ROOT}/gateway.toml"
if [[ -f "${linux_cfg}" ]]; then
  cp -f "${linux_cfg}" "${opt_dir}/gateway.toml"
elif [[ -f "${repo_cfg}" ]]; then
  cp -f "${repo_cfg}" "${opt_dir}/gateway.toml"
else
  echo "error: default config not found: ${linux_cfg} or ${repo_cfg}"
  exit 1
fi

# Runtime scripts required by postinstall/systemd on the installed device.
echo "[stage] runtime scripts"
mkdir -p "${opt_dir}/systemd" "${opt_dir}/scripts"
install -m 0644 "${REPO_ROOT}/deploy/linux/systemd/ng-gateway-ap-bootstrap.service" \
  "${opt_dir}/systemd/ng-gateway-ap-bootstrap.service"
for unit in ng-gateway-ap-setup.service ng-gateway-hostapd.service ng-gateway-dnsmasq.service ng-gateway-ap-auto.service ng-gateway-first-boot.service ng-gateway-installation.service; do
  src="${REPO_ROOT}/deploy/linux/systemd/${unit}"
  if [[ -f "$src" ]]; then
    cp -f "$src" "${opt_dir}/systemd/${unit}"
  fi
done
cp -f "${REPO_ROOT}/deploy/linux/scripts/shared/_common.sh" "${opt_dir}/scripts/_common.sh"
chmod +x "${opt_dir}/scripts/_common.sh"
install -m 0755 "${REPO_ROOT}/deploy/linux/scripts/runtime/verify-builtin.sh" "${opt_dir}/scripts/verify-builtin.sh"
install -m 0755 "${REPO_ROOT}/deploy/linux/scripts/runtime/initialize-config.sh" "${opt_dir}/scripts/initialize-config.sh"
for script in init-network.sh ap-setup.sh ap-teardown.sh ap-auto-provision.sh first-boot-resize.sh verify-image.sh; do
  src="${REPO_ROOT}/deploy/linux/scripts/runtime/${script}"
  if [[ -f "$src" ]]; then
    cp -f "$src" "${opt_dir}/scripts/${script}"
    chmod +x "${opt_dir}/scripts/${script}"
  fi
done

# ng-gateway main service unit (always deployed).
main_unit="${REPO_ROOT}/deploy/linux/systemd/ng-gateway.service"
if [[ -f "$main_unit" ]]; then
  cp -f "$main_unit" "${opt_dir}/systemd/ng-gateway.service"
fi

mv "${opt_dir}" "${opt_root}/"
echo "[ok] staged rootfs at: ${ROOTFS_DIR}"
