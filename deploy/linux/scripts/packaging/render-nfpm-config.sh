#!/usr/bin/env bash
set -euo pipefail

# render-nfpm-config.sh
#
# Render a nfpm config from a simple `{{PLACEHOLDER}}` template.
# This keeps CI dependencies minimal (no envsubst/jinja).

tmpl="${TMPL:-}"
out="${OUT:-}"

if [[ -z "${tmpl}" || -z "${out}" ]]; then
  echo "error: missing TMPL/OUT"
  exit 1
fi
if [[ ! -f "${tmpl}" ]]; then
  echo "error: template not found: ${tmpl}"
  exit 1
fi

cp -f "${tmpl}" "${out}"

replace() {
  local key="$1"
  local val="$2"
  if [[ -z "${val}" ]]; then
    echo "error: missing value for ${key}"
    exit 1
  fi
  # Use `|` as separator to avoid path escaping.
  sed -i.bak -e "s|{{${key}}}|${val}|g" "${out}"
  rm -f "${out}.bak"
}

replace "PKG_VERSION" "${PKG_VERSION:-}"
replace "ROOTFS_DIR" "${ROOTFS_DIR:-}"
replace "SYSTEMD_UNIT" "${SYSTEMD_UNIT:-}"

postinstall="${POSTINSTALL:?missing POSTINSTALL}"
preremove="${PREREMOVE:?missing PREREMOVE}"
postremove="${POSTREMOVE:?missing POSTREMOVE}"

write_rpm_scriptlet() {
  local original="$1"
  local output="$2"
  shift 2
  {
    # nFPM assigns /bin/sh as the RPM interpreter regardless of the source shebang.
    cat <<'RPM_SH'
#!/bin/sh
[ -n "${BASH_VERSION:-}" ] || exec /bin/bash "$0" "$@"
RPM_SH
    printf '%s\n' "$@"
    tail -n +2 "$original"
  } > "$output"
}

if grep -Fq "{{RPM_PREINSTALL}}" "${out}"; then
  rpm_preinstall="${out}.rpm-preinstall.sh"
  write_rpm_scriptlet "$preremove" "$rpm_preinstall" 'set -- --stop-gateway'
  write_rpm_scriptlet "$postinstall" "${out}.rpm-posttrans.sh"
  write_rpm_scriptlet "$preremove" "${out}.rpm-preremove.sh"
  write_rpm_scriptlet "$postremove" "${out}.rpm-postremove.sh"
  replace "RPM_PREINSTALL" "$rpm_preinstall"
  postinstall="${out}.rpm-posttrans.sh"
  preremove="${out}.rpm-preremove.sh"
  postremove="${out}.rpm-postremove.sh"
fi

replace "POSTINSTALL" "$postinstall"
replace "PREREMOVE" "$preremove"
replace "POSTREMOVE" "$postremove"

if grep -q "{{DEB_ARCH}}" "${out}"; then
  replace "DEB_ARCH" "${DEB_ARCH:-}"
fi
if grep -q "{{RPM_ARCH}}" "${out}"; then
  replace "RPM_ARCH" "${RPM_ARCH:-}"
fi

echo "[ok] rendered: ${out}"
