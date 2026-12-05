#!/usr/bin/env bash
set -euo pipefail
umask 077

# postinstall.sh
#
# This script prepares runtime directories and default config/data for NG Gateway.
# It is used by both `.deb` and `.rpm` packages via nfpm.

runtime_dir="/var/lib/ng-gateway"
config_dir="/etc/ng-gateway"
active_config="${runtime_dir}/config/gateway.toml"
opt_dir="/opt/ng-gateway"
systemd_dir="/lib/systemd/system"

bash "${opt_dir}/scripts/verify-builtin.sh" --package-only

for kind in drivers plugins; do
  builtin="${runtime_dir}/${kind}/builtin"
  packaged="${opt_dir}/${kind}/builtin"
  previous="${builtin}.pre-package"
  if [[ -L "${builtin}" ]]; then
    if [[ ! "${builtin}" -ef "${packaged}" ]]; then
      echo "[postinstall] Unexpected builtin link: ${builtin}" >&2
      exit 1
    fi
  elif [[ -e "${builtin}" ]] && [[ ! -d "${builtin}" || -e "${previous}" || -L "${previous}" ]]; then
    echo "[postinstall] Cannot preserve previous builtin directory: ${builtin}" >&2
    exit 1
  fi
done

if [[ -d /usr/lib/systemd/system ]]; then
  systemd_dir="/usr/lib/systemd/system"
fi

mkdir -p "${runtime_dir}" "${config_dir}"
mkdir -p "${runtime_dir}/data" "${runtime_dir}/certs" "${runtime_dir}/pki/own" "${runtime_dir}/pki/private"
mkdir -p "${runtime_dir}/drivers/custom" "${runtime_dir}/plugins/custom"
chmod 0700 "${runtime_dir}/data" "${runtime_dir}/certs" "${runtime_dir}/pki" \
    "${runtime_dir}/pki/own" "${runtime_dir}/pki/private"

# Keep runtime-relative database paths while taking builtin bytes from the package.
for kind in drivers plugins; do
  builtin="${runtime_dir}/${kind}/builtin"
  if [[ -L "${builtin}" ]]; then
    continue
  fi
  if [[ -d "${builtin}" ]]; then
    mv -T --no-clobber -- "${builtin}" "${builtin}.pre-package"
  fi
  ln -sT -- "${opt_dir}/${kind}/builtin" "${builtin}"
done

if [[ ! "${runtime_dir}/drivers/builtin" -ef "${opt_dir}/drivers/builtin" ||
      ! "${runtime_dir}/plugins/builtin" -ef "${opt_dir}/plugins/builtin" ]]; then
  echo "[postinstall] Builtin directories do not refer to the installed package." >&2
  exit 1
fi

# Authorize first installation only when introducing the stock state and configuration.
# Loss of a previously installed database must never authorize another initialization.
if [[ ! -e "${active_config}" && ! -L "${active_config}" &&
      ! -e "${config_dir}/gateway.toml" && ! -L "${config_dir}/gateway.toml" &&
      ! -e "${config_dir}/env" && ! -e "${runtime_dir}/data/ng-gateway.db" &&
      ! -L "${runtime_dir}/data/ng-gateway.db" ]]; then
  install -m 0600 /dev/null "${runtime_dir}/.installation-pending"
fi
# The active file is written by the gateway inside its writable state directory.
bash "${opt_dir}/scripts/initialize-config.sh" "${runtime_dir}/config" \
  "${config_dir}/gateway.toml" "${opt_dir}/gateway.toml"

# Create an optional environment override file.
if [[ ! -f "${config_dir}/env" ]]; then
  {
    printf "%s\n" "# NG Gateway environment overrides (optional)"
    printf "%s\n" "# Example: NG__GENERAL__RUNTIME_DIR=/var/lib/ng-gateway"
    printf "%s\n" ""
  } > "${config_dir}/env"
fi

# A populated /run can be mounted into an offline root. Only a confirmed
# booted target may call the system manager or probe the host network.
systemd_mode=none
if command -v systemctl >/dev/null 2>&1; then
  systemd_mode=offline
  if [[ -d /run/systemd/system ]] && command -v systemd-detect-virt >/dev/null 2>&1; then
    detection=0
    systemd-detect-virt --quiet --chroot 2>/dev/null || detection=$?
    if [[ "$detection" -eq 1 ]]; then
      systemd_mode=live
    fi
  fi
fi

