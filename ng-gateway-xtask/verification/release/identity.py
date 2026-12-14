"""Resolve the SDK contract from the same checkout as the build."""
from pathlib import Path
import re
import tomllib

from evidence import ROOT, require

PACKAGES = ("ng-gateway-error", "ng-gateway-models", "ng-gateway-plugin-wire", "ng-gateway-sdk")


def contract(root: Path):
    manifests = [tomllib.loads((root / name / "Cargo.toml").read_text()) for name in PACKAGES]
    version = manifests[-1]["package"]["version"]
    for name, data in zip(PACKAGES, manifests, strict=True):
        package = data["package"]
        require(package["name"] == name and package["version"] == version,
                f"SDK package identity mismatch: {name}")
    headers = [item for item in manifests[-1]["package"]["include"] if item.endswith(".h")]
    require(len(headers) == 1, "Exactly one SDK ABI header is required")
    header, = headers
    pattern = re.fullmatch(r"abi/ng_gateway_plugin_v([1-9][0-9]*)\.h", header)
    require(pattern, "Unrecognized SDK ABI header")
    major = int(pattern[1])
    source = (root / PACKAGES[-1] / header).read_text()
    require(re.findall(r"^#define NG_ABI_MAJOR (\d+)$", source, re.M) == [str(major)]
            and f"ng_gateway_plugin_v{major}(" in source, "Inconsistent SDK ABI header")
    return version, major, header


VERSION, ABI_MAJOR, ABI_HEADER = contract(ROOT)
