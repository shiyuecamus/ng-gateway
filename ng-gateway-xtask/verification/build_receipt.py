#!/usr/bin/env python3.13
"""Freeze one Release build and verify its reuse across the Phase-01 gates."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tomllib
from tempfile import TemporaryDirectory

from check import (DIRECTORY, EXIT_CRITERIA, ROOT, RUST_INPUTS_COMMAND, digest, require, rust_input_names,
                   source_bindings_identity, unique_object)
from execution import MAXIMUM_LOG_BYTES, RECEIPT_ENV, execute, hosted_temp, on_verifier_volume, run_recorded, save

CASE_REGISTRIES = (
    "contracts/contract-cases.json", "contracts/schema-cases.json",
    "system/system-baseline-cases.json", "system/system-current-cases.json",
)
SCOPED_BUILD_TIMEOUT_SECONDS = 30 * 60
WORKSPACE_BUILD_TIMEOUT_SECONDS = 90 * 60
PROTOCOL_TESTS = ROOT / "ng-gateway-xtask" / "tests"
NATIVE_CARGO_EVENTS = "native-cargo-artifacts.stdout"
RELEASE_ARTIFACTS = "artifacts"


def workspace_inputs(log, required):
    """Capture Rust and Cargo inputs from the actual Git delivery tree."""
    status, listing = run_recorded(RUST_INPUTS_COMMAND, log)
    require(status == 0, "Could not enumerate Phase-01 source inputs")
    paths = {ROOT / name for name in rust_input_names(listing.read_bytes())} | required
    result = {}
    for path in sorted(paths):
        relative = path.relative_to(ROOT).as_posix()
        require(path.resolve() == path, f"Phase-01 source is aliased: {relative}")
        if path.is_file():
            result[relative] = digest(path)
        else:
            require(path not in required and not path.exists(), f"Phase-01 input is missing: {relative}")
            result[relative] = None
    return result


def input_paths():
    """Bind the release policy and execution code alongside the build graph."""
    fixtures = DIRECTORY / "fixture-cases.json"
    architecture_cases = json.loads(fixtures.read_bytes(), object_pairs_hook=unique_object)["architecture_rule_cases"]
    return {
        ROOT / "Cargo.toml", ROOT / "Cargo.lock", ROOT / ".cargo/config.toml",
        ROOT / "rust-toolchain.toml", ROOT / ".github/workflows/check-build.yml",
        ROOT / EXIT_CRITERIA, DIRECTORY / "performance/workloads.json",
        ROOT / "ng-gateway-sdk/abi/ng_gateway_plugin_v3.h",
        ROOT / "ng-gateway-sdk/boot-contract",
        DIRECTORY / "release/p01-consumers/northward.toml", DIRECTORY / "release/p01-consumers/southward.toml",
        fixtures, *(ROOT / name for case in architecture_cases for name in case["inputs"]),
        DIRECTORY / "architecture/semantic-queries.json", DIRECTORY / "architecture/native-boundary-reviews.json",
        DIRECTORY / "architecture/vendor-provenance.json",
        DIRECTORY / "architecture/test-layout-queries.json",
        ROOT / "deploy/docker/gateway.Dockerfile",
        *(PROTOCOL_TESTS / name for name in (
            "mqtt_ack_relay.py", "native_protocol_fixtures.py", "public_sdk_journey.py",
            "sdk_abi_layout.py", "sdk_reference_oci.py",
        )),
        *DIRECTORY.rglob("*.py"), *(DIRECTORY / name for name in CASE_REGISTRIES),
    }


def source_identity(inputs):
    """Hash present files identically in the main worktree and a materialized checkout."""
    material = json.dumps({key: value for key, value in inputs.items() if value is not None},
                          sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(material).hexdigest()


def toolchain():
    """Read the actual compiler triplet and version used in this checkout."""
    return subprocess.check_output(["rustc", "-vV"], cwd=ROOT, timeout=15, text=True).strip()


def external_inputs():
    """Bind declared embedded UI and the real XSD validator when present."""
    validator = os.environ.get("NG__GENERAL__ENGINEERING__VALIDATOR_PATH")
    store = os.environ.get("NG_UI_ARTIFACT_STORE")
    return {
        "ui_tree": os.environ.get("NG_UI_ARTIFACT_TREE"),
        "ui_store": str(Path(store).resolve(strict=True)) if store else None,
        "xsd_validator_sha256": digest(Path(validator).resolve(strict=True)) if validator else None,
    }


def build_events(path):
    """Read the actual successful final Cargo event and its artifact list."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Cargo artifacts exceed their evidence size limit")
    rows = [json.loads(line, object_pairs_hook=unique_object) for line in path.read_bytes().splitlines()]
    require(rows and rows[-1] == {"reason": "build-finished", "success": True}
            and sum(row["reason"] == "build-finished" for row in rows) == 1,
            "Cargo artifacts have no unique successful terminal event")
    return rows