# Package installation is separate from factory disk and identity initialization.
if [[ ! -f "${runtime_dir}/.first-boot-done" ]]; then
  date -Iseconds > "${runtime_dir}/.first-boot-done"
fi
factory_unit=ng-gateway-first-boot.service
ap_unit=ng-gateway-ap-bootstrap.service
ap_pending="${runtime_dir}/.ap-bootstrap-pending"
init_script="${opt_dir}/scripts/init-network.sh"
if [[ "$systemd_mode" != none ]]; then
  install -m 0644 "${opt_dir}/systemd/ng-gateway-installation.service" "${systemd_dir}/ng-gateway-installation.service"
  cp -f "${opt_dir}/systemd/$ap_unit" "${systemd_dir}/$ap_unit"
  if [[ -f "${opt_dir}/systemd/$factory_unit" ]]; then
    cp -f "${opt_dir}/systemd/$factory_unit" "${systemd_dir}/$factory_unit"
    if [[ "$systemd_mode" == offline ]]; then
      systemctl --root=/ enable "$factory_unit"
    fi
  fi
fi

if [[ "$systemd_mode" == live ]]; then
  if ! systemctl daemon-reload; then
    echo "[postinstall] Gateway service activation failed." >&2
    exit 1
  fi
  if [[ -f "${opt_dir}/systemd/$factory_unit" ]]; then
    systemctl reenable "$factory_unit" 2>/dev/null || systemctl enable "$factory_unit" 2>/dev/null ||
      echo "[postinstall] WARN: Could not enable the factory first-boot unit." >&2
  fi
  if [[ -f "$init_script" ]]; then
    ap_command=(bash "$init_script")
    if [[ -f "$ap_pending" ]]; then
      ap_command=(systemctl start "$ap_unit")
    fi
    if ! "${ap_command[@]}"; then
      echo "[postinstall] WARN: Network initialization had issues. See: $init_script" >&2
    fi
  fi
  if ! systemctl enable ng-gateway.service || ! systemctl start ng-gateway.service; then
    echo "[postinstall] Gateway service activation failed." >&2
    exit 1
  fi
  activation="The systemd start request completed. Check /health/ready for runtime readiness."
else
  activation="Enable and start the service on the booted target."
  if [[ -f "$init_script" ]]; then
    touch -- "$ap_pending"
    echo "[postinstall] AP initialization deferred to the booted target."
  fi
  if [[ "$systemd_mode" == offline ]]; then
    if [[ -f "$ap_pending" ]] && ! systemctl --root=/ enable "$ap_unit"; then
      echo "[postinstall] Could not enable deferred AP initialization." >&2
      exit 1
    fi
    if ! systemctl --root=/ enable ng-gateway.service; then
      echo "[postinstall] Could not enable the Gateway service in the offline root." >&2
      exit 1
    fi
    activation="Gateway is enabled for boot."
  fi
fi

cat <<EOF

============================================================
NG Gateway package configuration complete
============================================================

Service activation:
  ${activation}

Runtime directory (WorkingDirectory):
  ${runtime_dir}

Edit configuration:
  ${active_config}

Optional environment overrides:
  ${config_dir}/env

Runtime sub-directories (default layout):
  - data:    ${runtime_dir}/data
  - drivers: ${runtime_dir}/drivers (builtin/custom)
  - plugins: ${runtime_dir}/plugins (builtin/custom)
  - certs:   ${runtime_dir}/certs
  - pki:     ${runtime_dir}/pki

Logs (recommended):
  - systemd journal: journalctl -u ng-gateway -f

Service management (systemd):
  - status:  systemctl status ng-gateway --no-pager
  - start:   systemctl start ng-gateway
  - stop:    systemctl stop ng-gateway
  - restart: systemctl restart ng-gateway
  - enable:  systemctl enable --now ng-gateway

Health checks (defaults from ${active_config}):
  - HTTP:  curl -fsS http://127.0.0.1:8978/health/ready   # -> OK
  - HTTPS: curl -kfsS https://127.0.0.1:8979/health/ready # if enabled (self-signed: -k)

Web access (depends on [web.ui] settings):
  - UI:  http://127.0.0.1:8978/ (if UI enabled)
  - API: http://127.0.0.1:8978/api

First administrator sign-in:
  - When initializing an administrator, Gateway logs the protected path to
    bootstrap-admin.json, which contains the one-time credentials.

Manual run (without systemd):
  cd ${runtime_dir} && ${opt_dir}/bin/ng-gateway-bin --config ${active_config}

============================================================

EOF

exit 0
