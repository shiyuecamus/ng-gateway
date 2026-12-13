#!/usr/bin/env python3
"""Qualify the RS006 compiler-path enforcement with real Cargo subprocesses."""
import argparse
import hashlib
import json
import os
import sys
from pathlib import Path
import shutil
import subprocess
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from fixture_inputs import materialize
from architecture.check_compiler_receipts import verify

ROOT = Path(__file__).resolve().parents[3]
FIXTURE = ROOT / "ng-gateway-xtask/tests/fixtures/policy/RS006/compiler"


def execute(workspace, env, *arguments):
    """Capture the actual Cargo terminal status and process output."""
    return subprocess.run(["cargo", *arguments], cwd=workspace, env=env, check=False,
                          capture_output=True, timeout=90)


def qualify(executable, workspace):
    """Compare real compiler invocations with independent expected results."""
    expected = json.loads((FIXTURE / "expected.json").read_bytes())
    materialize(FIXTURE, workspace)
    response = workspace / "audit.rsp"
    response.write_bytes(b"--cap-lints=warn\r\n")
    channel = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT,
                                      text=True, timeout=30).split()[0]
    env = {**os.environ, "RUSTUP_TOOLCHAIN": channel}
    for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS", "CARGO_BUILD_WARNINGS",
                "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CLIPPY_ARGS"):
        env.pop(key, None)
    lock = execute(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    lint_help = workspace / "lint-registry.txt"
    lint_help.write_bytes(subprocess.check_output(["rustc", "-W", "help", "--color=never"],
                                                cwd=workspace, env=env, timeout=30))
    compiler_audit = workspace / "ng-gateway-rustc-audit"
    shutil.copy2(executable, compiler_audit)
    for case in expected:
        name = case["name"]
        operation, *arguments = case["argv"]
        args = [operation, "--locked", "--offline", "--message-format=json", *arguments]
        run = workspace / name
        logs = run / "receipts"
        logs.mkdir(parents=True)
        fixture_env = {**env, **case["environment"], "CARGO_TARGET_DIR": str(run / "control")}
        control = execute(workspace, fixture_env, *args)
        assert control.returncode == 0, (name, control.stderr.decode())
        active_env = {
            **fixture_env, "CARGO_TARGET_DIR": str(run / "observed"),
            "RUSTC_WRAPPER": str(compiler_audit), "NG_GATEWAY_RUSTC_AUDIT_ROOT": str(workspace),
            "NG_GATEWAY_RUSTC_AUDIT_RECEIPTS": str(logs), "NG_GATEWAY_RUSTC_AUDIT_LINTS": str(lint_help),
        }
        result = execute(workspace, active_env, *args)
        should_fail = bool(case["compiler"] or case["clippy"] or case["other"])
        assert (result.returncode != 0) is should_fail, (name, result.stderr.decode())
        records = [json.loads(path.read_bytes()) for path in logs.glob("rustc-*.json")]
        assert len(records) == (1 if should_fail else 2), (name, records, result.stderr)
        for record in records:
            assert record["suite"] == "foundation" and record["package"] == "lint-receipt-fixture"
            assert record["package_directory"] == "" and record["crate_name"] == "lint_receipt_fixture"
            assert Path(record["compiler"]).stem == ("clippy-driver" if operation == "clippy" else "rustc")
            assert record["lint_registry_sha256"] == hashlib.sha256(lint_help.read_bytes()).hexdigest()
            assert [entry["setting"] for entry in record["suppressions"]] == case["compiler"], record
            assert [entry["setting"] for entry in record["clippy_suppressions"]] == case["clippy"], record
            expected_findings = list(case["other"])
            if case["compiler"]:
                expected_findings.append("compiler_lint_suppression")
            if case["clippy"]:
                expected_findings.append("clippy_lint_suppression")
            assert sorted(record["findings"]) == sorted(expected_findings), record
            if name == "response":
                assert record["argument_file_sha256"] == [hashlib.sha256(response.read_bytes()).hexdigest()]
        if should_fail:
            assert b"RS006 rejected the compiler arguments" in result.stderr, result.stderr
        else:
            assert {row["test"] for row in records} == {True, False}, records
            events = [json.loads(line) for line in result.stdout.splitlines()]
            assert sum(event.get("reason") == "compiler-artifact" for event in events) == 2, events
            assert events[-1] == {"reason": "build-finished", "success": True}, events
            raw = run / "cargo-events.jsonl"
            raw.write_bytes(result.stdout)
            verify(raw, logs, lint_help, "clippy-driver" if operation == "clippy" else "rustc",
                   workspace=workspace, target_dir=run / "observed")
        print(f"RS006 compiler fixture {name} matched {len(records)} actual invocation(s)")


def main():
    """Use one owned fixture directory for every controlled compiler invocation."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("xtask", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ng-lint-audit-fixture-") as parent:
        qualify(args.xtask.resolve(strict=True), Path(parent).resolve())


if __name__ == "__main__":
    main()