def copy_build_prefix(stdout, events):
    """Preserve Cargo's exact build JSON before arbitrary test output."""
    partial = events.with_suffix(".partial")
    with stdout.open("rb") as original, partial.open("xb") as output:
        offset = 0
        while offset < MAXIMUM_LOG_BYTES:
            line = original.readline(MAXIMUM_LOG_BYTES - offset + 1)
            offset += len(line)
            require(line.endswith(b"\n") and offset <= MAXIMUM_LOG_BYTES,
                    "Missing complete Cargo build-finished event before test output")
            row = json.loads(line, object_pairs_hook=unique_object)
            require(isinstance(row, dict), "Invalid message in Cargo build prefix")
            reason = row.get("reason")
            if reason == "build-finished":
                require(set(row) == {"reason", "success"} and type(row["success"]) is bool,
                        "Invalid Cargo build-finished event")
                output.write(line)
                break
            require(reason in {"compiler-artifact", "compiler-message", "build-script-executed"},
                    f"Unexpected Cargo build prefix message: {reason}")
            output.write(line)
        else:
            raise ValueError("Cargo build prefix exceeds its evidence size limit")
    require(not events.exists(), "Cargo build events already exist")
    partial.rename(events)
    return offset, row["success"]


def workspace_test_readback(directory, manifest, events):
    """Validate same-run Cargo evidence without treating a test failure as a build failure."""
    record_path = directory / "workspace-tests.json"
    terminal_path = directory / "cargo-terminal.json"
    stdout = directory / "cargo-test.stdout"
    stderr = directory / "cargo-test.stderr"
    require(digest(record_path) == manifest.get("workspace_tests_sha256"),
            "Workspace test run record changed")
    record = json.loads(record_path.read_bytes(), object_pairs_hook=unique_object)
    terminal = json.loads(terminal_path.read_bytes(), object_pairs_hook=unique_object)
    require(record["schema_version"] == 1 and record["source_sha256"] == manifest["source_sha256"]
            and record["build_finished_success"] is True
            and record["cargo_terminal_sha256"] == digest(terminal_path)
            and record["command_state"] == terminal["state"]
            and record["command_exit_code"] == terminal["exit_code"]
            and terminal["argv"] == manifest["command"]
            and terminal["cwd"] == manifest["root"] and terminal["cargo_build_dir"] == manifest["target"]
            and terminal["target"] == manifest["artifact_target"] == str(directory / RELEASE_ARTIFACTS)
            and terminal["state"] in {"PASSED", "FAILED"}
            and type(terminal["exit_code"]) is int and terminal["exit_code"] >= 0
            and (terminal["exit_code"] == 0) == (terminal["state"] == "PASSED")
            and terminal["external_signal"] is None and terminal["environment_stop"] is None
            and terminal["runner_error"] is None and terminal["unretired_group_members_after_leader_exit"] == [],
            "Invalid workspace test command terminal or source identity")
    require(terminal["log"] == {"path": str(stdout), "sha256": digest(stdout)}
            and terminal["stderr"] == {"path": str(stderr), "sha256": digest(stderr)},
            "Workspace test raw streams changed")
    offset = record["test_stdout_start_bytes"]
    require(type(offset) is int and offset == events.stat().st_size <= MAXIMUM_LOG_BYTES,
            "Invalid workspace test stdout boundary")
    with stdout.open("rb") as original:
        require(original.read(offset) == events.read_bytes(),
                "Selected Cargo events do not match the raw test command")
    build_events(events)


def cargo_selection(full_workspace):
    """Select every registered A3 target and the configuration executable."""
    if full_workspace:
        return ["--workspace", "--exclude", "ng-gateway-bench"]
    packages = {"ng-gateway-bin"}
    targets = {"config_check"}
    for name in CASE_REGISTRIES:
        registry = json.loads((DIRECTORY / name).read_bytes(), object_pairs_hook=unique_object)
        for case in registry["cases"]:
            packages.add(case["package"])
            targets.add(case["target"])
    return [token for package in sorted(packages) for token in ("-p", package)] + [
        "--lib", *(token for name in sorted(targets - {"lib"}) for token in ("--test", name)),
    ]


