#!/usr/bin/env bash
set -euo pipefail

# Prepare the explicit AP_MODE from ap-env: concurrent, dedicated_card, or exclusive.
# RUNTIME_DIRECTORY is systemd's private preserved owner directory (/run/ng-gateway-ap).
# AP_EXCLUSIVE is a derived flag, retained only for existing generated bootstrap files.
LOG_TAG="[ap-setup]"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "${SCRIPT_DIR}/_common.sh" ]]; then
  source "${SCRIPT_DIR}/_common.sh"
else
  source "${SCRIPT_DIR}/../shared/_common.sh"
fi

resolve_ap_mode
require_commands iw ip flock awk
ap_open_owner
[[ ! -e "${AP_OWNER_FILE}" && ! -L "${AP_OWNER_FILE}" && ! -e "${AP_OWNER_FILE}.next" && ! -L "${AP_OWNER_FILE}.next" ]] || die "AP owner receipt requires recovery before another start"
ap_interface_identity "${STA_IFACE}" || die "Cannot identify the configured station radio"
sta_phy="${AP_NATIVE_PHY}"
sta_wdev="${AP_NATIVE_WDEV}"
sta_mac="${AP_NATIVE_MAC}"

# Failure cleanup uses only the accepted native owner. Unknown births remain fenced for recovery.
cleanup_failed_start() {
  local result=$?
  trap - EXIT
  if [[ ${result} -ne 0 && -e "${AP_OWNER_FILE}" ]]; then
    ap_release_owner || warn "AP cleanup failed; its owner receipt remains for recovery"
  fi
  exit "${result}"
}
trap cleanup_failed_start EXIT

case "${AP_MODE}" in
  concurrent)
    [[ "${AP_NATIVE_TYPE}" == managed ]] || die "Concurrent AP requires a managed station interface"
    if iw dev "${AP_IFACE}" info >/dev/null 2>&1; then
      die "Concurrent AP name already exists; refusing to claim or delete it"
    fi
    AP_OWN_PHY="${sta_phy}"; AP_OWN_INDEX=0; AP_OWN_WDEV=pending
    ap_create_owner pending
    iw dev "${STA_IFACE}" interface add "${AP_IFACE}" type __ap || die "Virtual AP create failed; no exclusive fallback is allowed"
    ap_interface_identity "${AP_IFACE}" || die "Virtual AP create identity is unknown"
    [[ "${AP_NATIVE_PHY}" == "${sta_phy}" && "${AP_NATIVE_WDEV}" != "${sta_wdev}" && ( "${AP_NATIVE_TYPE}" == AP || "${AP_NATIVE_TYPE}" == __ap ) ]] || die "Virtual AP create identity does not match its requested radio"
    AP_OWN_INDEX="${AP_NATIVE_INDEX}"; AP_OWN_WDEV="${AP_NATIVE_WDEV}"
    ap_record_owned || die "Cannot record the accepted virtual AP identity"
    release_iface_from_nm "${AP_IFACE}"
    # Keep the derived address local and unicast; never change the station's native MAC.
    first="${sta_mac%%:*}"; last="${sta_mac##*:}"; middle="${sta_mac#*:}"; middle="${middle%:*}"
    printf -v derived_mac '%02x:%s:%02x' "$(( (16#${first} | 2) & 254 ))" "${middle}" "$((16#${last} ^ 1))"
    ip link set dev "${AP_IFACE}" address "${derived_mac}"
    ip link set dev "${AP_IFACE}" up || die "Concurrent AP activation failed; station mode is preserved"
    ip addr flush dev "${AP_IFACE}"
    ip addr add "${AP_IP}/${AP_PREFIX}" dev "${AP_IFACE}" ;;
  dedicated_card|exclusive)
    ap_interface_identity "${AP_IFACE}" || die "Cannot identify the configured physical AP card"
    [[ "${AP_NATIVE_TYPE}" == managed ]] || die "Unowned physical AP or unsupported role requires explicit recovery before a new start"
    if [[ "${AP_MODE}" == dedicated_card ]]; then
      [[ "${AP_NATIVE_PHY}" != "${sta_phy}" && "${AP_NATIVE_WDEV}" != "${sta_wdev}" ]] || die "Dedicated AP requires an independent physical radio"
    fi
    AP_OWN_PHY="${AP_NATIVE_PHY}"; AP_OWN_INDEX="${AP_NATIVE_INDEX}"; AP_OWN_WDEV="${AP_NATIVE_WDEV}"
    ap_create_owner owned
    setup_ap_interface_physical "${AP_IFACE}" "${AP_IP}" "${AP_PREFIX}" "${AP_OWN_WDEV}" || die "Physical AP preparation failed" ;;
esac

setup_nat_rules "${AP_IFACE}" "${UPLINK_IFACE:-}"
trap - EXIT
log "${AP_MODE} AP interface ${AP_IFACE} is up at ${AP_IP}/${AP_PREFIX}"
