#!/usr/bin/env bash
set -euo pipefail

mode="${1:---runtime}"
if [[ $# -gt 3 || ("$mode" != "--runtime" && "$mode" != "--package-only") ]]; then
  echo "[verify-builtin] Expected [--runtime|--package-only] [package-dir] [runtime-dir]." >&2
  exit 2
fi
package_dir="${2:-/opt/ng-gateway}"
runtime_dir="${3:-/var/lib/ng-gateway}"

case "$(uname -s)" in
  Linux)
    extension=so
    hash=(sha256sum)
    ;;
  Darwin)
    extension=dylib
    hash=(/usr/bin/shasum -a 256)
    ;;
  *)
    echo "[verify-builtin] Unsupported native artifact platform." >&2
    exit 1
    ;;
esac

verify_payload() {
  local checksums="$1" file expected actual
  shift
  [[ -f "$checksums" && ! -L "$checksums" && -s "$checksums" ]] || return 1
  for file in "$@"; do
    [[ -f "$file" && ! -L "$file" ]] || return 1
  done
  expected="$(< "$checksums")" || return 1
  actual="$("${hash[@]}" -- "$@")" || return 1
  [[ "$expected" == "$actual" ]]
}

if ! (
  cd "${package_dir}" || exit 1
  export LC_ALL=C
  shopt -s dotglob
  drivers=(drivers/builtin/*."$extension")
  plugins=(plugins/builtin/*."$extension")
  [[ -x bin/ng-gateway-bin && ${#drivers[@]} -eq 10 && ${#plugins[@]} -eq 4 ]] || exit 1
  verify_payload libexec/ng-plugin-build-payload.sha256 bin/ng-gateway-bin "${drivers[@]}" "${plugins[@]}"
); then
  echo "[verify-builtin] Packaged gateway or builtin module checksum verification failed." >&2
  exit 1
fi

if ! (
  cd "${package_dir}/libexec" || exit 1
  [[ -x xmllint ]] || exit 1
  verify_payload xsd-validator-payload.sha256 xmllint libxml2-Copyright xsd-validator-manifest.json
); then
  echo "[verify-builtin] Packaged XSD validator checksum verification failed." >&2
  exit 1
fi

# Installation verifies the package before preparing runtime links.
if [[ "$mode" == "--package-only" ]]; then
  exit 0
fi
if [[ ! "${runtime_dir}/drivers/builtin" -ef "${package_dir}/drivers/builtin" ||
      ! "${runtime_dir}/plugins/builtin" -ef "${package_dir}/plugins/builtin" ]]; then
  echo "[verify-builtin] Builtin directories do not refer to the installed package." >&2
  exit 1
fi
