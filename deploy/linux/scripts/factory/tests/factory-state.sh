#!/usr/bin/env bash
set -euo pipefail
umask 077
factory="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
test_root="$(mktemp -d)"
trap 'rm -rf -- "$test_root"' EXIT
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

rm -- "$runtime/.ap-bootstrap-pending"
touch "$runtime/.first-boot-done"
python3 -B - "$factory/create-device-label.py" "$runtime" <<'PY'
from pathlib import Path
import json
import runpy
import sys
import uuid

create_label = runpy.run_path(sys.argv[1])["label"]
runtime = Path(sys.argv[2])
assert not (runtime / ".ap-bootstrap-pending").exists()
identity = runtime / "data/ng-gateway.db.identity"
identity.mkdir()
(runtime / "ap/ap-env").write_text('AP_IFACE="wlan0"\nAP_IP="10.47.0.1"\n')
(runtime / "ap/hostapd.conf").write_text(
    f"interface=wlan0\nssid=fixture;one\nwpa_passphrase={'e' * 48}\nap_isolate=1\n"
)
installation = str(uuid.uuid4())
(identity / "installation.json").write_text(json.dumps({"installation_id": installation}))
admin = identity / "bootstrap-admin.json"
admin.write_text(json.dumps({"installation_id": installation, "username": "admin", "password": "test-only"}))
record = create_label(runtime, "fixture-1")
assert record["installation_id"] == installation
assert record["gateway_ip"] == "10.47.0.1"
assert r"S:fixture\;one" in record["wifi_qr"]
assert record["bootstrap_admin"]["password"] == "test-only"
admin.write_text(json.dumps({"installation_id": str(uuid.uuid4()), "username": "admin", "password": "test-only"}))
try:
    create_label(runtime, "fixture-1")
except ValueError:
    pass
else:
    raise AssertionError("Label accepted credentials from another installation")
PY
