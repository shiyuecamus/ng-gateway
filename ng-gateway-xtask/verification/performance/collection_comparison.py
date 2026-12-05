"""Qualify one receiving-key change against its frozen source through the real 100k Modbus workload."""
import argparse
from fractions import Fraction
import json
from pathlib import Path
from statistics import median
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.snapshot_checkout import ROOT, digest, save, verify_tree

from check import require, unique_object
from performance.observe_zero_rules import BENCHMARK, REGISTRY, artifact, collect, measure_scale, scale_coordinates
from performance.paired_receipt import FROZEN_OBSERVATION_FEATURE

POINTS = 100_000
PRODUCT_CHANGES = {
    "ng-gateway-sdk/src/collection/plan.rs",
    "ng-gateway-sdk/src/ffi/point_sample/mod.rs",
    "ng-gateway-native/src/collection.rs",
    "ng-gateway-native/src/sample_batch.rs",
}
REGRESSIONS = {
    "ng-gateway-sdk/tests/collection_plan.rs",
    "ng-gateway-sdk/tests/unit/ffi/native_point_sample.rs",
}
FROZEN_TOOL_NAMES = {
    "admit-workbooks.mjs", "collection_comparison.py", "fanout-actor.mjs", "ingress.py",
    "mapping-actor.mjs", "monitor-actor.mjs", "observe_zero_rules.py", "performance-workloads.json",
    "performance_snapshot.py",
}


