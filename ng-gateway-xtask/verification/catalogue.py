"""Exchange typed verification data with the actual xtask executable."""
import json
import os
import subprocess

from evidence import ROOT, evaluate, require, unique_object

INVENTORY = evaluate("inventory")
VERSION = INVENTORY["sdk"]["version"]
ABI_MAJOR = INVENTORY["sdk"]["abi"]
ABI_HEADER = INVENTORY["sdk"]["header"]
PACKAGES = tuple(INVENTORY["sdk"]["packages"])
COMMANDS_BY_GATE = dict(INVENTORY["commands"])
PLAN_INVARIANTS = set(INVENTORY["invariants"])
RUN_SCOPES = INVENTORY["scopes"]


REGISTRY = ROOT / "ng-gateway-xtask/src/verify/cases/mod.rs"


def catalogue(suite, directory=None):
    tool = os.environ.get("NG_GATEWAY_VERIFIER")
    cmd = [tool] if tool else ["cargo", "xtask"]
    arguments = ["verify", "cases", "--suite", suite]
    if directory is not None:
        arguments.extend(["--run-dir", str(directory)])
    output = subprocess.check_output([*cmd, *arguments], cwd=ROOT, timeout=2400 if directory else 300)
    cases = json.loads(output, object_pairs_hook=unique_object)
    require(cases and isinstance(cases, list), f"No cases in {suite}")
    return cases


def read_json(path):
    """Read evidence or a registry without permitting duplicate fields."""
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)