def project_native_packages(products):
    """Select product cdylibs from the actual workspace Cargo target declarations."""
    packages = {}
    built = set()
    for event in products:
        if event["reason"] != "compiler-artifact" or "cdylib" not in event["target"]["crate_types"]:
            continue
        manifest = Path(event["manifest_path"])
        if not manifest.is_relative_to(ROOT):
            continue
        relative = manifest.relative_to(ROOT)
        if len(relative.parts) != 3 or relative.parts[0] not in {"ng-gateway-northward", "ng-gateway-southward"}:
            continue
        packages[manifest] = tomllib.loads(manifest.read_text())["package"]["name"]
        if not event["profile"]["test"]:
            built.add(manifest)
    return packages, built


def sdk_cohort(products):
    """Read the SDK features and provenance Cargo actually compiled for the host cohort."""
    manifest = str(ROOT / "ng-gateway-sdk/Cargo.toml")
    units = [row for row in products if row["reason"] == "compiler-artifact"
             and row["manifest_path"] == manifest and not row["profile"]["test"]
             and row["target"]["name"] == "ng_gateway_sdk"]
    selections = {(row["package_id"], tuple(sorted(row["features"]))) for row in units}
    require(len(selections) == 1, "Cargo did not compile one shared production SDK feature selection")
    (package, features), = selections
    identities = {dict(row["env"]).get("NG_SDK_BUILD_ID") for row in products
                  if row["reason"] == "build-script-executed" and row["package_id"] == package}
    require(len(identities) == 1, "Cargo did not report one shared SDK build identity")
    identity, = identities
    require(isinstance(identity, str) and len(identity) == 64
            and all(character in "0123456789abcdef" for character in identity),
            "Cargo did not report a valid SDK build identity")
    return features, identity


def build_native_products(directory, target, events, jobs):
    """Keep immutable final cdylibs for the test cohort while sharing Cargo intermediates."""
    packages, _ = project_native_packages(events)
    require(packages, "The workspace Release selected no native product manifests")
    artifacts = directory / RELEASE_ARTIFACTS
    artifacts.mkdir(mode=0o700, exist_ok=True)
    features, identity = sdk_cohort(events)
    sdk_features = ",".join(f"ng-gateway-sdk/{feature}" for feature in features)
    command = ["cargo", "build", "--locked", "--release", "--all-features", "-j", jobs,
               "--message-format=json-render-diagnostics",
               *(("--features", sdk_features) if sdk_features else ()),
               *(part for manifest in sorted(packages) for part in ("-p", packages[manifest]))]
    terminal = execute(command, directory, artifacts, SCOPED_BUILD_TIMEOUT_SECONDS,
                       separate_stderr=True, log_name=NATIVE_CARGO_EVENTS,
                       environment={**os.environ, "CARGO_BUILD_BUILD_DIR": str(target)})
    require(terminal["state"] == "PASSED", f"Production native image build {terminal['state']}: {terminal['exit_code']}")
    logs = directory / NATIVE_CARGO_EVENTS
    products = build_events(logs)
    _, actual = project_native_packages(products)
    require(packages.keys() == actual, "Cargo did not build exactly the registered native products")
    actual_features, actual_identity = sdk_cohort(products)
    require((actual_features, actual_identity) == (features, identity),
            f"Native products used SDK features {actual_features} and identity {actual_identity}. "
            f"The shared Release uses {features} and {identity}")
    selected = [row for row in products if row["reason"] == "compiler-artifact"
                and Path(row["manifest_path"]) in packages and not row["profile"]["test"]]
    return selected, {"native_cargo_events_sha256": digest(logs)}


def prepare_portable_budget(directory, target, sources):
    """Build the independently linked SDK storage witness from the current package bytes."""
    from release.public_release import PACKAGES
    from release.sdk_staging import build_consumer, check_archived_sources, registry

    packages = target / "package"
    try:
        sums = check_archived_sources(packages, sources)
        require((packages / "tmp-registry").is_dir(), "Missing Cargo staging index")
    except (OSError, ValueError, tarfile.TarError):
        command = ["cargo", "package", "--locked", "--offline", "--allow-dirty", "--registry", "crates-io",
                   *(token for package in PACKAGES for token in ("-p", package))]
        status, _ = run_recorded(command, directory / "portable-budget-packages", timeout=SCOPED_BUILD_TIMEOUT_SECONDS)
        require(status == 0, "Current staged SDK archive preparation failed")
        sums = check_archived_sources(packages, sources)
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True, timeout=15).split()[0]
    with TemporaryDirectory(prefix="phase01-portable-budget-") as temp, registry(packages) as (index, read_back):
        require(sums == read_back, "Staged SDK archive checksums changed before independent compilation")
        image, build = build_consumer("budget", Path(temp).resolve() / "consumer", index, sums, compiler,
                                     target=directory / RELEASE_ARTIFACTS, intermediates=target)
    require(sums == check_archived_sources(packages, sources), "Staged SDK archive checksums changed while building")
    return image, {"image": str(image), **build}


