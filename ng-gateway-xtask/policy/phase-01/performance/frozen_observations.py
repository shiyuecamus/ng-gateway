"""Re-read current sampling from the unchanged frozen release after the approved scope decision."""

from datetime import datetime, timedelta
from hashlib import file_digest, sha256
import json
import subprocess
import tarfile

from build_receipt import build_events, source_identity
from check import ROOT, digest, require
from frozen_product import git, verify_frozen_product
from performance import observe_dirty as dirty
from performance import observe_zero_rules as zero
from performance.paired_receipt import OBSERVATION_FEATURE, inside, read_receipt, source_input
from performance.stage_observer import baseline_sources

BENCH_HELPER = "third-party/futures-intrusive/benches/utils/mod.rs"
FROZEN_BENCH_SHA = "21a3a06cfe929ad1e460571991efac484763b5214e132f8dca3acf22ee625aed"
OBSERVED_BENCH_SHA = "a00db13c6f6945a1d1e390e0a35811ac47e355976cf0fff93574da15dfcc4e34"


def frozen_sampling_contract(registry):
    """Require the original workload, observer, Release and measurement window."""
    commit = verify_frozen_product(registry["fixed_dirty_baseline_limits"]["frozen_candidate_commit"])
    original = json.loads(git("show", f"{commit}:{zero.REGISTRY.relative_to(ROOT)}"))
    require(all(original[field] == registry[field] for field in (
        "host_profile", "comparison", "observation", "workloads", "baseline_reference",
    )), "The actual frozen workload or observer selection changed")
    return commit


def verify_sampling_sources(commit, observed, sources, required, events):
    """Compare the raw sampling manifest with the Git checkout, including its one non-built file."""
    require(source_identity(sources) == observed, "The retained sampling source identity changed")
    old = {name: digest for name, digest in sources.items() if digest is not None}
    expected, bench = {}, None
    with subprocess.Popen(["git", "archive", "--format=tar", commit], cwd=ROOT, stdout=subprocess.PIPE) as tree:
        with tarfile.open(fileobj=tree.stdout, mode="r|") as archive:
            for member in archive:
                name = member.name
                if not member.isfile() or (name not in old and name not in required and not source_input(name)):
                    continue
                with archive.extractfile(member) as stream:
                    if name == BENCH_HELPER:
                        bench = stream.read()
                        expected[name] = sha256(bench).hexdigest()
                    else:
                        expected[name] = file_digest(stream, "sha256").hexdigest()
        require(tree.wait(timeout=60) == 0, "Cannot read the approved sampling tree")
    require(old.keys() == expected.keys(), "The retained sampling source inventory changed")
    changes = {name for name, sha in old.items() if expected[name] != sha}
    if changes:
        require(changes == {BENCH_HELPER} and expected[BENCH_HELPER] == FROZEN_BENCH_SHA
                and old[BENCH_HELPER] == OBSERVED_BENCH_SHA
                and sha256(bench.replace(b"\n", b"\r\n")).hexdigest() == OBSERVED_BENCH_SHA,
                "The retained sampling used changed authored inputs")
        units = [row["target"] for row in build_events(events) if row["reason"] == "compiler-artifact"
                 and "third-party/futures-intrusive" in row["manifest_path"]]
        require(units and all(unit["kind"] == ["lib"] and unit["src_path"].endswith(
            "/third-party/futures-intrusive/src/lib.rs") for unit in units),
            "The differently checked-out vendored benchmark helper entered the sampling build")
    return {"observed_source_sha256": observed, "frozen_source_sha256": source_identity(expected),
            "unbuilt_checkout_changes": sorted(changes)}


