"""Verify the current Native test that compiles and loads both template roles."""

import hashlib
import os
from pathlib import Path

from build_receipt import build_events, toolchain
from check import digest as file_digest, require
from command_receipt import read_json
from rust_cases import verify_case

TEMPLATE = "tests/support/src/identity/native_plugin_identity.rs"
IDENTITY = "tests/support/src/identity.rs"
MANIFEST = "ng-gateway-native/Cargo.toml"
TEST = "ng-gateway-native/tests/plugin_identity_gate.rs"
CASE = "each_role_accepts_identity"
INPUTS = {
    TEMPLATE, IDENTITY, MANIFEST, TEST, "Cargo.toml", "Cargo.lock", "rust-toolchain.toml",
    "tests/support/Cargo.toml", "tests/support/src/lib.rs", "ng-gateway-sdk/src/ffi/abi.rs",
    "ng-gateway-sdk/abi/ng_gateway_plugin_v2.h", "ng-gateway-sdk/build.rs", "ng-gateway-sdk/Cargo.toml",
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def verify_identity_template(root, path):
    """Bind both materializations and their retirement to the real current test terminal."""
    target = Path(os.environ.get("CARGO_TARGET_DIR") or root / "target").resolve()
    catalogue = root / path
    require(catalogue.is_relative_to(target) and catalogue.resolve(strict=True) == catalogue,
            "Identity case catalogue is outside the current target")
    data = read_json(catalogue)
    declaration = {"package": "ng-gateway-native", "target": "plugin_identity_gate", "source": TEST, "case": CASE}
    entries = [row["witness"] for row in data["cases"] if row["declaration"] == declaration]
    require(data["schema_version"] == 1 and len(entries) == 1, "Missing the exact current identity test terminal")
    witness, = entries

    def artifact(record):
        file = root / record["path"]
        require(file.is_relative_to(target) and file.resolve(strict=True) == file and file.is_file()
                and file_digest(file) == record["sha256"], f"Unbound identity case artifact: {file.name}")
        return file

    build_path = artifact(witness["build"])
    build = read_json(build_path)
    events = artifact(data["cargo_events"])
    current = {name: file_digest(root / name) for name in INPUTS}
    require(build["root"] == str(root) and build["target"] == str(target) and build["profile"] == "release"
            and build["feature_selection"] == "all-features" and build["toolchain"] == toolchain()
            and build["cargo_events_sha256"] == data["cargo_events"]["sha256"]
            and all(build["inputs_sha256"].get(name) == sha for name, sha in current.items()),
            "Identity test has stale source, Cargo or compiler inputs")
    executable = artifact(witness["executable"])
    units = [row for row in build_events(events) if row["reason"] == "compiler-artifact"
             and row["profile"]["test"] and row.get("executable") == str(executable)
             and row["manifest_path"] == str(root / MANIFEST) and row["target"]["src_path"] == str(root / TEST)
             and row["target"]["kind"] == ["test"] and row["target"]["name"] == "plugin_identity_gate"]
    require(len(units) == 1 and executable.parent == target / "release/deps"
            and build["executables_sha256"].get(str(executable)) == witness["executable"]["sha256"],
            "Identity test did not run its current Native Cargo unit")
    terminal_path = artifact(witness["terminal"])
    terminal = read_json(terminal_path)
    log = artifact(terminal["log"])
    owned = terminal_path.parent / "fixture-runtime"
    require(witness["case"] == CASE and terminal["argv"] == [str(executable), CASE, "--exact", "--test-threads=1"]
            and terminal["state"] == "PASSED" and terminal["exit_code"] == 0
            and terminal["cwd"] == str(root) and terminal["target"] == str(target)
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit"))
            and terminal.get("fixture_runtime_retired") is True and owned.resolve(strict=True) == owned
            and not any(owned.iterdir()) and verify_case(log, CASE),
            "Identity template compilers or fixture owners did not retire after the exact test")
    return current