def prepare(directory, full_workspace, *, run_tests=False):
    """Record one actual Release build and optionally its normal Cargo test execution."""
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
    require(on_verifier_volume(directory, target), "Hosted build receipt must be on the job volume")
    required = input_paths()
    snapshot = workspace_inputs(directory / "source-before", required)
    compiler, external, bindings = toolchain(), external_inputs(), source_bindings_identity()
    mode = "--no-fail-fast" if run_tests else "--no-run"
    jobs = os.environ.get("CARGO_BUILD_JOBS", "2")
    command = ["cargo", "test", "--locked", "--release", "--all-features", "-j", jobs, mode,
               "--message-format=json-render-diagnostics", *cargo_selection(full_workspace)]
    timeout = WORKSPACE_BUILD_TIMEOUT_SECONDS if full_workspace else SCOPED_BUILD_TIMEOUT_SECONDS
    events = directory / "cargo-artifacts.stdout"
    log = "cargo-test.stdout" if run_tests else events.name
    artifacts = directory / RELEASE_ARTIFACTS
    artifacts.mkdir(mode=0o700)
    terminal = execute(command, directory, artifacts, timeout, separate_stderr=True, log_name=log,
                       environment={**os.environ, "CARGO_BUILD_BUILD_DIR": str(target)})
    terminal["cargo_build_dir"] = str(target)
    terminal_path = directory / "cargo-terminal.json"
    save(terminal_path, terminal)
    source = source_identity(snapshot)
    test_record = directory / "workspace-tests.json"
    if run_tests:
        require(terminal["state"] in {"PASSED", "FAILED"}
                and type(terminal["exit_code"]) is int and terminal["exit_code"] >= 0,
                f"Workspace Cargo test {terminal['state']} (exit {terminal['exit_code']}). See {terminal_path}")
        offset, success = copy_build_prefix(directory / log, events)
        save(test_record, {
            "schema_version": 1, "source_sha256": source,
            "cargo_terminal_sha256": digest(terminal_path), "build_finished_success": success,
            "test_stdout_start_bytes": offset, "command_state": terminal["state"],
            "command_exit_code": terminal["exit_code"],
        })
        if not success:
            require(terminal["exit_code"] != 0, "Cargo exited successfully after a failed build")
            return terminal["exit_code"]
    else:
        require(terminal["state"] == "PASSED",
                f"Release build {terminal['state']} (exit {terminal['exit_code']}). See {terminal_path}")
        require(Path(terminal["stderr"]["path"]).stat().st_size <= MAXIMUM_LOG_BYTES,
                "Release Cargo diagnostics exceed their evidence size limit")
    products = build_events(events)
    native, native_build = build_native_products(directory, target, products, jobs) if full_workspace else (products, {})
    paths = {Path(row["executable"]) for row in products if row.get("executable")}
    images = {Path(name) for row in native if row["reason"] == "compiler-artifact" and not row["profile"]["test"]
              and "cdylib" in row["target"]["crate_types"] for name in row["filenames"]
              if Path(name).suffix in {".so", ".dylib", ".dll"}}
    if full_workspace:
        try:
            fixture_image, fixture_build = prepare_portable_budget(directory, target, snapshot)
            images.add(fixture_image)
        except (OSError, KeyError, TypeError, ValueError, tarfile.TarError, subprocess.SubprocessError) as error:
            fixture_build = {"detail": str(error).replace(str(ROOT) + "/", "")}
        native_build["portable_budget"] = fixture_build
    require(paths, "Release build did not produce executable artifacts")
    for row in products:
        if not row.get("executable"):
            continue
        path = Path(row["executable"])
        owner = target / "release/deps" if row["profile"]["test"] else artifacts / "release"
        require(path.resolve(strict=True) == path and path.is_file() and path.parent == owner,
                f"Cargo executable is outside its selected Release output: {path}")
    native_release = (directory / RELEASE_ARTIFACTS if full_workspace else target) / "release"
    for image in images:
        require(image.resolve(strict=True) == image and image.is_file()
                and (image.parent == native_release if full_workspace else native_release in image.parents),
                f"Cargo image is outside the selected native Release: {image}")
    binaries = {str(path): digest(path) for path in sorted(paths)}
    native_images = {str(path): digest(path) for path in sorted(images)}
    require(snapshot == workspace_inputs(directory / "source-after", required)
            and compiler == toolchain() and external == external_inputs()
            and bindings == source_bindings_identity(),
            "Phase-01 inputs changed during the Release build")
    manifest = {
        "schema_version": 1, "phase": "P01", "root": str(ROOT), "target": str(target),
        "artifact_target": str(artifacts), "source_scope": "workspace_rust_and_cargo", "inputs_sha256": snapshot,
        "source_sha256": source, "cargo_lock_sha256": snapshot["Cargo.lock"],
        "toolchain": compiler, "external_inputs": external, "profile": "release",
        "source_bindings_sha256": bindings,
        "feature_selection": "all-features", "command": command,
        "cargo_events_sha256": digest(events), "executables_sha256": binaries,
        "native_images_sha256": native_images, **native_build,
    }
    if run_tests:
        manifest["workspace_tests_sha256"] = digest(test_record)
        workspace_test_readback(directory, manifest, events)
    save(directory / "build-receipt.json", manifest)
    print(f"Produced {len(binaries)} Release executables from {manifest['source_sha256']}")
    return terminal["exit_code"]