def replay_large_zero_scale(receipt, registry):
    """Replay the five already measured 100,000-point pairs and their repaired P00 Release."""
    commit = frozen_sampling_contract(registry)
    work, index = zero.read_zero_index(inside(receipt), registry, 100_000)
    source = verify_sampling_sources(
        commit, index["source_sha256"]["candidate"], index["inputs_sha256"],
        {path.relative_to(ROOT).as_posix() for path in zero.observer_inputs(registry)},
        work / "candidate-build/cargo.jsonl",
    )
    measurement = zero.replay_zero_index(work, index, registry)
    (scale,) = measurement["scales"]
    require(scale["thermally_matched_pairs"] >= registry["comparison"]["minimum_pairs"]
            and scale["comparison"]["meets_minimum_throughput"] is True,
            "The retained 100,000-point workload lacks five valid throughput pairs")
    return {"sampling": source, "measurement": measurement}


def raw_dirty_result(work, index, shape, role, recipe, prior):
    """Retain an actual red terminal and replay successful outcomes through the normal reader."""
    if prior is None or prior["state"] == "PASSED":
        outcome = dirty.read_round(work, index, role, shape, recipe)
        if prior is not None:
            expected = {"state", "exit_code", "dirty_sha256", "broker_sha256", "ingress_sha256"}
            require(prior.keys() == expected and all(outcome[key] == value for key, value in prior.items()),
                    "The retained dirty round changed")
        return outcome
    terminal = read_receipt(work / f"{role}-terminal.json")
    require(prior["state"] == "FAILED" and role == "baseline" and terminal["state"] == "FAILED"
            and isinstance(terminal["exit_code"], int) and terminal["exit_code"] != 0
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error")),
            "The recorded baseline failure lacks its original failed terminal")
    plan = work / f"{role}.json"
    relay = read_receipt(work / "relay-ready.json")
    require(terminal["argv"] == ["node", str(zero.BENCHMARK), str(plan), str(work / role)]
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and read_receipt(plan) == {"role": role, **dirty.plan_for(work, index, role, shape, recipe, relay)},
            "The original failed baseline used another workload")
    verified = read_receipt(work / role / "process-retirement.json")
    require(verified["gateway"]["code"] == 1 or verified["gateway"]["signal"] == "SIGKILL",
            "The retained baseline failure did not show the recorded Gateway retirement problem")
    return prior