def read(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def qualify(cohort, *, frozen=False):
    src = (cohort / "source").resolve(strict=True)
    snapshot = read(cohort / "source.json")
    result = read(cohort / "qualified-build.json")
    terminal = read(cohort / "cargo-terminal.json")
    require({k: v for k, v in terminal.items() if k != "artifacts"} ==
            {k: v for k, v in result.items() if k != "artifacts"} and not terminal["artifacts"]
            and result["status"] == 0 and result["cwd"] == str(src)
            and result["business_snapshot"] == snapshot["product"]["sha256"]
            and result["ui_snapshot"] == snapshot["ui"]["sha256"]
            and result["cargo_events_sha256"] == digest(cohort / "cargo.jsonl")
            and result["diagnostics_sha256"] == digest(cohort / "cargo.stderr")
            and result["lock_sha256"] == digest(src / "Cargo.lock"),
            "Measurement role differs from its original compiler terminal")
    verify_tree(src, snapshot["product"], False)
    verify_tree(src / "ng-gateway-ui", snapshot["ui"], True)
    target = Path(result["target"]).resolve(strict=True)
    require(target == (cohort / "cargo-target").resolve(strict=True), "Unexpected comparison target")
    products = {}
    host_features = [FROZEN_OBSERVATION_FEATURE.split("/", 1)[1]] if frozen else []
    selectors = {
        "host": ("ng-gateway-bin/Cargo.toml", "ng-gateway-bin", host_features),
        "image": ("ng-gateway-southward/modbus/Cargo.toml", "ng_driver_modbus", []),
    }
    events = [json.loads(line) for line in (cohort / "cargo.jsonl").read_bytes().splitlines()]
    require(events[-1] == {"reason": "build-finished", "success": True}, "Cargo did not complete the role")
    for role, (manifest, name, features) in selectors.items():
        item = result["artifacts"][role]
        rows = [r for r in events if r["reason"] == "compiler-artifact" and
                Path(r["manifest_path"]).resolve() == src / manifest and r["target"]["name"] == name and
                not r["profile"]["test"]]
        require(len(rows) == 1, f"Missing or ambiguous {role} Cargo output")
        row, = rows
        copy = Path(item["path"]).resolve(strict=True)
        original = target / "release" / copy.name
        require(copy.parent == cohort and str(original) in row["filenames"] and
                row["features"] == item["features"] == features and row["profile"] == item["profile"] and
                digest(original) == item["sha256"] == digest(copy), f"Wrong or replaced {role} product")
        products[role] = artifact(copy)
    return snapshot, result, {**products, "source_sha256": result["business_snapshot"], "gateway_contract": "installed-v2"}


def verify_delta(base, before, after, candidate):
    changes = read(candidate / "source-delta.json")
    require(changes["base_manifest_sha256"] == digest(base / "source.json")
            and before["head_gitlink"] == after["head_gitlink"] and before["ui"] == after["ui"]
            and before["product"]["head"] == after["product"]["head"],
            "The receiving-key comparison has different base or UI inputs")
    old, new = [item["product"]["files"] for item in (before, after)]
    require(old.keys() == new.keys(), "The candidate changed the source inventory")
    delta = {key: {"before": old[key]["sha256"], "after": new[key]["sha256"]} for key in old if old[key] != new[key]}
    require(delta.keys() == PRODUCT_CHANGES | REGRESSIONS and delta == changes["changes"],
            "The receiving-key comparison contains unreviewed changes")
    return delta


def fixture_identity():
    perf = BENCHMARK.parent
    scripts = (BENCHMARK, REGISTRY, perf / "observe_zero_rules.py", perf / "ingress.py",
               perf / "fanout-actor.mjs", perf / "mapping-actor.mjs", perf / "monitor-actor.mjs",
               Path(__file__).resolve(), Path(__file__).with_name("snapshot_checkout.py"))
    return {str(path.relative_to(ROOT)): digest(path) for path in scripts}


def frozen_fixture(base, snapshot, instruments):
    """Read the archived rules and bind the original command path by its frozen bytes."""
    source = base / "source"
    expected = snapshot["product"]["files"]
    files = {}
    for name, checksum in instruments.items():
        relative = Path(name)
        require(not relative.is_absolute() and ".." not in relative.parts
                and relative.as_posix() == name and relative.name in FROZEN_TOOL_NAMES
                and relative.name not in files and expected.get(name, {}).get("sha256") == checksum
                and digest(source / relative) == checksum,
                f"Frozen collection verification input changed: {name}")
        files[relative.name] = relative
    require(files.keys() == FROZEN_TOOL_NAMES, "Frozen collection comparison is missing its original verification inputs")
    policy = read(source / files["performance-workloads.json"])
    return policy, ROOT / files[BENCHMARK.name]


def run(args):
    out, base = args.directory.resolve(), args.baseline.resolve(strict=True)
    peer, validator = artifact(args.peer), artifact(args.validator)
    before, prebuild, first = qualify(base, frozen=args.replay_frozen)
    if args.replay_frozen:
        instruments = read(out / "inputs.json")["fixture_sha256"]
        policy, benchmark = frozen_fixture(base, before, instruments)
    else:
        instruments = fixture_identity()
        policy, benchmark = read(REGISTRY), BENCHMARK
    replay = args.replay or args.replay_frozen
    config = {"source_sha256": first["source_sha256"], "baseline": str(base), "peer": peer, "validator": validator,
              "fixture_sha256": instruments, "points": POINTS, "pairs": policy["comparison"]["minimum_pairs"]}
    if args.first:
        out.mkdir(parents=True, mode=0o700)
        save(out / "inputs.json", config)
        common = scale_coordinates(out, POINTS, policy, peer, validator, replay=False)
        pair = out / "pair-1"
        pair.mkdir()
        collect(pair, "baseline", {**common, **first}, policy["observation"])
        return
    require(args.candidate and out.is_dir() and read(out / "inputs.json") == config,
            "Start the original baseline leg before completing its comparison")
    candidate = args.candidate.resolve(strict=True)
    after, postbuild, second = qualify(candidate, frozen=args.replay_frozen)
    delta = verify_delta(base, before, after, candidate)
    require(all(prebuild[key] == postbuild[key] for key in ("argv", "machine", "rustc", "lock_sha256", "ui_snapshot"))
            and all(prebuild["artifacts"][r]["profile"] == postbuild["artifacts"][r]["profile"] for r in ("host","image")),
            "Different toolchain, UI, dependencies or build options across receiving-key roles")
    roles = {"baseline": first, "candidate": second}
    selected = measure_scale(out, POINTS, config["pairs"], policy, roles, peer, validator,
                             replay=replay, resume=not replay, benchmark=benchmark)
    if not replay:
        save(out / "collection-result.json", selected)
    else:
        require(selected == read(out / "collection-result.json"), "Stored result differs from original observed windows")
    require(config["pairs"] == selected["observed_pairs"] == selected["thermally_matched_pairs"],
            "A complete comparison requires every original thermal pair")
    frames = {role: [row["measured"][role]["ingress"] for row in selected["pairs"]] for role in roles}
    normalized = {role: {metric: float(median(Fraction(row[metric], row["accepted"]) for row in rows))
                        for metric in ("allocation_requests", "allocated_bytes", "point_key_copy_bytes",
                                       "coverage_checks", "coverage_dispositions")}
                  for role, rows in frames.items()}
    comparison = selected["comparison"]
    require(all(row["point_key_copy_bytes"] > 0 for row in frames["baseline"])
            and all(row["point_key_copy_bytes"] == 0 for row in frames["candidate"])
            and normalized["candidate"]["allocation_requests"] < normalized["baseline"]["allocation_requests"]
            and normalized["candidate"]["allocated_bytes"] < normalized["baseline"]["allocated_bytes"]
            and comparison["meets_minimum_throughput"] and comparison["meets_ingress_p99_target"],
            "The observed 100k reception did not meet its registered behavior and cost limits")
    report = {"source_delta": delta, "per_accepted_point": normalized, "medians": selected["pair_medians"],
              "comparison": comparison, "inputs": config, "candidate": str(candidate),
              "candidate_source_sha256": second["source_sha256"], "paired_raw_sha256": digest(out / "collection-result.json")}
    if args.replay_frozen:
        require(frozen_fixture(base, before, instruments) == (policy, benchmark),
                "Frozen inputs changed during collection replay")
    else:
        require(fixture_identity() == instruments, "The verifier changed across the physical comparison")
    if replay:
        require(read(out / "qualification.json") == report, "Qualification does not replay")
    else:
        save(out / "qualification.json", report)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--peer", type=Path, required=True)
    parser.add_argument("--validator", type=Path, required=True)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--first", action="store_true", help="Start the real baseline before the candidate has linked")
    mode.add_argument("--replay", action="store_true", help="Rebuild findings from both roles' original raw outputs")
    mode.add_argument("--replay-frozen", action="store_true", help="Replay the archived pre-retirement comparison from its frozen tools")
    run(parser.parse_args())
