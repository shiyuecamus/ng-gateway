#!/usr/bin/env bash
set -euo pipefail

# Restore the recorded running generation, rather than guessing ownership from a new ap-env.
# Unknown identities and failed restoration retain the receipt for explicit recovery.
LOG_TAG="[ap-teardown]"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "${SCRIPT_DIR}/_common.sh" ]]; then
  source "${SCRIPT_DIR}/_common.sh"
else
  source "${SCRIPT_DIR}/../shared/_common.sh"
fi

require_commands iw ip flock awk
ap_open_owner
if [[ ! -e "${AP_OWNER_FILE}" && ! -L "${AP_OWNER_FILE}" ]]; then
  resolve_ap_mode
  if ap_interface_identity "${AP_IFACE}" && [[ "${AP_NATIVE_TYPE}" == AP || "${AP_NATIVE_TYPE}" == __ap ]]; then
    die "An unowned AP interface exists; recovery requires an explicit native identity"
  fi
  log "No recorded AP interface owner to release"
  exit 0
fi
ap_load_owner || die "Unknown AP owner receipt; recovery fence is retained"
remove_nat_rules "${AP_IFACE}" "${UPLINK_IFACE:-}"
ap_release_owner || die "AP interface restoration failed; recovery fence is retained"
log "Recorded AP interface ${AP_IFACE} released"
