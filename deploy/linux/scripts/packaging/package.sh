#!/usr/bin/env bash
set -euo pipefail

# package.sh
#
# Build and package NG Gateway into a `.deb` or `.rpm` using nfpm.
# Unified script replacing the former package-deb.sh and package-rpm.sh.
#
# Usage:
#   TARGET_TRIPLE=aarch64-unknown-linux-gnu PKG_ARCH=arm64 \
#     bash package.sh --format deb
#
# Inputs (env):
#   PKG_VERSION    - if supplied, must equal Cargo's 0.0.0-boot
#   TARGET_TRIPLE  - x86_64-unknown-linux-gnu / aarch64-unknown-linux-gnu (required)
#   PKG_ARCH       - deb: amd64/arm64  |  rpm: x86_64/aarch64 (required)
#   OUT_DIR        - output directory (default: deploy/linux/dist)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"

# ─── Argument Parsing ───

FORMAT=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --format|-f) FORMAT="$2"; shift 2 ;;
    *)           echo "error: unknown option: $1"; exit 1 ;;
  esac
done

if [[ "${PKG_VERSION:-0.0.0-boot}" != "0.0.0-boot" ]]; then
  echo "error: only the boot package contract is supported"
  exit 1
fi
# Debian and RPM use tilde for a prerelease; RPM forbids a hyphen in Version.
PKG_VERSION="0.0.0~boot"
TARGET_TRIPLE="${TARGET_TRIPLE:-}"
PKG_ARCH="${PKG_ARCH:-}"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/deploy/linux/dist}"

if [[ -z "${FORMAT}" ]]; then
  echo "error: missing --format (deb or rpm)"
  exit 1
fi
if [[ -z "${TARGET_TRIPLE}" || -z "${PKG_ARCH}" ]]; then
  echo "error: missing TARGET_TRIPLE/PKG_ARCH"
  exit 1
fi

# ─── Format-specific configuration ───

case "${FORMAT}" in
  deb)
    nfpm_tmpl="${REPO_ROOT}/deploy/linux/nfpm/nfpm.deb.yaml.tmpl"
    nfpm_cfg_name="nfpm.deb.yaml"
    pkg_name="ng-gateway_${PKG_VERSION}_${PKG_ARCH}.deb"
    ARCH_VAR="DEB_ARCH"
    ;;
  rpm)
    nfpm_tmpl="${REPO_ROOT}/deploy/linux/nfpm/nfpm.rpm.yaml.tmpl"
    nfpm_cfg_name="nfpm.rpm.yaml"
    pkg_name="ng-gateway-${PKG_VERSION}-1.${PKG_ARCH}.rpm"
    ARCH_VAR="RPM_ARCH"
    ;;
  *)
    echo "error: unsupported format '${FORMAT}' (must be deb or rpm)"
    exit 1
    ;;
esac

case "${TARGET_TRIPLE}:${FORMAT}:${PKG_ARCH}" in
  x86_64-unknown-linux-gnu:deb:amd64|aarch64-unknown-linux-gnu:deb:arm64|\
  x86_64-unknown-linux-gnu:rpm:x86_64|aarch64-unknown-linux-gnu:rpm:aarch64) ;;
  *) echo "error: ${FORMAT} architecture ${PKG_ARCH} does not match ${TARGET_TRIPLE}" >&2; exit 1 ;;
esac

# ─── Build ───

workdir="$(mktemp -d)"
trap 'rm -rf "$workdir"' EXIT

rootfs="${workdir}/rootfs"
mkdir -p "${rootfs}"

ROOTFS_DIR="${rootfs}" TARGET_TRIPLE="${TARGET_TRIPLE}" PROFILE="release" \
  bash "${SCRIPT_DIR}/stage-rootfs.sh"

# Resolve relative output paths at the caller before entering the staging directory.
[[ "${OUT_DIR}" == /* ]] || OUT_DIR="${PWD}/${OUT_DIR}"
mkdir -p "${OUT_DIR}"
out_path="${OUT_DIR}/${pkg_name}"

# Keep caller paths out of YAML values and nFPM file glob patterns.
(
  cd -- "${workdir}"
  hook_dir="${REPO_ROOT}/deploy/linux/scripts/hooks"
  mkdir hooks
  install -m 0755 "${hook_dir}/postinstall.sh" "${hook_dir}/preremove.sh" "${hook_dir}/postremove.sh" hooks/

  export "${ARCH_VAR}=${PKG_ARCH}"
  TMPL="${nfpm_tmpl}" OUT="${nfpm_cfg_name}" \
  PKG_VERSION="${PKG_VERSION}" ROOTFS_DIR=rootfs \
  SYSTEMD_UNIT=rootfs/opt/ng-gateway/systemd/ng-gateway.service \
  POSTINSTALL=hooks/postinstall.sh PREREMOVE=hooks/preremove.sh POSTREMOVE=hooks/postremove.sh \
    bash "${SCRIPT_DIR}/render-nfpm-config.sh"

  echo "[nfpm] building ${FORMAT} -> ${out_path}"
  nfpm package -f "${nfpm_cfg_name}" -p "${FORMAT}" -t "${out_path}"
)

echo "[ok] built: ${out_path}"
