#!/usr/bin/env bash
set -euo pipefail

# Produce both distributions from one private, verified release snapshot.
# A single-format invocation also requires its matching PKG_ARCH.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd -P)"
if [[ $# != 2 || "$1" != --format ]]; then
  echo "usage: package.sh --format deb|rpm|both" >&2
  exit 2
fi
release="$(cd "$REPO_ROOT" && cargo run --quiet --locked -p ng-gateway-xtask -- package version --target "${TARGET_TRIPLE:?Missing package target}")"
product="$(jq -er '.version' <<< "$release")"
if [[ "${PKG_VERSION:-$product}" != "$product" ]]; then
  echo "Expected the selected Gateway version $product" >&2
  exit 1
fi
deb_arch="$(jq -er '.target.architecture' <<< "$release")"
rpm_arch="$(jq -er '.target.machine' <<< "$release")"
deb="$(jq -er '.target.deb' <<< "$release")"
rpm="$(jq -er '.target.rpm' <<< "$release")"
case "$2:${PKG_ARCH:-}" in
  "both:") formats=(deb rpm) ;;
  "deb:$deb_arch") formats=(deb) ;;
  "rpm:$rpm_arch") formats=(rpm) ;;
  *) echo "error: invalid format or architecture for $TARGET_TRIPLE" >&2; exit 1 ;;
esac

version="$(jq -er '.linux_version' <<< "$release")"
out_dir="${OUT_DIR:-${REPO_ROOT}/deploy/linux/dist}"
mkdir -p -- "$out_dir"
out_dir="$(cd "$out_dir" && pwd -P)"
work="$(mktemp -d "$out_dir/.ng-linux-package.XXXXXXXX")"
trap 'rm -r -- "$work"' EXIT
package_name() {
  case "$1" in
    deb) printf '%s' "$deb" ;;
    rpm) printf '%s' "$rpm" ;;
    *) return 1 ;;
  esac
}
for format in "${formats[@]}"; do
  out="$out_dir/$(package_name "$format")"
  if [[ -e "$out" || -L "$out" ]]; then
    echo "error: package already exists: $out" >&2
    exit 1
  fi
done

# Select the build host independently of the package target, including for cross builds.
prepare=(package nfpm --output "$work/tools")
if [[ -n "${NFPM_SOURCE_ARCHIVE:-}" ]]; then
  prepare+=(--source-archive "$NFPM_SOURCE_ARCHIVE")
fi
(cd "$REPO_ROOT" && cargo run --quiet --locked -p ng-gateway-xtask -- "${prepare[@]}")
packager="$work/tools/nfpm"
"$packager" --version

# Only the fresh root created here is eligible. Never import an arbitrary staging path.
mkdir "$work/source"
ROOTFS_DIR="$work/source" PROFILE=release bash "$SCRIPT_DIR/stage-rootfs.sh"
if [[ -n "$(find "$work/source" ! -type f ! -type d -print -quit)" ]]; then
  echo "error: redirected Linux package input" >&2
  exit 1
fi
snapshot="$work/payload.tar"
tar -C "$work/source" -cf "$snapshot" opt
chmod 0400 "$snapshot"
hash="$(sha256sum -- "$snapshot")"
for format in "${formats[@]}"; do
  dir="$work/$format"
  mkdir -p "$dir/rootfs" "$dir/hooks"
  [[ "$(sha256sum -- "$snapshot")" == "$hash" ]]
  # Restore the exact modes from our private, verified snapshot for both packagers.
  tar -C "$dir/rootfs" --same-permissions -xf "$snapshot"
  payload="$dir/rootfs/opt/ng-gateway"
  bash "$payload/scripts/verify-builtin.sh" --package-only "$payload"
  diff -qr "$work/source" "$dir/rootfs"
  pkg="$(package_name "$format")"
  (
    cd "$dir"
    for script in postinstall preremove postremove; do
      install -m 0755 "$REPO_ROOT/deploy/linux/scripts/hooks/$script.sh" "hooks/$script.sh"
    done
    TMPL="$REPO_ROOT/deploy/linux/nfpm/nfpm.$format.yaml.tmpl" OUT=nfpm.yaml \
      DEB_ARCH="$deb_arch" RPM_ARCH="$rpm_arch" PKG_VERSION="$version" ROOTFS_DIR=rootfs \
      SYSTEMD_UNIT=rootfs/opt/ng-gateway/systemd/ng-gateway.service \
      POSTINSTALL=hooks/postinstall.sh PREREMOVE=hooks/preremove.sh POSTREMOVE=hooks/postremove.sh \
      bash "$SCRIPT_DIR/render-nfpm-config.sh"
    "$packager" package -f nfpm.yaml -p "$format" -t "$work/$pkg"
  )
  if [[ "$format" == rpm ]]; then
    # LONGARCHIVESIZE includes the CPIO headers, filenames, padding and trailer.
    declared="$(rpm -qp --qf '%{LONGARCHIVESIZE}' "$work/$pkg")"
    if ! actual="$(rpm2cpio "$work/$pkg" | wc -c)"; then
      echo "error: rpm2cpio rejected $pkg (declared $declared bytes, streamed $actual)" >&2
      exit 1
    fi
    if [[ ! "$declared" =~ ^[1-9][0-9]*$ || "$actual" != "$declared" ]]; then
      echo "error: $pkg declares $declared archive bytes but contains $actual" >&2
      exit 1
    fi
  fi
  diff -qr "$work/source" "$dir/rootfs"
  [[ "$(sha256sum -- "$snapshot")" == "$hash" ]]
done
for format in "${formats[@]}"; do
  pkg="$(package_name "$format")"
  ln -T -- "$work/$pkg" "$out_dir/$pkg"
  echo "[ok] built: $out_dir/$pkg"
done
