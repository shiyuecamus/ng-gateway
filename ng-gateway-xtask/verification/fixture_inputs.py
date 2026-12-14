"""Copy the declared native inputs of an independent foundation fixture."""

import json
import shutil
from pathlib import Path
import subprocess
import tomllib

from evidence import DIRECTORY, ROOT, digest, require, unique_object

CASE_ROOT = Path("ng-gateway-xtask/tests/fixtures/policy")
COMPILER_CASE = Path("ng-gateway-xtask/semantic/tests/fixtures")
REGISTRY = DIRECTORY / "fixture-cases.json"


def delivered_files():
    """Discover the inputs of the declared cases from their native Cargo and Git layout."""
    data = json.loads(REGISTRY.read_bytes(), object_pairs_hook=unique_object)
    require(data["schema_version"] == 1 and data["policy_cases"], "Unknown foundation fixture case inventory")
    cases = {CASE_ROOT / name: row for name, row in data["policy_cases"].items()}
    cases[COMPILER_CASE] = {"kind": "cargo"}
    raw = subprocess.check_output(["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--",
                                   str(CASE_ROOT), str(COMPILER_CASE)], cwd=ROOT, timeout=30)
    tracked = {Path(name.decode()) for name in raw.split(b"\0") if name}
    result = {}
    for case, definition in cases.items():
        require(not case.is_absolute() and ".." not in case.parts, f"Invalid fixture case root: {case}")
        files = {path.relative_to(case) for path in tracked if path.is_relative_to(case)}
        kind = definition["kind"]
        if kind == "cargo":
            inputs = cargo_inputs(case, files, definition.get("locked", False))
        else:
            require(kind == "rust", f"Unknown fixture case kind: {kind}")
            inputs = {name for name in files if name.parent == Path() and name.suffix == ".rs"}
        inputs.update(Path(name) for name in definition.get("extra_inputs", []))
        require(inputs and inputs <= files, f"Missing Git-deliverable inputs for {case}: {inputs - files}")
        result[case] = sorted(case / name for name in inputs)
    return result


def cargo_inputs(case, files, locked):
    """Select the declared fixture workspace and its own package sources."""
    root_manifest = Path("Cargo.toml")
    require(root_manifest in files, f"Missing fixture workspace manifest: {case / root_manifest}")
    manifest = tomllib.loads((ROOT / case / root_manifest).read_text())
    require("workspace" in manifest, f"Fixture must own its Cargo workspace: {case}")
    workspace_members = manifest["workspace"].get("members", [])
    members = {path.parent for path in files if path.name == "Cargo.toml" and path != root_manifest
               and any(path.parent.match(pattern) for pattern in workspace_members)}
    if "package" in manifest:
        members.add(Path())
    require(members, f"Fixture has no own Cargo package: {case}")
    inputs = {root_manifest, *(member / "Cargo.toml" for member in members)}
    for file in files:
        owner = next((path for path in file.parents if path in members), None)
        if owner is None or file.suffix != ".rs":
            continue
        relative = file.relative_to(owner)
        if relative == Path("build.rs") or relative.parts[0] in {"src", "tests", "examples", "benches"}:
            inputs.add(file)
    inputs.update(files & {Path(".cargo/config.toml"), Path(".cargo/config")})
    if locked:
        inputs.add(Path("Cargo.lock"))
    return inputs


def materialize(fixture, destination):
    """Copy only registered original inputs, using their native relative paths."""
    prefix = fixture.relative_to(ROOT)
    sources = {}
    for path in delivered_files().get(prefix, []):
        source = ROOT / path
        require(source.is_file() and source.resolve() == source, f"Missing or redirected fixture input: {path}")
        relative = path.relative_to(prefix).as_posix()
        require(relative not in sources, f"Repeated fixture input: {path}")
        copy = destination / relative
        copy.parent.mkdir(parents=True, exist_ok=True)
        with source.open("rb") as raw, copy.open("xb") as fixture_file:
            shutil.copyfileobj(raw, fixture_file)
        sources[relative] = digest(source)
        require(digest(copy) == sources[relative], f"Fixture input changed during copy: {path}")
    require(sources, f"No native inputs are registered for {prefix}")
    return sources


if __name__ == "__main__":
    print(json.dumps([path.as_posix() for paths in delivered_files().values() for path in paths]))