class BuildReceipt:
    """A current, immutable source and executable selection from one Cargo build."""

    def __init__(self, path, events, manifest):
        self.path, self.events, self.manifest = path, events, manifest
        self.identity = {
            "receipt_sha256": digest(path),
            "scope": "shared_release_build",
            "artifact_target": manifest["artifact_target"],
            **{key: manifest[key] for key in ("source_sha256", "cargo_lock_sha256", "toolchain",
                                             "profile", "feature_selection", "cargo_events_sha256",
                                             "external_inputs", "source_bindings_sha256")},
        }

    @classmethod
    def load(cls, output, *, copy_events=True):
        """Match the job or local release batch with the currently running verifier."""
        requested, temporary = os.environ.get(RECEIPT_ENV), hosted_temp()
        if not requested:
            require(temporary is None, f"Hosted Phase-01 requires {RECEIPT_ENV}")
            return None
        path = Path(requested).resolve(strict=True)
        target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
        require(on_verifier_volume(path, target),
                "Hosted Phase-01 build receipt escaped the job volume")
        require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Release receipt exceeds its evidence size limit")
        data = json.loads(path.read_bytes(), object_pairs_hook=unique_object)
        require(data["schema_version"] == 1 and data["phase"] == "P01" and data["root"] == str(ROOT)
                and data["target"] == str(target)
                and data["profile"] == "release" and data["feature_selection"] == "all-features",
                "Release receipt belongs to another workspace, target or profile")
        require(data["artifact_target"] == str(path.with_name(RELEASE_ARTIFACTS)),
                "Release products escaped their producing receipt")
        require(data["toolchain"] == toolchain() and data["external_inputs"] == external_inputs(),
                "Release receipt toolchain or external inputs changed")
        require(data["source_bindings_sha256"] == source_bindings_identity(),
                "Release receipt source item bindings changed")
        current = workspace_inputs(output / "bundle-source", input_paths())
        require(data["inputs_sha256"] == current and data["source_sha256"] == source_identity(current)
                and data["cargo_lock_sha256"] == current["Cargo.lock"],
                "Release receipt source files or Cargo.lock changed")
        events = path.with_name("cargo-artifacts.stdout")
        require(digest(events) == data["cargo_events_sha256"], "Release Cargo artifact events changed")
        if "workspace_tests_sha256" in data or "--no-fail-fast" in data.get("command", ()):
            workspace_test_readback(path.parent, data, events)
        readback = cls(path, events, data)
        if copy_events:
            shutil.copyfile(events, output / "cargo-artifacts.stdout")
        return readback

    def verify_executables(self, binaries):
        """Check the selected bytes and immutable receipt after the real test calls."""
        require(all(self.manifest["executables_sha256"].get(str(path)) == sha for path, sha in binaries.items()),
                "An executable differs from the recorded Release build")
        require(digest(self.path) == self.identity["receipt_sha256"]
                and digest(self.events) == self.identity["cargo_events_sha256"]
                and self.manifest["external_inputs"] == external_inputs()
                and self.identity["source_bindings_sha256"] == source_bindings_identity(),
                "Release build receipt, artifact events or external inputs changed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--workspace", action="store_true")
    parser.add_argument("--run-tests", action="store_true")
    args = parser.parse_args()
    if args.run_tests and not args.workspace:
        parser.error("--run-tests requires --workspace")
    try:
        directory = args.output.resolve()
        directory.mkdir(parents=True)
        return prepare(directory, args.workspace, run_tests=args.run_tests)
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Phase-01 build receipt failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
