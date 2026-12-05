#!/usr/bin/env python3
"""Bind the initial P01 scenario registry to its actual archived P00 Rust run."""
import argparse
import hashlib
import json
import re
from collections import Counter, defaultdict
from dataclasses import dataclass
from datetime import datetime
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import DIRECTORY, PLAN_INVARIANTS, ROOT, digest, require, unique_object

SCOPE = "p00_archived_rust_behavior"
REQUIRED_CASES = {
    "batch-rejection", "batch-snapshot-atomicity", "retired-delivery-ack",
    "late-configuration-completion", "repeated-observation-time",
    "queued-and-started-sql-retirement", "native-sql-argument-retirement",
    "native-thread-retirement", "physical-claim-transaction", "control-cancellation-race",
    "control-late-completion", "alarm-transaction-retry", "startup-constructor-retirement",
    "shutdown-original-deadline",
}
RUNNER = re.compile(r"\s*Running (?:unittests )?(?P<source>.+?) \((?P<artifact>.+)\)\s*")
RESULT = re.compile(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;.*")
ARTIFACT_STEM = re.compile(r"(?P<name>.+)-[0-9a-f]+(?:\.exe)?")
TEST_ROW = re.compile(r"test (?P<name>\S+)(?: - should panic)? \.\.\. (?P<outcome>ok|FAILED|ignored(?:, .*)?)")


@dataclass(frozen=True)
class CargoTarget:
    """Cargo's declared source and the corresponding historical runner coordinates."""
    source: Path
    runner: tuple


def read_json(path):
    """Read evidence or a registry without permitting duplicate fields."""
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def registry_cases(registry):
    """Reject incomplete or repeated baseline obligations."""
    require(registry["schema_version"] == 1 and registry["phase"] == "P01"
            and registry["scope"] == SCOPE, "Invalid baseline registry identity")
    rows = registry["cases"]
    ids = [case["id"] for case in rows]
    require(len(set(ids)) == len(ids) and set(ids) == REQUIRED_CASES,
            "Baseline registry differs from the required scenarios")
    require(all(case["invariant"] in PLAN_INVARIANTS for case in rows), "Unknown invariant in registry")
    coordinates = [(case["package"], case["target"], case["name"]) for case in rows]
    require(len(set(coordinates)) == len(coordinates), "A Cargo test was registered more than once")
    return rows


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


def test_groups(log, selected):
    """Read per-executable completions for the registry's declared target coordinates."""
    groups = defaultdict(list)
    active = None
    for line in log.splitlines():
        runner = RUNNER.fullmatch(line)
        if runner:
            require(active is None, "Cargo started another test before closing its prior result")
            artifact = runner["artifact"]
            stem = ARTIFACT_STEM.fullmatch(Path(artifact).name)
            key = (runner["source"], stem["name"] if stem else "")
            if key in selected:
                active = (key, artifact, {})
        elif active is not None:
            test = TEST_ROW.fullmatch(line)
            if test:
                require(test["name"] not in active[2], f"Duplicate libtest result: {test['name']}")
                active[2][test["name"]] = test["outcome"].split(",", 1)[0]
            elif result := RESULT.fullmatch(line):
                key, artifact, statuses = active
                counts = Counter(statuses.values())
                require((counts["ok"], counts["FAILED"], counts["ignored"])
                        == tuple(map(int, result.groups()[1:])), f"Incomplete libtest results: {artifact}")
                groups[key].append((artifact, result[1], statuses))
                active = None
    require(active is None, "Final libtest executable lacks a terminal result")
    return groups


def contextual_target(entry, target, snapshot, provenance):
    """Prove ownership when multiple packages use the same relative test target name."""
    require(provenance is not None, f"Baseline case needs Cargo module provenance: {entry['id']}")
    source_digests = provenance["source_sha256"]
    paths = ("Cargo.lock", entry["source"], target.source.relative_to(ROOT).as_posix())
    require(all(source_digests.get(path) == snapshot["root"]["files"][path]["sha256"] for path in paths),
            f"Target provenance uses different source for {entry['id']}")
    report = provenance["report"]
    require(report["all_targets"] is True, "Target provenance omitted Cargo tests")
    matching = [row for row in report["files"] if row["file"] == entry["source"]]
    require(len(matching) == 1 and len(matching[0]["results"]) == 1,
            f"Target provenance omitted {entry['source']}")
    finding = matching[0]["results"][0]
    require(finding["kind"] == "module_contexts" and finding["contexts"]
            and all(Path(context["crate_root"]) == target.source for context in finding["contexts"]),
            f"Test source has an ambiguous compilation owner: {entry['id']}")


def reconcile(cases, targets, groups, snapshot, provenance=None):
    """Require one observed passing execution for every named baseline case."""
    rows = []
    sources = snapshot["root"]["files"]
    target_cardinality = Counter(target.runner for target in targets.values())
    for entry in cases:
        identity = entry["id"]
        target = (entry["package"], entry["target"])
        require(target in targets, f"Baseline case has no Cargo target: {identity}")
        cargo_target = targets[target]
        if target_cardinality[cargo_target.runner] != 1:
            contextual_target(entry, cargo_target, snapshot, provenance)
        matching = [(artifact, result) for artifact, result, statuses in groups[cargo_target.runner]
                    if entry["name"] in statuses and statuses[entry["name"]] == "ok"]
        require(len(matching) == 1 and matching[0][1] == "ok",
                f"Baseline case lacks one passing execution in its exact target: {identity}")
        source = sources.get(entry["source"], {})
        require(source.get("kind") == "file" and source.get("sha256"),
                f"Baseline case lacks archived source bytes: {identity}")
        rows.append({**entry, "required_phase": "P01", "evidence_kind": "rust_libtest",
                     "artifact": matching[0][0], "archive_source_sha256": source["sha256"],
                     "state": "ARCHIVED_PASS"})
    return rows


def main():
    """Report only the archived baseline and the invariants represented in it."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--receipt", type=Path, required=True)
    parser.add_argument("--source-snapshot", type=Path, required=True)
    parser.add_argument("--metadata", type=Path, required=True)
    parser.add_argument("--module-contexts", type=Path)
    args = parser.parse_args()
    try:
        terminal = read_json(args.receipt)
        require(terminal["state"] == "PASSED" and terminal["exit_code"] == 0,
                "The archived Cargo execution did not pass")
        require(Path(terminal["cwd"]).resolve() == ROOT, "Receipt names a different workspace")
        log = Path(terminal["log"]["path"])
        require(digest(log) == terminal["log"]["sha256"], "Archived Cargo output changed")
        snapshot = read_json(args.source_snapshot)
        source = {"root": snapshot["root"], "phase_inputs": snapshot["phase_inputs"]}
        encoded = json.dumps(source, sort_keys=True, ensure_ascii=True, separators=(",", ":")).encode()
        require(hashlib.sha256(encoded).hexdigest() == snapshot["source_sha256"], "Archived source identity changed")
        require(datetime.fromisoformat(snapshot["captured_at_utc"]) <= datetime.fromisoformat(terminal["at_utc"]),
                "Source capture postdates the run")
        registered = registry_cases(read_json(DIRECTORY / "system/system-baseline-cases.json"))
        metadata = read_json(args.metadata)
        require(metadata["version"] == 1 and Path(metadata["workspace_root"]).resolve() == ROOT,
                "Cargo metadata names a different workspace or schema")
        targets = cargo_targets(metadata)
        selected = {targets[(case["package"], case["target"])].runner for case in registered
                    if (case["package"], case["target"]) in targets}
        provenance = read_json(args.module_contexts) if args.module_contexts else None
        rows = reconcile(registered, targets, test_groups(log.read_text(), selected), snapshot, provenance)
    except (OSError, KeyError, TypeError, ValueError) as failure:
        parser.exit(1, f"System baseline could not be verified: {failure}\n")
    observed = {row["invariant"] for row in rows}
    print(json.dumps({"phase": "P01", "scope": SCOPE, "state": "ARCHIVE_REPLAY_VERIFIED",
                      "source_sha256": snapshot["source_sha256"],
                      "terminal_sha256": digest(args.receipt), "metadata_sha256": digest(args.metadata),
                      "module_contexts_sha256": digest(args.module_contexts) if args.module_contexts else None,
                      "cases": rows, "invariants_outside_this_registry": sorted(PLAN_INVARIANTS - observed)},
                     indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
