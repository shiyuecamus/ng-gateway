#!/usr/bin/env bash
set -euo pipefail
umask 077

# One validated retained/generated AP plan owns configuration, NM policy and boot dispatch.
# Bootstrap discovery is read-only. The gateway's supervised native probe owns active detection.
# FORCE_REGENERATE=1 replaces a complete stopped configuration generation.
# DEFER_SERVICE_ACTIVATION=1 enables the selected boot policy without starting services.
LOG_TAG="[init-network]"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "${SCRIPT_DIR}/_common.sh" ]]; then
  source "${SCRIPT_DIR}/_common.sh"
else
  source "${SCRIPT_DIR}/../shared/_common.sh"
fi
CONFIG_DIR="/var/lib/ng-gateway/ap"
OPT_DIR="/opt/ng-gateway"
SYSTEMD_DIR="$(systemd_unit_dir)"

# Fixed format/work capacities bound this one cold-start process, independent of runtime RSS.
readonly AP_BOOT_MAX_FILE_BYTES=65536
readonly AP_BOOT_MAX_PHY_BYTES=1048576
readonly AP_BOOT_MAX_INTERFACES=64
DEFAULT_AP_SSID_TEMPLATE="NG-Gateway-{MAC4}"
DEFAULT_AP_COUNTRY_CODE="CN"
DEFAULT_AP_IP="10.47.0.1"
DEFAULT_AP_PREFIX=24
DEFAULT_AP_DHCP_START="10.47.0.10"
DEFAULT_AP_DHCP_END="10.47.0.200"
DEFAULT_AP_DHCP_LEASE="12h"
AP_FILES=(ap-env hostapd.conf dnsmasq-ap.conf)
AP_UNITS=(ng-gateway-ap-setup.service ng-gateway-hostapd.service ng-gateway-dnsmasq.service)

# The bound applies before a complete file can enter shell memory. NUL/truncation is refused.
boot_file_text() {
  [[ -f "$1" ]] || return 1
  head -c "$((AP_BOOT_MAX_FILE_BYTES + 1))" "$1" | LC_ALL=C awk -v limit="${AP_BOOT_MAX_FILE_BYTES}" '
    { bytes+=length($0)+1; if(bytes>limit || index($0,sprintf("%c",0))) bad=1; lines[NR]=$0 }
    END {if(bad) exit 1; for(i=1;i<=NR;i++) print lines[i]}'
}

# Parse data assignments only; a retained environment is never sourced or evaluated as shell code.
boot_load_identity() {
  local assignments key value
  assignments=$(boot_file_text "$1" | awk '
    function trim(s) {sub(/^[ \t]+/,"",s);sub(/[ \t\r]+$/,"",s);return s}
    {t=trim($0);if(t=="" || substr(t,1,1)=="#") next
     eq=index(t,"=");if(!eq) {bad=1;next};key=trim(substr(t,1,eq-1));v=trim(substr(t,eq+1))
     q=substr(v,1,1);if(q=="\"" || q==sprintf("%c",39)) {
       if(length(v)<2 || substr(v,length(v),1)!=q) {bad=1;next};v=substr(v,2,length(v)-2)
     }
     if(key=="AP_MODE" || key=="AP_EXCLUSIVE" || key=="AP_IFACE" || key=="STA_IFACE") {
       if(seen[key]++) bad=1;values[key]=v
     }}
    END {if(bad || !seen["AP_IFACE"] || !seen["STA_IFACE"] || (!seen["AP_MODE"] && !seen["AP_EXCLUSIVE"])) exit 1
      split("AP_MODE AP_EXCLUSIVE AP_IFACE STA_IFACE",keys," ");for(i=1;i<=4;i++) if(seen[keys[i]]) print keys[i] "\t" values[keys[i]]}') || return 1
  while IFS=$'\t' read -r key value; do
    case "${key}" in
      AP_MODE) AP_MODE="${value}" ;;
      AP_EXCLUSIVE) AP_EXCLUSIVE="${value}" ;;
      AP_IFACE) AP_IFACE="${value}" ;;
      STA_IFACE) STA_IFACE="${value}" ;;
      *) return 1 ;;
    esac
  done <<< "${assignments}"
  resolve_ap_mode
}

