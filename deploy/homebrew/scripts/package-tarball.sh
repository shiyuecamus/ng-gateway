#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
HB_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

uname_s="$(uname -s | tr '[:upper:]' '[:lower:]')"
uname_m="$(uname -m)"
if [[ "$uname_s" != "darwin" ]]; then
  echo "错误: 该脚本目前仅用于 macOS (darwin)，当前: ${uname_s}"
  exit 1
fi

arch="${ARCH:-}"
if [[ -z "${arch}" ]]; then
  case "${TARGET_TRIPLE:-$uname_m}" in
    arm64|aarch64-apple-darwin) arch="arm64" ;;
    x86_64|x86_64-apple-darwin) arch="amd64" ;;
    *)
      echo "错误: 不支持的构建目标: ${TARGET_TRIPLE:-$uname_m}" >&2
      exit 1
      ;;
  esac
fi

case "$arch" in
  arm64) target_triple="aarch64-apple-darwin" ;;
  amd64) target_triple="x86_64-apple-darwin" ;;
  *) echo "错误: 不支持的 ARCH: ${arch}（期望 arm64/amd64）" >&2; exit 1 ;;
esac
if [[ "${TARGET_TRIPLE:-$target_triple}" != "$target_triple" ]]; then
  echo "错误: TARGET_TRIPLE ${TARGET_TRIPLE} 与 ARCH ${arch} 不匹配" >&2
  exit 1
fi

release="$(cd "$REPO_ROOT" && cargo run --quiet --locked -p ng-gateway-xtask -- package version --target "$target_triple")"
product="$(jq -er '.version' <<< "$release")"
if [[ "${VERSION:-$product}" != "$product" ]]; then
  echo "Expected the selected Gateway version $product" >&2
  exit 1
fi
VERSION="$product"
dist_dir="${OUT_DIR:-${HB_DIR}/dist}"
mkdir -p "$dist_dir"
dist_dir="$(cd "$dist_dir" && pwd -P)"

filename="$(jq -er '.target.homebrew' <<< "$release")"
pkg_name="${filename%.tar.gz}"
tarball="${dist_dir}/${filename}"
sha_file="${tarball}.sha256"
if [[ -e "$tarball" || -L "$tarball" || -e "$sha_file" || -L "$sha_file" ]]; then
  echo "error: tarball or checksum already exists in $dist_dir" >&2
  exit 1
fi

echo "=========================================="
echo "Homebrew tarball packaging (macOS)"
echo "=========================================="
echo "VERSION: ${VERSION}"
echo "ARCH:    ${arch}"
echo "TARGET:  ${target_triple}"
echo "OUTPUT:  ${tarball}"
echo "=========================================="
echo ""

without_ui="${WITHOUT_UI:-}"
xtask_args=(build --profile release --no-deploy)
if [[ "$without_ui" == "1" || "$without_ui" == "true" || "$without_ui" == "yes" ]]; then
  # A directory's presence is insufficient: verify the selected bytes and file set.
  (cd "$REPO_ROOT" && cargo xtask verify-ui --dir ng-gateway-web/ui-dist)
  xtask_args+=(--without-ui)
  echo "[build] cargo xtask build (release, ui-embedded, --without-ui)"
else
  echo "[build] cargo xtask build (release, ui-embedded)"
fi
cd "$REPO_ROOT"
workdir="$(mktemp -d)"
trap 'rm -r -- "$workdir"' EXIT
workdir="$(cd "$workdir" && pwd -P)"
cargo xtask "${xtask_args[@]}" --cohort-path-file "$workdir/cohort" -- \
  --locked \
  --target "${target_triple}" \
  --features ng-gateway-bin/ui-embedded
IFS= read -r cohort < "$workdir/cohort"

target_dir="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"

root="${workdir}/${pkg_name}"
# Stage native images and the pinned validator into one exclusively published payload.
stage=(package stage --cohort "$cohort" --kind full --target "${target_triple}" --output "${root}"
  --cache-dir "${target_dir}/xsd-validator/${target_triple}/build")
if [[ -n "${XSD_VALIDATOR_SOURCE_ARCHIVE:-}" ]]; then
  stage+=(--source-archive "${XSD_VALIDATOR_SOURCE_ARCHIVE}")
fi
if [[ -n "${XSD_VALIDATOR_CMAKE_TOOLCHAIN:-}" ]]; then
  stage+=(--cmake-toolchain "${XSD_VALIDATOR_CMAKE_TOOLCHAIN}")
fi
cargo xtask "${stage[@]}"
bash "${REPO_ROOT}/deploy/linux/scripts/runtime/verify-builtin.sh" --package-only "${root}"
if [[ "$arch" == "$uname_m" || ("$arch" == amd64 && "$uname_m" == x86_64) ]]; then
  test "$("$root/bin/ng-gateway-bin" --version)" = "ng-gateway $product"
fi
install -m 0755 "${REPO_ROOT}/deploy/linux/scripts/runtime/verify-builtin.sh" "${root}/libexec/verify-builtin.sh"
mkdir -p "${root}/data"
mkdir -p "${root}/certs"
mkdir -p "${root}/pki/own" "${root}/pki/private"

# Default config for Homebrew (embedded UI mode)
install -m 0644 "${HB_DIR}/resources/gateway.toml" "${root}/gateway.toml"

echo "[pack] tar.gz"
cd "$workdir"
/usr/bin/tar --no-mac-metadata --no-xattrs -czf "$tarball" "$pkg_name"

echo "[verify] tarball layout (single top-level directory)"
top_levels="$(/usr/bin/tar -tzf "$tarball" | cut -d/ -f1 | sort -u)"
top_level_count="$(printf "%s\n" "$top_levels" | sed '/^$/d' | wc -l | tr -d ' ')"
if [[ "$top_level_count" != "1" ]]; then
  echo "错误: tarball 顶层目录数量不为 1（方案A要求只有一个顶层目录）"
  echo "top levels:"
  printf "%s\n" "$top_levels"
  exit 1
fi
if [[ "$top_levels" != "$pkg_name" ]]; then
  echo "错误: tarball 顶层目录名不匹配（期望: ${pkg_name}，实际: ${top_levels}）"
  exit 1
fi

echo "[sha256] ${sha_file}"
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$tarball" | awk '{print $1}' > "$sha_file"
else
  shasum -a 256 "$tarball" | awk '{print $1}' > "$sha_file"
fi

echo ""
echo "=========================================="
echo "done"
echo "=========================================="
echo "tarball: ${tarball}"
echo "sha256:  $(cat "$sha_file")"
echo ""

