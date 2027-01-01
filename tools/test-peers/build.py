"""Build pinned reference applications in a fresh native output directory."""

import argparse
import importlib
import json
from pathlib import Path
import shlex
import shutil
import tempfile
import tomllib

from common import ROOT, sha256


def bindings(out):
    """The current Rust tests own their child processes and verify local paths."""
    names = {
        "NG_MODBUS_REFERENCE_PEER": "modbus/modbus-driver-peer",
        "NG_IEC104_REFERENCE_PEER_BIN": "iec104/iec104-reference_peer",
        "NG_IEC104_INTERROGATION_PEER_BIN": "iec104/iec104-interrogation_peer",
        "NG_S7_REFERENCE_PEER": "s7/snap7-peer",
        "NG_DNP3_REFERENCE_PEER": "dnp3/opendnp3-peer",
        "NG_IEC61850_PEER_BIN": "iec61850/mms-peer",
        "NG_IEC61850_CONTROL_PEER_BIN": "iec61850/control_peer_driver",
        "NG_IEC61850_ENGINEERING_PEER_BIN": "iec61850/engineering_peer_driver",
        "NG_IEC61850_NATIVE_TLS_PEER": "iec61850/engineering_tls",
        "NG_IEC61850_GOOSE_PEER_BIN": "iec61850/goose_live_peer",
        "NG_IEC61850_GOOSE_ENGINEERING_PEER": "iec61850/goose_engineering_peer",
        "NG_EIP_REFERENCE_PEER": "ethernet-ip/cip-counted-peer",
        "NG_EIP_DIRECT_REFERENCE_PEER": "ethernet-ip/cip-direct-peer",
        "NG_EIP_PACKED_REFERENCE_PEER": "ethernet-ip/cip-packed-peer",
        "NG_MC_REFERENCE_PYTHON": "mc/venv/bin/python",
    }
    env = {key: str(out / file) for key, file in names.items() if (out / file).is_file()}
    if "NG_IEC61850_PEER_BIN" in env:
        env["NG_IEC61850_PEER_SOURCE"] = str(out / "iec61850/source")
    if "NG_MODBUS_REFERENCE_PEER" in env:
        env["NG_MODBUS_REFERENCE_PEER_SHA256"] = sha256(env["NG_MODBUS_REFERENCE_PEER"])
        bridge = out / "modbus/modbus-rtu"
        if bridge.is_file():
            env["NG_MODBUS_RTU_BRIDGE"] = str(bridge)
            env["NG_MODBUS_RTU_BRIDGE_SHA256"] = sha256(bridge)
    if "NG_EIP_REFERENCE_PEER" in env:
        env["NG_EIP_SCALAR_MANIFEST_SHA256"] = sha256(out / "ethernet-ip/cip-reference.json")
        manifest = out / "ethernet-ip/reference-manifest.json"
        env["NG_EIP_LOGIX_REFERENCE_MANIFEST"] = str(manifest)
        env["NG_EIP_LOGIX_REFERENCE_SHA256"] = sha256(manifest)
    if "NG_MC_REFERENCE_PYTHON" in env:
        binding = json.loads((out / "mc/bindings.json").read_text())
        observations = out / "observations"
        observations.mkdir(mode=0o700)
        env["NG_GATEWAY_REFERENCE_OBSERVATIONS"] = str(observations)
        env["NG_GATEWAY_REFERENCE_BINDINGS"] = json.dumps(binding)
        env["NG_MC_REFERENCE_PEER"] = binding["mc"]["script"]
    return "".join(f"export {key}={shlex.quote(value)}\n" for key, value in env.items())


def main():
    pins = tomllib.loads((ROOT / "peers.toml").read_text())
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", action="store_true", help="Omit host-only Git checkout and test bindings")
    parser.add_argument("--output", type=Path, required=True, help="New directory, never overwritten")
    parser.add_argument("families", nargs="+", choices=["all", *pins])
    args = parser.parse_args()
    if len(set(args.families)) != len(args.families) or ("all" in args.families and len(args.families) > 1):
        parser.error("Choose distinct families or all")
    out = args.output.resolve()
    out.mkdir(parents=True)
    try:
        for name in (pins if args.families == ["all"] else args.families):
            print(f"Building {name}", flush=True)
            recipe = {"ethernet-ip": "ethernet_ip", "mc": "mc",
                      "iec61850": "events", "opcua": "events"}.get(name, "native")
            module = importlib.import_module("recipes." + recipe)
            target = out / name
            target.mkdir()
            with tempfile.TemporaryDirectory(prefix=f"peer-{name}-") as tmp:
                work = Path(tmp).resolve()
                module.build(name, pins[name], work, target)
                if name == "iec61850" and not args.image:
                    # The control and parameter E2E tests check the exact upstream commit.
                    shutil.move(work / "source", target / "source")
        if not args.image:
            (out / "env.sh").write_text(bindings(out))
    except BaseException:
        shutil.rmtree(out)
        raise
    if not args.image:
        print(f"Host test environment: . {shlex.quote(str(out / 'env.sh'))}")


if __name__ == "__main__":
    main()