# Every retained daemon file must describe the same selected interface generation.
boot_file_interface() {
  boot_file_text "$1" | awk '
    /^[ \t]*#/ {next}
    {eq=index($0,"=");if(!eq) next;key=substr($0,1,eq-1);gsub(/^[ \t]+|[ \t]+$/,"",key)
     if(key=="interface") {value=substr($0,eq+1);gsub(/^[ \t]+|[ \t\r]+$/,"",value);count++}}
    END {if(count!=1) exit 1;print value}'
}

# A native phy name is read-only and bounded before it becomes a command argument.
get_phy_name() {
  local name
  name=$(head -c 64 "/sys/class/net/$1/phy80211/name") || return 1
  [[ "${name}" =~ ^phy[0-9]+$ && ${#name} -le 16 ]] || return 1
  printf '%s\n' "${name}"
}

# One query has a fixed output capacity and supervised wait; never create a probe interface here.
boot_read_phy() {
  local LC_ALL=C
  BOOT_PHY_INFO=$(timeout --signal=TERM --kill-after=1s 5s iw phy "$1" info | head -c "$((AP_BOOT_MAX_PHY_BYTES + 1))") || return 1
  [[ ${#BOOT_PHY_INFO} -le ${AP_BOOT_MAX_PHY_BYTES} && -n "${BOOT_PHY_INFO}" ]]
}

# Exact advertised roles exclude AP/VLAN and unrelated HE/frame-type mentions.
phy_supports_mode() {
  printf '%s\n' "$1" | awk -v wanted="$2" '
    {t=$0;sub(/^[ \t]+/,"",t);sub(/[ \t]+$/,"",t)
     if(t=="Supported interface modes:") {section=1;next}
     if(section) {if(t !~ /^\* /) exit;sub(/^\* /,"",t);if(t==wanted) found=1}}
    END {exit !found}'
}

# STA and AP must fit one complete alternative, every shared role limit and the total limit.
phy_supports_sta_ap() {
  printf '%s\n' "$1" | awk '
    function feasible(text,rest,group,cap,types,n,i,sta,ap,hassta,hasap,total) {
      if(!match(text,/total[ \t]*<=[ \t]*[0-9]+/)) return 0
      total=substr(text,RSTART,RLENGTH);sub(/^.*<=[ \t]*/,"",total);if(total+0<2) return 0
      rest=text;hassta=0;hasap=0
      while(match(rest,/#\{[^}]*\}[ \t]*<=[ \t]*[0-9]+/)) {
        group=substr(rest,RSTART,RLENGTH);rest=substr(rest,RSTART+RLENGTH)
        cap=group;sub(/^.*<=[ \t]*/,"",cap)
        types=group;sub(/^#\{/,"",types);sub(/\}.*$/,"",types);n=split(types,tokens,",");sta=0;ap=0
        for(i=1;i<=n;i++) {gsub(/^[ \t]+|[ \t]+$/,"",tokens[i]);if(tokens[i]=="managed") sta=1;if(tokens[i]=="AP") ap=1}
        if(cap+0<sta+ap) return 0
        hassta=hassta||sta;hasap=hasap||ap
      }
      return hassta && hasap
    }
    {t=$0;sub(/^[ \t]+/,"",t)
     if(t=="valid interface combinations:") {section=1;next}
     if(!section) next
     if(t ~ /^\* #\{/) {if(feasible(alternative)) found=1;alternative=t;next}
     if(t ~ /^(#\{|total|#channels)/) {alternative=alternative " " t;next}
     if(t=="") next
     if(feasible(alternative)) found=1;alternative="";section=0}
    END {if(feasible(alternative)) found=1;exit !found}'
}

# Only bounded names from actual native enumeration can be dedicated-card candidates.
boot_interfaces() {
  timeout --signal=TERM --kill-after=1s 5s iw dev | head -c "$((AP_BOOT_MAX_PHY_BYTES + 1))" | awk -v maximum="${AP_BOOT_MAX_INTERFACES}" -v limit="${AP_BOOT_MAX_PHY_BYTES}" '
    {bytes+=length($0)+1;if(bytes>limit) bad=1}
    $1=="Interface" {if(++count>maximum) bad=1;names[count]=$2}
    END {if(bad) exit 1;for(i=1;i<=count;i++) print names[i]}' | LC_ALL=C sort
}

# New defaults follow the configured station: advertised concurrent, independent card, exclusive.
boot_choose_identity() {
  STA_IFACE=$(find_managed_wifi_iface) || return 1
  BOOT_STA_PHY=$(get_phy_name "${STA_IFACE}") || die "Cannot identify station phy"
  boot_read_phy "${BOOT_STA_PHY}" || die "Cannot read station capabilities"
  local station_info="${BOOT_PHY_INFO}" names candidate candidate_phy
  phy_supports_mode "${station_info}" managed || die "Station role is not supported"
  if phy_supports_mode "${station_info}" AP && phy_supports_sta_ap "${station_info}"; then
    AP_MODE=concurrent;AP_IFACE="${STA_IFACE}_ap";AP_EXCLUSIVE=false;BOOT_AP_PHY="${BOOT_STA_PHY}"
    BOOT_PHY_INFO="${station_info}";resolve_ap_mode;return 0
  fi
  names=$(boot_interfaces) || die "Wireless interface enumeration exceeded its capacity"
  while IFS= read -r candidate; do
    [[ -n "${candidate}" && "${candidate}" != "${STA_IFACE}" ]] || continue
    candidate_phy=$(get_phy_name "${candidate}") || continue
    [[ "${candidate_phy}" != "${BOOT_STA_PHY}" ]] || continue
    [[ "$(wifi_iface_type "${candidate}")" == managed ]] || continue
    boot_read_phy "${candidate_phy}" || die "Cannot read candidate AP phy"
    if phy_supports_mode "${BOOT_PHY_INFO}" AP; then
      AP_MODE=dedicated_card;AP_IFACE="${candidate}";AP_EXCLUSIVE=false;BOOT_AP_PHY="${candidate_phy}"
      resolve_ap_mode;return 0
    fi
  done <<< "${names}"
  if phy_supports_mode "${station_info}" AP; then
    AP_MODE=exclusive;AP_IFACE="${STA_IFACE}";AP_EXCLUSIVE=true;BOOT_AP_PHY="${BOOT_STA_PHY}"
    BOOT_PHY_INFO="${station_info}";resolve_ap_mode;return 0
  fi
  return 1
}

# Retained configuration selects the AP radio; a new hardware guess cannot rewrite its mode.
boot_validate_identity() {
  BOOT_STA_PHY=$(get_phy_name "${STA_IFACE}") || die "Configured station interface is unavailable"
  boot_read_phy "${BOOT_STA_PHY}" || die "Cannot read configured station phy"
  phy_supports_mode "${BOOT_PHY_INFO}" managed || die "Configured station role is unavailable"
  if [[ "${AP_MODE}" == dedicated_card ]]; then
    BOOT_AP_PHY=$(get_phy_name "${AP_IFACE}") || die "Configured AP card is unavailable"
    [[ "${BOOT_AP_PHY}" != "${BOOT_STA_PHY}" ]] || die "Dedicated AP requires a different physical radio"
    boot_read_phy "${BOOT_AP_PHY}" || die "Cannot read configured AP phy"
  else
    BOOT_AP_PHY="${BOOT_STA_PHY}"
    if [[ "${AP_MODE}" == concurrent && -e "/sys/class/net/${AP_IFACE}" ]]; then
      [[ "$(get_phy_name "${AP_IFACE}")" == "${BOOT_STA_PHY}" ]] || die "Concurrent AP target belongs to a different radio"
    fi
  fi
  phy_supports_mode "${BOOT_PHY_INFO}" AP || die "Configured AP role is unavailable"
}

# A current runtime owner can be retained, but never regenerated or silently changed by bootstrap.
boot_check_running_owner() {
  BOOT_RUNNING=false
  local owner="/run/ng-gateway-ap/interface-owner" unit
  if [[ -e "${owner}" || -L "${owner}" ]]; then
    [[ "${FORCE_REGENERATE:-0}" != 1 ]] || die "Stop the owned AP before regenerating its configuration"
    (
      local mode="${AP_MODE}" ap="${AP_IFACE}" sta="${STA_IFACE}"
      AP_OWNER_FILE="${owner}";ap_load_owner || exit 1
      [[ "${AP_MODE}" == "${mode}" && "${AP_IFACE}" == "${ap}" && "${STA_IFACE}" == "${sta}" ]] || exit 1
      ap_interface_identity "${AP_IFACE}" || exit 1
      [[ "${AP_NATIVE_TYPE}" == AP || "${AP_NATIVE_TYPE}" == __ap ]] || exit 1
      [[ "${AP_NATIVE_PHY}" == "${AP_OWN_PHY}" && "${AP_NATIVE_INDEX}" == "${AP_OWN_INDEX}" && "${AP_NATIVE_WDEV}" == "${AP_OWN_WDEV}" ]]
    ) || die "Existing AP ownership requires recovery before bootstrap"
    for unit in "${AP_UNITS[@]}"; do
      systemctl is-active --quiet "${unit}" || die "Recorded AP services require recovery before bootstrap"
    done
    BOOT_RUNNING=true
  else
    for unit in "${AP_UNITS[@]}"; do
      if systemctl is-active --quiet "${unit}"; then die "Active AP service has no accepted interface owner"; fi
    done
  fi
}

# Only non-DFS advertised 2.4/5-GHz channels participate in the original default preference.
resolve_channel_and_band() {
  RESOLVED_CHANNEL=$(printf '%s\n' "${BOOT_PHY_INFO}" | awk '
    {t=tolower($0);if(t ~ /disabled|no[- ]ir|radar|passive/) next
     if($1!="*" || $3!="MHz" || !match($0,/\[[0-9]+\]/)) next
     ch=substr($0,RSTART+1,RLENGTH-2)+0;freq=$2+0;rank=0
     if(freq>=5000 && freq<5900) {if(ch>=149 && ch<=165) rank=4;else if(ch>=36 && ch<=48) rank=3}
     else if(freq>=2400 && freq<2500 && ch>=1 && ch<=14) rank=(ch==6 ? 2 : 1)
     if(rank>best || (rank==best && rank>0 && ch<channel)) {best=rank;channel=ch}}
    END {print best>0 ? channel : 6}')
  if [[ "${RESOLVED_CHANNEL}" -ge 32 ]]; then
    RESOLVED_HW_MODE=a;RESOLVED_BAND_CAPS=$'ieee80211n=1\nieee80211ac=1\nwmm_enabled=1'
  else
    RESOLVED_HW_MODE=g;RESOLVED_BAND_CAPS=$'ieee80211n=1\nwmm_enabled=0'
  fi
}

# Staging and original inodes stay private; a failed/crashed publication leaves an explicit fence.
boot_file_id() { stat -c '%d:%i' -- "$1"; }
boot_stage_cleanup() {
  local name
  for name in "${AP_FILES[@]}"; do
    [[ ! -e "${BOOT_STAGE}/${name}" && ! -L "${BOOT_STAGE}/${name}" ]] || rm -- "${BOOT_STAGE}/${name}" || return 1
  done
  rmdir -- "${BOOT_STAGE}"
}
boot_restore_files() {
  local i name target id failed=0
  for i in 2 1 0; do
    name="${AP_FILES[$i]}";target="${CONFIG_DIR}/${name}"
    if [[ -e "${target}" || -L "${target}" ]]; then
      id=$(boot_file_id "${target}") || { failed=1;continue; }
      if [[ "${id}" == "${BOOT_NEW_IDS[$i]}" ]]; then
        rm -- "${target}" || { failed=1;continue; }
      elif [[ "${id}" == "${BOOT_OLD_IDS[$i]}" && ! -e "${BOOT_STAGE}/old-${name}" && ! -L "${BOOT_STAGE}/old-${name}" ]]; then
        continue
      else
        failed=1;continue
      fi
    fi
    if [[ "${BOOT_OLD_IDS[$i]}" != absent ]]; then
      id=$(boot_file_id "${BOOT_STAGE}/old-${name}") || { failed=1;continue; }
      [[ "${id}" == "${BOOT_OLD_IDS[$i]}" ]] || { failed=1;continue; }
      mv --no-clobber -T -- "${BOOT_STAGE}/old-${name}" "${target}" || { failed=1;continue; }
      [[ "$(boot_file_id "${target}")" == "${BOOT_OLD_IDS[$i]}" ]] || failed=1
    fi
  done
  [[ ${failed} -eq 0 ]] || return 1
  sync -f "${CONFIG_DIR}"
}
boot_publish_exit() {
  local result=$?
  trap - EXIT
  if [[ ${result} -ne 0 && "${BOOT_DECIDED}" == false && -n "${BOOT_INTENT_ID}" ]]; then
    if boot_restore_files && [[ "$(boot_file_id "${CONFIG_DIR}/.ap-config.intent")" == "${BOOT_INTENT_ID}" ]] && boot_stage_cleanup; then
      rm -- "${CONFIG_DIR}/.ap-config.intent" || warn "Restored bootstrap intent could not be retired"
      sync -f "${CONFIG_DIR}" || warn "Restored bootstrap directory could not be synced"
    else
      warn "AP bootstrap recovery is incomplete; intent/preimages are retained"
    fi
  elif [[ "${BOOT_INTENT_CREATED}" == false ]]; then
    boot_stage_cleanup || warn "Private AP candidates require cleanup"
  fi
  exit "${result}"
}

# Complete all candidate bytes before the first target move; exact original absence is distinct.
boot_publish_files() {
  [[ ! -L "${CONFIG_DIR}" ]] || die "AP state directory is a symbolic link"
  install -d -m 0700 "${CONFIG_DIR}"
  BOOT_STAGE=$(mktemp -d "${CONFIG_DIR}/.ap-bootstrap.XXXXXXXX")
  BOOT_INTENT_ID="";BOOT_DECIDED=false;BOOT_INTENT_CREATED=false
  BOOT_NEW_IDS=(absent absent absent);BOOT_OLD_IDS=(absent absent absent)
  trap boot_publish_exit EXIT
  local mac suffix password i name target
  mac=$(head -c 18 "/sys/class/net/${STA_IFACE}/address")
  [[ "${mac}" =~ ^([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}$ ]] || die "Cannot derive the bootstrap device identity"
  suffix="${mac//:/}";suffix="${suffix: -4}";suffix=$(printf '%s' "${suffix}" | tr '[:lower:]' '[:upper:]')
  local ssid="${DEFAULT_AP_SSID_TEMPLATE/\{MAC4\}/${suffix}}"
  password="$(od -An -N24 -tx1 /dev/urandom | tr -d '[:space:]')"
  [[ "$password" =~ ^[0-9a-f]{48}$ ]] || die "Cannot generate the device AP credential"
  resolve_channel_and_band
  cat > "${BOOT_STAGE}/ap-env" <<APENV
# Auto-generated by init-network.sh; one explicit AP generation.
AP_IFACE="${AP_IFACE}"
STA_IFACE="${STA_IFACE}"
UPLINK_IFACE="${BOOT_UPLINK}"
AP_MODE="${AP_MODE}"
AP_EXCLUSIVE="${AP_EXCLUSIVE}"
AP_IP="${DEFAULT_AP_IP}"
AP_PREFIX="${DEFAULT_AP_PREFIX}"
AP_DHCP_START="${DEFAULT_AP_DHCP_START}"
AP_DHCP_END="${DEFAULT_AP_DHCP_END}"
APENV
  cat > "${BOOT_STAGE}/hostapd.conf" <<HOSTAPD
# Auto-generated by init-network.sh.
interface=${AP_IFACE}
driver=nl80211
ssid=${ssid}
country_code=${DEFAULT_AP_COUNTRY_CODE}
ieee80211d=1
hw_mode=${RESOLVED_HW_MODE}
channel=${RESOLVED_CHANNEL}
${RESOLVED_BAND_CAPS}
macaddr_acl=0
auth_algs=1
ignore_broadcast_ssid=0
wpa=2
wpa_passphrase=${password}
wpa_key_mgmt=WPA-PSK
rsn_pairwise=CCMP
ap_isolate=1
ctrl_interface=/var/run/hostapd
ctrl_interface_group=0
HOSTAPD
  cat > "${BOOT_STAGE}/dnsmasq-ap.conf" <<DNSMASQ
# Auto-generated by init-network.sh.
interface=${AP_IFACE}
bind-dynamic
listen-address=${DEFAULT_AP_IP}
dhcp-range=${DEFAULT_AP_DHCP_START},${DEFAULT_AP_DHCP_END},${DEFAULT_AP_DHCP_LEASE}
dhcp-option=6,${DEFAULT_AP_IP}
no-resolv
server=8.8.8.8
server=1.1.1.1
DNSMASQ
  for i in 0 1 2; do
    name="${AP_FILES[$i]}";target="${CONFIG_DIR}/${name}"
    BOOT_NEW_IDS[$i]=$(boot_file_id "${BOOT_STAGE}/${name}")
    sync -f "${BOOT_STAGE}/${name}"
    if [[ -e "${target}" || -L "${target}" ]]; then
      [[ -f "${target}" || -L "${target}" ]] || die "Unsupported AP configuration file type"
      BOOT_OLD_IDS[$i]=$(boot_file_id "${target}")
    fi
  done
  (set -o noclobber;printf 'NGAPBT01\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n' "${BOOT_STAGE}" "${BOOT_OLD_IDS[0]}" "${BOOT_OLD_IDS[1]}" "${BOOT_OLD_IDS[2]}" "${BOOT_NEW_IDS[0]}" "${BOOT_NEW_IDS[1]}" "${BOOT_NEW_IDS[2]}" > "${CONFIG_DIR}/.ap-config.intent") || die "An AP configuration intent already requires recovery"
  BOOT_INTENT_CREATED=true
  BOOT_INTENT_ID=$(boot_file_id "${CONFIG_DIR}/.ap-config.intent")
  sync -f "${CONFIG_DIR}/.ap-config.intent"
  for i in 0 1 2; do
    name="${AP_FILES[$i]}";target="${CONFIG_DIR}/${name}"
    [[ "$(boot_file_id "${CONFIG_DIR}/.ap-config.intent")" == "${BOOT_INTENT_ID}" ]] || die "Bootstrap configuration intent was replaced"
    if [[ "${BOOT_OLD_IDS[$i]}" != absent ]]; then
      [[ "$(boot_file_id "${target}")" == "${BOOT_OLD_IDS[$i]}" ]] || die "An AP original was replaced before preservation"
      mv -T -- "${target}" "${BOOT_STAGE}/old-${name}"
    fi
    [[ ! -e "${target}" && ! -L "${target}" ]] || die "An unowned AP target appeared"
    mv --no-clobber -T -- "${BOOT_STAGE}/${name}" "${target}"
    [[ "$(boot_file_id "${target}")" == "${BOOT_NEW_IDS[$i]}" ]] || die "AP candidate publication did not acquire its intended target"
  done
  sync -f "${CONFIG_DIR}"
  BOOT_DECIDED=true
  printf 'committed\n' >> "${CONFIG_DIR}/.ap-config.intent"
  sync -f "${CONFIG_DIR}/.ap-config.intent"
  for i in 0 1 2; do
    name="${AP_FILES[$i]}"
    if [[ "${BOOT_OLD_IDS[$i]}" != absent ]]; then
      [[ "$(boot_file_id "${BOOT_STAGE}/old-${name}")" == "${BOOT_OLD_IDS[$i]}" ]] || die "A preserved AP original changed during retirement"
      rm -- "${BOOT_STAGE}/old-${name}"
    fi
  done
  boot_stage_cleanup
  [[ "$(boot_file_id "${CONFIG_DIR}/.ap-config.intent")" == "${BOOT_INTENT_ID}" ]] || die "Bootstrap intent retirement is not owned"
  rm -- "${CONFIG_DIR}/.ap-config.intent"
  sync -f "${CONFIG_DIR}"
  trap - EXIT
}

# Only services accepted by this invocation participate in failure rollback.
boot_start_services() {
  [[ "${BOOT_RUNNING}" == false && "${DEFER_SERVICE_ACTIVATION:-0}" != 1 ]] || return 0
  if [[ "${AP_MODE}" == exclusive ]]; then
    systemctl restart ng-gateway-ap-auto.service
    return
  fi
  local accepted=() unit index failed=0
  for unit in "${AP_UNITS[@]}"; do
    if systemctl start "${unit}"; then
      accepted+=("${unit}")
    else
      for ((index=${#accepted[@]}-1;index>=0;index--)); do
        systemctl stop "${accepted[$index]}" || failed=1
      done
      [[ ${failed} -eq 0 ]] || warn "Accepted AP services did not all confirm rollback"
      die "AP service start failed; subsequent start work was refused"
    fi
  done
}

main() {
  require_root
  log "Starting network initialization"
  [[ ! -e "${CONFIG_DIR}/.ap-config.intent" && ! -L "${CONFIG_DIR}/.ap-config.intent" ]] || die "Pending AP configuration requires recovery"
  if ! command -v iw >/dev/null 2>&1; then
    local pkg_manager
    pkg_manager=$(detect_package_manager) || { log "No wireless tooling/package manager; AP remains unavailable";return 0; }
    install_packages "${pkg_manager}" iw || die "Cannot install required wireless tooling"
  fi
  require_commands awk head timeout
  local AP_MODE AP_EXCLUSIVE AP_IFACE STA_IFACE BOOT_AP_PHY BOOT_STA_PHY BOOT_PHY_INFO BOOT_UPLINK BOOT_RUNNING
  unset AP_MODE AP_EXCLUSIVE AP_IFACE STA_IFACE
  local retained=false name unit
  if [[ -e "${CONFIG_DIR}/ap-env" || -L "${CONFIG_DIR}/ap-env" ]] && [[ "${FORCE_REGENERATE:-0}" != 1 ]]; then
    boot_load_identity "${CONFIG_DIR}/ap-env" || die "Retained AP environment is invalid or exceeds its input bound"
    for name in hostapd.conf dnsmasq-ap.conf; do
      [[ "$(boot_file_interface "${CONFIG_DIR}/${name}")" == "${AP_IFACE}" ]] || die "Retained AP configuration is incomplete or describes different interfaces"
    done
    boot_validate_identity;retained=true
  else
    if [[ "${FORCE_REGENERATE:-0}" != 1 ]]; then
      for name in hostapd.conf dnsmasq-ap.conf; do
        [[ ! -e "${CONFIG_DIR}/${name}" && ! -L "${CONFIG_DIR}/${name}" ]] || die "Incomplete retained AP configuration requires recovery"
      done
    fi
    if ! boot_choose_identity; then
      log "No usable wireless AP hardware; wired gateway initialization is unchanged"
      return 0
    fi
  fi
  require_commands stat sync mktemp mv systemctl od tr install
  boot_check_running_owner
  BOOT_UPLINK=$(find_uplink_iface) || die "Cannot read the bootstrap uplink decision"
  [[ -n "${BOOT_UPLINK}" ]] || BOOT_UPLINK="${STA_IFACE}"
  [[ "${retained}" == true ]] || boot_publish_files
  configure_nm_ap_unmanaged "${AP_IFACE}" "${AP_MODE}"

  local missing=() pkg_manager
  command -v hostapd >/dev/null 2>&1 || missing+=(hostapd)
  command -v dnsmasq >/dev/null 2>&1 || {
    if command -v apt-get >/dev/null 2>&1; then missing+=(dnsmasq-base);else missing+=(dnsmasq);fi
  }
  command -v iptables >/dev/null 2>&1 || missing+=(iptables)
  if [[ ${#missing[@]} -gt 0 ]]; then
    pkg_manager=$(detect_package_manager) || die "AP packages are unavailable"
    install_packages "${pkg_manager}" "${missing[@]}" || die "AP package installation failed"
  fi
  sanitize_conflicting_services
  for unit in "${AP_UNITS[@]}" ng-gateway-ap-auto.service; do
    [[ -f "${OPT_DIR}/systemd/${unit}" ]] || die "Required AP unit is missing"
    cp -f "${OPT_DIR}/systemd/${unit}" "${SYSTEMD_DIR}/${unit}"
  done
  systemctl daemon-reload
  if [[ "${AP_MODE}" == exclusive ]]; then
    for unit in "${AP_UNITS[@]}"; do systemctl disable "${unit}";done
    systemctl enable ng-gateway-ap-auto.service
  else
    systemctl disable ng-gateway-ap-auto.service
    for unit in "${AP_UNITS[@]}"; do systemctl enable "${unit}";done
  fi
  boot_start_services
  log "AP bootstrap complete: mode=${AP_MODE}, interface=${AP_IFACE}, phy=${BOOT_AP_PHY}, retained=${retained}"
}
main "$@"
