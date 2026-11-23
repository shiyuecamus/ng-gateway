#!/usr/bin/env bash
set -euo pipefail

# ap-auto-provision.sh
#
# Boot-time AP auto-provision for EXCLUSIVE-mode hardware.
#
# Decision rule:
#   WiFi module exists  +  no active WiFi connection  →  start AP hotspot
#   Otherwise                                         →  do nothing
#
# Called by ng-gateway-ap-auto.service (oneshot, After=NetworkManager.service).
# By the time this script runs, NetworkManager has already had a chance to
# auto-connect to any previously-known Wi-Fi network.
#
# Environment variables (from /etc/ng-gateway/ap-env via systemd EnvironmentFile):
#   AP_IFACE, STA_IFACE, AP_EXCLUSIVE, AP_IP, AP_PREFIX, etc.

LOG_TAG="[ap-auto]"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "${SCRIPT_DIR}/_common.sh" ]]; then
  source "${SCRIPT_DIR}/_common.sh"
else
  source "${SCRIPT_DIR}/../shared/_common.sh"
fi

NM_AUTOCONNECT_TIMEOUT_SEC="${NM_AUTOCONNECT_TIMEOUT_SEC:-20}"
NM_AUTOCONNECT_POLL_SEC="${NM_AUTOCONNECT_POLL_SEC:-1}"

resolve_sta_iface() {
  local iface="${STA_IFACE:-}"

  if [[ -n "${iface}" ]] && is_wireless_iface "${iface}"; then
    printf "%s\n" "${iface}"
    return 0
  fi

  [[ -n "${iface}" ]] && warn "Configured STA_IFACE=${iface} is not present — probing runtime interface"
  find_managed_wifi_iface
}

wait_for_wifi_connection() {
  local iface="$1"
  local timeout_sec="$2"
  local poll_sec="$3"
  local attempts=1
  local attempt=1
  local state=""
  local last_state="__unset__"

  command -v nmcli >/dev/null 2>&1 || return 1
  (( poll_sec > 0 )) || poll_sec=1
  attempts=$(( (timeout_sec + poll_sec - 1) / poll_sec ))
  (( attempts > 0 )) || attempts=1

  for ((attempt = 1; attempt <= attempts; attempt++)); do
    state=$(nm_device_state "${iface}" 2>/dev/null || true)

    if [[ -z "${state}" ]]; then
      if [[ "${last_state}" != "__missing__" ]]; then
        log "NetworkManager does not yet report a state for ${iface}"
        last_state="__missing__"
      fi
    else
      if [[ "${state}" != "${last_state}" ]]; then
        log "NetworkManager state for ${iface}: ${state} (attempt ${attempt}/${attempts})"
        last_state="${state}"
      fi
      if nm_state_is_connected "${state}"; then
        return 0
      fi
    fi

    (( attempt < attempts )) && sleep "${poll_sec}"
  done

  return 1
}

# ─── Gate: only run in exclusive mode ───

resolve_ap_mode
if [ "${AP_MODE}" != "exclusive" ]; then
  log "Not in exclusive mode — skipping (concurrent mode uses ap-setup.service)"
  exit 0
fi

# ─── Check: WiFi module exists? ───

if ! command -v iw >/dev/null 2>&1; then
  log "iw not found — cannot detect WiFi module, skipping"
  exit 0
fi

wifi_iface=$(resolve_sta_iface || true)
if [ -z "$wifi_iface" ]; then
  log "No WiFi module detected — skipping"
  exit 0
fi
log "Using station interface: ${wifi_iface}"

[[ "${AP_IFACE}" == "${wifi_iface}" ]] || die "AP environment does not match the runtime station interface"

# Only a previous accepted owner may restore an AP interface before NM autoconnect.
iface_type=$(wifi_iface_type "$wifi_iface")
if [[ "${iface_type}" == __ap || "${iface_type}" == AP ]]; then
  "${SCRIPT_DIR}/ap-teardown.sh" || die "Previous AP ownership requires recovery"
fi

# ─── Check: WiFi already connected via NM? ───

if wait_for_wifi_connection "${wifi_iface}" "${NM_AUTOCONNECT_TIMEOUT_SEC}" "${NM_AUTOCONNECT_POLL_SEC}"; then
  log "WiFi management channel is available on ${wifi_iface} — not starting AP"
  exit 0
fi

# ─── No management channel — start AP ───

log "No active WiFi management channel on ${wifi_iface} — starting AP hotspot"

# The setup service owns interface preparation and its recovery receipt in every entry path.
systemctl start ng-gateway-ap-setup.service || die "AP interface setup failed"
if ! systemctl start ng-gateway-hostapd.service; then
  systemctl stop ng-gateway-ap-setup.service || warn "AP interface restoration requires recovery"
  die "hostapd failed to start"
fi
if ! systemctl start ng-gateway-dnsmasq.service; then
  systemctl stop ng-gateway-hostapd.service || warn "hostapd stop failed"
  systemctl stop ng-gateway-ap-setup.service || warn "AP interface restoration requires recovery"
  die "dnsmasq failed to start"
fi
log "AP hotspot started on ${AP_IFACE} at ${AP_IP}/${AP_PREFIX}"