def replay_fixed(directory, registry):
    """Keep the original P00 results and reread the real additional candidate windows."""
    work = inside(directory)
    commit = frozen_sampling_contract(registry)
    raw = read_receipt(work / "fixed-readback.json")
    require(digest(work / "results.json") == raw["original_results_sha256"],
            "The original fixed-change results changed")
    prepared = read_receipt(work / "build-prepared.json")
    index = raw["inputs"]
    limits = dirty.approved_baseline_limits(registry)
    expected = [shape for shape in dirty.shapes(registry) if shape["scope"] == "fixed_dirty"]
    minimum = registry["comparison"]["minimum_pairs"]
    require(index["shapes"] == expected and index["pairs"] == minimum and
            prepared["products"] == index["products"]["candidate"],
            "The retained fixed-change run omitted approved coordinates or changed products")
    source = verify_sampling_sources(
        commit, index["source_sha256"]["candidate"], prepared["sources"],
        {path.relative_to(ROOT).as_posix() for path in dirty.observer_inputs(registry)},
        work / "candidate-build/cargo.jsonl",
    )
    base, original, _, overlay = baseline_sources(registry, "sparse_dirty")
    staged = {**original, **overlay}
    checkout = work.parent / "p00"
    require(base == index["baseline_commit"] and source_identity(original) == index["source_sha256"]["baseline"]
            and source_identity(staged) == index["baseline_observed_source_sha256"]
            and all(digest(checkout / name) == sha for name, sha in staged.items()),
            "The retained fixed-change run lost the original P00 sources")
    old = zero.verify_build(work.parent / "original-build", checkout, work.parent / "cargo-target",
                            (OBSERVATION_FEATURE,), dirty.IMAGES, index["products"]["baseline"])
    current = zero.verify_build(work / "candidate-build", ROOT, ROOT / "target",
                                (OBSERVATION_FEATURE,), dirty.IMAGES, index["products"]["candidate"])
    dirty.compare_builds({"baseline": old, "candidate": current}, registry)
    for name in ("peer", "validator"):
        zero.verified_reference(index["inputs"][name])
    observed = []
    traces = set()
    recipe = dirty.recipe_for(registry)
    timing = {"original": [], "additional": []}

    def actual_round(folder, clock, shape, role, prior=None):
        folder = inside(folder)
        terminal = read_receipt(folder / f"{role}-terminal.json")
        start = datetime.fromisoformat(terminal["at_utc"])
        elapsed = terminal["elapsed_seconds"]
        intervals = timing["additional" if prior is None else "original"]
        require(elapsed > 0 and (not intervals or start >= intervals[-1][1]),
                "The original fixed-change timing windows overlap")
        intervals.append((start, start + timedelta(seconds=elapsed)))
        row = raw_dirty_result(folder, clock, shape, role, recipe, prior)
        if row["state"] == "PASSED":
            for key in ("dirty_sha256", "broker_sha256", "ingress_sha256"):
                require(row[key] not in traces, "The retained fixed-change trace was reused")
                traces.add(row[key])
        return row

    for shape, earlier in zip(expected, raw["observations"], strict=True):
        require(all(earlier[key] == value for key, value in shape.items()), "The original fixed-change coordinate moved")
        trials, rounds = [], []
        for number, pair in enumerate(earlier["pairs"], 1):
            order = dirty.execution_order(number)
            require(pair["pair"] == number and pair["order"] == order
                    and list(pair["results"]) == order, "The original fixed-change order changed")
            results = {
                role: actual_round(work / f"{dirty.coordinate(shape)}-{number}-{role}",
                                   index, shape, role, pair["results"][role])
                for role in order
            }
            trials.append({"pair": number, "order": order, "results": results})
            if results["candidate"]["state"] == "PASSED":
                rounds.append({"round": len(rounds) + 1, "order": ["candidate"],
                               "results": {"candidate": results["candidate"]}})
        result = dirty.paired_scope(shape, trials, registry)
        require(all(result[name] == earlier[name] for name in (
            "thermally_matched_pairs", "throughput_ratio", "confirmed_throughput_ratio", "complete",
        )), "The original fixed-change paired result changed")
        limit = limits.get((shape["points"], shape["changed"]))
        if limit is None:
            require(dirty.complete_observation(result, minimum), "An ordinary fixed-change coordinate still lacks its pairs")
            observed.append(result)
            continue
        failures = [{"pair": row["pair"], "detail": row["results"]["baseline"]["detail"]}
                    for row in trials if row["results"]["baseline"]["state"] == "FAILED"]
        require(result["thermally_matched_pairs"] == limit["original_valid_pairs"] and len(failures) == 1,
                "The original P00 count or failed terminal changed")
        original_pair_subset = {
            "valid_pairs": result["thermally_matched_pairs"],
            "throughput_ratio": result["throughput_ratio"],
            "confirmed_throughput_ratio": result["confirmed_throughput_ratio"],
        }
        additional = work / "approved-candidate-only"
        for offset in range(1, minimum - len(rounds) + 1):
            folder = additional / f"{dirty.coordinate(shape)}-candidate-{offset}"
            relay = read_receipt(folder / "relay-ready.json")
            clock = {**index, "broker_port": relay["broker_port"]}
            outcome = actual_round(folder, clock, shape, "candidate")
            rounds.append({"round": len(rounds) + 1, "order": ["candidate"], "results": {"candidate": outcome}})
        result = dirty.candidate_scope(shape, limit, rounds, minimum)
        result["original_failed_rounds"] = failures
        require(result["original_pair_subset"] == original_pair_subset,
                "The reported historical subset differs from the original measured ratios")
        require(dirty.complete_observation(result, minimum), "The limited coordinate lacks five distinct candidate rounds")
        observed.append(result)
    require(timing["additional"] and timing["original"][-1][1] <= timing["additional"][0][0],
            "Additional candidate results overlap the original fixed-change run")
    return {"sampling": source, "observations": observed, "products": index["products"]}
