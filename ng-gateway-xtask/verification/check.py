#!/usr/bin/env python3
"""Validate the Phase-01 ledger and optionally check its local evidence."""
import argparse
import hashlib
import json
import re
import subprocess
from collections import Counter
from pathlib import Path

from source_policy import MIGRATED_CALLERS, OBLIGATIONS, RETIRED

DIRECTORY = Path(__file__).resolve().parent
ROOT = DIRECTORY.parents[1]
PLAN_RULES = {f"{prefix}{index:03d}"
              for prefix, count in (("AR", 9), ("RS", 8), ("FD", 7), ("CT", 8))
              for index in range(1, count + 1)}
CONVENTION_RULES = {
    "01": {"AR005", "FD005"},
    "02": {"AR005", "AR007"},
    "03": {"RS001"},
    "04": {"RS002", "RS003", "RS004"},
    "05": {"FD002", "FD003"},
    "06": {"FD004", "FD007"},
    "07": {"FD005"},
    "08": {"FD001"},
    "09": {"RS005", "RS006", "CT005"},
    "10": {"RS007"},
    "11": {"RS008"},
}
PLAN_INVARIANTS = {f"INV{index:02d}" for index in range(1, 16)}
PLAN_SOURCE_ITEMS = {f"T{index:02d}" for index in [
    *range(3, 12), 14, 16, 19, 32, 50, 54, *range(57, 61), 65,
]}
COMMANDS_BY_GATE = {
    "architecture": "cargo xtask architecture check --format json",
    "audit": "cargo xtask architecture audit-functions --format json --require-reviewed",
    "contracts": "cargo xtask contracts check",
    "config": "cargo xtask config check",
    "schema": "cargo xtask schema verify",
    "system": "cargo xtask system verify --phase P01",
    "performance": "cargo xtask performance run --phase P01",
}
PLAN_COMMANDS = set(COMMANDS_BY_GATE.values())
REQUIRED_P01_WORK = {
    "P01.A1.1", "P01.A1.2", "P01.A1.3", "P01.A2", "P01.A3", "P01.B1", "P01.B2",
    "P01.C1", "P01.C2", "P01.D1", "P01.D2", "P01.D3", "P01.D3.product-version-contract",
}
MANDATORY_WORK = {f"P00.{n}" for n in range(1, 11)} | REQUIRED_P01_WORK
EFFECTIVE_PHASE_SCOPE = "ng-gateway-xtask/verification/release/platform-and-release-scope.md"
SCOPE_APPROVAL_COMMIT = "51944fdf1240f6549b9e3b91f0a505e138d261b4"
SCOPE_APPROVAL_BLOB = "4f404a4b38db20b5efe4df5b2611c0d2f69ea726"
EXIT_CRITERIA = "ng-gateway-xtask/verification/exit-criteria.md"
PLATFORM_HANDOFF_DOC = "deploy/sdk-release-and-platform-validation.md"
PLATFORM_HANDOFF_OBLIGATIONS = {"four_platform_final_build_runtime", "dedicated_four_platform_ci"}
PUBLIC_SDK_PACKAGES = {"ng-gateway-error", "ng-gateway-models", "ng-gateway-plugin-wire", "ng-gateway-sdk"}
PUBLIC_SDK_LINUX_TARGETS = {"linux/arm64", "linux/amd64"}
PRODUCT_VERSION_WORK = "P01.D3.product-version-contract"
STATES = {"planned", "active", "waiting", "verified"}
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
    """Resolve a ledger path within the current repository."""
    require(isinstance(relative, str) and relative, "Missing evidence path")
    name = Path(relative)
    require(not name.is_absolute() and ".." not in name.parts, f"Invalid ledger path: {relative}")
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


def check_references(references, verify_evidence):
    """Validate each reference before using the ledger to claim closure."""
    for relative in references:
        path = evidence_path(relative)
        if verify_evidence:
            require(path.is_file(), f"Missing local evidence: {relative}")


def rust_input_names(output):
    """Decode the exact Git manifest used by the executable verification commands."""
    names = output.split(b"\0")
    require(names[-1] == b"" and len(names) > 1, "Git source inventory is missing or incomplete")
    return {name.decode("utf-8") for name in names[:-1]}


def read_ledger():
    """Read the approved delivery records without accepting duplicate keys."""
    return json.loads((DIRECTORY / "ledger.json").read_bytes(), object_pairs_hook=unique_object)


