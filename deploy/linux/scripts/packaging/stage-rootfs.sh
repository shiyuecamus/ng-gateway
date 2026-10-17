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

# UI embedding contract:
# When we build with `ui-embedded`, the binary expects `ng-gateway-web/ui-dist.zip`
# to exist at compile-time. In CI we build it once and download it before packaging.
if [[ ! -f "${REPO_ROOT}/ng-gateway-web/ui-dist.zip" ]]; then
  echo "error: missing prebuilt UI zip: ${REPO_ROOT}/ng-gateway-web/ui-dist.zip"
  echo "hint: download the workflow artifact to this path before building"
  exit 1
fi

echo "=========================================="
echo "Linux staging rootfs"
echo "=========================================="
echo "TARGET_TRIPLE: ${TARGET_TRIPLE}"
echo "PROFILE:       ${PROFILE}"
echo "ROOTFS_DIR:    ${ROOTFS_DIR}"
echo "=========================================="
echo ""

cd "${REPO_ROOT}"

# Build (drivers/plugins + deploy) for the given target.
# - We skip UI build because ui-dist.zip is already present.
# - We enable `ui-embedded` so Linux packages contain embedded UI by default.
cargo xtask build \
  --profile "${PROFILE}" \
  --without-ui \
  -- \
  --target "${TARGET_TRIPLE}" \
  --features ng-gateway-bin/ui-embedded

target_dir="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
bin_path="${target_dir}/${TARGET_TRIPLE}/${PROFILE}/ng-gateway-bin"
if [[ ! -f "${bin_path}" ]]; then
  echo "error: binary not found: ${bin_path}"
  exit 1
fi

opt_dir="${ROOTFS_DIR}/opt/ng-gateway"
mkdir -p "${opt_dir}/bin" "${opt_dir}/data" "${opt_dir}/drivers/builtin" "${opt_dir}/plugins/builtin"

# Build a pinned self-contained backend; the actual target header is checked before staging.
xsd_output="${target_dir}/xsd-validator/${TARGET_TRIPLE}"
xsd_arguments=(--target "${TARGET_TRIPLE}" --output "${xsd_output}")
if [[ -n "${XSD_VALIDATOR_SOURCE_ARCHIVE:-}" ]]; then
  xsd_arguments+=(--source-archive "${XSD_VALIDATOR_SOURCE_ARCHIVE}")
fi
if [[ -n "${XSD_VALIDATOR_CMAKE_TOOLCHAIN:-}" ]]; then
  xsd_arguments+=(--cmake-toolchain "${XSD_VALIDATOR_CMAKE_TOOLCHAIN}")
fi
python3 "${REPO_ROOT}/scripts/build-xsd-validator.py" "${xsd_arguments[@]}"
mkdir -p "${opt_dir}/libexec"
for resource in xmllint libxml2-Copyright xsd-validator-manifest.json; do
  cp -f "${xsd_output}/${resource}" "${opt_dir}/libexec/${resource}"
done

# Config and runtime directories (/etc/ng-gateway, /var/lib/ng-gateway) are
# created by postinstall.sh at install time — NOT included in the package
# payload. This avoids dpkg claiming ownership of parent directories like
# /opt and /etc, which causes "not empty" warnings on purge.

echo "[stage] binary"
cp -f "${bin_path}" "${opt_dir}/bin/ng-gateway-bin"
chmod +x "${opt_dir}/bin/ng-gateway-bin"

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

# Builtin drivers/plugins (shared objects) were deployed by xtask into
# `drivers/builtin` and `plugins/builtin`.
echo "[stage] builtin drivers/plugins"
cp -f "${REPO_ROOT}/drivers/builtin/"*.so "${opt_dir}/drivers/builtin/" 2>/dev/null || true
cp -f "${REPO_ROOT}/plugins/builtin/"*.so "${opt_dir}/plugins/builtin/" 2>/dev/null || true

# Runtime scripts required by postinstall/systemd on the installed device.
echo "[stage] runtime scripts"
mkdir -p "${opt_dir}/systemd" "${opt_dir}/scripts"
for unit in ng-gateway-ap-setup.service ng-gateway-hostapd.service ng-gateway-dnsmasq.service ng-gateway-ap-auto.service ng-gateway-first-boot.service; do
  src="${REPO_ROOT}/deploy/linux/systemd/${unit}"
  if [[ -f "$src" ]]; then
    cp -f "$src" "${opt_dir}/systemd/${unit}"
  fi
done
cp -f "${REPO_ROOT}/deploy/linux/scripts/shared/_common.sh" "${opt_dir}/scripts/_common.sh"
chmod +x "${opt_dir}/scripts/_common.sh"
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

echo "[ok] staged rootfs at: ${ROOTFS_DIR}"
