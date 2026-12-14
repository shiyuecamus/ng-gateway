#!/usr/bin/env python3.13
"""Freeze one Release build and verify its reuse across the foundation gates."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory

from catalogue import ABI_HEADER, PACKAGES, REGISTRY, catalogue
from evidence import (DIRECTORY, ROOT, RUST_INPUTS_COMMAND, digest, require, rust_input_names,
                   evaluate, unique_object)
from execution import MAXIMUM_LOG_BYTES, RECEIPT_ENV, execute, hosted_temp, on_verifier_volume, run_recorded, save

SCOPED_BUILD_TIMEOUT_SECONDS = 30 * 60
WORKSPACE_BUILD_TIMEOUT_SECONDS = 90 * 60
PROTOCOL_TESTS = ROOT / "ng-gateway-xtask" / "tests"
NATIVE_CARGO_EVENTS = "native-cargo-artifacts.stdout"
RELEASE_ARTIFACTS = "artifacts"


def workspace_inputs(log, required):
    """Capture Rust and Cargo inputs from the actual Git delivery tree."""
    status, listing = run_recorded(RUST_INPUTS_COMMAND, log)
    require(status == 0, "Could not enumerate foundation source inputs")
    paths = {ROOT / name for name in rust_input_names(listing.read_bytes())} | required
    result = {}
    for path in sorted(paths):
        relative = path.relative_to(ROOT).as_posix()
        require(path.resolve() == path, f"foundation source is aliased: {relative}")
        if path.is_file():
            result[relative] = digest(path)
        else:
            require(path not in required and not path.exists(), f"foundation input is missing: {relative}")
            result[relative] = None
    return result


def input_paths():
    """Bind the release policy and execution code alongside the build graph."""
    fixtures = DIRECTORY / "fixture-cases.json"
    architecture_cases = json.loads(fixtures.read_bytes(), object_pairs_hook=unique_object)["architecture_rule_cases"]
    return {
        ROOT / "Cargo.toml", ROOT / "Cargo.lock", ROOT / ".cargo/config.toml", ROOT / ".gitattributes",
        *(file for file in (ROOT / "ng-gateway-protocols/iec61850/assets").rglob("*") if file.is_file()),
        ROOT / "rust-toolchain.toml", ROOT / ".github/workflows/check-build.yml",
        DIRECTORY / "performance/workloads.json",
        DIRECTORY / "system/requirements.txt",
        ROOT / "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker-time-requirements.txt",
        ROOT / "ng-gateway-protocols/iec61850/tests/fixtures/run_named_type_proxy.py",
        ROOT / "ng-gateway-protocols/iec61850/tests/fixtures/generate_named_type_vectors.py",
        ROOT / "ng-gateway-sdk" / ABI_HEADER,
        ROOT / "ng-gateway-sdk/boot-contract",
        fixtures, *(ROOT / name for case in architecture_cases for name in case["inputs"]),
        DIRECTORY / "architecture/semantic.toml", DIRECTORY / "architecture/native-cases.toml",
        DIRECTORY / "architecture/vendor-provenance.json",
        ROOT / "deploy/docker/gateway.Dockerfile",
        *(PROTOCOL_TESTS / name for name in (
            "mqtt_ack_relay.py", "native_protocol_fixtures.py", "public_sdk_journey.py",
            "sdk_reference_oci.py", "fixtures/peers/budget_host.c",
        )),
        *DIRECTORY.rglob("*.py"), *REGISTRY.parent.glob("*.rs"),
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
    """Deserialize the Cargo stream in Rust and bind it to this exact file."""
    before = digest(path)
    events = evaluate("cargo_events", path=str(path))
    require(before == digest(path), "Cargo events changed during consumption")
    return events


def cargo_selection(full_workspace):
    """Select every registered A3 target and the configuration executable."""
    if full_workspace:
        return ["--workspace", "--exclude", "ng-gateway-bench"]
    packages = {"ng-gateway-bin"}
    targets = {"config_check"}
    for suite in ("contracts", "schema", "foundation"):
        for case in catalogue(suite):
            packages.add(case["package"])
            targets.add(case["target"])
    return [token for package in sorted(packages) for token in ("-p", package)] + [
        "--lib", *(token for name in sorted(targets - {"lib"}) for token in ("--test", name)),
    ]


def build_native_products(directory, target, events, jobs):
    """Keep immutable final cdylibs for the test cohort while sharing Cargo intermediates."""
    host = evaluate("native_build", products=events, target=str(target))
    artifacts = directory / RELEASE_ARTIFACTS
    artifacts.mkdir(mode=0o700, exist_ok=True)
    sdk_features = ",".join(f"ng-gateway-sdk/{feature}" for feature in host["features"])
    command = ["cargo", "build", "--locked", "--release", "--all-features", "-j", jobs,
               "--message-format=json-render-diagnostics",
               *(("--features", sdk_features) if sdk_features else ()),
               *(part for name in host["packages"].values() for part in ("-p", name))]
    terminal = execute(command, directory, artifacts, SCOPED_BUILD_TIMEOUT_SECONDS,
                       separate_stderr=True, log_name=NATIVE_CARGO_EVENTS,
                       environment={**os.environ, "CARGO_BUILD_BUILD_DIR": str(target)})
    require(terminal["state"] == "PASSED", f"Production native image build {terminal['state']}: {terminal['exit_code']}")
    logs = directory / NATIVE_CARGO_EVENTS
    products = build_events(logs)
    selected = [products[i] for i in evaluate("native_build", products=products, host=host, target=str(target))]
    return selected, {"native_cargo_events_sha256": digest(logs)}


def prepare_portable_budget(directory, target, sources):
    """Build the independently linked SDK storage witness from the current package bytes."""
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
    with TemporaryDirectory(prefix="foundation-portable-budget-") as temp, registry(packages) as (index, read_back):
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
    compiler, external, bindings = toolchain(), external_inputs(), evaluate("bindings")["sha256"]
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
        offset, success = evaluate("cargo_prefix", stdout=str(directory / log), events=str(events))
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
    manifest = {
        "schema_version": 1, "suite": "foundation", "root": str(ROOT), "target": str(target),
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
    evaluate("release_inputs", directory=str(directory), manifest=manifest, require_workspace=run_tests,
             current=workspace_inputs(directory / "source-after", required), external=external_inputs())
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
            require(temporary is None, f"Hosted foundation requires {RECEIPT_ENV}")
            return None
        path = Path(requested).resolve(strict=True)
        target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
        require(on_verifier_volume(path, target),
                "Hosted foundation build receipt escaped the job volume")
        require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Release receipt exceeds its evidence size limit")
        data = json.loads(path.read_bytes(), object_pairs_hook=unique_object)
        evaluate("release_inputs", directory=str(path.parent), manifest=data, external=external_inputs(),
                 current=workspace_inputs(output / "bundle-source", input_paths()))
        events = path.with_name("cargo-artifacts.stdout")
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
                and self.identity["source_bindings_sha256"] == evaluate("bindings")["sha256"],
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
        parser.exit(1, f"foundation build receipt failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
