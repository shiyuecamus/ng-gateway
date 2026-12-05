#!/usr/bin/env bash
set -euo pipefail

# golden-sanitize.sh
#
# Prepare a validated NG Gateway device for golden-image capture.
# The script removes machine-specific identity and transient factory data so the
# exported image can be safely replicated across production devices.
#
# Default behavior targets an "empty factory template" image:
#   - remove machine-id and SSH host keys
#   - remove gateway runtime database / logs / certificates
#   - remove NetworkManager saved Wi-Fi profiles
#   - clear first-boot marker so cloned devices re-run initialization
#
# Pass --poweroff to power off after cleanup and verification.

SCRIPT_NAME="$(basename "$0")"
LOG_TAG="[golden-sanitize]"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "${SCRIPT_DIR}/../shared/_common.sh"

POWER_OFF=0

usage() {
  cat <<EOF
Usage: ${SCRIPT_NAME} [OPTIONS]

Options:
  --poweroff    Power off the device after cleanup completes
  -h, --help    Show this help

Examples:
  sudo ${SCRIPT_NAME}
  sudo ${SCRIPT_NAME} --poweroff
EOF
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --poweroff) POWER_OFF=1; shift ;;
    -h|--help)  usage ;;
    *)          die "Unknown option: $1" ;;
  esac
done

require_root
require_commands systemctl cmp
runtime_dir="/var/lib/ng-gateway"
config_dir="/etc/ng-gateway"
package_dir="/opt/ng-gateway"
[[ -x "${package_dir}/scripts/initialize-config.sh" && -f "${package_dir}/gateway.toml" ]] ||
  die "Install the production package before preparing the image"
[[ -d "$runtime_dir" && ! -L "$runtime_dir" && -d "$config_dir" && ! -L "$config_dir" ]] ||
  die "Factory state directories must belong to the installed gateway"

log "=========================================="
log "NG Gateway Golden Sample Sanitizer"
log "=========================================="
log "Profile: empty production template"
log "=========================================="

# Stop gateway-managed services so files are quiescent before cleanup.
for unit in \
  ng-gateway.service \
  ng-gateway-hostapd.service \
  ng-gateway-dnsmasq.service \
  ng-gateway-ap-setup.service \
  ng-gateway-ap-auto.service; do
  service_state=$(systemctl show -p LoadState --value "$unit")
  [[ "$service_state" == not-found ]] && continue
  systemctl stop "$unit" || die "Could not stop $unit before sanitizing"
  [[ "$(systemctl show -p ActiveState --value "$unit")" == inactive ]] ||
    die "Service $unit has not retired"
done

log "Removing machine identity..."
truncate -s 0 /etc/machine-id
rm -f /var/lib/dbus/machine-id

log "Removing SSH host keys..."
rm -f /etc/ssh/ssh_host_*

log "Cleaning NG Gateway runtime state..."
for directory in data certs pki logs ap config; do
  rm -rf -- "${runtime_dir}/${directory}"
done
rm -f -- "${runtime_dir}/ng-gateway.db" "${runtime_dir}/ng-gateway.db-"*
rm -rf -- "${runtime_dir}/ng-gateway.db.identity"
install -d -m 0700 "${runtime_dir}/data" "${runtime_dir}/certs" "${runtime_dir}/pki"
rm -f -- "${config_dir}/gateway.toml" "${config_dir}/env" "${config_dir}/ap-env" \
  "${config_dir}/hostapd.conf" "${config_dir}/dnsmasq-ap.conf" "${config_dir}/.ap-config.intent"
bash "${package_dir}/scripts/initialize-config.sh" "${runtime_dir}/config" \
  "${config_dir}/gateway.toml" "${package_dir}/gateway.toml"

log "Removing saved NetworkManager Wi-Fi profiles..."
for profile in /etc/NetworkManager/system-connections/*.nmconnection; do
  [[ -e "${profile}" ]] || continue
  if grep -Eq '(^type=wifi$|^\[wifi\]$)' "${profile}" 2>/dev/null; then
    rm -f "${profile}"
  fi
done

log "Clearing first-boot completion marker..."
rm -f -- "${runtime_dir}/.first-boot-done"
install -m 0600 /dev/null "${runtime_dir}/.installation-pending"
install -m 0600 /dev/null "${runtime_dir}/.ap-bootstrap-pending"
systemctl enable ng-gateway-first-boot.service ng-gateway-ap-bootstrap.service ng-gateway.service

if command -v apt-get >/dev/null 2>&1; then
  log "Cleaning APT caches..."
  apt-get clean
  rm -rf /var/cache/apt/archives/*.deb
fi

if command -v journalctl >/dev/null 2>&1; then
  log "Vacuuming system journal..."
  journalctl --rotate || true
  journalctl --vacuum-time=1s || true
fi

log "Cleaning plain-text log files..."
rm -rf /var/log/*.gz /var/log/*.old /var/log/*.1
truncate -s 0 /var/log/syslog 2>/dev/null || true
truncate -s 0 /var/log/kern.log 2>/dev/null || true

log "Clearing shell history..."
truncate -s 0 /root/.bash_history 2>/dev/null || true

if [[ -n "${SUDO_USER:-}" ]] && [[ "${SUDO_USER}" != "root" ]]; then
  user_home="$(getent passwd "${SUDO_USER}" | cut -d: -f6 || true)"
  if [[ -n "${user_home}" ]]; then
    truncate -s 0 "${user_home}/.bash_history" 2>/dev/null || true
  fi
fi

log "Syncing filesystem buffers..."
sync
bash "${SCRIPT_DIR}/verify-empty-root.sh" /

log ""
log "Golden sample cleanup complete."
log "Do not boot from the eMMC again before creating the image."
log "Boot from SD card and run create-golden-image.sh next."

if [[ ${POWER_OFF} -eq 1 ]]; then
  log "Powering off..."
  poweroff
fi
