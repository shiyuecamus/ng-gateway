#!/usr/bin/env bash
set -euo pipefail
umask 077
factory="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
test_root="$(mktemp -d)"
trap 'rm -r -- "$test_root"' EXIT
runtime="$test_root/var/lib/ng-gateway"
mkdir -p "$runtime/config" "$runtime/data" "$test_root/etc/ng-gateway" "$test_root/opt/ng-gateway"
printf '[web]\nport=8978\n' > "$runtime/config/gateway.toml"
cp "$runtime/config/gateway.toml" "$test_root/opt/ng-gateway/gateway.toml"
touch "$runtime/.ap-bootstrap-pending"
bash "$factory/verify-empty-root.sh" "$test_root"

for residual in data/ng-gateway.db data/ng-gateway.db-wal pki/web/managed.key ap/hostapd.conf; do
  mkdir -p "$(dirname "$runtime/$residual")"
  touch "$runtime/$residual"
  if bash "$factory/verify-empty-root.sh" "$test_root"; then
    echo "Golden check accepted $residual" >&2
    exit 1
  fi
  rm -- "$runtime/$residual"
done
printf 'NG__WEB__HOST=127.0.0.1\n' > "$test_root/etc/ng-gateway/env"
if bash "$factory/verify-empty-root.sh" "$test_root"; then
  echo "Golden check accepted a retained environment file" >&2
  exit 1
fi
rm -- "$test_root/etc/ng-gateway/env"

case "$(uname -sm)" in
  'Linux aarch64') image=ubuntu@sha256:0441d7a15b4d567b3e581c598cea45bd2f38cb2834c3b706550c8bebf075064f ;;
  'Linux x86_64') image=ubuntu@sha256:b7521181b30c566b297c6b60a0a59124213353c05552c67c76285ffef2866486 ;;
  *) echo 'Factory-state integration requires a Linux QA runner' >&2; exit 1 ;;
esac

# Cargo selects both programs. The Rust test refuses to touch the device location outside private mounts.
workspace="$(cd "$factory/../../../.." && pwd -P)"
cd "$workspace"
cargo test --locked -j 2 -p ng-gateway-device-label --test commissioning --no-run \
  --message-format=json-render-diagnostics > "$test_root/build.jsonl"
select_program() {
  jq -ser --arg manifest "$factory/device-label/Cargo.toml" --arg name "$1" --arg kind "$2" '
    if (.[-1].reason != "build-finished" or .[-1].success != true) then error("Incomplete label build") else
      [.[] | select(.reason == "compiler-artifact" and .manifest_path == $manifest and
        .target.name == $name and .target.kind == [$kind] and .profile.test == ($kind == "test") and
        .executable != null) | .executable] |
      if length == 1 then .[0] else error("Missing or repeated QA executable") end
    end' "$test_root/build.jsonl"
}
install -d -m 0700 "$test_root/qa-tools"
install -m 0755 "$(select_program ng-gateway-device-label bin)" "$test_root/qa-tools/program"
install -m 0755 "$(select_program commissioning test)" "$test_root/qa-tools/commissioning"
chmod 0755 "$test_root/qa-tools"
endpoint="$(docker context inspect --format '{{.Endpoints.docker.Host}}')"
[[ "$endpoint" == unix:///* && -S "${endpoint#unix://}" ]] || { echo 'A local Docker engine is required' >&2; exit 1; }
docker --host "$endpoint" run --rm --network none --read-only --pids-limit 64 \
  --security-opt no-new-privileges --tmpfs /tmp:rw,nosuid,nodev,noexec,size=4m \
  --tmpfs /var/lib/ng-gateway:rw,nosuid,nodev,noexec,mode=0700,size=2m \
  --tmpfs /qa:rw,nosuid,nodev,noexec,mode=0700,size=2m \
  --mount "type=bind,src=$test_root/qa-tools,dst=/tool,readonly" \
  --env CARGO_BIN_EXE_ng-gateway-device-label=/tool/program \
  "$image" /tool/commissioning --ignored --exact private_station_cli --test-threads=1 \
  > "$test_root/commissioning.log"
grep -Fxq 'test private_station_cli ... ok' "$test_root/commissioning.log"
grep -Eq '^test result: ok\. 1 passed; 0 failed; 0 ignored;' "$test_root/commissioning.log"
