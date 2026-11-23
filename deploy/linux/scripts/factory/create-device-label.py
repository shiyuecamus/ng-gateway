#!/usr/bin/env python3
"""Collect a private, single-device label after first boot at the QA station."""

import argparse
import ipaddress
import json
import os
from pathlib import Path
import re
import stat
import uuid


def private_text(path):
    """Read a bounded regular file owned by the QA process."""
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as handle:
        metadata = os.fstat(handle.fileno())
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.geteuid()
                or stat.S_IMODE(metadata.st_mode) & 0o077 or metadata.st_size > 65536):
            raise ValueError(f"Invalid private material at {path.name}")
        content = handle.read(65537)
        if len(content) > 65536:
            raise ValueError(f"Private material grew while reading {path.name}")
        return content.decode("utf-8")


def fields(content, wanted):
    """Read selected literal file assignments without evaluating shell input."""
    result = {}
    for line in content.splitlines():
        key, separator, value = line.partition("=")
        if not separator or key not in wanted:
            continue
        if key in result:
            raise ValueError(f"Duplicate commissioning field {key}")
        result[key] = value[1:-1] if value.startswith('"') and value.endswith('"') else value
    if set(result) != wanted:
        raise ValueError("Incomplete commissioning fields")
    return result


def qr_field(value):
    """Escape the delimiters in the Wi-Fi QR text format."""
    return re.sub(r'([\\;,":])', r'\\\1', value)


def label(runtime, serial):
    """Bind the device identity, radio configuration and first administrator."""
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", serial):
        raise ValueError("Invalid device serial")
    if not (runtime / ".first-boot-done").is_file() or (runtime / ".ap-bootstrap-pending").exists():
        raise ValueError("Device first boot and AP activation must finish before printing")

    ap = fields(private_text(runtime / "ap/ap-env"), {"AP_IFACE", "AP_IP"})
    host = fields(private_text(runtime / "ap/hostapd.conf"),
                  {"interface", "ssid", "wpa_passphrase", "ap_isolate"})
    if host["interface"] != ap["AP_IFACE"] or host["ap_isolate"] != "1":
        raise ValueError("AP files do not describe the same isolated interface")
    if not re.fullmatch(r"[0-9a-f]{48}", host["wpa_passphrase"]):
        raise ValueError("Device does not have a factory-generated AP credential")
    if not 1 <= len(host["ssid"].encode("utf-8")) <= 32:
        raise ValueError("Invalid AP SSID")
    address = ipaddress.IPv4Address(ap["AP_IP"])

    identity = runtime / "data/ng-gateway.db.identity"
    marker = json.loads(private_text(identity / "installation.json"))
    admin = json.loads(private_text(identity / "bootstrap-admin.json"))
    installation = uuid.UUID(marker["installation_id"])
    if installation.int == 0 or uuid.UUID(admin["installation_id"]) != installation:
        raise ValueError("Bootstrap credentials belong to another installation")
    if not all(isinstance(admin.get(key), str) and admin[key] for key in ("username", "password")):
        raise ValueError("Incomplete bootstrap credential")

    return {
        "serial": serial,
        "installation_id": str(installation),
        "ssid": host["ssid"],
        "gateway_ip": str(address),
        "wifi_qr": f'WIFI:T:WPA;S:{qr_field(host["ssid"])};P:{qr_field(host["wpa_passphrase"])};;',
        "bootstrap_admin": {"username": admin["username"], "password": admin["password"]},
    }


def main():
    """Write a protected label artifact and print only its non-secret binding."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serial", required=True, help="Physical device serial from the QA fixture")
    parser.add_argument("--url-port", type=int, default=8978, help="Installed HTTP port")
    parser.add_argument("--output", required=True, type=Path, help="New file in a private directory")
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error("Run from the device's authorized root maintenance session")
    if not 1 <= args.url_port <= 65535:
        parser.error("Invalid installed HTTP port")
    try:
        record = label(Path("/var/lib/ng-gateway"), args.serial)
        address = record.pop("gateway_ip")
        record["management_url"] = f"http://{address}:{args.url_port}/"
        directory = args.output.parent.lstat()
        if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.geteuid()
                or stat.S_IMODE(directory.st_mode) & 0o077):
            raise ValueError("Output directory must be private and owned by the QA operator")
        with os.fdopen(os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                               0o600), "w", encoding="utf-8") as output:
            json.dump(record, output, ensure_ascii=False, indent=2)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        print(json.dumps({key: record[key] for key in ("serial", "installation_id", "ssid")}))
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.error(f"Cannot create label: {type(error).__name__}")


if __name__ == "__main__":
    main()
