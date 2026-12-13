"""Bind the four approved Rust build profiles to their current Cargo units and compiler inputs."""

from pathlib import Path
import json
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

from build_receipt import SCOPED_BUILD_TIMEOUT_SECONDS, BuildReceipt, build_events
from check import ROOT, digest, require, unique_object
from execution import MAXIMUM_LOG_BYTES, execute, save

ENVIRONMENT = "NG_GATEWAY_CARGO_PROFILE_EVIDENCE"
BENCHMARK = "ng-gateway-bench"
PROFILES = {
    "workspace_default": ("--workspace",),
    "workspace_all_features": ("--workspace", "--exclude", BENCHMARK, "--all-features"),
    "bench_modbus": ("-p", BENCHMARK, "--no-default-features", "--features", "modbus"),
    "bench_opcua": ("-p", BENCHMARK, "--no-default-features", "--features", "opcua"),
}
MAKE_TOKEN = re.compile(r"(?:\\.|[^\s\\])+")
MAKE_ESCAPED = re.compile(r"\\([\\ :#])")


def metadata():
    """Use Cargo's actual named roles and source owners rather than a hand-entered roster."""
    raw = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT, timeout=60,
    )
    value = json.loads(raw, object_pairs_hook=unique_object)
    require(Path(value["workspace_root"]) == ROOT, "Cargo profiles point to another workspace")
    return {
        package["id"]: package for package in value["packages"]
        if package["id"] in value["workspace_members"]
        and Path(package["manifest_path"]).relative_to(ROOT).parts[0] != "third-party"
    }


def command(selection):
    """Match the ordinary CI strict lint settings for the approved roles."""
    return [
        "cargo", "clippy", "--locked", "--all-targets", *selection,
        "--message-format=json-render-diagnostics", "--", "-D", "warnings",
    ]


def coordinates(target):
    return target["name"], tuple(target["kind"]), target["src_path"], target["edition"]


def dependency_info(artifact, target):
    """Locate the Rust dependency file for a concrete first-party Cargo artifact."""
    matches = set()
    for name in artifact["filenames"]:
        path = Path(name)
        require(path.is_relative_to(target) and path.is_file() and path.resolve() == path,
                f"Cargo artifact escaped the selected build root: {path}")
        if path.name in {"build-script-build", "build-script-build.exe"}:
            matches.update(path.parent.glob("build_script_build-*.d"))
        else:
            candidate = path.with_name(path.stem.removeprefix("lib") + ".d")
            if candidate.is_file():
                matches.add(candidate)
    require(len(matches) == 1, f"Cargo unit lacks one compiler input file: {artifact['target']['src_path']}")
    path, = matches
    require(path.resolve() == path and path.stat().st_size <= MAXIMUM_LOG_BYTES,
            "Unexpected compiler dependency file")
    first = path.read_text().splitlines()[0]
    product, separator, dependencies = first.partition(": ")
    require(separator and not first.endswith("\\") and Path(MAKE_ESCAPED.sub(r"\1", product)) == path,
            f"Compiler dependency file identifies another unit: {path}")
    names = [MAKE_ESCAPED.sub(r"\1", match.group()) for match in MAKE_TOKEN.finditer(dependencies)]
    sources = {(ROOT / name).resolve(strict=True) for name in names if name.endswith(".rs")}
    require(Path(artifact["target"]["src_path"]) in sources,
            f"Compiler dependencies omit the actual target root: {path}")
    return path, sources


