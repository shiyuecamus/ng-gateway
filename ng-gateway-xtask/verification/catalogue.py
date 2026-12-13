"""Exchange typed verification data with the actual xtask executable."""
from dataclasses import dataclass
from pathlib import Path
import json
import os
import subprocess

from check import ROOT, require, unique_object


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


@dataclass(frozen=True)
class CargoTarget:
    """Cargo's declared source and the corresponding historical runner coordinates."""
    source: Path
    runner: tuple


def read_json(path):
    """Read evidence or a registry without permitting duplicate fields."""
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def cargo_targets(metadata):
    """Expose actual members and their unit or integration target coordinates."""
    members = set(metadata["workspace_members"])
    packages = [package for package in metadata["packages"] if package["id"] in members]
    require(len(packages) == len(members), "Cargo metadata omits a member")
    require(len({package["name"] for package in packages}) == len(packages),
            "Cargo metadata contains ambiguous package names")
    found = {}
    for package in packages:
        root = Path(package["manifest_path"]).parent
        for target in package["targets"]:
            # Cargo reports explicit crate types such as ["cdylib", "rlib"] for plugin libraries.
            if "lib" in target["kind"] or (target.get("test") is True
                    and {"rlib", "dylib", "cdylib", "staticlib", "proc-macro"}.intersection(target["kind"])):
                name = "lib"
            elif "test" in target["kind"] or ("bin" in target["kind"] and target.get("test") is True):
                name = target["name"]
            else:
                continue
            key = (package["name"], name)
            require(key not in found, f"Cargo metadata repeats a test target: {key}")
            source = Path(target["src_path"])
            found[key] = CargoTarget(source=source,
                                     runner=(source.relative_to(root).as_posix(),
                                             target["name"].replace("-", "_")))
    return found


