#!/usr/bin/env python3
"""Validate the current engineering obligations and their executable evidence."""
import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path

from source_policy import MIGRATED_CALLERS, OBLIGATIONS, RETIRED

DIRECTORY = Path(__file__).resolve().parent
ROOT = DIRECTORY.parents[1]
PLAN_RULES = {f"{prefix}{index:03d}"
              for prefix, count in (("AR", 9), ("RS", 8), ("FD", 7), ("CT", 8))
              for index in range(2 if prefix == "FD" else 1, count + 1)}
PLAN_INVARIANTS = {f"INV{index:02d}" for index in range(1, 16)}
PLAN_SOURCE_ITEMS = {f"T{index:02d}" for index in [
    *range(3, 12), 14, 16, 19, 32, 50, 54, *range(57, 61), 65,
]}
COMMANDS_BY_GATE = {
    "architecture": "cargo xtask verify architecture --format json",
    "audit": "cargo xtask verify architecture --format json --require-reviewed",
    "contracts": "cargo xtask verify contracts",
    "config": "cargo xtask verify config",
    "schema": "cargo xtask verify schema",
    "system": "cargo xtask verify system --suite foundation",
    "performance": "cargo xtask verify performance --suite gateway --comparison foundation",
}
PLAN_COMMANDS = set(COMMANDS_BY_GATE.values())
RUN_SCOPES = {
    "config": "deployed_configuration",
    "schema": "current_boot_schema",
    "contracts": "current_wire_contracts",
    "system": "current_registered_baseline_cases",
}
SHA256 = re.compile(r"[0-9a-f]{64}")
RUST_INPUTS_COMMAND = (
    "git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--",
    "*.rs", "*Cargo.toml", "*Cargo.lock", ".cargo/config", ".cargo/config.toml",
    "rust-toolchain.toml",
)


def require(condition, reason):
    """Fail closed with an actionable message."""
    if not condition:
        raise ValueError(reason)


def exact_keys(actual, expected, identity):
    """Detect deleted, duplicated, or unexpectedly substituted obligations."""
    actual = list(actual)
    require(len(actual) == len(set(actual)), f"Duplicate {identity}")
    changed = set(actual) ^ expected
    require(not changed, f"{identity} differs from approved V2: {sorted(changed)}")


def evidence_path(relative):
    """Resolve a source path within the current repository."""
    require(isinstance(relative, str) and relative, "Missing evidence path")
    name = Path(relative)
    require(not name.is_absolute() and ".." not in name.parts, f"Invalid source path: {relative}")
    destination = (ROOT / name).resolve()
    require(ROOT in destination.parents, f"Evidence path escapes the workspace: {name}")
    return destination


def digest(path):
    """Compute an exact input digest."""
    sha = hashlib.sha256()
    with path.open("rb") as contents:
        for block in iter(lambda: contents.read(128 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


def rust_input_names(output):
    """Decode the exact Git manifest used by the executable verification commands."""
    names = output.split(b"\0")
    require(names[-1] == b"" and len(names) > 1, "Git source inventory is missing or incomplete")
    return {name.decode("utf-8") for name in names[:-1]}


def source_items():
    """Derive a single responsibility map. No progress record can certify a test."""
    exact_keys(OBLIGATIONS, PLAN_SOURCE_ITEMS, "source obligation assignments")
    items = {}
    for identity, (owner, definition, caller, gates) in OBLIGATIONS.items():
        bindings = {}
        for role, (relative, fragment) in (("definition", definition), ("caller", caller)):
            path = evidence_path(relative)
            require(path == ROOT / relative and path.is_file() and path.read_text().count(fragment) == 1,
                    f"{identity} {role} is absent, redirected or ambiguous: {relative}")
            bindings[role] = {"path": relative, "fragment": fragment}
        retired = list(RETIRED.get(identity, ()))
        for relative in retired:
            path = ROOT / relative
            require(not path.exists() and not path.is_symlink(), f"{identity} retained old definition {relative}")
        items[identity] = {**bindings, "owner": owner, "retired_paths": retired, "gates": gates,
                           "migrated_callers": [bindings["caller"]] if identity in MIGRATED_CALLERS else []}
    return items


def source_bindings_identity():
    return hashlib.sha256(json.dumps(source_items(), sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def gate_source_items(gate, observed):
    """Report scoped results and refuse omissions or failures of assigned scenarios."""
    mapped = []
    missing = []
    for identity, row in source_items().items():
        scenarios = row["gates"].get(gate)
        if scenarios is None:
            continue
        results = []
        for case in scenarios:
            result = observed.get(case, {"state": "MISSING"})
            if result["state"] != "PASSED" or not SHA256.fullmatch(result.get("artifact_sha256", "")):
                missing.append(f"{identity}/{case}")
            results.append({"scenario": case, **result})
        mapped.append({"id": identity, **{k: v for k, v in row.items() if k != "gates"}, "scenarios": results})
    require(mapped, f"No approved source item is assigned to {gate}")
    return mapped, missing


def require_complete():
    """Only the current command outcomes can establish qualification."""
    from current_results import verify

    verify(required=True)


def check_resource_bindings():
    """Detect changed AR008 inputs before starting the long compiler and runtime batch."""
    registry = json.loads((DIRECTORY / "architecture/resource-contracts.json").read_bytes(), object_pairs_hook=unique_object)
    changed = []
    for site in registry["sites"]:
        for relative, expected in site["source_sha256"].items():
            path = evidence_path(relative)
            if not path.is_file() or digest(path) != expected:
                changed.append(f"{site['file']} ({relative})")
    require(not changed, "AR008 resource ownership inputs changed: " + ", ".join(changed))


def unique_object(pairs):
    """Reject duplicate JSON fields, including duplicate rule and invariant IDs."""
    result = {}
    for name, value in pairs:
        require(name not in result, f"Duplicate input field: {name}")
        result[name] = value
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify-bindings", action="store_true", help="Check required definitions and callers")
    parser.add_argument("--verify-evidence", action="store_true", help="Check recorded command inputs")
    parser.add_argument("--require-complete", action="store_true", help="Require complete current results")
    runs = parser.add_mutually_exclusive_group()
    runs.add_argument("--run", action="store_true", help="Execute the complete foundation gate")
    runs.add_argument("--qualify-architecture", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        check_resource_bindings()
        source_bindings_identity()
        if args.qualify_architecture:
            from current_results import qualify_architecture

            qualify_architecture()
            return
        if args.run:
            from current_results import capture, require_complete_commands

            require_complete_commands(capture())
        if args.require_complete:
            require_complete()
        elif args.verify_evidence:
            from current_results import verify

            require(verify() is not None, "Current results are missing")
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
        parser.exit(1, f"Verification failed: {failure}\n")
    print(f"Coverage: {len(PLAN_SOURCE_ITEMS)} source obligations, {len(PLAN_RULES)} rules, "
          f"{len(PLAN_INVARIANTS)} invariants, {len(PLAN_COMMANDS)} commands")


if __name__ == "__main__":
    main()