def inspect_profile(profile, directory, packages, build):
    """Check the actual command, every legal Cargo root and its exact Rust input paths."""
    terminal_path = directory / "terminal.json"
    events_path = directory / "cargo.jsonl"
    terminal = json.loads(terminal_path.read_bytes(), object_pairs_hook=unique_object)
    target = Path(build.manifest["target"])
    require(terminal["argv"] == command(PROFILES[profile]) and terminal["cwd"] == str(ROOT)
            and terminal["target"] == str(target) and terminal["state"] == "PASSED"
            and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and terminal["log"] == {"path": str(events_path), "sha256": digest(events_path)}
            and not any(terminal[key] for key in ("environment_stop", "runner_error", "external_signal",
                                                   "unretired_group_members_after_leader_exit")),
            f"Missing current strict Cargo terminal for {profile}")
    events = build_events(events_path)
    bench_driver = profile.removeprefix("bench_") if profile.startswith("bench_") else None
    selected = {package_id for package_id, package in packages.items()
                if (profile == "workspace_default"
                    or profile == "workspace_all_features" and package["name"] != BENCHMARK
                    or bench_driver is not None and package["name"] == BENCHMARK)}
    expected = {(package_id, coordinates(target)) for package_id in selected for target in packages[package_id]["targets"]}
    generated = {Path(row["out_dir"]) / "sdk_build_identity.rs" for row in events
                 if row["reason"] == "build-script-executed" and row["package_id"] in packages
                 and packages[row["package_id"]]["name"] == "ng-gateway-sdk"}
    observed, compiled_units, dependency_hashes = set(), set(), {}
    actual_sources = set()
    allocator_owners = set()
    for event in events:
        if event["reason"] != "compiler-artifact" or event["package_id"] not in packages:
            continue
        package = packages[event["package_id"]]
        require(event["manifest_path"] == package["manifest_path"], "Cargo unit has another source owner")
        key = (event["package_id"], coordinates(event["target"]))
        require(key[1] in {coordinates(item) for item in package["targets"]}, f"Undeclared Cargo target: {key!r}")
        if event["package_id"] in selected:
            observed.add(key)
        if bench_driver is not None and package["name"] == BENCHMARK:
            require(event["features"] == [bench_driver], f"Cargo selected another benchmark feature for {profile}")
        dep_file, inputs = dependency_info(event, target)
        require(dep_file not in compiled_units, f"Repeated Cargo unit dependency file in {profile}: {dep_file}")
        compiled_units.add(dep_file)
        dependency_hashes[dep_file.relative_to(target).as_posix()] = digest(dep_file)
        if ROOT / "ng-gateway-sdk/src/measurement.rs" in inputs:
            owner = Path(event["target"]["src_path"]).relative_to(ROOT).as_posix()
            require(owner == "tests/support/src/lib.rs"
                    or (owner == "ng-gateway-sdk/src/lib.rs" and event["profile"]["test"] is True),
                    f"Measurement code entered a product target in {profile}: {owner}")
            allocator_owners.add(owner)
        actual_sources.update(inputs)
    if bench_driver is None:
        require(allocator_owners == {"tests/support/src/lib.rs", "ng-gateway-sdk/src/lib.rs"},
                f"Missing compiler evidence for the SDK and test allocator owners in {profile}")
    require(expected and observed == expected,
            f"{profile} omitted Cargo targets: {sorted(target[1][2] for target in expected - observed)}")
    authored = {ROOT / name for name, sha in build.manifest["inputs_sha256"].items()
                if sha is not None and name.endswith(".rs")}
    unexpected = actual_sources - authored - generated
    require(not unexpected, f"Unclassified Rust compilation inputs in {profile}: {sorted(map(str, unexpected))}")
    return {
        "roots": len(observed), "units": len(compiled_units),
        "authored_sources": len(actual_sources & authored),
        "generated_sdk_sources": len(actual_sources & generated),
        "events_sha256": digest(events_path),
        "dependency_files": dependency_hashes,
    }


def capture(directory, target):
    """Collect compiler evidence in the existing verifier's disposable run directory."""
    directory.mkdir()
    build = BuildReceipt.load(directory, copy_events=False)
    require(build is not None, "Legal Cargo profiles require this run's shared Release")
    packages = metadata()
    for label, selection in PROFILES.items():
        output = directory / label
        output.mkdir()
        terminal = execute(command(selection), output, target, SCOPED_BUILD_TIMEOUT_SECONDS,
                           separate_stderr=True, log_name="cargo.jsonl")
        save(output / "terminal.json", terminal)
        require(terminal["state"] == "PASSED", f"Strict Cargo profile {label} ended {terminal['state']}")
    profiles = {label: inspect_profile(label, directory / label, packages, build) for label in PROFILES}
    save(directory / "profiles.json", {"release": build.identity, "profiles": profiles})
    return {label: {key: value for key, value in row.items() if key != "dependency_files"}
            for label, row in profiles.items()}


def verify(directory):
    """Re-read the raw terminal inputs before either architecture command consumes them."""
    require(directory.is_dir() and directory.resolve() == directory and ROOT in directory.parents,
            "Cargo profile evidence must be in the current workspace")
    path = directory / "profiles.json"
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Cargo profile evidence exceeds its read limit")
    expected = json.loads(path.read_bytes(), object_pairs_hook=unique_object)
    with TemporaryDirectory(dir=directory) as work:
        build = BuildReceipt.load(Path(work), copy_events=False)
    require(build is not None, "No current Release identity for the Cargo inventory")
    packages = metadata()
    profiles = {label: inspect_profile(label, directory / label, packages, build) for label in PROFILES}
    require(expected == {"release": build.identity, "profiles": profiles}, "Current Cargo profile evidence changed")
    return {label: {key: value for key, value in row.items() if key != "dependency_files"}
            for label, row in profiles.items()}


if __name__ == "__main__":
    try:
        require(len(sys.argv) == 2, "Provide one current Cargo profile evidence directory")
        print(json.dumps(verify(ROOT / sys.argv[1])))
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as failure:
        sys.exit(str(failure))