def binding_digest(items):
    """Hash declared source responsibilities independently of progress notes."""
    fields = ("owner", "deliverable", "definition", "caller", "caller_state", "retired_paths", "gates")
    data = json.dumps({key: {field: row[field] for field in fields} for key, row in items.items()},
                      sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(data.encode()).hexdigest()


def check_source_items(ledger, verify_files=False, verify_evidence=False):
    """Bind every approved source item to its own caller and verification cases."""
    items = ledger["source_items"]
    exact_keys(items, PLAN_SOURCE_ITEMS, "source item set")
    exact_keys(OBLIGATIONS, PLAN_SOURCE_ITEMS, "source obligation assignment set")
    for identity, row in items.items():
        owner, definition, caller, gates = OBLIGATIONS[identity]
        require(row["owner"] == owner
                and isinstance(row["deliverable"], str) and row["deliverable"].strip(),
                f"Source item {identity} has an empty deliverable or the wrong owner")
        require(row["state"] in STATES and isinstance(row["remaining"], list)
                and all(isinstance(note, str) and note.strip() for note in row["remaining"])
                and bool(row["remaining"]) == (row["state"] != "verified"),
                f"Source item {identity} has no recorded exit evidence or remaining work")
        require(row["gates"] == {name: list(cases) for name, cases in gates.items()},
                f"Source item {identity} has another item's verification cases")
        require(row["retired_paths"] == list(RETIRED.get(identity, ()))
                and row["caller_state"] == ("migrated" if identity in MIGRATED_CALLERS else "existing"),
                f"Source item {identity} has the wrong migration declaration")
        for role, (relative, fragment) in (("definition", definition), ("caller", caller)):
            binding = row[role]
            require(binding["path"] == relative and binding["fragment"] == fragment,
                    f"Source item {identity} has the wrong {role}")
            path = evidence_path(relative)
            if verify_files:
                require(path == ROOT / relative and path.is_file(),
                        f"Source item {identity} {role} is missing or aliased: {relative}")
                require(path.read_text().count(fragment) == 1,
                        f"Source item {identity} {role} has no unique occurrence: {relative}")
        if verify_files:
            for relative in row["retired_paths"]:
                path = ROOT / relative
                require(not path.exists() and not path.is_symlink(),
                        f"Source item {identity} has a retained old definition: {relative}")
        check_references(row.get("evidence", []), verify_evidence)


def source_bindings_identity():
    """Hash the declared source responsibilities, independently of progress notes."""
    ledger = read_ledger()
    check_source_items(ledger, verify_files=True)
    return binding_digest(ledger["source_items"])


def gate_source_items(gate, observed):
    """Report scoped results and refuse omissions or failures of assigned scenarios."""
    ledger = read_ledger()
    check_source_items(ledger, verify_files=True)
    mapped = []
    missing = []
    for identity, row in ledger["source_items"].items():
        scenarios = row["gates"].get(gate)
        if scenarios is None:
            continue
        results = []
        for case in scenarios:
            result = observed.get(case, {"state": "MISSING"})
            if result["state"] != "PASSED" or not SHA256.fullmatch(result.get("artifact_sha256", "")):
                missing.append(f"{identity}/{case}")
            results.append({"scenario": case, **result})
        mapped.append({"id": identity, "owner": row["owner"], "deliverable": row["deliverable"],
                       "definition": row["definition"], "caller": row["caller"],
                       "migrated_callers": [row["caller"]] if row["caller_state"] == "migrated" else [],
                       "retired_paths": row["retired_paths"], "scenarios": results,
                       "state": row["state"], "remaining": row["remaining"]})
    require(mapped, f"No approved source item is assigned to {gate}")
    return mapped, missing


def verify_scope_amendment(amendment):
    """Retain the approved Git bytes and verify their one relocated documentation link."""
    git = ["git", "--no-replace-objects"]
    tree = subprocess.check_output([*git, "ls-tree", "-rz", SCOPE_APPROVAL_COMMIT], cwd=ROOT, timeout=30)
    expected = b"100644 blob " + SCOPE_APPROVAL_BLOB.encode()
    filename = b"/platform-and-release-scope.md"
    entries = (row.partition(b"\t") for row in tree.split(b"\0"))
    matching = [name for metadata, _, name in entries
                if metadata == expected and name.endswith(filename)]
    require(len(matching) == 1, "Approved platform and release scope blob is absent from its Git tree")
    approved = subprocess.check_output([*git, "cat-file", "blob", SCOPE_APPROVAL_BLOB], cwd=ROOT, timeout=30)
    require(hashlib.sha256(approved).hexdigest() == amendment["sha256"],
            "Approved platform and release scope checksum differs from its Git blob")
    old_link = b"](exit-criteria.md)"
    new_link = b"](../exit-criteria.md)"
    require(approved.count(old_link) == 1
            and evidence_path(amendment["path"]).read_bytes() == approved.replace(old_link, new_link, 1),
            "Approved platform and release scope differs beyond its reviewed link relocation")


def check_effective_scope(ledger, verify_evidence=False, *, required=False):
    """Validate the current platform, release and engineering exit scope."""
    amendment = ledger["authority"].get("release_and_platform_scope_amendment")
    if amendment is None:
        require(not required, "Phase-01 completion requires the current scope amendment")
        return
    require(amendment["path"] == EFFECTIVE_PHASE_SCOPE and SHA256.fullmatch(amendment["sha256"]),
            "Missing approved Phase-01 platform and release scope")
    if verify_evidence:
        verify_scope_amendment(amendment)
    require(ledger["authority"]["exit_criteria"] == EXIT_CRITERIA,
            "The ledger must name the current Phase-01 exit criteria")
    if required:
        require(evidence_path(EXIT_CRITERIA).is_file(), "The current Phase-01 exit criteria are missing")

    scope = ledger["effective_scope"]
    require(scope["exit_criteria"] == EXIT_CRITERIA,
            "The effective scope must use the current Phase-01 exit criteria")
    handoff = scope["manual_platform_handoff"]
    require(handoff["documentation"] == PLATFORM_HANDOFF_DOC, "Wrong Phase-01 platform handoff")
    exact_keys(handoff["excluded"], PLATFORM_HANDOFF_OBLIGATIONS, "Phase-01 manual platform obligations")
    active = {entry["id"] for entry in ledger["work"]}
    require(not active.intersection(PLATFORM_HANDOFF_OBLIGATIONS), "Manual platform obligation is active in Phase-01")

    release = scope["public_sdk_release"]
    require(release["version"] == "0.2.0" and release["package_registry"] == "crates.io"
            and release["reference_image_registry"] == "Docker Hub"
            and release["reference_image_identity"] == "immutable_oci_index_digest"
            and release["anonymous_external_install"] is True,
            "Public SDK release or anonymous external installation left Phase-01")
    exact_keys(release["packages"], PUBLIC_SDK_PACKAGES, "public SDK release packages")
    exact_keys(release["reference_image_platforms"], PUBLIC_SDK_LINUX_TARGETS, "SDK reference image platforms")

    product = scope["product_version_contract"]
    require(product["work_id"] == PRODUCT_VERSION_WORK and PRODUCT_VERSION_WORK in active
            and product["version_source"] == "selected_commit_cargo_product_package"
            and product["current_scope"] == "design_and_acceptance_plan"
            and product["actual_product_release_phase"] == "P10/P11",
            "Product version contract or product release boundary differs")


def validate(ledger, verify_evidence=False, verify_bindings=False):
    """Verify current obligations and the current results that are actually claimed."""
    require(ledger["schema_version"] == 2 and ledger["phase"] == "P01", "Unknown ledger version or phase")
    authority = ledger["authority"]
    require(authority["approved"] is True and authority["plan"] == "Phase-01 V2", "Missing approved V2")
    require(SHA256.fullmatch(authority["sha256"]), "Invalid approved plan digest")
    require(evidence_path(authority["documentation"]).is_file(), "Phase-01 technical plan is missing")
    check_effective_scope(ledger, verify_evidence)

    work = {item["id"]: item for item in ledger["work"]}
    require(len(work) == len(ledger["work"]), "Duplicate work identity")
    require(MANDATORY_WORK <= work.keys(), "A mandatory work item was removed")
    check_source_items(ledger, verify_files=verify_evidence or verify_bindings, verify_evidence=verify_evidence)
    exact_keys(ledger["rules"], PLAN_RULES, "rule set")
    exact_keys(ledger["conventions"], set(CONVENTION_RULES), "coding convention set")
    exact_keys(ledger["invariants"], PLAN_INVARIANTS, "invariant set")
    exact_keys((row["command"] for row in ledger["commands"]), PLAN_COMMANDS, "command set")
    for command in ledger["commands"]:
        require(command["state"] in STATES, f"Unknown command state: {command['command']}")
        check_references(command.get("evidence", []), verify_evidence)
    for family in ("source_items", "rules", "invariants"):
        require(all(row["owner"] in work for row in ledger[family].values()),
                f"{family} contains work without an owner")
    for identity, convention in ledger["conventions"].items():
        exact_keys(convention["rules"], CONVENTION_RULES[identity], f"convention {identity} rules")
        require(convention["title"] and convention["decision"] and convention["proof"],
                f"Convention {identity} has no design or acceptance proof")
        sources = convention["official_sources"]
        require(isinstance(sources, list) and sources
                and all(isinstance(url, str) and url.startswith("https://") for url in sources),
                f"Convention {identity} is missing primary language or tooling references")
    for identity, rule in ledger["rules"].items():
        require(rule["decision"] and rule["green"] and rule["red"], f"Missing rule contract: {identity}")
        require(rule["state"] in STATES, f"Unknown rule state: {identity}")
        check_references(rule["evidence"], verify_evidence)
    for identity, invariant in ledger["invariants"].items():
        require(invariant["p01_state"] in STATES and invariant["contract"] and invariant["later_evidence"],
                f"Invalid invariant: {identity}")
        check_references(invariant.get("evidence", []), verify_evidence)
    require(ledger["focus"] and all(k in work for k in ledger["focus"]), "Unknown or missing active work")
    for key, item in work.items():
        require(item["state"] in STATES and item["work"] and item["exit_condition"], f"Invalid work state: {key}")
        if item["state"] == "waiting":
            require(item["remaining"], f"Waiting work lacks a specific unmet condition: {key}")
        if item["state"] == "verified":
            require(not item["remaining"], f"Verified work still has remaining actions: {key}")
            if key == PRODUCT_VERSION_WORK:
                require(item["evidence"] == [PLATFORM_HANDOFF_DOC] and evidence_path(PLATFORM_HANDOFF_DOC).is_file(),
                        "The accepted product version design must be documented in the repository")
        check_references(item["evidence"], verify_evidence)
    return Counter(row["state"] for row in work.values())


def require_complete(ledger):
    """Allow phase closure only when every mandatory family has evidence."""
    check_effective_scope(ledger, required=True)
    from current_results import verify

    verify(required=True)
    incomplete = [row["id"] for row in ledger["work"]
                  if row["id"] in REQUIRED_P01_WORK and row["state"] != "verified"]
    require(not incomplete, "Phase-01 has outstanding approved work: " + ", ".join(incomplete))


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
        require(name not in result, f"Duplicate ledger field: {name}")
        result[name] = value
    return result


def main():
    """Report factually verified ledger structure rather than an invented phase pass."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify-evidence", action="store_true", help="verify current results claimed by the ledger")
    parser.add_argument("--verify-bindings", action="store_true", help="verify deliveries using checkout files")
    parser.add_argument("--require-complete", action="store_true", help="require the current Phase-01 exit conditions")
    parser.add_argument("--run", action="store_true", help="run the seven normal commands and replace the current result summary")
    args = parser.parse_args()
    try:
        contents = read_ledger()
        if args.run or args.verify_bindings or args.require_complete:
            check_resource_bindings()
        counts = validate(contents, args.verify_evidence or args.require_complete, args.verify_bindings)
        if args.run:
            from current_results import capture, require_complete_commands

            result = capture()
            require_complete_commands(result)
        if args.require_complete:
            require_complete(contents)
        elif args.verify_evidence:
            from current_results import verify

            if verify() is None:
                print("No current command summary. Runtime and publication exit conditions remain open.")
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as failure:
        parser.exit(1, f"Phase-01 ledger invalid: {failure}\n")
    print(f"V2 coverage: {len(PLAN_SOURCE_ITEMS)} source items, {len(CONVENTION_RULES)} conventions, "
          f"{len(PLAN_RULES)} rules, "
          f"{len(PLAN_INVARIANTS)} invariants, {len(PLAN_COMMANDS)} commands")
    print(f"Work: {dict(sorted(counts.items()))}. Focus: {', '.join(contents['focus'])}")


if __name__ == "__main__":
    main()
